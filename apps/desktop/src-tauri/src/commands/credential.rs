//! Credential management commands
//!
//! IPC commands for:
//! - Reusing configured server inputs across Spaces (Issue #227)
//! - Managing central credential profiles and secrets across Spaces with
//!   gateway runtime resolution, live rotation reconnects, and immediate
//!   revocation on profile deletion.

use std::collections::HashMap;
use std::sync::Arc;
use tauri::State;
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;

use mcpmux_core::domain::{DomainEvent, InstalledServer, PriorCredentialSummary};
use mcpmux_core::service::{
    find_prior_credential as find_prior, get_prior_credential_values as get_prior,
    CredentialProfileService,
};
use mcpmux_core::{CredentialProfile, CredentialProfileSummary};
use mcpmux_gateway::pool::transport::resolution::{
    build_transport_config_with_profile, missing_required_inputs, resolve_linked_profile,
};
use mcpmux_gateway::{ConnectionContext, ConnectionResult, ServerKey};

use crate::commands::gateway::GatewayAppState;
use crate::commands::server_manager::ServerManagerState;
use crate::state::AppState;

fn make_service(state: &AppState) -> CredentialProfileService {
    CredentialProfileService::new(
        state.credential_profile_repository.clone(),
        state.installed_server_repository.clone(),
    )
}

async fn emit_server_config_updated(
    gateway_state: &Arc<RwLock<GatewayAppState>>,
    space_uuid: Uuid,
    server_id: &str,
) {
    let gw_inner = gateway_state.read().await.gateway_state.clone();
    if let Some(gw) = gw_inner {
        gw.read()
            .await
            .emit_domain_event(DomainEvent::ServerConfigUpdated {
                space_id: space_uuid,
                server_id: server_id.to_string(),
            });
    }
}

