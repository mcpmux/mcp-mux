//! Outbound OAuth Client Commands — Pre-registered (user-supplied) OAuth credentials
//!
//! Thin Tauri IPC wrappers over `mcpmux_runtime::outbound_oauth`.
//!
//! Security invariants:
//! - `client_secret` is stored encrypted at rest via `OutboundOAuthRepository`.
//! - `client_secret` is NEVER returned over IPC (`ServerOAuthClientInfo` structurally
//!   omits it and only reports `hasClientSecret`).
//! - `client_secret` is NEVER written to logs (redacted in `Debug`).
//! - The request's copy of `client_secret` is zeroized on `Drop`. That is best
//!   effort: copies made on the way in (the IPC message, serde's buffers) and
//!   those the OAuth libraries keep (rmcp's `OAuthClientConfig`, oauth2's
//!   `ClientSecret`) are not wiped.
//! - Read commands use `get_summary` / `list_summaries_for_space`, so stored secrets
//!   are not decrypted, and resolve the callback port by probing: candidate ports are
//!   bound and released, never kept. Only when none is free, even after a stopping
//!   gateway would have released its port, is a new fallback port saved, the one a
//!   sign-in would then use.

use std::collections::HashMap;
use std::sync::Arc;

use mcpmux_core::{branding, DomainEvent, OutboundOAuthClientSummary};
use mcpmux_runtime::outbound_oauth::{
    clear_preregistered_oauth_client, resolve_oauth_callback_port, set_preregistered_oauth_client,
    OutboundOAuthError, OutboundOAuthRuntimeHandles, SetOutboundOAuthClientInput,
};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, State};
use tokio::sync::RwLock;
use tracing::warn;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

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
    /// Scopes requested for a user-configured client, when overridden.
    pub scopes: Option<String>,
}

/// Request payload for saving a pre-registered OAuth client.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetServerOAuthClientRequest {
    pub client_id: String,
    /// Optional client secret. When `None` and `clear_client_secret` is `false`,
    /// an existing user-configured secret is preserved only if `client_id` is unchanged.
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
    /// Scopes to request (separated by spaces). Omitted keeps the saved
    /// scopes; empty requests the scopes the server advertises.
    #[serde(default)]
    pub scopes: Option<String>,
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
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Wipes this copy of the secret only; see the module docs for the others.
impl Drop for SetServerOAuthClientRequest {
    fn drop(&mut self) {
        if let Some(ref mut secret) = self.client_secret {
            secret.zeroize();
        }
    }
}

async fn resolve_desktop_callback_port(
    app_state: &AppState,
    manager_state: &Arc<RwLock<ServerManagerState>>,
) -> u16 {
    let pool_service = {
        let guard = manager_state.read().await;
        guard.pool_service.clone()
    };

    resolve_oauth_callback_port(
        app_state.settings_repository.as_ref(),
        pool_service.as_deref(),
    )
    .await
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
                scopes: summary.scopes,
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
            scopes: None,
        },
    }
}

async fn emit_server_config_updated(
    gateway_state: &Arc<RwLock<GatewayAppState>>,
    app_handle: &tauri::AppHandle,
    space_uuid: Uuid,
    server_id: &str,
) {
    let gw_inner = gateway_state.read().await.gateway_state.clone();
    if let Some(gw) = gw_inner {
        // Domain event bridge forwards this to Tauri "server-changed" as well.
        gw.read()
            .await
            .emit_domain_event(DomainEvent::ServerConfigUpdated {
                space_id: space_uuid,
                server_id: server_id.to_string(),
            });
    } else if let Err(e) = app_handle.emit(
        "server-changed",
        serde_json::json!({
            "action": "config_updated",
            "space_id": space_uuid,
            "server_id": server_id,
        }),
    ) {
        warn!(
            "[OutboundOAuth] Failed to emit server-changed event while gateway stopped: {}",
            e
        );
    }
}

/// A client change that failed part-way still changed what is stored: announce
/// it so the UI shows the current state.
async fn announce_partial_change(
    gateway_state: &Arc<RwLock<GatewayAppState>>,
    app_handle: &tauri::AppHandle,
    space_uuid: Uuid,
    server_id: &str,
    error: &OutboundOAuthError,
) {
    if matches!(error, OutboundOAuthError::Incomplete(_)) {
        emit_server_config_updated(gateway_state, app_handle, space_uuid, server_id).await;
    }
}

