//! Tauri commands for managing the user's local Private Library (`private-library.json`).

use std::sync::Arc;

use mcpmux_core::application::ServerAppService;
use mcpmux_core::{InstalledServer, ServerDefinition};
use mcpmux_gateway::pool::transport::resolution::build_transport_config;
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

#[derive(Debug, Clone, Serialize)]
pub struct SavePrivateServerResult {
    pub definition: ServerDefinition,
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
    pool_service.remove_instance(space_uuid, &installed.server_id);
    manager.set_connecting(&key).await;

    let transport =
        build_transport_config(&definition.transport, installed, Some(app_state.data_dir()));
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
pub async fn list_private_servers(
    state: State<'_, AppState>,
) -> Result<Vec<ServerDefinition>, String> {
    state
        .server_discovery
        .private_library()
        .list()
        .await
        .map_err(|e| e.to_string())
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
    let saved = state
        .server_discovery
        .private_library()
        .save(definition)
        .await
        .map_err(|e| e.to_string())?;

    state.server_discovery.reload_private_library().await;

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
    let deleted = state
        .server_discovery
        .private_library()
        .delete(&server_id)
        .await
        .map_err(|e| e.to_string())?;

    if deleted {
        state.server_discovery.reload_private_library().await;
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
pub async fn export_private_library(state: State<'_, AppState>) -> Result<String, String> {
    state
        .server_discovery
        .private_library()
        .export_json()
        .await
        .map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn import_private_library(
    json: String,
    overwrite: bool,
    propagate: bool,
    app: AppHandle,
    state: State<'_, AppState>,
    app_service: State<'_, Arc<RwLock<Option<ServerAppService>>>>,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<Vec<ServerDefinition>, String> {
    let imported = state
        .server_discovery
        .private_library()
        .import_json(&json, overwrite)
        .await
        .map_err(|e| e.to_string())?;

    state.server_discovery.reload_private_library().await;

    if propagate {
        for def in &imported {
            let updated_installations = {
                let service_lock = app_service.read().await;
                let service = service_lock
                    .as_ref()
                    .ok_or("ServerAppService not initialized")?;
                service
                    .propagate_private_definition(def)
                    .await
                    .map_err(|e| e.to_string())?
            };
            for installed in &updated_installations {
                reconnect_if_running(
                    installed,
                    def,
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
        serde_json::json!({ "action": "imported", "count": imported.len() }),
    ) {
        warn!("[PrivateLibrary] Failed to emit event: {}", e);
    }

    Ok(imported)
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

    state.server_discovery.reload_user_spaces().await;
    Ok(updated)
}