/// Reconnect a running server after its linked credential profile was updated
/// (or after a profile holding only optional keys was deleted).
async fn reconnect_linked_server(
    installed: &InstalledServer,
    app_state: &AppState,
    server_manager_state: &Arc<RwLock<ServerManagerState>>,
    gateway_state: &Arc<RwLock<GatewayAppState>>,
) {
    let Ok(space_uuid) = Uuid::parse_str(&installed.space_id) else {
        return;
    };

    emit_server_config_updated(gateway_state, space_uuid, &installed.server_id).await;

    if !installed.enabled {
        return;
    }

    let Some(definition) = installed.get_definition() else {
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

    let profile = match resolve_linked_profile(
        installed,
        Some(app_state.credential_profile_repository.as_ref()),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            warn!(
                space_id = %installed.space_id,
                server_id = %installed.server_id,
                error = %e,
                "[CredentialProfile] Failed to resolve linked credential profile on rotation"
            );
            manager.set_error(&key, e.to_string()).await;
            return;
        }
    };

    // If the user removed a required key from the profile, revoke runtime access
    // immediately instead of launching the server with unresolved `${input:...}` placeholders.
    if missing_required_inputs(&definition.transport, installed, profile.as_ref()) {
        manager.set_disconnected(&key).await;
        if let Some(ref fs) = gateway_state.read().await.feature_service {
            let _ = fs
                .mark_unavailable(&installed.space_id, &installed.server_id)
                .await;
        }
        let _ = app_state
            .installed_server_repository
            .set_enabled(&installed.id, false)
            .await;
        emit_server_config_updated(gateway_state, space_uuid, &installed.server_id).await;
        return;
    }

    manager.set_connecting(&key).await;
    let transport = build_transport_config_with_profile(
        &definition.transport,
        installed,
        profile.as_ref(),
        Some(app_state.data_dir()),
    );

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

/// Revoke a deleted credential profile's secrets from a previously linked server:
/// - Kills any active pool instance and cancels pending OAuth flows.
/// - If the server now lacks required inputs, disables it in SQLite, marks its
///   features unavailable, and leaves it disconnected so it won't error-loop on
///   next restart.
/// - Otherwise (only optional keys were in the profile), reconnects the server
///   without the deleted profile's values.
async fn revoke_deleted_profile_for_server(
    installed: &InstalledServer,
    app_state: &AppState,
    server_manager_state: &Arc<RwLock<ServerManagerState>>,
    gateway_state: &Arc<RwLock<GatewayAppState>>,
) {
    let Ok(space_uuid) = Uuid::parse_str(&installed.space_id) else {
        return;
    };

    // Reflect the post-delete unlinked state (ON DELETE SET NULL already ran in SQLite).
    let mut unlinked = installed.clone();
    unlinked.credential_profile_id = None;

    let needs_required_inputs = match unlinked.get_definition() {
        Some(definition) => missing_required_inputs(&definition.transport, &unlinked, None),
        None => true,
    };

    if needs_required_inputs {
        let (manager, pool_service) = {
            let sm = server_manager_state.read().await;
            (sm.manager.clone(), sm.pool_service.clone())
        };
        let key = ServerKey::new(space_uuid, &unlinked.server_id);
        if let Some(pool) = pool_service {
            pool.remove_instance(space_uuid, &unlinked.server_id);
            pool.oauth_manager()
                .cancel_flow_for_space(space_uuid, &unlinked.server_id);
        }
        if let Some(manager) = manager {
            manager.set_disconnected(&key).await;
        }
        if let Some(ref fs) = gateway_state.read().await.feature_service {
            let _ = fs
                .mark_unavailable(&unlinked.space_id, &unlinked.server_id)
                .await;
        }
        if unlinked.enabled {
            if let Err(e) = app_state
                .installed_server_repository
                .set_enabled(&unlinked.id, false)
                .await
            {
                warn!(
                    space_id = %unlinked.space_id,
                    server_id = %unlinked.server_id,
                    error = %e,
                    "[CredentialProfile] Failed to disable server after linked profile deletion"
                );
            } else {
                info!(
                    space_id = %unlinked.space_id,
                    server_id = %unlinked.server_id,
                    "[CredentialProfile] Disabled server after linked profile deletion (missing required inputs)"
                );
            }
        }
        emit_server_config_updated(gateway_state, space_uuid, &unlinked.server_id).await;
    } else {
        reconnect_linked_server(&unlinked, app_state, server_manager_state, gateway_state).await;
    }
}

/// Find if the same server has been installed/configured with non-empty inputs
/// in another Space.
///
/// Returns the best matching prior configuration (without secret values).
#[tauri::command]
pub async fn find_prior_credential(
    state: State<'_, AppState>,
    space_id: String,
    server_id: String,
    input_ids: Option<Vec<String>>,
) -> Result<Option<PriorCredentialSummary>, String> {
    // Attached, the values cannot be copied (see get_prior_credential_values),
    // so do not offer to.
    if state.is_attached() {
        return Ok(None);
    }
    find_prior(
        &*state.installed_server_repository,
        state.space_service().repository().as_ref(),
        &space_id,
        &server_id,
        input_ids.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())
}

/// Fetch decrypted input values from the source Space for the given server,
/// restricted strictly to `input_ids`.
///
/// This is invoked ONLY when the user clicks "[ Use ]" on the reuse nudge.
/// OAuth tokens stored in `credential_repository` are never exposed.
#[tauri::command]
pub async fn get_prior_credential_values(
    state: State<'_, AppState>,
    source_space_id: String,
    server_id: String,
    input_ids: Vec<String>,
) -> Result<HashMap<String, String>, String> {
    // Attached, secrets stay in the daemon: reads return a placeholder that
    // only stands for the value stored for that same server, so it cannot be
    // copied into another Space.
    if state.is_attached() {
        return Err(
            "Reusing saved values from another Space is not available while McpMux is \
             attached to the mcpmuxd daemon: stored secrets stay in the daemon. Enter the \
             values instead."
                .to_string(),
        );
    }
    get_prior(
        &*state.installed_server_repository,
        &source_space_id,
        &server_id,
        &input_ids,
    )
    .await
    .map_err(|e| e.to_string())
}

/// List all credential profiles as non-sensitive summaries without decrypting secrets.
#[tauri::command]
pub async fn list_credential_profiles(
    state: State<'_, AppState>,
) -> Result<Vec<CredentialProfileSummary>, String> {
    let service = make_service(&state);
    service
        .list_summaries()
        .await
        .map_err(|e| format!("Failed to list credential profiles: {e}"))
}

/// List credential profiles for a specific MCP server definition ID without decrypting secrets.
#[tauri::command]
pub async fn get_credential_profiles_for_server(
    state: State<'_, AppState>,
    server_id: String,
) -> Result<Vec<CredentialProfileSummary>, String> {
    let service = make_service(&state);
    service
        .list_summaries_for_server(&server_id)
        .await
        .map_err(|e| format!("Failed to list credential profiles for server {server_id}: {e}"))
}

/// Get a full credential profile by ID (including decrypted values).
///
/// Invoked only when the user explicitly requests to view or edit a profile's secrets.
#[tauri::command]
pub async fn get_credential_profile(
    state: State<'_, AppState>,
    id: Uuid,
) -> Result<CredentialProfile, String> {
    let service = make_service(&state);
    service
        .get(&id)
        .await
        .map_err(|e| format!("Failed to get credential profile {id}: {e}"))?
        .ok_or_else(|| format!("Credential profile not found: {id}"))
}

/// Create a new credential profile and return its non-sensitive summary.
#[tauri::command]
pub async fn create_credential_profile(
    state: State<'_, AppState>,
    name: String,
    server_id: String,
    server_name: Option<String>,
    values: HashMap<String, String>,
) -> Result<CredentialProfileSummary, String> {
    let service = make_service(&state);
    service
        .create(name, server_id, server_name, values)
        .await
        .map_err(|e| format!("Failed to create credential profile: {e}"))
}

/// Rename an existing credential profile without modifying secrets or reconnecting servers.
#[tauri::command]
pub async fn rename_credential_profile(
    state: State<'_, AppState>,
    id: Uuid,
    name: String,
) -> Result<CredentialProfileSummary, String> {
    let service = make_service(&state);
    service
        .rename(&id, name)
        .await
        .map_err(|e| format!("Failed to rename credential profile: {e}"))
}

/// Update an existing credential profile and immediately reconnect all linked running servers
/// so rotated secrets take effect without manual restarts.
#[tauri::command]
pub async fn update_credential_profile(
    state: State<'_, AppState>,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
    id: Uuid,
    name: String,
    values: HashMap<String, String>,
) -> Result<CredentialProfileSummary, String> {
    let service = make_service(&state);
    let result = service
        .update(&id, name, values)
        .await
        .map_err(|e| format!("Failed to update credential profile: {e}"))?;

    // Attached, the daemon applies the change to the linked servers itself;
    // this app runs none of them.
    if !state.is_attached() {
        for server in &result.affected_servers {
            reconnect_linked_server(server, &state, &server_manager_state, &gateway_state).await;
        }
    }

    Ok(result.summary)
}

/// Delete a credential profile by ID and immediately revoke access on all linked servers.
#[tauri::command]
pub async fn delete_credential_profile(
    state: State<'_, AppState>,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
    id: Uuid,
) -> Result<(), String> {
    let service = make_service(&state);
    let affected = service
        .delete(&id)
        .await
        .map_err(|e| format!("Failed to delete credential profile: {e}"))?;

    // Attached, the daemon revokes the deleted values itself (and disables
    // a server left without a required key); a second, local pass would
    // only race it.
    if !state.is_attached() {
        for server in &affected {
            revoke_deleted_profile_for_server(
                server,
                &state,
                &server_manager_state,
                &gateway_state,
            )
            .await;
        }
    }

    Ok(())
}
