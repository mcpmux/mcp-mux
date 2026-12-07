//! Outbound OAuth Client Commands — Pre-registered (user-supplied) OAuth credentials
//!
//! Enables connecting to remote MCP servers that require a pre-registered OAuth app
//! (do not support Dynamic Client Registration or Client ID Metadata Documents,
//! e.g. HubSpot Remote MCP).
//!
//! Security invariants:
//! - `client_secret` is stored encrypted at rest via `OutboundOAuthRepository`.
//! - `client_secret` is NEVER returned over IPC (`ServerOAuthClientInfo` structurally
//!   omits it and only reports `hasClientSecret`).
//! - `client_secret` is NEVER written to logs (redacted in `Debug`, zeroized on `Drop`).
//! - Read commands use `get_summary` / `list_summaries_for_space` so stored secrets
//!   are not even decrypted for UI display.

use std::collections::HashMap;
use std::sync::Arc;

use mcpmux_core::{
    branding, normalize_preregistered_redirect_host, normalize_token_endpoint_auth_method,
    validate_auth_method_secret_combination, validate_preregistered_client_id,
    validate_preregistered_client_secret, OutboundOAuthClientSummary, OutboundOAuthRegistration,
};
use mcpmux_gateway::pool::transport::resolution::build_transport_config;
use mcpmux_gateway::ServerKey;
use serde::{Deserialize, Serialize};
use tauri::State;
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::commands::gateway::GatewayAppState;
use crate::commands::server_manager::ServerManagerState;
use crate::AppState;

/// McpMux's active loopback OAuth redirect URLs for external OAuth app setup.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthRedirectInfo {
    pub callback_port: u16,
    pub localhost_redirect_uri: String,
    pub loopback_ip_redirect_uri: String,
}

/// Safe metadata about a server's outbound OAuth client configuration.
/// Structurally omits `client_secret` — only reports `hasClientSecret`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerOAuthClientInfo {
    pub server_id: String,
    pub space_id: String,
    pub user_configured: bool,
    pub client_id: Option<String>,
    pub has_client_secret: bool,
    pub token_endpoint_auth_method: Option<String>,
    pub redirect_host: String,
    pub redirect_uri: String,
    pub callback_port: u16,
    pub localhost_redirect_uri: String,
    pub loopback_ip_redirect_uri: String,
}

/// Request payload for saving a pre-registered OAuth client.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetServerOAuthClientRequest {
    pub client_id: String,
    /// Optional client secret. When `None` and `clear_client_secret` is `false`,
    /// an existing user-configured secret is preserved.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// Explicitly remove a previously saved client secret (switch to public client).
    #[serde(default)]
    pub clear_client_secret: bool,
    /// Optional token endpoint auth method override (`auto`, `client_secret_post`,
    /// `client_secret_basic`, `none`).
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
    /// Preferred loopback callback host (`localhost` default or `127.0.0.1`).
    #[serde(default)]
    pub redirect_host: Option<String>,
}

impl std::fmt::Debug for SetServerOAuthClientRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetServerOAuthClientRequest")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[redacted]"),
            )
            .field("clear_client_secret", &self.clear_client_secret)
            .field(
                "token_endpoint_auth_method",
                &self.token_endpoint_auth_method,
            )
            .field("redirect_host", &self.redirect_host)
            .finish()
    }
}

impl Drop for SetServerOAuthClientRequest {
    fn drop(&mut self) {
        if let Some(ref mut secret) = self.client_secret {
            secret.zeroize();
        }
    }
}

async fn resolve_callback_port(
    app_state: &AppState,
    manager_state: &Arc<RwLock<ServerManagerState>>,
) -> u16 {
    let pool_service = {
        let guard = manager_state.read().await;
        guard.pool_service.clone()
    };

    if let Some(pool) = pool_service {
        match pool.oauth_manager().ensure_callback_port().await {
            Ok(port) => return port,
            Err(e) => {
                warn!(
                    "[OutboundOAuth] Failed to ensure live OAuth callback port, falling back to settings: {}",
                    e
                );
            }
        }
    }

    app_state
        .settings_repository
        .get("oauth.callback_port")
        .await
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(branding::DEFAULT_OAUTH_CALLBACK_PORT)
}

