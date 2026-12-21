//! Server Manager Commands - Event-driven server connection management
//!
//! These commands use the new ServerManager for:
//! - Event-driven status updates (no polling needed)
//! - Proper state machine with flow_id for race prevention
//! - Browser debounce for OAuth flows
//! - Connect/Reconnect button based on connection history

use crate::AppState;
use mcpmux_gateway::pool::transport::resolution::resolve_transport_config; // Import from gateway
use mcpmux_gateway::{
    ConnectionContext, ConnectionResult, ConnectionStatus, ServerKey, ServerManager,
};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tauri::State;
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;

/// Server status for UI display
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ServerStatusResponse {
    pub server_id: String,
    pub status: ConnectionStatus,
    pub flow_id: u64,
    pub has_connected_before: bool,
    pub message: Option<String>,
}

/// App state wrapper for ServerManager
#[derive(Default)]
pub struct ServerManagerState {
    pub manager: Option<Arc<ServerManager>>,
    pub pool_service: Option<Arc<mcpmux_gateway::PoolService>>,
}

/// Ask the daemon to enable or disable a server (attached mode).
///
/// Enabling also connects: the daemon's `servers.enable` persists the flag and
/// drives the connection, so the desktop has nothing to do locally.
async fn enable_or_disable_on_daemon(
    app_state: &AppState,
    space_id: &str,
    server_id: &str,
    enabled: bool,
) -> Result<(), String> {
    let client = app_state
        .control_client()
        .ok_or_else(|| "not attached to a daemon".to_string())?;
    let method = if enabled {
        mcpmux_control::Method::ServersEnable
    } else {
        mcpmux_control::Method::ServersDisable
    };
    client
        .call_typed::<serde_json::Value>(
            method,
            mcpmux_control::ServersTargetParams {
                server_id: server_id.to_string(),
                space_id: Some(space_id.to_string()),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Ask the daemon to drop a server's live connection, keeping it enabled
/// (attached mode).
async fn disconnect_on_daemon(
    app_state: &AppState,
    space_id: &str,
    server_id: &str,
) -> Result<(), String> {
    let client = app_state
        .control_client()
        .ok_or_else(|| "not attached to a daemon".to_string())?;
    client
        .call_typed::<serde_json::Value>(
            mcpmux_control::Method::ServersDisconnect,
            mcpmux_control::ServersDisconnectParams {
                space_id: Some(space_id.to_string()),
                server_id: server_id.to_string(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Make the daemon drop a server's running instance and connect it again with
/// its current configuration (attached mode).
///
/// `servers.enable` alone reuses a healthy instance, so new inputs, a rotated
/// credential or an edited definition would not reach a process that is
/// already running. Disconnecting first forces a fresh connection.
pub(crate) async fn reconnect_on_daemon(
    app_state: &AppState,
    space_id: &str,
    server_id: &str,
) -> Result<(), String> {
    disconnect_on_daemon(app_state, space_id, server_id).await?;
    enable_or_disable_on_daemon(app_state, space_id, server_id, true).await
}

/// The daemon's live status of one server (attached mode).
async fn daemon_server_status(
    app_state: &AppState,
    space_id: &str,
    server_id: &str,
) -> Option<ConnectionStatus> {
    let client = app_state.control_client()?;
    let statuses = client
        .call_typed::<HashMap<String, ServerStatusResponse>>(
            mcpmux_control::Method::ServersStatus,
            mcpmux_control::ServersStatusParams {
                space_id: Some(space_id.to_string()),
            },
        )
        .await
        .ok()?;
    statuses.get(server_id).map(|s| s.status)
}

// Event bridge moved to unified gateway event system in commands/gateway.rs
// See: start_gateway_event_bridge() which handles all backend→frontend events

/// Get all server statuses for a space
#[tauri::command]
pub async fn get_server_statuses(
    space_id: String,
    state: State<'_, Arc<RwLock<ServerManagerState>>>,
    app_state: State<'_, AppState>,
) -> Result<HashMap<String, ServerStatusResponse>, String> {
    // In the attached mode the daemon owns the server manager and the pool,
    // so it is the only process that knows the live status. Ask it.
    if app_state.is_attached() {
        let client = app_state
            .control_client()
            .ok_or_else(|| "not attached to a daemon".to_string())?;
        return client
            .call_typed::<HashMap<String, ServerStatusResponse>>(
                mcpmux_control::Method::ServersStatus,
                mcpmux_control::ServersStatusParams {
                    space_id: Some(space_id),
                },
            )
            .await
            .map_err(|e| e.to_string());
    }

    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    let manager_state = state.read().await;
    let manager = manager_state
        .manager
        .as_ref()
        .ok_or("ServerManager not initialized")?;

    let statuses = manager.get_all_statuses(space_uuid).await;

    Ok(statuses
        .into_iter()
        .map(|(server_id, (status, flow_id, has_connected, msg))| {
            (
                server_id.clone(),
                ServerStatusResponse {
                    server_id,
                    status,
                    flow_id,
                    has_connected_before: has_connected,
                    message: msg,
                },
            )
        })
        .collect())
}

/// Enable a server and attempt connection
///
/// This replaces the old `set_server_enabled(true)` + `connect_server()` pattern.
/// Flow:
/// 1. Update database (enabled = true)
/// 2. Set status = Connecting, emit event
/// 3. Build TransportConfig from registry + installed server
/// 4. Call pool_service.connect_server()
/// 5. Set Connected/AuthRequired/Error based on result
/// 6. Mark features available (connected) or unavailable (auth required/error)
#[tauri::command]
pub async fn enable_server_v2(
    space_id: String,
    server_id: String,
    state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<crate::commands::gateway::GatewayAppState>>>,
    app_state: State<'_, AppState>,
) -> Result<(), String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    // In the attached mode the daemon owns the pool: enabling and connecting
    // happen there, and the desktop only reports the resulting status.
    if app_state.is_attached() {
        enable_or_disable_on_daemon(&app_state, &space_id, &server_id, true).await?;
        return Ok(());
    }

    // Get installed server record
    let installed = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
        .map_err(|e| format!("Failed to get server: {}", e))?
        .ok_or_else(|| format!("Server {} not installed", server_id))?;

    // Use cached definition from InstalledServer (offline-first)
    let server_definition = installed
        .get_definition()
        .ok_or_else(|| format!("Server {} has no cached definition", server_id))?;

    // Update database first
    app_state
        .installed_server_repository
        .set_enabled(&installed.id, true)
        .await
        .map_err(|e| format!("Failed to update database: {}", e))?;

    let manager_state = state.read().await;
    let manager = manager_state
        .manager
        .as_ref()
        .ok_or("ServerManager not initialized")?
        .clone();
    let pool_service = manager_state
        .pool_service
        .as_ref()
        .ok_or("PoolService not initialized")?
        .clone();
    drop(manager_state);

    let key = ServerKey::new(space_uuid, &server_id);

    // Set status = Connecting
    manager.set_connecting(&key).await;

    // Build transport config (resolving any linked credential profile)
    let transport = resolve_transport_config(
        &server_definition.transport,
        &installed,
        Some(app_state.credential_profile_repository.as_ref()),
        Some(app_state.data_dir()),
    )
    .await
    .map_err(|e| format!("Failed to resolve transport config: {}", e))?;

    // Attempt connection with auto_reconnect=true to avoid starting OAuth flow
    // If OAuth is needed, we just set AuthRequired and let user click Connect
    let ctx = ConnectionContext::auto(space_uuid, server_id.clone(), transport);
    let result = pool_service.connect_server(&ctx).await;

    match result {
        ConnectionResult::Connected { features, .. } => {
            manager.set_connected(&key, features).await;
            // Features are marked available during discover_and_cache (called by pool_service)
            Ok(())
        }
        ConnectionResult::OAuthRequired { .. } => {
            // OAuth is needed - set state to AuthRequired
            // auto_reconnect=true prevented OAuth flow from starting, so no cancel needed
            // User will click "Connect" to start the actual OAuth flow
            manager.set_auth_required(&key, None).await;

            // Mark features unavailable - not connected
            if let Some(ref feature_service) = gateway_state.read().await.feature_service {
                if let Err(e) = feature_service
                    .mark_unavailable(&space_id, &server_id)
                    .await
                {
                    warn!("[ServerManager] Failed to mark features unavailable: {}", e);
                }
            }

            Ok(())
        }
        ConnectionResult::Failed { error } => {
            manager.set_error(&key, error.clone()).await;

            // Mark features unavailable - connection failed
            if let Some(ref feature_service) = gateway_state.read().await.feature_service {
                if let Err(e) = feature_service
                    .mark_unavailable(&space_id, &server_id)
                    .await
                {
                    warn!("[ServerManager] Failed to mark features unavailable: {}", e);
                }
            }

            Err(error)
        }
    }
}

/// Disable a server (marks as disabled, marks features unavailable, keeps tokens & DCR for fast re-enable)
#[tauri::command]
pub async fn disable_server_v2(
    space_id: String,
    server_id: String,
    state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<crate::commands::gateway::GatewayAppState>>>,
    app_state: State<'_, AppState>,
) -> Result<(), String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    if app_state.is_attached() {
        enable_or_disable_on_daemon(&app_state, &space_id, &server_id, false).await?;
        return Ok(());
    }

    // Get installed server record
    let installed = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
        .map_err(|e| format!("Failed to get server: {}", e))?
        .ok_or_else(|| format!("Server {} not installed", server_id))?;

    let manager_state = state.read().await;
    let manager = manager_state
        .manager
        .as_ref()
        .ok_or("ServerManager not initialized")?
        .clone();
    let pool_service = manager_state
        .pool_service
        .as_ref()
        .ok_or("PoolService not initialized")?
        .clone();
    drop(manager_state);

    let key = ServerKey::new(space_uuid, &server_id);

    // Just remove from pool (close connection) but don't clear tokens
    pool_service.remove_instance(space_uuid, &server_id);

    // Cancel any pending OAuth flows
    pool_service
        .oauth_manager()
        .cancel_flow_for_space(space_uuid, &server_id);

    // Update state to disconnected (not connected, but not cleared either)
    manager.set_disconnected(&key).await;

    // Update database - just mark as disabled
    app_state
        .installed_server_repository
        .set_enabled(&installed.id, false)
        .await
        .map_err(|e| format!("Failed to update database: {}", e))?;

    // Mark features as unavailable (they'll be re-discovered on re-enable)
    // This ensures features don't show in effective features while server is disabled
    if let Some(ref feature_service) = gateway_state.read().await.feature_service {
        if let Err(e) = feature_service
            .mark_unavailable(&space_id, &server_id)
            .await
        {
            warn!("[ServerManager] Failed to mark features unavailable: {}", e);
        }
    }

    info!(
        "[ServerManager] Server {} disabled (features unavailable, tokens preserved)",
        server_id
    );
    Ok(())
}

/// Start OAuth flow (from AuthRequired state)
///
/// Handles debounce: if called within 2s of last browser open, ignores silently.
/// If >= 2s and already authenticating, reopens the browser with the existing auth URL.
/// If in AuthRequired state, initiates new OAuth flow.
#[tauri::command]
pub async fn start_auth_v2(
    space_id: String,
    server_id: String,
    state: State<'_, Arc<RwLock<ServerManagerState>>>,
    app_state: State<'_, AppState>,
) -> Result<(), String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    // In attach mode the daemon starts the OAuth flow; the desktop opens the
    // authorization URL it returns.
    if app_state.is_attached() {
        let client = app_state
            .control_client()
            .ok_or_else(|| "not attached to a daemon".to_string())?;
        let resp: mcpmux_control::AuthUrlResponse = match client
            .call_typed(
                mcpmux_control::Method::ServersAuthenticate,
                mcpmux_control::ServersAuthenticateParams {
                    server_id: server_id.clone(),
                    space_id: Some(space_id.clone()),
                },
            )
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                // Stored tokens still worked, so the server connected without
                // a new sign-in: that is success, as it is in local mode.
                if daemon_server_status(&app_state, &space_id, &server_id).await
                    == Some(ConnectionStatus::Connected)
                {
                    return Ok(());
                }
                return Err(e.to_string());
            }
        };
        let Some(url) =
            mcpmux_gateway::pool::oauth_utils::checked_oauth_url(&resp.authorization_url)
        else {
            // Don't leave the daemon waiting on a flow nobody will finish.
            let _ = client
                .call_typed::<serde_json::Value>(
                    mcpmux_control::Method::ServersCancelAuth,
                    mcpmux_control::ServersDisconnectParams {
                        space_id: Some(space_id.clone()),
                        server_id: server_id.clone(),
                    },
                )
                .await;
            return Err(mcpmux_gateway::pool::REFUSED_AUTH_URL.to_string());
        };
        // Open the parsed URL that was checked, not the raw string, and
        // without a console flash on Windows: as `ServerManager::open_browser`.
        crate::commands::oauth::open_url_no_flash(url.as_str())
            .map_err(|e| format!("Failed to open browser: {e}"))?;
        return Ok(());
    }

    let manager_state = state.read().await;
    let manager = manager_state
        .manager
        .as_ref()
        .ok_or("ServerManager not initialized")?
        .clone();
    let pool_service = manager_state
        .pool_service
        .as_ref()
        .ok_or("PoolService not initialized")?
        .clone();
    drop(manager_state);

    let key = ServerKey::new(space_uuid, &server_id);

    // Check if already authenticating
    if manager
        .is_status(&key, ConnectionStatus::Authenticating)
        .await
    {
        // Check debounce
        if manager.should_debounce_browser(&key).await {
            info!("[ServerManager] Browser debounce - ignoring quick re-click");
            return Ok(());
        }

        // Reopen browser with existing URL
        if let Some(auth_url) = manager.get_auth_url(&key).await {
            manager.update_browser_opened(&key).await;
            if !manager.open_browser(&auth_url) {
                manager
                    .set_error(&key, mcpmux_gateway::pool::REFUSED_AUTH_URL.to_string())
                    .await;
                return Err(mcpmux_gateway::pool::REFUSED_AUTH_URL.to_string());
            }
            info!("[ServerManager] Reopened browser for existing OAuth flow");
        }
        return Ok(());
    }

    // Need to start new OAuth flow - get installed server (with cached definition)
    let installed = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
        .map_err(|e| format!("Failed to get server: {}", e))?
        .ok_or_else(|| format!("Server {} not installed", server_id))?;

    // Use cached definition (offline-first)
    let server_definition = installed
        .get_definition()
        .ok_or_else(|| format!("Server {} has no cached definition", server_id))?;

    // Set status = Connecting
    manager.set_connecting(&key).await;

    // Build transport config and attempt connection (manual connect from user clicking Connect button)
    let transport = resolve_transport_config(
        &server_definition.transport,
        &installed,
        Some(app_state.credential_profile_repository.as_ref()),
        Some(app_state.data_dir()),
    )
    .await
    .map_err(|e| format!("Failed to resolve transport config: {}", e))?;
    let ctx = ConnectionContext::new(space_uuid, server_id.clone(), transport);
    let result = pool_service.connect_server(&ctx).await;

    match result {
        ConnectionResult::Connected { features, .. } => {
            manager.set_connected(&key, features).await;
            Ok(())
        }
        ConnectionResult::OAuthRequired { auth_url } => {
            manager.set_authenticating(&key, auth_url.clone()).await;
            if !manager.open_browser(&auth_url) {
                manager
                    .set_error(&key, mcpmux_gateway::pool::REFUSED_AUTH_URL.to_string())
                    .await;
                return Err(mcpmux_gateway::pool::REFUSED_AUTH_URL.to_string());
            }
            Ok(())
        }
        ConnectionResult::Failed { error } => {
            manager.set_error(&key, error.clone()).await;
            Err(error)
        }
    }
}

/// Cancel OAuth flow - resets to AuthRequired state
#[tauri::command]
pub async fn cancel_auth_v2(
    space_id: String,
    server_id: String,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    app_state: State<'_, AppState>,
) -> Result<(), String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    if app_state.is_attached() {
        let client = app_state
            .control_client()
            .ok_or_else(|| "not attached to a daemon".to_string())?;
        client
            .call_typed::<serde_json::Value>(
                mcpmux_control::Method::ServersCancelAuth,
                mcpmux_control::ServersDisconnectParams {
                    space_id: Some(space_id.clone()),
                    server_id: server_id.clone(),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let manager_state = server_manager_state.read().await;
    let manager = manager_state
        .manager
        .as_ref()
        .ok_or("ServerManager not initialized")?
        .clone();
    let pool_service = manager_state
        .pool_service
        .as_ref()
        .ok_or("PoolService not initialized")?
        .clone();
    drop(manager_state);

    let key = ServerKey::new(space_uuid, &server_id);

    // Cancel the pending OAuth flow in BackendOAuthManager
    pool_service
        .oauth_manager()
        .cancel_flow_for_space(space_uuid, &server_id);

    // Clear oauth_connected flag - requires fresh approval
    if let Ok(Some(installed)) = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
    {
        if let Err(e) = app_state
            .installed_server_repository
            .set_oauth_connected(&installed.id, false)
            .await
        {
            warn!(
                "[ServerManager] Failed to clear oauth_connected for {}: {}",
                server_id, e
            );
        } else {
            info!(
                "[ServerManager] Cleared oauth_connected for cancelled OAuth flow: {}",
                server_id
            );
        }
    }

    // Reset to AuthRequired state
    manager
        .set_auth_required(&key, Some("Authentication cancelled".to_string()))
        .await;

    Ok(())
}

/// Retry connection (from Error state or after config change)
///
/// IMPORTANT: This MUST remove the existing instance first to ensure
/// new credentials/tokens/inputs are used. Otherwise pool_service.connect_server()
/// will reuse the existing healthy connection with stale config.
#[tauri::command]
pub async fn retry_connection(
    space_id: String,
    server_id: String,
    state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<crate::commands::gateway::GatewayAppState>>>,
    app_state: State<'_, AppState>,
) -> Result<(), String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    // Attached: the running instance lives in the daemon, so the daemon has
    // to drop it before reconnecting with the new config.
    if app_state.is_attached() {
        return reconnect_on_daemon(&app_state, &space_id, &server_id).await;
    }

    // First, remove the existing instance to force fresh connection with new config
    {
        let manager_state = state.read().await;
        if let Some(pool_service) = manager_state.pool_service.as_ref() {
            pool_service.remove_instance(space_uuid, &server_id);
            info!(
                "[ServerManager] Removed existing instance for retry: {}",
                server_id
            );
        }
    }

    // Now enable_server_v2 will create a fresh connection with current config
    enable_server_v2(space_id, server_id, state, gateway_state, app_state).await
}

/// Logout server - Clear OAuth tokens but keep enabled
///
/// Preserves: DCR registration (client_id), input values, enabled flag
/// Clears: OAuth tokens, oauth_connected flag
/// Result: State = auth_required, user must re-authenticate
#[tauri::command]
pub async fn logout_server(
    space_id: String,
    server_id: String,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<crate::commands::gateway::GatewayAppState>>>,
    app_state: State<'_, AppState>,
) -> Result<(), String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    if app_state.is_attached() {
        let client = app_state
            .control_client()
            .ok_or_else(|| "not attached to a daemon".to_string())?;
        client
            .call_typed::<serde_json::Value>(
                mcpmux_control::Method::ServersLogout,
                mcpmux_control::ServersDisconnectParams {
                    space_id: Some(space_id.clone()),
                    server_id: server_id.clone(),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let manager_state = server_manager_state.read().await;
    let manager = manager_state
        .manager
        .as_ref()
        .ok_or("ServerManager not initialized")?
        .clone();
    let pool_service = manager_state
        .pool_service
        .as_ref()
        .ok_or("PoolService not initialized")?
        .clone();
    drop(manager_state);

    let key = ServerKey::new(space_uuid, &server_id);

    // 1. Close active connection (if any)
    pool_service.remove_instance(space_uuid, &server_id);

    // 2. Cancel any pending OAuth flows
    pool_service
        .oauth_manager()
        .cancel_flow_for_space(space_uuid, &server_id);

    // 3. Clear all credentials for this server
    if let Err(e) = app_state
        .credential_repository
        .delete_all(&space_uuid, &server_id)
        .await
    {
        warn!(
            "[ServerManager] Failed to delete credentials for {}: {}",
            server_id, e
        );
    } else {
        info!("[ServerManager] Cleared credentials for {}", server_id);
    }

    // 4. Clear oauth_connected flag
    if let Ok(Some(installed)) = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
    {
        if let Err(e) = app_state
            .installed_server_repository
            .set_oauth_connected(&installed.id, false)
            .await
        {
            warn!(
                "[ServerManager] Failed to clear oauth_connected for {}: {}",
                server_id, e
            );
        }
    }

    // 5. Set state = auth_required (keep enabled = true)
    manager
        .set_auth_required(&key, Some("Logged out - please reconnect".to_string()))
        .await;

    // 6. Mark features unavailable - not connected
    if let Some(ref feature_service) = gateway_state.read().await.feature_service {
        if let Err(e) = feature_service
            .mark_unavailable(&space_id, &server_id)
            .await
        {
            warn!("[ServerManager] Failed to mark features unavailable: {}", e);
        }
    }

    info!(
        "[ServerManager] Server {} logged out (tokens cleared, features unavailable)",
        server_id
    );

    Ok(())
}

/// Disconnect server v2 - Stop connection but keep enabled and preserve all credentials
///
/// Preserves: Everything (tokens, DCR, inputs, enabled flag)
/// Result: State = auth_required (for OAuth) or connecting attempt on next enable
/// Use case: Temporary pause, quick reconnect possible
#[tauri::command]
pub async fn disconnect_server_v2(
    space_id: String,
    server_id: String,
    server_manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<crate::commands::gateway::GatewayAppState>>>,
    app_state: State<'_, AppState>,
) -> Result<(), String> {
    use mcpmux_core::AuthConfig;

    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {}", e))?;

    if app_state.is_attached() {
        disconnect_on_daemon(&app_state, &space_id, &server_id).await?;
        return Ok(());
    }

    let manager_state = server_manager_state.read().await;
    let manager = manager_state
        .manager
        .as_ref()
        .ok_or("ServerManager not initialized")?
        .clone();
    let pool_service = manager_state
        .pool_service
        .as_ref()
        .ok_or("PoolService not initialized")?
        .clone();
    drop(manager_state);

    let key = ServerKey::new(space_uuid, &server_id);

    // 1. Close active connection only
    pool_service.remove_instance(space_uuid, &server_id);

    // 2. Cancel any pending OAuth flows
    pool_service
        .oauth_manager()
        .cancel_flow_for_space(space_uuid, &server_id);

    // 3. Check if this is an OAuth server (use cached definition)
    let installed = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
        .ok()
        .flatten();
    let is_oauth = installed
        .and_then(|i| i.get_definition())
        .map(|def| matches!(def.auth, Some(AuthConfig::Oauth)))
        .unwrap_or(false);

    // 4. Set state based on server type
    if is_oauth {
        // OAuth server: go to auth_required (can reconnect with stored tokens)
        manager.set_auth_required(&key, None).await;
    } else {
        // Non-OAuth server: go to disconnected
        manager.set_disconnected(&key).await;
    }

    // 5. Mark features unavailable - not connected
    if let Some(ref feature_service) = gateway_state.read().await.feature_service {
        if let Err(e) = feature_service
            .mark_unavailable(&space_id, &server_id)
            .await
        {
            warn!("[ServerManager] Failed to mark features unavailable: {}", e);
        }
    }

    info!(
        "[ServerManager] Server {} disconnected (features unavailable, credentials preserved)",
        server_id
    );

    Ok(())
}
