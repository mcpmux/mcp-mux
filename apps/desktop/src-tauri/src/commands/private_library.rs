//! Tauri commands for managing the user's local Private Library (`private-library.json`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mcpmux_core::application::ServerAppService;
use mcpmux_core::{InstalledServer, PrivateLibraryService, ServerDefinition, ServerSource};
use mcpmux_gateway::pool::transport::resolution::resolve_transport_config;
use mcpmux_gateway::{ConnectionContext, ConnectionResult, ServerKey};
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::RwLock;
use tracing::warn;
use uuid::Uuid;

use crate::commands::gateway::GatewayAppState;
use crate::commands::server_manager::ServerManagerState;
use crate::state::AppState;

#[derive(Debug, Clone, Serialize)]
pub struct PrivateServerUsage {
    pub count: usize,
    pub space_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct SavePrivateServerResult {
    pub definition: ServerDefinition,
    pub propagated_spaces: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpaceCustomServerCandidate {
    pub space_id: String,
    pub space_name: String,
    pub file_path: String,
    pub definition: ServerDefinition,
    pub already_in_library: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportSpaceCustomServerResult {
    pub definition: ServerDefinition,
    pub linked_space_id: Option<String>,
    pub propagated_spaces: Vec<String>,
}

/// Reconnect an already-running Space installation after its Private Library
/// base definition changed.
async fn reconnect_if_running(
    installed: &InstalledServer,
    definition: &ServerDefinition,
    app_state: &AppState,
    server_manager_state: &Arc<RwLock<ServerManagerState>>,
    gateway_state: &Arc<RwLock<GatewayAppState>>,
) {
    if !installed.enabled {
        return;
    }
    // Attached: the running instance lives in the daemon.
    if app_state.is_attached() {
        if let Err(e) = crate::commands::server_manager::reconnect_on_daemon(
            app_state,
            &installed.space_id,
            &installed.server_id,
        )
        .await
        {
            warn!(
                server_id = %installed.server_id,
                "[PrivateLibrary] Daemon reconnect after a definition change failed: {}",
                e
            );
        }
        return;
    }
    let Ok(space_uuid) = Uuid::parse_str(&installed.space_id) else {
        return;
    };

    let (manager, pool_service) = {
        let sm = server_manager_state.read().await;
        match (&sm.manager, &sm.pool_service) {
            (Some(m), Some(p)) => (m.clone(), p.clone()),
            _ => return,
        }
    };

    let key = ServerKey::new(space_uuid, &installed.server_id);
    let _ = manager.cancel_auth(&key).await;
    pool_service.remove_instance(space_uuid, &installed.server_id);
    manager.set_connecting(&key).await;

    let transport = match resolve_transport_config(
        &definition.transport,
        installed,
        Some(app_state.credential_profile_repository.as_ref()),
        Some(app_state.data_dir()),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            manager.set_error(&key, e.to_string()).await;
            return;
        }
    };
    let ctx = ConnectionContext::auto(space_uuid, installed.server_id.clone(), transport);

    match pool_service.connect_server(&ctx).await {
        ConnectionResult::Connected { features, .. } => {
            manager.set_connected(&key, features).await;
        }
        ConnectionResult::OAuthRequired { .. } => {
            manager.set_auth_required(&key, None).await;
            if let Some(ref fs) = gateway_state.read().await.feature_service {
                let _ = fs
                    .mark_unavailable(&installed.space_id, &installed.server_id)
                    .await;
            }
        }
        ConnectionResult::Failed { error } => {
            manager.set_error(&key, error).await;
            if let Some(ref fs) = gateway_state.read().await.feature_service {
                let _ = fs
                    .mark_unavailable(&installed.space_id, &installed.server_id)
                    .await;
            }
        }
    }
}

#[tauri::command]
pub async fn get_private_server_usage(
    server_id: String,
    app_service: State<'_, Arc<RwLock<Option<ServerAppService>>>>,
) -> Result<PrivateServerUsage, String> {
    let service_lock = app_service.read().await;
    let service = service_lock
        .as_ref()
        .ok_or("ServerAppService not initialized")?;

    let installs = service
        .list_private_installations(&server_id)
        .await
        .map_err(|e| e.to_string())?;

    let space_ids: Vec<String> = installs.into_iter().map(|s| s.space_id).collect();
    Ok(PrivateServerUsage {
        count: space_ids.len(),
        space_ids,
    })
}

#[tauri::command]
pub async fn save_private_server(
    definition: ServerDefinition,
    propagate: bool,
    app: AppHandle,
    state: State<'_, AppState>,
    app_service: State<'_, Arc<RwLock<Option<ServerAppService>>>>,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<SavePrivateServerResult, String> {
    // Attached: the daemon keeps its own catalog and runs the servers, so it
    // saves, reloads, propagates and reconnects; this window only reloads
    // its copy of the catalog.
    if let Some(client) = state.control_client() {
        let result: SavePrivateServerResult = client
            .call_typed(
                mcpmux_control::Method::LibrarySave,
                mcpmux_control::LibrarySaveParams {
                    definition,
                    propagate,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        state.server_discovery().reload_private_library().await;
        if let Err(e) = app.emit(
            "private-library-changed",
            serde_json::json!({ "action": "saved", "server_id": result.definition.id }),
        ) {
            warn!("[PrivateLibrary] Failed to emit event: {}", e);
        }
        return Ok(result);
    }

    let saved = state
        .server_discovery()
        .private_library()
        .save(definition)
        .await
        .map_err(|e| e.to_string())?;

    state.server_discovery().reload_private_library().await;

    let mut propagated_spaces = Vec::new();
    if propagate {
        let updated_installations = {
            let service_lock = app_service.read().await;
            let service = service_lock
                .as_ref()
                .ok_or("ServerAppService not initialized")?;
            service
                .propagate_private_definition(&saved)
                .await
                .map_err(|e| e.to_string())?
        };

        for installed in &updated_installations {
            propagated_spaces.push(installed.space_id.clone());
            reconnect_if_running(
                installed,
                &saved,
                &state,
                &server_manager_state,
                &gateway_state,
            )
            .await;
        }
    }

    if let Err(e) = app.emit(
        "private-library-changed",
        serde_json::json!({ "action": "saved", "server_id": saved.id }),
    ) {
        warn!("[PrivateLibrary] Failed to emit event: {}", e);
    }

    Ok(SavePrivateServerResult {
        definition: saved,
        propagated_spaces,
    })
}

#[tauri::command]
pub async fn delete_private_server(
    server_id: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let deleted = match state.control_client() {
        // Attached: delete through the daemon so its catalog drops it too.
        Some(client) => client
            .call(
                mcpmux_control::Method::LibraryDelete,
                mcpmux_control::LibraryDeleteParams {
                    server_id: server_id.clone(),
                },
            )
            .await
            .map_err(|e| e.to_string())?
            .get("deleted")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        None => state
            .server_discovery()
            .private_library()
            .delete(&server_id)
            .await
            .map_err(|e| e.to_string())?,
    };

    if deleted {
        state.server_discovery().reload_private_library().await;
        if let Err(e) = app.emit(
            "private-library-changed",
            serde_json::json!({ "action": "deleted", "server_id": server_id }),
        ) {
            warn!("[PrivateLibrary] Failed to emit event: {}", e);
        }
    }

    Ok(deleted)
}

#[tauri::command]
pub async fn detach_server_to_space_config(
    space_id: String,
    server_id: String,
    state: State<'_, AppState>,
    app_service: State<'_, Arc<RwLock<Option<ServerAppService>>>>,
) -> Result<InstalledServer, String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| e.to_string())?;
    let updated = {
        let service_lock = app_service.read().await;
        let service = service_lock
            .as_ref()
            .ok_or("ServerAppService not initialized")?;
        service
            .detach_to_user_config(space_uuid, &server_id, state.spaces_dir())
            .await
            .map_err(|e| e.to_string())?
    };

    state.server_discovery().reload_user_spaces().await;
    Ok(updated)
}

#[tauri::command]
pub async fn list_space_custom_servers(
    state: State<'_, AppState>,
) -> Result<Vec<SpaceCustomServerCandidate>, String> {
    let spaces = state
        .space_service()
        .list()
        .await
        .map_err(|e| e.to_string())?;
    let space_names: HashMap<String, String> = spaces
        .into_iter()
        .map(|s| (s.id.to_string(), s.name))
        .collect();

    let private_ids: HashSet<String> = state
        .server_discovery()
        .private_library()
        .list()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|d| d.id)
        .collect();

    let user_defs = state
        .server_discovery()
        .list_user_space_definitions()
        .await
        .map_err(|e| e.to_string())?;

    let mut candidates = Vec::new();
    for def in user_defs {
        let ServerSource::UserSpace {
            space_id,
            file_path,
        } = &def.source
        else {
            continue;
        };
        let space_name = space_names
            .get(space_id)
            .cloned()
            .unwrap_or_else(|| space_id.clone());
        let already_in_library = private_ids.contains(&def.id);
        candidates.push(SpaceCustomServerCandidate {
            space_id: space_id.clone(),
            space_name,
            file_path: file_path.display().to_string(),
            definition: def,
            already_in_library,
        });
    }

    candidates.sort_by(|a, b| {
        a.space_name
            .to_lowercase()
            .cmp(&b.space_name.to_lowercase())
            .then_with(|| {
                a.definition
                    .name
                    .to_lowercase()
                    .cmp(&b.definition.name.to_lowercase())
            })
    });

    Ok(candidates)
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn import_space_custom_server(
    space_id: String,
    original_server_id: Option<String>,
    mut definition: ServerDefinition,
    link_space: bool,
    propagate: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
    app_service: State<'_, Arc<RwLock<Option<ServerAppService>>>>,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<ImportSpaceCustomServerResult, String> {
    let orig_id = original_server_id.unwrap_or_else(|| definition.id.clone());
    let normalized_id = PrivateLibraryService::normalize_id(&definition.id);
    if link_space && orig_id != normalized_id {
        return Err(format!(
            "Cannot link Space server '{}' when renamed to '{}'; keep the same ID or uncheck linking",
            orig_id, normalized_id
        ));
    }

    let space_uuid = if link_space {
        Some(Uuid::parse_str(&space_id).map_err(|e| e.to_string())?)
    } else {
        None
    };

    // Move literal env / header values into `${input:...}` placeholders before
    // saving to `private-library.json` so Space secrets never leak across Spaces
    // or sit unencrypted in the shared library file.
    let extracted_inputs = mcpmux_core::move_definition_literals_to_inputs(&mut definition);

    // Attached, the daemon owns private-library.json: it saves (under its
    // own write lock, which other daemon-side saves share) and reloads its
    // catalog. Writing the file from this process too could drop a
    // concurrent save.
    let saved = match state.control_client() {
        Some(client) => {
            let result: SavePrivateServerResult = client
                .call_typed(
                    mcpmux_control::Method::LibrarySave,
                    mcpmux_control::LibrarySaveParams {
                        definition,
                        propagate: false,
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            result.definition
        }
        None => state
            .server_discovery()
            .private_library()
            .save(definition)
            .await
            .map_err(|e| e.to_string())?,
    };

    // Reload immediately after persisting so partial errors below cannot leave
    // discovery out of sync with disk.
    state.server_discovery().reload_private_library().await;

    let mut linked_space_id = None;
    let mut propagated_spaces = Vec::new();

    if let Some(space_uuid) = space_uuid {
        let linked = {
            let service_lock = app_service.read().await;
            let service = service_lock
                .as_ref()
                .ok_or("ServerAppService not initialized")?;
            service
                .promote_user_config_to_private_library(
                    space_uuid,
                    &orig_id,
                    &saved,
                    &extracted_inputs,
                    state.spaces_dir(),
                )
                .await
                .map_err(|e| e.to_string())?
        };
        state.server_discovery().reload_user_spaces().await;
        if let Some(installed) = linked {
            linked_space_id = Some(installed.space_id);
        }
    }

    // Only propagate to other already-linked Spaces when explicitly opted in.
    if propagate.unwrap_or(false) {
        let updated_installations = {
            let service_lock = app_service.read().await;
            let service = service_lock
                .as_ref()
                .ok_or("ServerAppService not initialized")?;
            service
                .propagate_private_definition(&saved)
                .await
                .map_err(|e| e.to_string())?
        };

        for installed in &updated_installations {
            if Some(&installed.space_id) != linked_space_id.as_ref() {
                propagated_spaces.push(installed.space_id.clone());
                reconnect_if_running(
                    installed,
                    &saved,
                    &state,
                    &server_manager_state,
                    &gateway_state,
                )
                .await;
            }
        }
    }

    if let Err(e) = app.emit(
        "private-library-changed",
        serde_json::json!({ "action": "imported_from_space", "server_id": saved.id }),
    ) {
        warn!("[PrivateLibrary] Failed to emit event: {}", e);
    }

    Ok(ImportSpaceCustomServerResult {
        definition: saved,
        linked_space_id,
        propagated_spaces,
    })
}