fn build_client_info(
    space_id: &str,
    server_id: String,
    summary: Option<OutboundOAuthClientSummary>,
    callback_port: u16,
) -> ServerOAuthClientInfo {
    let localhost_redirect_uri = branding::oauth_localhost_callback_uri_with_port(callback_port);
    let loopback_ip_redirect_uri = branding::oauth_callback_uri_with_port(callback_port);

    match summary {
        Some(summary) => {
            let redirect_host = summary.callback_host().to_string();
            let redirect_uri = branding::oauth_callback_uri_for_host(&redirect_host, callback_port);
            ServerOAuthClientInfo {
                server_id,
                space_id: space_id.to_string(),
                user_configured: summary.user_configured,
                client_id: Some(summary.client_id),
                has_client_secret: summary.has_client_secret,
                token_endpoint_auth_method: summary.token_endpoint_auth_method,
                redirect_host,
                redirect_uri,
                callback_port,
                localhost_redirect_uri,
                loopback_ip_redirect_uri,
            }
        }
        None => ServerOAuthClientInfo {
            server_id,
            space_id: space_id.to_string(),
            user_configured: false,
            client_id: None,
            has_client_secret: false,
            token_endpoint_auth_method: None,
            redirect_host: branding::OAUTH_CALLBACK_HOST_LOCALHOST.to_string(),
            redirect_uri: localhost_redirect_uri.clone(),
            callback_port,
            localhost_redirect_uri,
            loopback_ip_redirect_uri,
        },
    }
}

/// Get McpMux's active OAuth Redirect URLs (for copying into an external OAuth app).
#[tauri::command]
pub async fn get_oauth_redirect_info(
    app_state: State<'_, AppState>,
    manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
) -> Result<OAuthRedirectInfo, String> {
    let callback_port = resolve_callback_port(&app_state, &manager_state).await;
    Ok(OAuthRedirectInfo {
        callback_port,
        localhost_redirect_uri: branding::oauth_localhost_callback_uri_with_port(callback_port),
        loopback_ip_redirect_uri: branding::oauth_callback_uri_with_port(callback_port),
    })
}

/// Get safe metadata about a server's outbound OAuth client configuration.
#[tauri::command]
pub async fn get_server_oauth_client(
    space_id: String,
    server_id: String,
    app_state: State<'_, AppState>,
    manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
) -> Result<ServerOAuthClientInfo, String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {e}"))?;
    let summary = app_state
        .runtime()
        .repositories
        .backend_oauth
        .get_summary(&space_uuid, &server_id)
        .await
        .map_err(|e| format!("Failed to load OAuth client info: {e}"))?;
    let callback_port = resolve_callback_port(&app_state, &manager_state).await;

    Ok(build_client_info(
        &space_id,
        server_id,
        summary,
        callback_port,
    ))
}

/// List safe outbound OAuth client metadata for all servers in a Space.
#[tauri::command]
pub async fn list_space_oauth_clients(
    space_id: String,
    app_state: State<'_, AppState>,
    manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
) -> Result<HashMap<String, ServerOAuthClientInfo>, String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {e}"))?;
    let summaries = app_state
        .runtime()
        .repositories
        .backend_oauth
        .list_summaries_for_space(&space_uuid)
        .await
        .map_err(|e| format!("Failed to list OAuth clients: {e}"))?;
    let callback_port = resolve_callback_port(&app_state, &manager_state).await;

    let mut out = HashMap::with_capacity(summaries.len());
    for summary in summaries {
        let server_id = summary.server_id.clone();
        out.insert(
            server_id.clone(),
            build_client_info(&space_id, server_id, Some(summary), callback_port),
        );
    }
    Ok(out)
}