/// Get McpMux's active OAuth Redirect URLs (for copying into an external OAuth app).
#[tauri::command]
pub async fn get_oauth_redirect_info(
    app_state: State<'_, AppState>,
    manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
) -> Result<OAuthRedirectInfo, String> {
    let callback_port = resolve_desktop_callback_port(&app_state, &manager_state).await;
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
    let callback_port = resolve_desktop_callback_port(&app_state, &manager_state).await;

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
    let callback_port = resolve_desktop_callback_port(&app_state, &manager_state).await;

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
    mut request: SetServerOAuthClientRequest,
    app_state: State<'_, AppState>,
    manager_state: State<'_, Arc<RwLock<ServerManagerState>>>,
    gateway_state: State<'_, Arc<RwLock<GatewayAppState>>>,
    app_handle: tauri::AppHandle,
) -> Result<ServerOAuthClientInfo, String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {e}"))?;

    let (manager, pool_service) = {
        let guard = manager_state.read().await;
        (guard.manager.clone(), guard.pool_service.clone())
    };
    let feature_service = gateway_state.read().await.feature_service.clone();

    let input = SetOutboundOAuthClientInput {
        client_id: request.client_id.clone(),
        client_secret: request.client_secret.take().map(Zeroizing::new),
        clear_client_secret: request.clear_client_secret,
        token_endpoint_auth_method: request.token_endpoint_auth_method.clone(),
        redirect_host: request.redirect_host.clone(),
        scopes: request.scopes.clone(),
    };
    let handles = OutboundOAuthRuntimeHandles {
        pool_service: pool_service.as_deref(),
        server_manager: manager.as_deref(),
        feature_service: feature_service.as_deref(),
    };

    let saved =
        set_preregistered_oauth_client(app_state.runtime(), space_uuid, &server_id, input, handles)
            .await;
    let saved = match saved {
        Ok(saved) => saved,
        Err(e) => {
            announce_partial_change(&gateway_state, &app_handle, space_uuid, &server_id, &e).await;
            return Err(e.to_string());
        }
    };

    emit_server_config_updated(&gateway_state, &app_handle, space_uuid, &server_id).await;

    Ok(build_client_info(
        &space_id,
        server_id,
        Some(saved.summary),
        saved.callback_port,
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
    app_handle: tauri::AppHandle,
) -> Result<ServerOAuthClientInfo, String> {
    let space_uuid = Uuid::parse_str(&space_id).map_err(|e| format!("Invalid space_id: {e}"))?;

    let (manager, pool_service) = {
        let guard = manager_state.read().await;
        (guard.manager.clone(), guard.pool_service.clone())
    };
    let feature_service = gateway_state.read().await.feature_service.clone();

    let handles = OutboundOAuthRuntimeHandles {
        pool_service: pool_service.as_deref(),
        server_manager: manager.as_deref(),
        feature_service: feature_service.as_deref(),
    };

    let callback_port = match clear_preregistered_oauth_client(
        app_state.runtime(),
        space_uuid,
        &server_id,
        handles,
    )
    .await
    {
        Ok(port) => port,
        Err(e) => {
            announce_partial_change(&gateway_state, &app_handle, space_uuid, &server_id, &e).await;
            return Err(e.to_string());
        }
    };

    emit_server_config_updated(&gateway_state, &app_handle, space_uuid, &server_id).await;

    Ok(build_client_info(&space_id, server_id, None, callback_port))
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
            scopes: None,
        };
        let debug = format!("{req:?}");
        assert!(
            !debug.contains("super-secret-hubspot-value"),
            "Debug output must never contain client_secret: {debug}"
        );
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn client_info_serialization_never_contains_client_secret_field() {
        let summary = OutboundOAuthClientSummary {
            space_id: Uuid::new_v4(),
            server_id: "hubspot".to_string(),
            server_url: "https://mcp.hubspot.com/".to_string(),
            client_id: "hubspot-app-id".to_string(),
            has_client_secret: true,
            token_endpoint_auth_method: Some("client_secret_post".to_string()),
            redirect_uri: Some("http://localhost:45819/oauth2redirect".to_string()),
            user_configured: true,
            scopes: Some("crm.objects.contacts.read".to_string()),
        };
        let info = build_client_info(
            &summary.space_id.to_string(),
            "hubspot".to_string(),
            Some(summary),
            45819,
        );
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"hasClientSecret\":true"));
        assert!(!json.contains("\"clientSecret\""));
        assert!(!json.contains("\"client_secret\""));
        assert_eq!(info.redirect_uri, "http://localhost:45819/oauth2redirect");
        assert!(json.contains("\"scopes\":\"crm.objects.contacts.read\""));
    }

    #[test]
    fn client_info_defaults_to_localhost_when_unconfigured() {
        let info = build_client_info("space-1", "hubspot".to_string(), None, 45819);
        assert!(!info.user_configured);
        assert!(info.client_id.is_none());
        assert!(!info.has_client_secret);
        assert_eq!(info.redirect_host, "localhost");
        assert_eq!(info.redirect_uri, "http://localhost:45819/oauth2redirect");
        assert_eq!(
            info.loopback_ip_redirect_uri,
            "http://127.0.0.1:45819/oauth2redirect"
        );
    }
}