/// Save a pre-registered (user-supplied) OAuth client for an installed HTTP server.
#[tauri::command]
pub async fn set_server_oauth_client(
    space_id: String,
    server_id: String,
    request: SetServerOAuthClientRequest,
    app_state: State<'_, AppState>,
    manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<ServerOAuthClientInfo, String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {e}"))?;

    let installed = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
        .map_err(|e| format!("Failed to load installed server: {e}"))?
        .ok_or_else(|| format!("Server '{server_id}' is not installed in this space"))?;

    let definition = installed
        .get_definition()
        .ok_or_else(|| format!("Server '{server_id}' has no cached definition"))?;

    let resolved_transport = build_transport_config(
        &definition.transport,
        &installed,
        Some(app_state.data_dir()),
    );
    let server_url = resolved_transport
        .url()
        .map(str::to_string)
        .ok_or_else(|| {
            "Pre-registered OAuth clients are only supported for HTTP servers".to_string()
        })?;

    let client_id = validate_preregistered_client_id(&request.client_id)?;
    if request.clear_client_secret && request.client_secret.is_some() {
        return Err("Cannot provide both clientSecret and clearClientSecret".to_string());
    }
    let validated_secret = match request.client_secret.as_deref() {
        Some(raw) => Some(validate_preregistered_client_secret(raw)?),
        None => None,
    };
    let auth_method =
        normalize_token_endpoint_auth_method(request.token_endpoint_auth_method.as_deref())?;

    let repo = &app_state.runtime().repositories.backend_oauth;
    let existing = repo
        .get(&space_uuid, &server_id)
        .await
        .map_err(|e| format!("Failed to load existing OAuth client: {e}"))?;

    let effective_secret = if request.clear_client_secret {
        None
    } else if validated_secret.is_some() {
        validated_secret
    } else if existing.as_ref().is_some_and(|r| r.user_configured) {
        existing.as_ref().and_then(|r| r.client_secret.clone())
    } else {
        None
    };

    validate_auth_method_secret_combination(auth_method.as_deref(), effective_secret.is_some())?;

    let default_host = existing
        .as_ref()
        .filter(|r| r.user_configured)
        .map(|r| r.callback_host())
        .unwrap_or(branding::OAUTH_CALLBACK_HOST_LOCALHOST);
    let redirect_host =
        normalize_preregistered_redirect_host(request.redirect_host.as_deref(), default_host)?;

    let callback_port = resolve_callback_port(&app_state, &manager_state).await;
    let redirect_uri = branding::oauth_callback_uri_for_host(redirect_host, callback_port);

    let now = chrono::Utc::now();
    let registration = OutboundOAuthRegistration {
        id: existing.as_ref().map(|r| r.id).unwrap_or_else(Uuid::new_v4),
        space_id: space_uuid,
        server_id: server_id.clone(),
        server_url,
        client_id,
        client_secret: effective_secret,
        client_secret_expires_at: None,
        token_endpoint_auth_method: auth_method,
        redirect_uri: Some(redirect_uri),
        metadata: None,
        user_configured: true,
        created_at: existing.as_ref().map(|r| r.created_at).unwrap_or(now),
        updated_at: now,
    };

    repo.save(&registration)
        .await
        .map_err(|e| format!("Failed to save OAuth client credentials: {e}"))?;

    info!(
        space_id = %space_uuid,
        server_id = %server_id,
        has_secret = registration.client_secret.is_some(),
        redirect_host = %redirect_host,
        "[OutboundOAuth] Saved pre-registered OAuth client"
    );

    reset_server_oauth_runtime(
        space_uuid,
        &space_id,
        &server_id,
        &installed.id,
        installed.enabled,
        &app_state,
        &manager_state,
        &gateway_state,
    )
    .await;

    let summary = OutboundOAuthClientSummary::from(registration);
    Ok(build_client_info(
        &space_id,
        server_id,
        Some(summary),
        callback_port,
    ))
}

/// Remove pre-registered OAuth client credentials and revert to CIMD/DCR discovery.
#[tauri::command]
pub async fn clear_server_oauth_client(
    space_id: String,
    server_id: String,
    app_state: State<'_, AppState>,
    manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
) -> Result<ServerOAuthClientInfo, String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {e}"))?;

    let installed = app_state
        .installed_server_repository
        .get_by_server_id(&space_id, &server_id)
        .await
        .map_err(|e| format!("Failed to load installed server: {e}"))?
        .ok_or_else(|| format!("Server '{server_id}' is not installed in this space"))?;

    app_state
        .runtime()
        .repositories
        .backend_oauth
        .delete(&space_uuid, &server_id)
        .await
        .map_err(|e| format!("Failed to clear OAuth client credentials: {e}"))?;

    info!(
        space_id = %space_uuid,
        server_id = %server_id,
        "[OutboundOAuth] Cleared OAuth client registration"
    );

    reset_server_oauth_runtime(
        space_uuid,
        &space_id,
        &server_id,
        &installed.id,
        installed.enabled,
        &app_state,
        &manager_state,
        &gateway_state,
    )
    .await;

    let callback_port = resolve_callback_port(&app_state, &manager_state).await;
    Ok(build_client_info(&space_id, server_id, None, callback_port))
}

#[allow(clippy::too_many_arguments)]
async fn reset_server_oauth_runtime(
    space_uuid: Uuid,
    space_id: &str,
    server_id: &str,
    installed_id: &Uuid,
    enabled: bool,
    app_state: &AppState,
    manager_state: &Arc<RwLock<ServerManagerState>>,
    gateway_state: &Arc<RwLock<GatewayAppState>>,
) {
    let (manager, pool_service) = {
        let guard = manager_state.read().await;
        (guard.manager.clone(), guard.pool_service.clone())
    };

    if let Some(pool) = pool_service {
        pool.remove_instance(space_uuid, server_id);
        pool.oauth_manager()
            .cancel_flow_for_space(space_uuid, server_id);
    }

    if let Err(e) = app_state
        .credential_repository
        .clear_tokens(&space_uuid, server_id)
        .await
    {
        warn!(
            "[OutboundOAuth] Failed to clear OAuth tokens for {}/{}: {}",
            space_uuid, server_id, e
        );
    }

    if let Err(e) = app_state
        .installed_server_repository
        .set_oauth_connected(installed_id, false)
        .await
    {
        warn!(
            "[OutboundOAuth] Failed to reset oauth_connected for {}/{}: {}",
            space_uuid, server_id, e
        );
    }

    if enabled {
        if let Some(manager) = manager {
            let key = ServerKey::new(space_uuid, server_id);
            manager.set_auth_required(&key, None).await;
        }
        if let Some(ref feature_service) = gateway_state.read().await.feature_service {
            if let Err(e) = feature_service.mark_unavailable(space_id, server_id).await {
                warn!(
                    "[OutboundOAuth] Failed to mark features unavailable for {}/{}: {}",
                    space_uuid, server_id, e
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_debug_redacts_client_secret() {
        let req = SetServerOAuthClientRequest {
            client_id: "hubspot-app-id".to_string(),
            client_secret: Some("super-secret-hubspot-value".to_string()),
            clear_client_secret: false,
            token_endpoint_auth_method: Some("client_secret_post".to_string()),
            redirect_host: Some("localhost".to_string()),
        };
        let debug = format!("{req:?}");
        assert!(
            !debug.contains("super-secret-hubspot-value"),
            "secret leaked in debug output: {debug}"
        );
        assert!(debug.contains("[redacted]"));
        assert!(debug.contains("hubspot-app-id"));
    }

    #[test]
    fn client_info_serialization_contains_no_secret_field() {
        let summary = OutboundOAuthClientSummary {
            space_id: Uuid::new_v4(),
            server_id: "hubspot".to_string(),
            server_url: "https://mcp.hubspot.com/".to_string(),
            client_id: "hs-client-1".to_string(),
            has_client_secret: true,
            token_endpoint_auth_method: Some("client_secret_post".to_string()),
            redirect_uri: Some("http://localhost:45819/oauth2redirect".to_string()),
            user_configured: true,
        };
        let info = build_client_info(
            &summary.space_id.to_string(),
            "hubspot".to_string(),
            Some(summary),
            45819,
        );
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"hasClientSecret\":true"));
        assert!(json.contains("\"userConfigured\":true"));
        assert!(json.contains("http://localhost:45819/oauth2redirect"));
        assert!(!json.contains("\"clientSecret\""));
        assert!(!json.contains("\"client_secret\""));
    }
}
