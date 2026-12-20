//! Backend OAuth Client - OAuth 2.1 PKCE flow using rmcp SDK
//!
//! Uses rmcp's OAuthState state machine for the complete OAuth flow:
//! - Metadata discovery (RFC 8414 + RFC 9728)
//! - Client ID Metadata Document (CIMD) when the authorization server advertises
//!   `client_id_metadata_document_supported`, otherwise Dynamic Client Registration (DCR),
//!   which McpMux performs itself (see `oauth_registration`) so it can send its logo
//!   and keep any client secret the server issues
//! - PKCE authorization flow
//! - Automatic token refresh
//!
//! OAuth callbacks are received via loopback HTTP server (per RFC 8252 Section 7.3)
//! using `http://127.0.0.1:{port}/oauth2redirect`. This method is universally
//! compatible with all OAuth providers, including enterprise security systems
//! that block custom URL schemes.
//!
//! Our DatabaseCredentialStore provides persistent encrypted storage.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use mcpmux_core::{
    branding, CredentialRepository, CredentialType, LogLevel, LogSource, OutboundOAuthRepository,
    ServerLog, ServerLogManager,
};
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession, OAuthState,
};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::credential_store::DatabaseCredentialStore;
use super::oauth_registration::{self, RegisteredClient};
use super::oauth_utils;
use super::registration_guard::{FlowSuperseded, FlowTicket, RegistrationGuards, RegistrationLock};

/// Default OAuth timeout (5 minutes for user to complete browser auth)
const DEFAULT_OAUTH_TIMEOUT: Duration = Duration::from_secs(300);

/// OAuth callback parameters from browser redirect (via deep link)
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct OAuthCallback {
    /// Authorization code (missing if error occurred)
    #[serde(default)]
    pub code: Option<String>,
    pub state: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
    /// Authorization server issuer (RFC 9207). rmcp checks it against the
    /// discovered issuer, and requires it when the server advertises
    /// `authorization_response_iss_parameter_supported`.
    #[serde(default)]
    pub iss: Option<String>,
}

/// Result of initiating OAuth flow
#[derive(Debug)]
pub enum OAuthInitResult {
    /// OAuth flow initiated - browser should open auth_url
    Initiated { auth_url: String },
    /// Already have valid credentials
    AlreadyAuthorized,
    /// OAuth not supported by server
    NotSupported(String),
}

/// Token info extracted from credentials (for status checks)
#[derive(Debug, Clone)]
pub struct OAuthTokenInfo {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub token_type: String,
    pub scope: Option<String>,
}

impl OAuthTokenInfo {
    /// Check if token is expired or about to expire (5 min buffer)
    pub fn is_expired(&self) -> bool {
        if let Some(expires_at) = self.expires_at {
            let buffer = chrono::Duration::seconds(300);
            expires_at - buffer < Utc::now()
        } else {
            false
        }
    }

    pub fn can_refresh(&self) -> bool {
        self.refresh_token.is_some()
    }
}

/// App setting holding the preferred OAuth callback port.
const CALLBACK_PORT_SETTING: &str = "oauth.callback_port";
/// App setting holding the port used while the preferred one is taken.
const CALLBACK_FALLBACK_PORT_SETTING: &str = "oauth.callback_fallback_port";

/// How long a stopping gateway's callback server may keep its port while it
/// drains, before its listeners are aborted.
const CALLBACK_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Pending OAuth flow - keyed by state parameter for callback routing
struct PendingOAuthFlow {
    space_id: Uuid,
    server_id: String,
    server_url: String,
    started_at: std::time::Instant,
    /// Channel to notify the waiting task when callback arrives
    callback_tx: tokio::sync::oneshot::Sender<OAuthCallback>,
}

/// OAuth completion event - emitted when OAuth flow completes
#[derive(Debug, Clone)]
pub struct OAuthCompleteEvent {
    pub space_id: Uuid,
    pub server_id: String,
    pub success: bool,
    pub error: Option<String>,
    /// OAuth `state` parameter identifying the flow that produced this event.
    pub flow_state: String,
    /// True when the flow ended because it was explicitly cancelled (e.g. by
    /// disconnect, cancel_auth, or updating OAuth client credentials).
    pub cancelled: bool,
    /// The sign-in's ticket. A consumer acting on a success checks it with
    /// [`Self::is_current`] while holding the server's registration lock, so a
    /// logout, disable or client change that ran after the sign-in isn't
    /// undone.
    pub ticket: Option<FlowTicket>,
}

impl OAuthCompleteEvent {
    /// Whether nothing (a cancel, logout or client change) has superseded the
    /// sign-in since it started. Check it under the registration lock.
    pub fn is_current(&self) -> bool {
        self.ticket.as_ref().is_none_or(FlowTicket::is_current)
    }
}

/// Read a non-zero port from app settings.
async fn read_port_setting(
    settings: Option<&dyn mcpmux_core::AppSettingsRepository>,
    key: &str,
) -> Option<u16> {
    settings?
        .get(key)
        .await
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0)
}

/// Whether a `start_oauth_flow` error means the sign-in was superseded (it was
/// cancelled, or the server's client changed, while it started), rather than
/// failed. The caller that superseded it has set the server's state.
pub fn is_superseded(err: &anyhow::Error) -> bool {
    err.downcast_ref::<FlowSuperseded>().is_some()
}

/// Safe prefix of an OAuth `state` parameter for log messages. Never panics on
/// short strings or multibyte UTF-8 characters.
fn state_prefix(state: &str) -> String {
    state.chars().take(8).collect()
}

/// Whether an IPv6 loopback bind error means IPv6 loopback is unavailable on
/// this host (as opposed to `AddrInUse` where another local listener holds the
/// port).
fn is_ipv6_loopback_unavailable(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::Unsupported
    ) {
        return true;
    }
    // EACCES/EPERM: a host policy (SELinux, a sandbox) denies IPv6 binds. On
    // Unix a port another process holds fails with EADDRINUSE instead, so
    // these never hide a squatter. (Windows reports both an excluded port
    // range and an exclusively held port as WSAEACCES, so not there.)
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        return matches!(
            code,
            libc::EAFNOSUPPORT
                | libc::EPROTONOSUPPORT
                | libc::EADDRNOTAVAIL
                | libc::ENETUNREACH
                | libc::EACCES
                | libc::EPERM
        );
    }
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        // WSAEAFNOSUPPORT (10047), WSAEPROTONOSUPPORT (10043),
        // WSAEADDRNOTAVAIL (10049), WSAENETUNREACH (10051)
        return matches!(code, 10047 | 10043 | 10049 | 10051);
    }
    false
}

/// Whether a failed `[::1]` bind means this host doesn't let McpMux listen on
/// IPv6 loopback at all (listen on 127.0.0.1 only), rather than that the port
/// is taken there (refuse the port).
///
/// Windows reports a port another process holds exclusively, a port in an
/// excluded range and a policy denying every IPv6 bind all as WSAEACCES. Only
/// the policy also refuses the port the OS picks, which `probe_any_port`
/// tries. Without this, such a host never gets a fixed port, and the redirect
/// URI would change on every start.
async fn ipv6_loopback_refused<F, Fut>(err: &std::io::Error, probe_any_port: F) -> bool
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    if is_ipv6_loopback_unavailable(err) {
        return true;
    }
    if err.kind() == std::io::ErrorKind::AddrInUse {
        return false;
    }
    probe_any_port().await.is_err()
}

/// Bind and release `[::1]` on a port the OS picks.
async fn probe_ipv6_loopback() -> std::io::Result<()> {
    tokio::net::TcpListener::bind(("::1", 0)).await.map(drop)
}

/// Backend OAuth manager - handles OAuth flows for server connections
///
/// OAuth callbacks are received via a persistent loopback HTTP server (per RFC 8252 Section 7.3)
/// which provides universal compatibility with enterprise security systems.
///
/// The callback server is started once and shared across all concurrent OAuth flows,
/// ensuring consistent port usage (like VS Code's 33418) for DCR registration.
/// If the preferred port is unavailable, a fallback port is used, and kept for
/// later runs while the preferred port stays taken.
pub struct OutboundOAuthManager {
    /// Pending flows keyed by OAuth state parameter (for callback routing)
    pending_by_state: Arc<DashMap<String, PendingOAuthFlow>>,
    /// Active flow state by space+server (for duplicate detection)
    /// Maps (space_id, server_id) -> state
    active_by_server: Arc<DashMap<(Uuid, String), String>>,
    /// Active OAuth state machines (state -> OAuthState)
    oauth_states: Arc<DashMap<String, Arc<Mutex<OAuthState>>>>,
    /// Completed OAuth flows ready for reconnection
    completed_flows: Arc<DashMap<(Uuid, String), std::time::Instant>>,
    /// OAuth timeout
    timeout: Duration,
    /// Event channel for OAuth completion notifications
    completion_tx: tokio::sync::broadcast::Sender<OAuthCompleteEvent>,
    /// Server log manager for detailed OAuth logging
    log_manager: Option<Arc<ServerLogManager>>,
    /// Shared callback server state (port + running flag)
    /// Using Mutex to ensure only one server starts
    callback_server: Arc<Mutex<Option<CallbackServerState>>>,
    /// App settings repository for persisting callback port
    settings_repo: Option<Arc<dyn mcpmux_core::AppSettingsRepository>>,
    /// Space repository for looking up space names (for DCR client_name)
    space_repo: Option<Arc<dyn mcpmux_core::SpaceRepository>>,
    /// Orders a sign-in's writes against cancels and client changes
    registration_guards: RegistrationGuards,
}

/// Persistent callback server state
struct CallbackServerState {
    /// Port the server is listening on
    port: u16,
    /// Shutdown signal sender
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    /// IPv4 loopback server task handle
    v4_task: tokio::task::JoinHandle<()>,
    /// Optional IPv6 loopback server task handle
    v6_task: Option<tokio::task::JoinHandle<()>>,
}

/// Outcome of handling an `invalid_client` error from the token endpoint.
enum RejectedClientOutcome {
    /// Dropped the rejected DCR/CIMD registration and its tokens.
    Dropped,
    /// Another client registration replaced it meanwhile; kept the newer one.
    KeptDifferentClient,
    /// User-configured pre-registered credentials must not be silently deleted;
    /// cleared stale tokens only so the user can inspect or update credentials.
    KeptUserConfigured,
}

impl OutboundOAuthManager {
    pub fn new() -> Self {
        let (completion_tx, _) = tokio::sync::broadcast::channel(32);
        Self {
            pending_by_state: Arc::new(DashMap::new()),
            active_by_server: Arc::new(DashMap::new()),
            oauth_states: Arc::new(DashMap::new()),
            completed_flows: Arc::new(DashMap::new()),
            timeout: DEFAULT_OAUTH_TIMEOUT,
            completion_tx,
            log_manager: None,
            callback_server: Arc::new(Mutex::new(None)),
            settings_repo: None,
            space_repo: None,
            registration_guards: RegistrationGuards::shared(),
        }
    }

    /// Hold the server's client-registration lock. Changing or clearing the
    /// server's client, logging out or disconnecting hold it while they cancel
    /// the server's flow and write, so a sign-in that started before the lock
    /// is released can neither overwrite the new state nor bring cleared
    /// credentials back.
    pub async fn lock_client_registration(
        &self,
        space_id: Uuid,
        server_id: &str,
    ) -> RegistrationLock {
        self.registration_guards
            .lock_registration(space_id, server_id)
            .await
    }

    pub fn with_log_manager(mut self, log_manager: Arc<ServerLogManager>) -> Self {
        self.log_manager = Some(log_manager);
        self
    }

    pub fn with_settings_repo(
        mut self,
        settings_repo: Arc<dyn mcpmux_core::AppSettingsRepository>,
    ) -> Self {
        self.settings_repo = Some(settings_repo);
        self
    }

    pub fn with_space_repo(mut self, space_repo: Arc<dyn mcpmux_core::SpaceRepository>) -> Self {
        self.space_repo = Some(space_repo);
        self
    }

    /// Get the DCR client name for a space (e.g., "McpMux (Work)")
    async fn get_client_name_for_space(&self, space_id: Uuid) -> String {
        let space_name = if let Some(repo) = &self.space_repo {
            repo.get(&space_id).await.ok().flatten().map(|s| s.name)
        } else {
            None
        };
        branding::outbound_oauth_client_name_for_space(space_name.as_deref())
    }

    /// Log an OAuth event
    async fn log(
        &self,
        space_id: &str,
        server_id: &str,
        level: LogLevel,
        message: String,
        metadata: Option<serde_json::Value>,
    ) {
        if let Some(log_manager) = &self.log_manager {
            let log = ServerLog::new(level, LogSource::OAuth, message)
                .with_metadata(metadata.unwrap_or(serde_json::json!({})));
            if let Err(e) = log_manager.append(space_id, server_id, log).await {
                warn!("[OAuth] Failed to write log: {}", e);
            }
        }
    }

    async fn ensure_metadata_with_origin_fallback(
        &self,
        manager: &mut AuthorizationManager,
        server_url: &str,
        _space_id: &str,
        _server_id: &str,
    ) -> Result<mcpmux_core::StoredOAuthMetadata, AuthError> {
        // Delegate to shared utility - returns both formats for setting on manager and storing
        let (rmcp_metadata, stored_metadata) =
            oauth_utils::discover_and_convert_metadata(manager, server_url).await?;
        manager.set_metadata(rmcp_metadata);
        Ok(stored_metadata)
    }

    /// Extract appropriate scopes from discovered OAuth metadata.
    ///
    /// Uses server-advertised scopes if available, otherwise falls back to empty scopes
    /// (letting the server determine defaults). This ensures compatibility with servers
    /// like Miro that require specific scopes and don't support generic ones like `offline_access`.
    ///
    /// Note: Some servers (like Atlassian) return `scopes_supported: null` in their metadata,
    /// meaning they don't advertise supported scopes. In this case, we pass empty scopes
    /// and the server will apply its default scope policy.
    fn get_scopes_from_metadata(metadata: &mcpmux_core::StoredOAuthMetadata) -> Vec<String> {
        match &metadata.scopes_supported {
            Some(scopes) if !scopes.is_empty() => {
                info!("[OAuth] Using server-advertised scopes: {:?}", scopes);
                scopes.clone()
            }
            Some(_) => {
                // Empty array - server advertised no specific scopes
                info!("[OAuth] Server advertised empty scopes_supported, using empty scopes (server will apply defaults)");
                Vec::new()
            }
            None => {
                // null/missing - server doesn't advertise scopes (e.g., Atlassian)
                info!("[OAuth] Server metadata has no scopes_supported (null), using empty scopes (server will apply defaults)");
                Vec::new()
            }
        }
    }

    /// Whether the authorization server accepts a Client ID Metadata Document URL as
    /// `client_id` (draft-ietf-oauth-client-id-metadata-document, MCP SEP-991)
    fn supports_client_id_metadata_document(metadata: &mcpmux_core::StoredOAuthMetadata) -> bool {
        metadata
            .additional_fields
            .get("client_id_metadata_document_supported")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Whether the authorization server supports the authorization code flow McpMux
    /// uses. `response_types_supported` is optional (RFC 8414); only a list without
    /// "code" rules it out, matching rmcp's check before its own registration.
    fn supports_authorization_code(metadata: &mcpmux_core::StoredOAuthMetadata) -> bool {
        metadata
            .response_types_supported
            .as_ref()
            .is_none_or(|types| types.iter().any(|t| t == "code"))
    }

    /// The OAuth error code of a failed code exchange (RFC 6749 §5.2), e.g.
    /// `invalid_grant`. rmcp passes on oauth2's message as text:
    /// "Server returned error response: <code>[: <description>][ (see <uri>)]".
    fn token_error_code(error: &AuthError) -> Option<&str> {
        let AuthError::TokenExchangeFailed(msg) = error else {
            return None;
        };
        msg.strip_prefix("Server returned error response: ")?
            .split([':', ' '])
            .next()
            .filter(|code| !code.is_empty())
    }

    /// Whether a failed code exchange means the server no longer accepts the client
    /// (`invalid_client`, RFC 6749 §5.2), so its registration can't be used again.
    /// Other failures (network errors, 5xx, `invalid_grant` for an expired or reused
    /// code, a failed save) say nothing about the registration. Only the error code
    /// counts: a description or error URI that mentions invalid_client doesn't.
    fn is_invalid_client(error: &AuthError) -> bool {
        Self::token_error_code(error) == Some("invalid_client")
    }

    /// Drop the stored client registration, and the tokens issued to it, after the
    /// server answered `invalid_client` for `client_id`. Only if that client is still
    /// the stored one: a sign-in started meanwhile may have registered another, and
    /// its registration must stay. User-configured (pre-registered) credentials are
    /// never silently deleted — only stale tokens are cleared.
    async fn drop_rejected_client(
        backend_oauth_repo: &dyn OutboundOAuthRepository,
        credential_repo: &dyn CredentialRepository,
        space_id: Uuid,
        server_id: &str,
        client_id: &str,
    ) -> anyhow::Result<RejectedClientOutcome> {
        // Check summary (zero secret decryption) and propagate repository errors
        // rather than falling through to delete() — never risk deleting a
        // user-configured registration on transient DB or read errors.
        match backend_oauth_repo.get_summary(&space_id, server_id).await? {
            None => Ok(RejectedClientOutcome::KeptDifferentClient),
            Some(summary) if summary.client_id != client_id => {
                Ok(RejectedClientOutcome::KeptDifferentClient)
            }
            Some(summary) if summary.user_configured => {
                credential_repo.clear_tokens(&space_id, server_id).await?;
                Ok(RejectedClientOutcome::KeptUserConfigured)
            }
            Some(_) => {
                backend_oauth_repo.delete(&space_id, server_id).await?;
                credential_repo.clear_tokens(&space_id, server_id).await?;
                Ok(RejectedClientOutcome::Dropped)
            }
        }
    }

    /// Convert scope Vec to slice references for RMCP API
    fn scopes_as_refs(scopes: &[String]) -> Vec<&str> {
        scopes.iter().map(|s| s.as_str()).collect()
    }

    /// The registration to store for a client McpMux just registered (`client` for
    /// DCR, `None` for a CIMD client_id)
    fn new_registration(
        space_id: Uuid,
        server_id: &str,
        server_url: &str,
        client_id: &str,
        redirect_uri: &str,
        metadata: Option<&mcpmux_core::StoredOAuthMetadata>,
        client: Option<&RegisteredClient>,
    ) -> mcpmux_core::OutboundOAuthRegistration {
        let registration = match metadata {
            Some(metadata) => mcpmux_core::OutboundOAuthRegistration::with_metadata(
                space_id,
                server_id,
                server_url,
                client_id,
                redirect_uri,
                metadata.clone(),
            ),
            None => mcpmux_core::OutboundOAuthRegistration::new(
                space_id,
                server_id,
                server_url,
                client_id,
                redirect_uri,
            ),
        };
        match client {
            Some(client) => registration
                .with_client_secret(client.client_secret.clone())
                .with_client_secret_expires_at(client.client_secret_expires_at)
                .with_token_endpoint_auth_method(client.token_endpoint_auth_method.clone()),
            None => registration,
        }
    }

    /// Save a new client registration, logging the outcome
    async fn save_registration(
        &self,
        backend_oauth_repo: &dyn OutboundOAuthRepository,
        registration: &mcpmux_core::OutboundOAuthRegistration,
    ) -> anyhow::Result<()> {
        let space_id_str = registration.space_id.to_string();
        let server_id = registration.server_id.as_str();
        match backend_oauth_repo.save(registration).await {
            Ok(()) => {
                info!(
                    "[OAuth] Saved new registration for {}/{} with redirect_uri={:?}",
                    space_id_str, server_id, registration.redirect_uri
                );
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Info,
                    format!(
                        "Saved client registration (client_id: {})",
                        registration.client_id
                    ),
                    Some(serde_json::json!({
                        "client_id": registration.client_id,
                        "redirect_uri": registration.redirect_uri,
                    })),
                )
                .await;
                Ok(())
            }
            Err(e) => {
                error!("[OAuth] Failed to save registration: {}", e);
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Error,
                    format!("Failed to save client registration: {}", e),
                    Some(serde_json::json!({"error": e.to_string()})),
                )
                .await;
                Err(e)
            }
        }
    }

    /// Configure `manager` with an already-registered client and start an
    /// authorization session for it, without going through rmcp's registration.
    /// `metadata` is the authorization server metadata already set on `manager`.
    async fn session_for_client(
        mut manager: AuthorizationManager,
        metadata: &mcpmux_core::StoredOAuthMetadata,
        client: &RegisteredClient,
        redirect_uri: &str,
        scopes: &[String],
    ) -> Result<AuthorizationSession, AuthError> {
        oauth_utils::configure_registered_client(
            &mut manager,
            Some(metadata),
            client,
            redirect_uri,
            scopes,
        )?;

        let auth_url = manager
            .get_authorization_url(&Self::scopes_as_refs(scopes))
            .await?;
        Ok(AuthorizationSession::for_scope_upgrade(
            manager,
            auth_url,
            redirect_uri,
        ))
    }

    /// Subscribe to OAuth completion events
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<OAuthCompleteEvent> {
        self.completion_tx.subscribe()
    }

    /// Check if OAuth flow is pending for a server
    pub fn is_pending(&self, space_id: Uuid, server_id: &str) -> bool {
        let key = (space_id, server_id.to_string());
        if let Some(state) = self.active_by_server.get(&key) {
            if let Some(flow) = self.pending_by_state.get(state.value()) {
                if flow.started_at.elapsed() < Duration::from_secs(600) {
                    return true;
                }
            }
            // Expired, clean up
            drop(state);
            if let Some((_, old_state)) = self.active_by_server.remove(&key) {
                self.pending_by_state.remove(&old_state);
                self.oauth_states.remove(&old_state);
            }
        }
        false
    }

    /// Get pending flow context
    pub fn get_pending_context(&self, space_id: Uuid, server_id: &str) -> Option<(Uuid, String)> {
        let key = (space_id, server_id.to_string());
        if let Some(state) = self.active_by_server.get(&key) {
            self.pending_by_state
                .get(state.value())
                .map(|flow| (flow.space_id, flow.server_url.clone()))
        } else {
            None
        }
    }

    /// Check if OAuth just completed (and consume the flag)
    pub fn take_completed(&self, space_id: Uuid, server_id: &str) -> bool {
        let key = (space_id, server_id.to_string());
        if let Some((_, completed_at)) = self.completed_flows.remove(&key) {
            completed_at.elapsed() < Duration::from_secs(300)
        } else {
            false
        }
    }

    /// Check if OAuth just completed (without consuming)
    pub fn has_completed(&self, space_id: Uuid, server_id: &str) -> bool {
        let key = (space_id, server_id.to_string());
        self.completed_flows
            .get(&key)
            .map(|e| e.elapsed() < Duration::from_secs(300))
            .unwrap_or(false)
    }

    /// Cancel any pending OAuth flow for a server
    ///
    /// Called when disconnecting to ensure a fresh flow can start on reconnect.
    /// Note: The persistent callback server keeps running - only the pending flow is removed.
    pub fn cancel_flow(&self, space_id: Uuid, server_id: &str) {
        // Also stops a sign-in still discovering metadata, before it has a
        // pending flow to remove: its next write sees the new generation.
        self.registration_guards.bump(space_id, server_id);
        let key = (space_id, server_id.to_string());
        if let Some((_, state)) = self.active_by_server.remove(&key) {
            info!(
                "[OAuth] Cancelled pending flow for {} (space={}) (state={})",
                server_id,
                space_id,
                state_prefix(&state)
            );
            // Remove from pending_by_state - this drops the oneshot sender,
            // causing the waiting task to get an error
            if let Some((_, flow)) = self.pending_by_state.remove(&state) {
                // Dropping flow.callback_tx signals cancellation to the waiting task
                drop(flow);
            }
            if self.oauth_states.remove(&state).is_some() {
                debug!("[OAuth] Removed OAuth state for {}", server_id);
            }
        }
    }

    /// Whether the sign-in behind `auth_url` is still the server's pending one:
    /// not cancelled (disconnect, disable, a client change, cancel) or replaced
    /// since. Check it under the server's registration lock before recording
    /// the sign-in as in progress.
    pub fn is_flow_active(&self, space_id: Uuid, server_id: &str, auth_url: &str) -> bool {
        let Some(state) = Self::extract_state_from_url(auth_url) else {
            return false;
        };
        self.active_by_server
            .get(&(space_id, server_id.to_string()))
            .is_some_and(|active| *active == state)
    }

    /// Cancel any pending OAuth flow for a space/server pair
    pub fn cancel_flow_for_space(&self, space_id: Uuid, server_id: &str) {
        self.cancel_flow(space_id, server_id);
        // Also clear completed flows
        self.completed_flows
            .remove(&(space_id, server_id.to_string()));
    }

    /// Get the redirect URI for OAuth callbacks (loopback interface per RFC 8252)
    ///
    /// Per RFC 8252 Section 7.3, loopback interface redirection uses:
    /// `http://127.0.0.1:{port}/oauth2redirect`
    ///
    /// This is the most compatible method for native app OAuth as enterprise
    /// security systems don't block loopback addresses.
    ///
    /// Note: Port is dynamically assigned when the callback server starts.
    pub fn get_redirect_uri_with_port(port: u16) -> String {
        branding::oauth_callback_uri_with_port(port)
    }

    /// Build the OAuth callback URI for a specific loopback host (`"localhost"`
    /// or `"127.0.0.1"`) and port.
    pub fn get_redirect_uri_for_host(host: &str, port: u16) -> String {
        branding::oauth_callback_uri_for_host(host, port)
    }

    /// Return the port the shared loopback callback server is currently listening
    /// on, without starting or binding a listener.
    pub async fn current_callback_port(&self) -> Option<u16> {
        self.callback_server.lock().await.as_ref().map(|s| s.port)
    }

    /// Ensure the shared loopback callback server is running and return the
    /// port it is actively bound to.
    pub async fn ensure_callback_port(&self) -> Result<u16> {
        self.ensure_callback_server().await
    }

    /// Gracefully shut down the shared loopback callback server (both IPv4 and
    /// IPv6 listeners) and wait briefly for the listening sockets to close so a
    /// subsequent gateway restart can rebind the preferred port cleanly.
    pub async fn shutdown_callback_server(&self) {
        let state = { self.callback_server.lock().await.take() };
        let Some(state) = state else {
            return;
        };

        let port = state.port;
        let _ = state.shutdown_tx.send(true);

        let v4_abort = state.v4_task.abort_handle();
        let v6_abort = state.v6_task.as_ref().map(|t| t.abort_handle());

        let join_all = async move {
            let _ = state.v4_task.await;
            if let Some(v6) = state.v6_task {
                let _ = v6.await;
            }
        };

        if tokio::time::timeout(CALLBACK_DRAIN_TIMEOUT, join_all)
            .await
            .is_err()
        {
            warn!(
                "[OAuth] Callback server on port {} did not drain within 1s; aborting listener tasks",
                port
            );
            v4_abort.abort();
            if let Some(abort) = v6_abort {
                abort.abort();
            }
        } else {
            info!("[OAuth] Released shared callback server on port {}", port);
        }
    }

    /// Bind `127.0.0.1:{port}` and, whenever IPv6 loopback is supported on this
    /// host, also bind `[::1]:{port}` on the same port.
    ///
    /// If `[::1]:{port}` fails while IPv6 loopback works on other ports
    /// (another local listener holds the IPv6 loopback port), this returns
    /// `Err` rather than silently ignoring it — otherwise browsers resolving
    /// `localhost` to `::1` would deliver the OAuth `code` and `state` to the
    /// other process. When the host refuses IPv6 loopback on every port, the
    /// server listens on 127.0.0.1 only (see [`ipv6_loopback_refused`]).
    async fn bind_loopback_pair(
        port: u16,
    ) -> std::io::Result<(tokio::net::TcpListener, Option<tokio::net::TcpListener>)> {
        use tokio::net::TcpListener;

        let v4 = TcpListener::bind(("127.0.0.1", port)).await?;
        let bound_port = v4.local_addr()?.port();

        match TcpListener::bind(("::1", bound_port)).await {
            Ok(v6) => Ok((v4, Some(v6))),
            Err(e) if ipv6_loopback_refused(&e, probe_ipv6_loopback).await => {
                debug!(
                    "[OAuth] IPv6 loopback unavailable ({}); listening on 127.0.0.1:{} only",
                    e, bound_port
                );
                Ok((v4, None))
            }
            Err(e) => {
                warn!(
                    "[OAuth] IPv6 loopback [::1]:{} could not be bound ({}); \
                     refusing partially-bound localhost callback port",
                    bound_port, e
                );
                Err(e)
            }
        }
    }

    /// Allocate an ephemeral loopback port where both IPv4 and (when supported)
    /// IPv6 loopback bind cleanly on the same port.
    ///
    /// Tries other ports whenever `[::1]` refuses one. If it refuses every
    /// port for a reason other than `AddrInUse`, that is the host's policy
    /// (e.g. Windows reporting WSAEACCES), not another listener, and the
    /// server listens on 127.0.0.1 only rather than not at all.
    async fn bind_dynamic_loopback_pair(
    ) -> Result<(tokio::net::TcpListener, Option<tokio::net::TcpListener>)> {
        use tokio::net::TcpListener;

        let bind_v4 = || async {
            TcpListener::bind(("127.0.0.1", 0))
                .await
                .context("Failed to bind loopback callback server")
        };
        let mut last_v6_err = None;
        for _ in 0..16 {
            let v4 = bind_v4().await?;
            let port = v4.local_addr()?.port();
            match TcpListener::bind(("::1", port)).await {
                Ok(v6) => return Ok((v4, Some(v6))),
                Err(e) if ipv6_loopback_refused(&e, probe_ipv6_loopback).await => {
                    return Ok((v4, None))
                }
                Err(e) => last_v6_err = Some(e),
            }
        }
        match last_v6_err {
            Some(e) if e.kind() != std::io::ErrorKind::AddrInUse => {
                warn!(
                    "[OAuth] IPv6 loopback refuses every port ({}); \
                     listening on 127.0.0.1 only",
                    e
                );
                Ok((bind_v4().await?, None))
            }
            e => Err(anyhow::anyhow!(
                "Failed to bind loopback callback server after retries: {:?}",
                e
            )),
        }
    }

    /// The callback ports to try, in order, and the persisted preferred port:
    /// 1. Persisted preferred port (`oauth.callback_port`, 45819 by default)
    /// 2. Default port (45819), when the persisted one differs
    /// 3. Saved fallback port (`oauth.callback_fallback_port`)
    async fn callback_port_candidates(
        settings: Option<&dyn mcpmux_core::AppSettingsRepository>,
    ) -> (Option<u16>, Vec<(u16, &'static str)>) {
        let persisted_port = read_port_setting(settings, CALLBACK_PORT_SETTING).await;
        let fallback_port = read_port_setting(settings, CALLBACK_FALLBACK_PORT_SETTING).await;

        let preferred_port = persisted_port.unwrap_or(branding::DEFAULT_OAUTH_CALLBACK_PORT);
        let mut candidates = vec![(preferred_port, "preferred")];
        if preferred_port != branding::DEFAULT_OAUTH_CALLBACK_PORT {
            candidates.push((branding::DEFAULT_OAUTH_CALLBACK_PORT, "default"));
        }
        if let Some(port) = fallback_port.filter(|p| candidates.iter().all(|(c, _)| c != p)) {
            candidates.push((port, "fallback"));
        }
        (persisted_port, candidates)
    }

    /// The port the callback server listens on, or, when it isn't running,
    /// the port it would bind if it started now (see
    /// [`Self::plan_callback_port`]). Shown as the redirect URI to register.
    pub async fn planned_callback_port(
        &self,
        settings: Option<&dyn mcpmux_core::AppSettingsRepository>,
    ) -> u16 {
        // Held so the server can't start (and take a candidate) mid-probe
        let server = self.callback_server.lock().await;
        if let Some(state) = server.as_ref() {
            return state.port;
        }
        Self::plan_callback_port(settings.or(self.settings_repo.as_deref())).await
    }

    /// The port the callback server would bind if it started now. Its
    /// candidates are bound and released in turn; no listener is kept.
    ///
    /// When none is free, this waits until a stopping gateway would have
    /// released its port and tries again. When none is free then either
    /// (another app holds them), a new port is reserved and saved as the
    /// fallback, as a sign-in starting now would do, so the redirect URL shown
    /// is the one the callback server binds.
    pub async fn plan_callback_port(
        settings: Option<&dyn mcpmux_core::AppSettingsRepository>,
    ) -> u16 {
        let (persisted_port, candidates) = Self::callback_port_candidates(settings).await;
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(CALLBACK_DRAIN_TIMEOUT + Duration::from_millis(250)).await;
            }
            for (port, _) in &candidates {
                if Self::bind_loopback_pair(*port).await.is_ok() {
                    return *port;
                }
            }
        }
        let preferred = persisted_port.unwrap_or(branding::DEFAULT_OAUTH_CALLBACK_PORT);
        let port = match Self::bind_dynamic_loopback_pair().await {
            Ok((v4, _)) => match v4.local_addr() {
                Ok(addr) => addr.port(),
                Err(_) => return preferred,
            },
            Err(e) => {
                warn!("[OAuth] No callback port is free: {}", e);
                return preferred;
            }
        };
        if let Some(settings) = settings {
            if let Err(e) = settings
                .set(CALLBACK_FALLBACK_PORT_SETTING, &port.to_string())
                .await
            {
                warn!(
                    "[OAuth] Failed to persist fallback callback port {}: {}",
                    port, e
                );
                return preferred;
            }
        }
        port
    }

    /// Get or start the shared callback server
    ///
    /// This ensures only ONE callback server runs at a time, shared across all
    /// concurrent OAuth flows. Like VS Code's consistent use of port 33418,
    /// this minimizes DCR re-registration and keeps pre-registered redirect URIs
    /// stable across restarts.
    ///
    /// Port resolution order (a port counts as available when both 127.0.0.1
    /// and, where IPv6 loopback exists, [::1] bind):
    /// 1. Persisted preferred port (`oauth.callback_port`, 45819 by default)
    /// 2. Default port (45819), when the persisted one differs
    /// 3. Saved fallback port (`oauth.callback_fallback_port`)
    /// 4. A new dynamic port, saved as the fallback. The preferred port is never
    ///    overwritten, so later runs return to it once it is free.
    ///
    /// The server routes callbacks to the correct flow using the `state` parameter.
    ///
    /// Returns the port the shared server is listening on.
    async fn ensure_callback_server(&self) -> Result<u16> {
        use axum::{
            extract::{Query, State as AxumState},
            response::Html,
            routing::get,
            Router,
        };

        let mut server_guard = self.callback_server.lock().await;

        // Check if server is already running
        if let Some(ref state) = *server_guard {
            debug!(
                "[OAuth] Reusing existing callback server on port {}",
                state.port
            );
            return Ok(state.port);
        }

        // Port resolution: persisted (or default) > default > saved fallback >
        // new dynamic port, saved as the fallback for later runs
        let (persisted_port, candidates) =
            Self::callback_port_candidates(self.settings_repo.as_deref()).await;

        let mut bound = None;
        for (port, source) in candidates {
            match Self::bind_loopback_pair(port).await {
                Ok((v4, v6)) => {
                    bound = Some((v4, v6, source));
                    break;
                }
                Err(e) => warn!(
                    "[OAuth] Callback port {} ({}) unavailable: {}",
                    port, source, e
                ),
            }
        }
        let (listener, v6_listener, port_source) = match bound {
            Some(bound) => bound,
            None => {
                let (v4, v6) = Self::bind_dynamic_loopback_pair().await?;
                (v4, v6, "dynamic")
            }
        };

        let port = listener.local_addr()?.port();
        info!(
            "[OAuth] Shared callback server listening on 127.0.0.1:{} ({})",
            port, port_source
        );

        // Persist the preferred port on initial setup. A fallback never replaces
        // it, so the port users register (45819 by default) comes back as soon
        // as it is free; a new dynamic port is saved as the fallback, so while
        // the preferred port stays taken every run uses the same other port
        // (stable redirect URIs for DCR clients and pre-registered apps).
        if let Some(ref settings) = self.settings_repo {
            let save = match port_source {
                "preferred" if persisted_port.is_none() => Some(CALLBACK_PORT_SETTING),
                "dynamic" => Some(CALLBACK_FALLBACK_PORT_SETTING),
                _ => None,
            };
            if let Some(key) = save {
                if let Err(e) = settings.set(key, &port.to_string()).await {
                    warn!("[OAuth] Failed to persist {} {}: {}", key, port, e);
                } else {
                    info!("[OAuth] Persisted {} {} for future use", key, port);
                }
            }
        }

        // Create shutdown channel
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

        // Clone pending_by_state for the handler
        let pending_map = self.pending_by_state.clone();

        // Build the callback handler that routes by state parameter
        let app = Router::new()
            .route(
                branding::oauth_callback_path(),
                get(
                    |AxumState(pending): AxumState<Arc<DashMap<String, PendingOAuthFlow>>>,
                     Query(callback): Query<OAuthCallback>| async move {
                        let state = &callback.state;
                        let state_short = state_prefix(state);

                        info!(
                            "[OAuth] Callback received on shared server, state={}",
                            state_short
                        );

                        // Route to the correct pending flow
                        match pending.remove(state) {
                            Some((_, flow)) => {
                                info!(
                                    "[OAuth] Routing callback to server={} (space={})",
                                    flow.server_id, flow.space_id
                                );
                                let _ = flow.callback_tx.send(callback);
                            }
                            None => {
                                warn!(
                                    "[OAuth] No pending flow for state={}, may have timed out",
                                    state_short
                                );
                            }
                        }

                        // Return a branded HTML page that auto-closes
                        let app_name = branding::DISPLAY_NAME;
                        Html(format!(
                            r##"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>{app_name} - Authorization Complete</title>
    <style>
        * {{ margin: 0; padding: 0; box-sizing: border-box; }}
        body {{
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, Oxygen, Ubuntu, sans-serif;
            min-height: 100vh;
            display: flex;
            align-items: center;
            justify-content: center;
            background: linear-gradient(135deg, #1a1210 0%, #2a1c17 50%, #1e1412 100%);
            color: #e6e6e6;
            padding: 1rem;
        }}
        .container {{
            text-align: center;
            max-width: 400px;
        }}
        .logo {{
            width: 64px;
            height: 64px;
            margin: 0 auto 1.5rem;
        }}
        .check {{
            width: 48px;
            height: 48px;
            margin: 0 auto 1rem;
            background: rgba(74, 222, 128, 0.12);
            border-radius: 50%;
            display: flex;
            align-items: center;
            justify-content: center;
        }}
        .check svg {{
            width: 24px;
            height: 24px;
        }}
        h1 {{
            font-size: 1.5rem;
            font-weight: 600;
            margin-bottom: 0.75rem;
            color: #fff;
        }}
        .subtitle {{
            color: #a0917e;
            line-height: 1.5;
            margin-bottom: 1.5rem;
        }}
        .note {{
            font-size: 0.875rem;
            color: #7a6e62;
        }}
    </style>
</head>
<body>
    <div class="container">
        <svg class="logo" viewBox="0 0 32 32" fill="none" xmlns="http://www.w3.org/2000/svg">
            <defs><linearGradient id="bg" x1="0" y1="0" x2="32" y2="32" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#DA7756"/><stop offset="100%" stop-color="#B8553A"/></linearGradient><mask id="m"><rect width="32" height="32" fill="white"/><circle cx="12" cy="17.5" r="1.75" fill="black"/><circle cx="20" cy="17.5" r="1.75" fill="black"/><ellipse cx="16" cy="20.6" rx="1" ry="0.75" fill="black"/></mask></defs>
            <rect width="32" height="32" rx="7" fill="url(#bg)"/>
            <path d="M 16 25.3 C 8.7 25.3 4.9 21.3 4.9 17.2 C 4.9 14 6.3 13.4 8.3 15.4 C 8.1 10.3 6.1 5 7.2 4.4 C 8.9 3.4 11.8 8.2 13.4 12.2 C 14.3 10.7 14.9 10.3 16 10.3 C 17.1 10.3 17.7 10.7 18.6 12.2 C 20.2 8.2 23.1 3.4 24.8 4.4 C 25.9 5 23.9 10.3 23.7 15.4 C 25.7 13.4 27.1 14 27.1 17.2 C 27.1 21.3 23.3 25.3 16 25.3 Z" fill="white" opacity="0.88" mask="url(#m)"/>
            <path d="M 13.9 22.2 Q 16 24.3 18.1 22.2" stroke="white" stroke-width="0.9" stroke-linecap="round" fill="none" opacity="0.95"/>
        </svg>
        <div class="check">
            <svg viewBox="0 0 24 24" fill="none" stroke="#4ade80" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>
        </div>
        <h1>Authorization Complete</h1>
        <p class="subtitle">
            You can close this window and return to {app_name}.
        </p>
        <p class="note">This window will close automatically.</p>
    </div>
    <script>setTimeout(function(){{ window.close(); }}, 2000);</script>
</body>
</html>"##
                        ))
                    },
                ),
            )
            .with_state(pending_map);

        // Spawn IPv6 loopback listener if bound cleanly alongside IPv4.
        let v6_task = v6_listener.map(|v6_listener| {
            let v6_app = app.clone();
            let mut v6_shutdown_rx = shutdown_tx.subscribe();
            debug!(
                "[OAuth] Shared callback server also listening on [::1]:{}",
                port
            );
            tokio::spawn(async move {
                let server = axum::serve(v6_listener, v6_app).with_graceful_shutdown(async move {
                    let _ = v6_shutdown_rx.changed().await;
                    debug!("[OAuth] IPv6 loopback callback server shutting down");
                });
                if let Err(e) = server.await {
                    debug!("[OAuth] IPv6 loopback callback server error: {}", e);
                }
            })
        });

        // Spawn persistent IPv4 loopback server task
        let v4_task = tokio::spawn(async move {
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                let _ = shutdown_rx.changed().await;
                info!("[OAuth] Shared callback server shutting down");
            });

            if let Err(e) = server.await {
                error!("[OAuth] Shared callback server error: {}", e);
            }
        });

        // Store server state
        *server_guard = Some(CallbackServerState {
            port,
            shutdown_tx,
            v4_task,
            v6_task,
        });

        Ok(port)
    }

    /// Register a pending OAuth flow and get a receiver for the callback
    ///
    /// This creates a oneshot channel for this specific flow and registers it
    /// in `pending_by_state` so the shared callback server can route to it.
    fn register_pending_flow(
        &self,
        state: String,
        space_id: Uuid,
        server_id: String,
        server_url: String,
    ) -> tokio::sync::oneshot::Receiver<OAuthCallback> {
        let (tx, rx) = tokio::sync::oneshot::channel();

        let flow = PendingOAuthFlow {
            space_id,
            server_id: server_id.clone(),
            server_url,
            started_at: std::time::Instant::now(),
            callback_tx: tx,
        };

        // Register by state for callback routing
        self.pending_by_state.insert(state.clone(), flow);

        // Track active flow by server
        self.active_by_server.insert((space_id, server_id), state);

        rx
    }

    /// Handle an OAuth callback received via deep link (legacy/fallback)
    ///
    /// This is called by the desktop app when it receives a deep link.
    /// With loopback redirect, this is typically not used, but kept for
    /// potential future custom scheme support.
    ///
    /// Routes the callback to the appropriate pending flow based on the state parameter.
    pub fn handle_callback(&self, callback: OAuthCallback) -> Result<(), String> {
        let state = &callback.state;
        let state_short = state_prefix(state);

        info!("[OAuth] Deep link callback received, state={}", state_short);

        // Look up the pending flow by state
        match self.pending_by_state.remove(state) {
            Some((_, flow)) => {
                info!(
                    "[OAuth] Found pending flow for server={}, forwarding callback",
                    flow.server_id
                );

                // Send callback to the waiting task
                match flow.callback_tx.send(callback) {
                    Ok(_) => {
                        info!(
                            "[OAuth] Callback sent to waiting task for {}",
                            flow.server_id
                        );
                        Ok(())
                    }
                    Err(_) => {
                        warn!("[OAuth] Waiting task already gone for {}", flow.server_id);
                        Err("OAuth flow already completed or timed out".to_string())
                    }
                }
            }
            None => {
                // Check if state exists in oauth_states (callback for completed/cancelled flow)
                if self.oauth_states.contains_key(state) {
                    warn!(
                        "[OAuth] Duplicate callback for state={} - already processed",
                        state_short
                    );
                    Err("OAuth callback already processed".to_string())
                } else {
                    warn!("[OAuth] Unknown state={} - expired or invalid", state_short);
                    Err("Unknown or expired OAuth state".to_string())
                }
            }
        }
    }

    /// Get stored token info (for status checks)
    pub async fn get_stored_token(
        &self,
        credential_repo: &dyn CredentialRepository,
        space_id: Uuid,
        server_id: &str,
    ) -> Option<OAuthTokenInfo> {
        // Load access token row
        let access_cred = match credential_repo
            .get(&space_id, server_id, &CredentialType::AccessToken)
            .await
        {
            Ok(Some(cred)) => cred,
            Ok(None) => return None,
            Err(e) => {
                warn!(
                    "[OAuth] Failed to load access token for {}/{}: {}",
                    space_id, server_id, e
                );
                return None;
            }
        };

        // Load refresh token row (optional)
        let refresh_token = match credential_repo
            .get(&space_id, server_id, &CredentialType::RefreshToken)
            .await
        {
            Ok(Some(cred)) => Some(cred.value),
            _ => None,
        };

        Some(OAuthTokenInfo {
            access_token: access_cred.value,
            refresh_token,
            expires_at: access_cred.expires_at,
            token_type: access_cred
                .token_type
                .unwrap_or_else(|| "Bearer".to_string()),
            scope: access_cred.scope,
        })
    }

    /// Create an AuthorizationManager with our database-backed credential store.
    pub async fn create_auth_manager(
        &self,
        credential_repo: Arc<dyn CredentialRepository>,
        backend_oauth_repo: Arc<dyn OutboundOAuthRepository>,
        space_id: Uuid,
        server_id: &str,
        server_url: &str,
    ) -> Result<AuthorizationManager> {
        let mut manager = AuthorizationManager::new(server_url)
            .await
            .context("Failed to create authorization manager")?;

        // Attach our database-backed credential store
        let store = DatabaseCredentialStore::new(
            space_id,
            server_id,
            server_url,
            credential_repo,
            backend_oauth_repo.clone(),
        );
        manager.set_credential_store(store);

        let registration = match backend_oauth_repo.get(&space_id, server_id).await {
            Ok(reg) => reg,
            Err(e) => {
                if backend_oauth_repo
                    .get_summary(&space_id, server_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|s| s.user_configured)
                {
                    return Err(anyhow::anyhow!(
                        "Stored pre-registered OAuth client secret could not be decrypted ({}). \
                         Re-enter or clear OAuth Client credentials for this server to reconnect.",
                        e
                    ));
                }
                warn!("[OAuth] Failed to load client registration: {}", e);
                None
            }
        };

        if let Some(ref reg) = registration {
            if reg.user_configured {
                if !oauth_utils::is_acceptable_oauth_endpoint(server_url) {
                    return Err(anyhow::anyhow!(
                        "Refusing to use pre-registered OAuth client credentials over an insecure \
                         server URL ({}). Server URL must use https:// (or http:// on localhost).",
                        mcpmux_core::log_redact::url_for_log(server_url)
                    ));
                }
                if !oauth_utils::registration_matches_server_origin(reg, server_url) {
                    return Err(anyhow::anyhow!(
                        "Server URL origin changed since pre-registered OAuth client credentials \
                         were saved. Re-save or clear OAuth Client credentials for this server \
                         before reconnecting."
                    ));
                }
            }
        }

        // Pin checked metadata, as the connect path does. Without it rmcp
        // re-discovers on refresh and would send the stored refresh token (and
        // client secret) to whatever token endpoint the server's metadata names
        // at that moment, unchecked. With nothing safe to pin, don't load the
        // stored credentials at all: the caller then asks for a sign-in.
        let pin =
            oauth_utils::pin_checked_metadata(&mut manager, registration.as_ref(), server_url)
                .await;
        let Some(pinned_metadata) = pin.metadata() else {
            return Ok(manager);
        };

        // Try to initialize from stored credentials, client secret included
        if oauth_utils::initialize_from_store(
            &mut manager,
            registration.as_ref(),
            Some(pinned_metadata),
        )
        .await
        .unwrap_or(false)
        {
            debug!(
                "[OAuth] Initialized from stored credentials for {}/{}",
                space_id, server_id
            );
        }

        Ok(manager)
    }

    /// Get access token for a server, with automatic refresh if needed.
    pub async fn get_access_token(
        &self,
        credential_repo: Arc<dyn CredentialRepository>,
        backend_oauth_repo: Arc<dyn OutboundOAuthRepository>,
        space_id: Uuid,
        server_id: &str,
        server_url: &str,
    ) -> Result<String> {
        let manager = self
            .create_auth_manager(
                credential_repo,
                backend_oauth_repo,
                space_id,
                server_id,
                server_url,
            )
            .await?;

        manager
            .get_access_token()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get access token: {}", e))
    }

    /// Start OAuth flow for a server using SDK's OAuthState
    pub async fn start_oauth_flow(
        &self,
        credential_repo: Arc<dyn CredentialRepository>,
        backend_oauth_repo: Arc<dyn OutboundOAuthRepository>,
        space_id: Uuid,
        server_id: &str,
        server_url: &str,
    ) -> Result<OAuthInitResult> {
        let space_id_str = space_id.to_string();
        info!(
            "[OAuth] start_oauth_flow called for {}/{}",
            space_id, server_id
        );

        let safe_server_url = mcpmux_core::log_redact::url_for_log(server_url);
        self.log(
            &space_id_str,
            server_id,
            LogLevel::Info,
            format!("Starting OAuth flow for server: {}", safe_server_url),
            Some(serde_json::json!({"server_url": safe_server_url})),
        )
        .await;

        if self.is_pending(space_id, server_id) {
            warn!(
                "[OAuth] Flow already pending for {}/{}; rejecting new request",
                space_id, server_id
            );
            return Err(anyhow::anyhow!(
                "OAuth flow already in progress for {}/{}",
                space_id,
                server_id
            ));
        }

        info!(
            "[OAuth] No pending flow for {}/{}; proceeding",
            space_id, server_id
        );

        // Taken before the registration is read: any cancel from here on (a
        // Set/Clear of the client, disconnect, disable) supersedes this sign-in.
        let ticket = self.registration_guards.ticket(space_id, server_id);

        // Check for existing valid/refreshable credentials
        if let Some(token_info) = self
            .get_stored_token(credential_repo.as_ref(), space_id, server_id)
            .await
        {
            if !token_info.is_expired() || token_info.can_refresh() {
                // Try to get access token (triggers refresh if needed)
                match self
                    .get_access_token(
                        credential_repo.clone(),
                        backend_oauth_repo.clone(),
                        space_id,
                        server_id,
                        server_url,
                    )
                    .await
                {
                    Ok(_) => {
                        info!("[OAuth] Valid token exists for {}/{}", space_id, server_id);
                        return Ok(OAuthInitResult::AlreadyAuthorized);
                    }
                    Err(e) => {
                        debug!("[OAuth] Token check failed ({}), starting fresh flow", e);
                    }
                }
            }
        }

        info!("[OAuth] Starting OAuth flow for {}/{}", space_id, server_id);

        // Check for existing client registration (user-configured pre-registered
        // client or previous DCR) BEFORE starting callback server or network
        // discovery so undecryptable or cross-origin user-configured rows fail
        // fast without leaking secrets or falling back to DCR/CIMD.
        let existing_registration = match backend_oauth_repo.get(&space_id, server_id).await {
            Ok(reg) => reg,
            Err(e) => {
                // Without knowing whether the row is user-configured, a new DCR
                // client could overwrite the user's pre-registered credentials.
                let summary = match backend_oauth_repo.get_summary(&space_id, server_id).await {
                    Ok(summary) => summary,
                    Err(summary_err) => {
                        let msg = format!(
                            "Can't read the stored OAuth client registration ({}; {}). \
                             Not registering a new client in its place; retry, or clear \
                             OAuth Client credentials for this server.",
                            e, summary_err
                        );
                        warn!("[OAuth] {} ({}/{})", msg, space_id, server_id);
                        self.log(&space_id_str, server_id, LogLevel::Error, msg.clone(), None)
                            .await;
                        return Err(anyhow::anyhow!("{}", msg));
                    }
                };
                let is_user_configured_row = summary.is_some_and(|s| s.user_configured);
                if is_user_configured_row {
                    let msg = format!(
                        "Stored pre-registered OAuth client secret could not be decrypted ({}). \
                         Re-enter or clear OAuth Client credentials for this server to reconnect.",
                        e
                    );
                    warn!("[OAuth] {} ({}/{})", msg, space_id, server_id);
                    self.log(&space_id_str, server_id, LogLevel::Error, msg.clone(), None)
                        .await;
                    return Err(anyhow::anyhow!("{}", msg));
                }
                warn!(
                    "[OAuth] Can't read the client registration for {}/{}, \
                     registering a new client: {}",
                    space_id, server_id, e
                );
                None
            }
        };

        let is_user_configured = existing_registration
            .as_ref()
            .is_some_and(|reg| reg.user_configured);

        if is_user_configured {
            let reg = existing_registration.as_ref().unwrap();
            if !oauth_utils::is_acceptable_oauth_endpoint(server_url) {
                let msg = format!(
                    "Refusing to send pre-registered OAuth client credentials over an insecure \
                     server URL ({}). Server URL must use https:// (or http:// on localhost).",
                    safe_server_url
                );
                warn!("[OAuth] {} ({}/{})", msg, space_id, server_id);
                self.log(&space_id_str, server_id, LogLevel::Error, msg.clone(), None)
                    .await;
                return Err(anyhow::anyhow!("{}", msg));
            }
            if !oauth_utils::registration_matches_server_origin(reg, server_url) {
                let saved_origin = oauth_utils::extract_origin(&reg.server_url)
                    .unwrap_or_else(|| "<unknown>".to_string());
                let current_origin = oauth_utils::extract_origin(server_url)
                    .unwrap_or_else(|| "<unknown>".to_string());
                let msg = format!(
                    "Server URL origin changed since pre-registered OAuth client credentials \
                     were saved (saved: {}, current: {}). Re-save or clear OAuth Client \
                     credentials for this server before reconnecting.",
                    saved_origin, current_origin
                );
                warn!("[OAuth] {} ({}/{})", msg, space_id, server_id);
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Error,
                    msg.clone(),
                    Some(serde_json::json!({
                        "saved_origin": saved_origin,
                        "current_origin": current_origin,
                    })),
                )
                .await;
                return Err(anyhow::anyhow!("{}", msg));
            }
        }

        // Ensure shared callback server is running (RFC 8252 Section 7.3)
        // This server is shared across all concurrent OAuth flows
        let callback_port = match self.ensure_callback_server().await {
            Ok(port) => port,
            Err(e) => {
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Error,
                    format!("Failed to start callback server: {}", e),
                    Some(serde_json::json!({"error": e.to_string()})),
                )
                .await;
                return Err(e);
            }
        };

        // Use loopback redirect URI with the shared port. Pre-registered clients
        // honor their configured loopback host (`localhost` by default, required
        // by providers like HubSpot that reject raw IP addresses); CIMD/DCR keep
        // `127.0.0.1` per RFC 8252 Section 7.3 and the published CIMD document.
        let redirect_uri = match existing_registration.as_ref() {
            Some(reg) if reg.user_configured => {
                let uri = Self::get_redirect_uri_for_host(reg.callback_host(), callback_port);
                if reg.redirect_uri.as_deref() != Some(uri.as_str()) {
                    warn!(
                        "[OAuth] Callback port changed for pre-registered client {}/{}: \
                         saved={:?}, active={}; keeping user-configured credentials",
                        space_id, server_id, reg.redirect_uri, uri
                    );
                    self.log(
                        &space_id_str,
                        server_id,
                        LogLevel::Warn,
                        format!(
                            "OAuth callback URL changed from {} to {}; update your OAuth app's \
                             allowed Redirect URL if authorization reports redirect_uri_mismatch",
                            reg.redirect_uri.as_deref().unwrap_or("<unset>"),
                            uri
                        ),
                        Some(serde_json::json!({
                            "saved_redirect_uri": reg.redirect_uri,
                            "active_redirect_uri": uri,
                        })),
                    )
                    .await;
                }
                uri
            }
            _ => Self::get_redirect_uri_with_port(callback_port),
        };

        info!(
            "[OAuth] Using shared callback server on port {}, redirect_uri={}",
            callback_port, redirect_uri
        );

        // Create OAuthState using the SDK (this performs metadata discovery/handshake)
        self.log(
            &space_id_str,
            server_id,
            LogLevel::Info,
            "Discovering OAuth metadata (RFC 8414 handshake)".to_string(),
            Some(serde_json::json!({"server_url": safe_server_url})),
        )
        .await;

        let oauth_state_result = OAuthState::new(server_url, None).await;
        let mut oauth_state = match oauth_state_result {
            Ok(state) => state,
            Err(e) => {
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Error,
                    format!("OAuth metadata discovery failed: {}", e),
                    Some(serde_json::json!({"error": e.to_string()})),
                )
                .await;
                return Err(anyhow::anyhow!("Failed to create OAuth state: {}", e));
            }
        };

        self.log(
            &space_id_str,
            server_id,
            LogLevel::Info,
            "OAuth metadata discovery completed successfully".to_string(),
            None,
        )
        .await;

        // Set our credential store on the manager
        if let OAuthState::Unauthorized(ref mut manager) = oauth_state {
            let store = DatabaseCredentialStore::new(
                space_id,
                server_id,
                server_url,
                credential_repo.clone(),
                backend_oauth_repo.clone(),
            )
            .with_flow_ticket(ticket.clone());
            manager.set_credential_store(store);
        }

        // Use app name + space name for DCR to help users identify registrations
        // e.g., "McpMux (Work)" vs "McpMux (Personal)"
        let client_name = self.get_client_name_for_space(space_id).await;

        // Check if we can reuse existing DCR: redirect_uri must match, and a client
        // secret must not expire before the code exchange, at most `timeout` away.
        // User-configured (pre-registered) clients ALWAYS bypass CIMD/DCR and are
        // never silently replaced on port changes or expiry.
        let exchange_deadline =
            chrono::Utc::now() + chrono::Duration::from_std(self.timeout).unwrap_or_default();
        let secret_expired = existing_registration
            .as_ref()
            .is_some_and(|reg| reg.client_secret_expired_by(exchange_deadline));
        let can_reuse_dcr = !is_user_configured
            && !secret_expired
            && existing_registration
                .as_ref()
                .is_some_and(|reg| reg.matches_redirect_uri(&redirect_uri));

        // The client from our own DCR, with its secret if the server issued one. rmcp
        // keeps the secret only in memory, so it's saved with the registration.
        let mut registered_client: Option<RegisteredClient> = None;
        // The client_id this sign-in uses, so a failed exchange drops only that client
        let flow_client_id: String;

        if is_user_configured || can_reuse_dcr {
            // REUSE PRE-REGISTERED OR EXISTING DCR CLIENT (skipping CIMD/DCR)
            let reg = existing_registration.as_ref().unwrap();
            flow_client_id = reg.client_id.clone();
            if is_user_configured {
                info!(
                    "[OAuth] Using pre-registered client_id={} for {}/{} (skipping CIMD/DCR)",
                    reg.client_id, space_id, server_id
                );
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Info,
                    format!("Using pre-registered OAuth client_id: {}", reg.client_id),
                    Some(serde_json::json!({
                        "client_id": reg.client_id,
                        "redirect_uri": redirect_uri,
                        "action": "pre_registered"
                    })),
                )
                .await;
            } else {
                info!(
                    "[OAuth] Reusing existing client_id={} for {}/{} (redirect_uri matches)",
                    reg.client_id, space_id, server_id
                );
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Info,
                    format!("Reusing existing DCR client_id: {}", reg.client_id),
                    Some(serde_json::json!({
                        "client_id": reg.client_id,
                        "redirect_uri": redirect_uri,
                        "action": "reuse_dcr"
                    })),
                )
                .await;
            }

            if let OAuthState::Unauthorized(ref mut manager) = oauth_state {
                // Discover metadata and configure the existing client
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Info,
                    "Configuring existing client with OAuth server".to_string(),
                    Some(serde_json::json!({"client_id": reg.client_id})),
                )
                .await;

                // First discover OAuth metadata to get endpoints, auth methods, and supported scopes
                let discovered_metadata = match self
                    .ensure_metadata_with_origin_fallback(
                        manager,
                        server_url,
                        &space_id_str,
                        server_id,
                    )
                    .await
                {
                    Ok(metadata) => metadata,
                    Err(e) => {
                        self.log(
                            &space_id_str,
                            server_id,
                            LogLevel::Error,
                            format!("Failed to discover OAuth metadata: {}", e),
                            Some(serde_json::json!({"error": e.to_string()})),
                        )
                        .await;
                        return Err(anyhow::anyhow!("Failed to discover metadata: {}", e));
                    }
                };

                if !Self::supports_authorization_code(&discovered_metadata) {
                    let msg = "the authorization server doesn't support the authorization \
                               code flow (response_types_supported lacks \"code\")";
                    self.log(
                        &space_id_str,
                        server_id,
                        LogLevel::Error,
                        msg.to_string(),
                        None,
                    )
                    .await;
                    return Err(anyhow::anyhow!("OAuth flow failed: {}", msg));
                }

                // Cache discovered metadata on user-configured registrations before the
                // code exchange so reconnects and token refreshes after restart pin it
                // without re-discovering. Preserve user_configured and client_secret,
                // and the redirect URI the user registered: it changes only once a
                // sign-in with the active one succeeds, so the port-change warning
                // above repeats until then.
                if is_user_configured {
                    // The user may have saved or cleared the client during
                    // discovery; then `reg` is stale and must not be written back.
                    let _write = match ticket.lock_for_write().await {
                        Ok(write) => write,
                        Err(e) => return Err(self.superseded(&space_id_str, server_id, e).await),
                    };
                    // Re-read under the lock: a save of the same client that kept
                    // this sign-in (e.g. another redirect host) must not be undone
                    // by the copy read before discovery. When the current client
                    // can't be read, or is another one, nothing is cached: the
                    // cache only spares a later discovery.
                    match backend_oauth_repo.get(&space_id, server_id).await {
                        Ok(Some(mut current))
                            if current.user_configured && current.client_id == reg.client_id =>
                        {
                            current.server_url = server_url.to_string();
                            current.metadata = Some(discovered_metadata.clone());
                            current.updated_at = chrono::Utc::now();
                            if let Err(e) = self
                                .save_registration(backend_oauth_repo.as_ref(), &current)
                                .await
                            {
                                warn!(
                                    "[OAuth] Failed to cache metadata on pre-registered client \
                                     {}/{}: {}",
                                    space_id, server_id, e
                                );
                            }
                        }
                        Ok(_) => debug!(
                            "[OAuth] Client of {}/{} changed during discovery; metadata not cached",
                            space_id, server_id
                        ),
                        Err(e) => warn!(
                            "[OAuth] Could not re-read the client of {}/{} ({}); metadata not cached",
                            space_id, server_id, e
                        ),
                    }
                }

                // A pre-registered app's own scopes when the user set them, since
                // the app may allow fewer than the server advertises; otherwise
                // the scopes from discovered metadata
                let scopes = match reg.scope_override() {
                    Some(scopes) => {
                        info!("[OAuth] Using the client's configured scopes: {:?}", scopes);
                        scopes
                    }
                    None => Self::get_scopes_from_metadata(&discovered_metadata),
                };

                // Configure the existing registration, with its client secret if set,
                // and start the session without registering again
                let taken_manager = std::mem::replace(
                    manager,
                    AuthorizationManager::new(server_url)
                        .await
                        .map_err(|e| anyhow::anyhow!("Failed: {}", e))?,
                );
                let session = match Self::session_for_client(
                    taken_manager,
                    &discovered_metadata,
                    &RegisteredClient::from(reg),
                    &redirect_uri,
                    &scopes,
                )
                .await
                {
                    Ok(session) => session,
                    Err(e) => {
                        self.log(
                            &space_id_str,
                            server_id,
                            LogLevel::Error,
                            format!("Failed to configure existing client: {}", e),
                            Some(serde_json::json!({"error": e.to_string()})),
                        )
                        .await;
                        return Err(anyhow::anyhow!("Failed to configure client: {}", e));
                    }
                };

                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Info,
                    "Client configuration completed".to_string(),
                    None,
                )
                .await;

                oauth_state = OAuthState::Session(session);
            }
        } else {
            // Need fresh DCR - no existing registration, port changed, or secret expired
            if let Some(ref reg) = existing_registration {
                if secret_expired {
                    warn!(
                        "[OAuth] Client secret of client_id={} expired - \
                         deleting old DCR and re-registering",
                        reg.client_id
                    );
                } else {
                    warn!(
                        "[OAuth] Port changed! Old redirect_uri={:?}, new={} - \
                         deleting old DCR and re-registering",
                        reg.redirect_uri, redirect_uri
                    );
                }
                // Delete the old registration since it can't be reused, unless the
                // user replaced or cleared it since this sign-in read it
                let _write = match ticket.lock_for_write().await {
                    Ok(write) => write,
                    Err(e) => return Err(self.superseded(&space_id_str, server_id, e).await),
                };
                if let Err(e) = backend_oauth_repo.delete(&space_id, server_id).await {
                    warn!("[OAuth] Failed to delete old DCR: {}", e);
                }
            } else {
                info!(
                    "[OAuth] No existing client_id for {}/{} - doing fresh DCR",
                    space_id, server_id
                );
            }

            let manager = match std::mem::replace(
                &mut oauth_state,
                OAuthState::Unauthorized(AuthorizationManager::new(server_url).await?),
            ) {
                OAuthState::Unauthorized(manager) => manager,
                _ => {
                    return Err(anyhow::anyhow!(
                        "OAuth state is not Unauthorized; cannot start authorization"
                    ));
                }
            };

            let mut manager = manager;
            let metadata_for_storage = match self
                .ensure_metadata_with_origin_fallback(
                    &mut manager,
                    server_url,
                    &space_id_str,
                    server_id,
                )
                .await
            {
                Ok(metadata) => Some(metadata),
                Err(e) => {
                    self.log(
                        &space_id_str,
                        server_id,
                        LogLevel::Error,
                        format!("Failed to discover OAuth metadata: {}", e),
                        Some(serde_json::json!({"error": e.to_string()})),
                    )
                    .await;
                    return Err(anyhow::anyhow!("Failed to discover metadata: {}", e));
                }
            };

            // Get scopes from discovered metadata (or use empty if not available)
            let scopes = metadata_for_storage
                .as_ref()
                .map(Self::get_scopes_from_metadata)
                .unwrap_or_default();

            // Prefer a Client ID Metadata Document over DCR when the authorization server
            // supports it: the server verifies our identity by fetching the HTTPS document,
            // so exact-client servers that disable open DCR can still authorize McpMux.
            // rmcp makes the same choice from the metadata set on the manager above.
            let client_metadata_url = branding::outbound_oauth_client_metadata_url();
            let uses_cimd = metadata_for_storage
                .as_ref()
                .is_some_and(Self::supports_client_id_metadata_document);

            if uses_cimd {
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Info,
                    "Using Client ID Metadata Document (CIMD) as client_id".to_string(),
                    Some(serde_json::json!({
                        "client_id": client_metadata_url,
                        "redirect_uri": redirect_uri,
                        "action": "cimd"
                    })),
                )
                .await;
            } else {
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Info,
                    "Starting Dynamic Client Registration (DCR)".to_string(),
                    Some(serde_json::json!({
                        "redirect_uri": redirect_uri,
                        "client_name": client_name,
                        "action": "new_dcr"
                    })),
                )
                .await;
            }

            let session_result = if uses_cimd {
                AuthorizationSession::new(
                    manager,
                    AuthorizationRequest::new(&redirect_uri)
                        .with_scopes(&scopes)
                        .with_client_name(&client_name)
                        .with_client_metadata_url(&client_metadata_url),
                )
                .await
                .map_err(|(_, e)| e)
            } else {
                // Register ourselves rather than via rmcp, so the request carries
                // McpMux's logo_uri/client_uri and we learn the client secret
                let registration_endpoint = metadata_for_storage
                    .as_ref()
                    .and_then(|m| m.registration_endpoint.clone());
                match (metadata_for_storage.as_ref(), registration_endpoint) {
                    (_, None) | (None, _) => Err(AuthError::RegistrationFailed(format!(
                        "Dynamic client registration not supported [{}]",
                        oauth_registration::DCR_NOT_SUPPORTED_CODE
                    ))),
                    // Checked before registering, as rmcp's registration did: the
                    // session would fail afterwards and leave an unused client behind
                    (Some(metadata), Some(_)) if !Self::supports_authorization_code(metadata) => {
                        Err(AuthError::RegistrationFailed(
                            "the authorization server doesn't support the authorization \
                             code flow (response_types_supported lacks \"code\")"
                                .to_string(),
                        ))
                    }
                    (Some(metadata), Some(endpoint)) => {
                        match oauth_registration::register_client(
                            &endpoint,
                            &client_name,
                            &redirect_uri,
                            &scopes,
                        )
                        .await
                        {
                            Ok(client) => {
                                let session = Self::session_for_client(
                                    manager,
                                    metadata,
                                    &client,
                                    &redirect_uri,
                                    &scopes,
                                )
                                .await;
                                registered_client = Some(client);
                                session
                            }
                            Err(e) => Err(e),
                        }
                    }
                }
            };

            match session_result {
                Ok(session) => {
                    // Save the new client now, before its code exchange. When the
                    // tokens arrive, rmcp's credential store saves a bare registration
                    // (no secret, no metadata) for a client_id it doesn't know yet; a
                    // connection made before the full one replaced it would refresh
                    // without the secret. Saved first, the full registration is already
                    // there and isn't overwritten. A sign-in that's abandoned or fails
                    // also leaves its client for the next attempt to reuse, instead of
                    // registering another.
                    // The client_id comes from our DCR, or is the CIMD URL, which rmcp
                    // uses as is. It's not read back from the session: that loads the
                    // stored tokens, which may be stale and unreadable (e.g. after a
                    // master key reset), and the save would be skipped.
                    let client_id = match &registered_client {
                        Some(client) => client.client_id.clone(),
                        None => client_metadata_url.clone(),
                    };
                    let registration = Self::new_registration(
                        space_id,
                        server_id,
                        server_url,
                        &client_id,
                        &redirect_uri,
                        metadata_for_storage.as_ref(),
                        registered_client.as_ref(),
                    );
                    let _write = match ticket.lock_for_write().await {
                        Ok(write) => write,
                        Err(e) => return Err(self.superseded(&space_id_str, server_id, e).await),
                    };
                    let saved = self
                        .save_registration(backend_oauth_repo.as_ref(), &registration)
                        .await;
                    drop(_write);
                    // Without the saved registration, the tokens would be stored with a
                    // bare one and every refresh would go out without the secret. A
                    // public client loses nothing but its metadata, so it carries on.
                    if let (Err(e), Some(_)) = (saved, registration.client_secret.as_ref()) {
                        return Err(anyhow::anyhow!(
                            "Failed to save the new client registration: {}",
                            e
                        ));
                    }
                    flow_client_id = client_id;
                    oauth_state = OAuthState::Session(session);
                    let message = if uses_cimd {
                        "Client configured with Client ID Metadata Document (CIMD)"
                    } else {
                        "Dynamic Client Registration (DCR) completed successfully"
                    };
                    self.log(
                        &space_id_str,
                        server_id,
                        LogLevel::Info,
                        message.to_string(),
                        None,
                    )
                    .await;
                }
                Err(AuthError::NoAuthorizationSupport) => {
                    self.log(
                        &space_id_str,
                        server_id,
                        LogLevel::Warn,
                        "OAuth not supported: Server doesn't support OAuth discovery".to_string(),
                        None,
                    )
                    .await;
                    return Ok(OAuthInitResult::NotSupported(
                        "Server doesn't support OAuth discovery".to_string(),
                    ));
                }
                Err(AuthError::RegistrationFailed(msg)) => {
                    self.log(
                        &space_id_str,
                        server_id,
                        LogLevel::Error,
                        format!("Client registration failed: {}", msg),
                        Some(serde_json::json!({"error": msg})),
                    )
                    .await;
                    return Err(anyhow::anyhow!("Client registration failed: {}", msg));
                }
                Err(e) => {
                    self.log(
                        &space_id_str,
                        server_id,
                        LogLevel::Error,
                        format!("OAuth flow failed: {}", e),
                        Some(serde_json::json!({"error": e.to_string()})),
                    )
                    .await;
                    return Err(anyhow::anyhow!("OAuth flow failed: {}", e));
                }
            }
        }

        // Get authorization URL
        let auth_url_result = oauth_state.get_authorization_url().await;
        let auth_url = match auth_url_result {
            Ok(url) => url,
            Err(e) => {
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Error,
                    format!("Failed to get authorization URL: {}", e),
                    Some(serde_json::json!({"error": e.to_string()})),
                )
                .await;
                return Err(anyhow::anyhow!("Failed to get auth URL: {}", e));
            }
        };

        // Extract state parameter from auth_url
        let state = match Self::extract_state_from_url(&auth_url) {
            Some(s) => s,
            None => {
                self.log(
                    &space_id_str,
                    server_id,
                    LogLevel::Error,
                    "Failed to extract state parameter from auth URL".to_string(),
                    None,
                )
                .await;
                return Err(anyhow::anyhow!("Failed to extract state from auth URL"));
            }
        };

        info!(
            "[OAuth] Auth URL ready, state={}: {}",
            state_prefix(&state),
            mcpmux_core::log_redact::url_for_log(&auth_url)
        );

        self.log(
            &space_id_str,
            server_id,
            LogLevel::Info,
            format!(
                "Authorization URL ready - browser should open (loopback callback: {})",
                redirect_uri
            ),
            Some(serde_json::json!({
                "auth_url": mcpmux_core::log_redact::url_for_log(&auth_url),
                "redirect_uri": redirect_uri,
                "callback_port": callback_port,
                "state": state_prefix(&state)
            })),
        )
        .await;

        // Register this flow for callback routing (shared server routes by state parameter)
        if let Err(e) = ticket.check() {
            return Err(self.superseded(&space_id_str, server_id, e).await);
        }
        let callback_rx = self.register_pending_flow(
            state.clone(),
            space_id,
            server_id.to_string(),
            server_url.to_string(),
        );

        // Store OAuth state for token exchange (keyed by state)
        self.oauth_states
            .insert(state.clone(), Arc::new(Mutex::new(oauth_state)));

        // A cancel bumps the generation before it removes the pending flow, so
        // one that ran between the check above and the insert is seen here.
        if let Err(e) = ticket.check() {
            self.pending_by_state.remove(&state);
            self.oauth_states.remove(&state);
            self.active_by_server
                .remove_if(&(space_id, server_id.to_string()), |_, v| v == &state);
            return Err(self.superseded(&space_id_str, server_id, e).await);
        }

        // Spawn callback handler task (callback_rx will receive from shared server)
        let server_id_clone = server_id.to_string();
        let state_clone = state.clone();
        let completed = self.completed_flows.clone();
        let oauth_states = self.oauth_states.clone();
        let active_by_server = self.active_by_server.clone();
        let pending_by_state = self.pending_by_state.clone();
        let space_id_for_cleanup = space_id;
        let server_id_for_cleanup = server_id.to_string();
        let timeout = self.timeout;
        let completion_tx = self.completion_tx.clone();
        let backend_oauth_repo_clone = backend_oauth_repo.clone();
        let flow_client_id_clone = flow_client_id.clone();
        let flow_ticket = ticket;
        // A pre-registered app's new redirect URI, recorded once the provider
        // accepts it in a successful exchange
        let accepted_redirect_uri = existing_registration
            .as_ref()
            .filter(|reg| {
                reg.user_configured && reg.redirect_uri.as_deref() != Some(redirect_uri.as_str())
            })
            .map(|_| redirect_uri.clone());

        // Clone log manager for the spawned task
        let log_manager_clone = self.log_manager.clone();
        let space_id_str_clone = space_id_str.clone();
        let credential_repo_clone = credential_repo.clone();

        tokio::spawn(async move {
            info!(
                "[OAuth] Waiting for callback for {} (timeout={}s)",
                server_id_clone,
                timeout.as_secs()
            );

            // Log waiting state
            if let Some(log_manager) = &log_manager_clone {
                let log = ServerLog::new(
                    LogLevel::Info,
                    LogSource::OAuth,
                    format!(
                        "Waiting for OAuth callback (timeout: {}s)",
                        timeout.as_secs()
                    ),
                );
                let _ = log_manager
                    .append(&space_id_str_clone, &server_id_clone, log)
                    .await;
            }

            let result = tokio::time::timeout(timeout, callback_rx).await;

            match result {
                Ok(Ok(callback)) => {
                    // Check for OAuth error first
                    if let Some(ref error) = callback.error {
                        let error_msg = callback
                            .error_description
                            .as_ref()
                            .map(|d| format!("{}: {}", error, d))
                            .unwrap_or_else(|| error.clone());

                        error!(
                            "[OAuth] Authorization failed for {}: {}",
                            server_id_clone, error_msg
                        );

                        if let Some(log_manager) = &log_manager_clone {
                            let log = ServerLog::new(
                                LogLevel::Error,
                                LogSource::OAuth,
                                format!("Authorization denied: {}", error_msg),
                            )
                            .with_metadata(serde_json::json!({
                                "error": error,
                                "error_description": callback.error_description,
                            }));
                            let _ = log_manager
                                .append(&space_id_str_clone, &server_id_clone, log)
                                .await;
                        }

                        let _ = completion_tx.send(OAuthCompleteEvent {
                            space_id,
                            server_id: server_id_clone.clone(),
                            success: false,
                            error: Some(error_msg),
                            flow_state: state_clone.clone(),
                            ticket: Some(flow_ticket.clone()),
                            cancelled: false,
                        });
                        oauth_states.remove(&state_clone);
                        active_by_server
                            .remove_if(&(space_id_for_cleanup, server_id_for_cleanup), |_, v| {
                                v == &state_clone
                            });
                        return;
                    }

                    // Check for authorization code
                    let code = match &callback.code {
                        Some(c) => c.clone(),
                        None => {
                            error!("[OAuth] Missing authorization code for {}", server_id_clone);

                            if let Some(log_manager) = &log_manager_clone {
                                let log = ServerLog::new(
                                    LogLevel::Error,
                                    LogSource::OAuth,
                                    "Missing authorization code in callback".to_string(),
                                );
                                let _ = log_manager
                                    .append(&space_id_str_clone, &server_id_clone, log)
                                    .await;
                            }

                            let _ = completion_tx.send(OAuthCompleteEvent {
                                space_id,
                                server_id: server_id_clone.clone(),
                                success: false,
                                error: Some("Missing authorization code".to_string()),
                                flow_state: state_clone.clone(),
                                ticket: Some(flow_ticket.clone()),
                                cancelled: false,
                            });
                            oauth_states.remove(&state_clone);
                            active_by_server.remove_if(
                                &(space_id_for_cleanup, server_id_for_cleanup),
                                |_, v| v == &state_clone,
                            );
                            return;
                        }
                    };

                    info!(
                        "[OAuth] Callback received for {} with code length {}",
                        server_id_clone,
                        code.len()
                    );

                    // Log callback received
                    if let Some(log_manager) = &log_manager_clone {
                        let log = ServerLog::new(
                            LogLevel::Info,
                            LogSource::OAuth,
                            "OAuth callback received from browser".to_string(),
                        )
                        .with_metadata(serde_json::json!({
                            "code_length": code.len(),
                            "state": state_prefix(&callback.state),
                            "has_error": callback.error.is_some(),
                        }));
                        let _ = log_manager
                            .append(&space_id_str_clone, &server_id_clone, log)
                            .await;
                    }

                    // Get the OAuth state (keyed by state)
                    let oauth_state_arc = match oauth_states.get(&state_clone) {
                        Some(state) => state.clone(),
                        None => {
                            error!("[OAuth] No OAuth state found for {}", server_id_clone);
                            let _ = completion_tx.send(OAuthCompleteEvent {
                                space_id,
                                server_id: server_id_clone.clone(),
                                success: false,
                                error: Some("OAuth state not found".to_string()),
                                flow_state: state_clone.clone(),
                                ticket: Some(flow_ticket.clone()),
                                cancelled: false,
                            });
                            active_by_server.remove_if(
                                &(space_id_for_cleanup, server_id_for_cleanup),
                                |_, v| v == &state_clone,
                            );
                            return;
                        }
                    };

                    // Handle callback using SDK (token exchange)
                    let mut oauth_state = oauth_state_arc.lock().await;

                    // Log token exchange start
                    if let Some(log_manager) = &log_manager_clone {
                        let log = ServerLog::new(
                            LogLevel::Info,
                            LogSource::OAuth,
                            "Exchanging authorization code for tokens".to_string(),
                        );
                        let _ = log_manager
                            .append(&space_id_str_clone, &server_id_clone, log)
                            .await;
                    }

                    if let Err(e) = oauth_state
                        .handle_callback_with_issuer(
                            &code,
                            &callback.state,
                            callback.iss.as_deref(),
                        )
                        .await
                    {
                        error!(
                            "[OAuth] Callback handling failed for {}: {}",
                            server_id_clone, e
                        );

                        if let Some(log_manager) = &log_manager_clone {
                            let log = ServerLog::new(
                                LogLevel::Error,
                                LogSource::OAuth,
                                format!("Token exchange failed: {}", e),
                            )
                            .with_metadata(serde_json::json!({"error": e.to_string()}));
                            let _ = log_manager
                                .append(&space_id_str_clone, &server_id_clone, log)
                                .await;
                        }

                        // The server rejecting the client (e.g. a confidential client
                        // saved before McpMux stored client secrets) fails every
                        // exchange the same way. Drop the registration, and the tokens
                        // issued to it, so the next attempt registers a fresh client.
                        // Any other failure says nothing about the registration.
                        // Cancelled (or its client changed) during the exchange: the
                        // canceller has set the server's state, so report a cancel,
                        // not a failure that would overwrite it. Read before dropping
                        // a rejected client below supersedes this sign-in itself.
                        let superseded = !flow_ticket.is_current();
                        if Self::is_invalid_client(&e) {
                            // A superseded sign-in leaves whatever is stored now alone.
                            let dropped = match flow_ticket.lock_for_write().await {
                                // A connection still using the rejected client can't
                                // store it back: only a sign-in creates a registration.
                                Ok(_write) => {
                                    Self::drop_rejected_client(
                                        backend_oauth_repo_clone.as_ref(),
                                        credential_repo_clone.as_ref(),
                                        space_id,
                                        &server_id_clone,
                                        &flow_client_id_clone,
                                    )
                                    .await
                                }
                                Err(_) => Ok(RejectedClientOutcome::KeptDifferentClient),
                            };
                            match dropped {
                                Ok(RejectedClientOutcome::KeptDifferentClient) => info!(
                                    "[OAuth] Client rejected for {}/{}, but the stored \
                                     registration is another client now; keeping it",
                                    space_id, server_id_clone
                                ),
                                Ok(RejectedClientOutcome::KeptUserConfigured) => {
                                    warn!(
                                        "[OAuth] Server rejected pre-registered OAuth client for {}/{} \
                                         with invalid_client; keeping user-configured credentials",
                                        space_id, server_id_clone
                                    );
                                    if let Some(log_manager) = &log_manager_clone {
                                        let log = ServerLog::new(
                                            LogLevel::Warn,
                                            LogSource::OAuth,
                                            "The server rejected the configured OAuth client credentials \
                                             (invalid_client). Check the Client ID, Client Secret, and \
                                             token auth method in OAuth Client settings."
                                                .to_string(),
                                        );
                                        let _ = log_manager
                                            .append(&space_id_str_clone, &server_id_clone, log)
                                            .await;
                                    }
                                }
                                Ok(RejectedClientOutcome::Dropped) => {
                                    warn!(
                                        "[OAuth] Dropped client registration for {}/{} \
                                         after invalid_client",
                                        space_id, server_id_clone
                                    );
                                    if let Some(log_manager) = &log_manager_clone {
                                        let log = ServerLog::new(
                                            LogLevel::Warn,
                                            LogSource::OAuth,
                                            "The server rejected the saved client; dropped it, \
                                             so the next sign-in registers a new client"
                                                .to_string(),
                                        );
                                        let _ = log_manager
                                            .append(&space_id_str_clone, &server_id_clone, log)
                                            .await;
                                    }
                                }
                                Err(e) => {
                                    warn!("[OAuth] Failed to drop client registration: {}", e)
                                }
                            }
                        }

                        let _ = completion_tx.send(OAuthCompleteEvent {
                            space_id,
                            server_id: server_id_clone.clone(),
                            success: false,
                            error: Some(format!("Token exchange failed: {}", e)),
                            flow_state: state_clone.clone(),
                            ticket: Some(flow_ticket.clone()),
                            cancelled: superseded,
                        });
                    } else {
                        // Recorded under the registration lock and only while the
                        // sign-in is current: a logout, disable or client change
                        // that ran after the tokens were saved gets a cancel, not a
                        // success that would reconnect the server.
                        match flow_ticket.lock_for_write().await {
                            Err(e) => {
                                info!(
                                    "[OAuth] Sign-in for {} stopped after its token exchange: {}",
                                    server_id_clone, e
                                );
                                let _ = completion_tx.send(OAuthCompleteEvent {
                                    space_id,
                                    server_id: server_id_clone.clone(),
                                    success: false,
                                    error: Some(format!("OAuth sign-in stopped: {}", e)),
                                    flow_state: state_clone.clone(),
                                    ticket: Some(flow_ticket.clone()),
                                    cancelled: true,
                                });
                            }
                            Ok(_write) => {
                                if let Some(uri) = &accepted_redirect_uri {
                                    Self::record_accepted_redirect_uri(
                                        backend_oauth_repo_clone.as_ref(),
                                        space_id,
                                        &server_id_clone,
                                        &flow_client_id_clone,
                                        uri,
                                    )
                                    .await;
                                }

                                info!("[OAuth] Token exchange completed for {}", server_id_clone);

                                if let Some(log_manager) = &log_manager_clone {
                                    let log = ServerLog::new(
                                        LogLevel::Info,
                                        LogSource::OAuth,
                                        "Token exchange completed successfully".to_string(),
                                    );
                                    let _ = log_manager
                                        .append(&space_id_str_clone, &server_id_clone, log)
                                        .await;
                                }

                                // Mark as completed
                                completed.insert(
                                    (space_id, server_id_clone.clone()),
                                    std::time::Instant::now(),
                                );

                                // Emit success event
                                info!("[OAuth] Emitting success event for {}", server_id_clone);

                                if let Some(log_manager) = &log_manager_clone {
                                    let log = ServerLog::new(
                                        LogLevel::Info,
                                        LogSource::OAuth,
                                        "OAuth flow completed successfully - ready to connect"
                                            .to_string(),
                                    );
                                    let _ = log_manager
                                        .append(&space_id_str_clone, &server_id_clone, log)
                                        .await;
                                }

                                let _ = completion_tx.send(OAuthCompleteEvent {
                                    space_id,
                                    server_id: server_id_clone.clone(),
                                    success: true,
                                    error: None,
                                    flow_state: state_clone.clone(),
                                    ticket: Some(flow_ticket.clone()),
                                    cancelled: false,
                                });
                            }
                        }
                    }
                }
                Ok(Err(_)) => {
                    // Sender dropped = flow was cancelled
                    info!("[OAuth] Flow cancelled for {}", server_id_clone);

                    if let Some(log_manager) = &log_manager_clone {
                        let log = ServerLog::new(
                            LogLevel::Warn,
                            LogSource::OAuth,
                            "OAuth flow cancelled by user".to_string(),
                        );
                        let _ = log_manager
                            .append(&space_id_str_clone, &server_id_clone, log)
                            .await;
                    }

                    let _ = completion_tx.send(OAuthCompleteEvent {
                        space_id,
                        server_id: server_id_clone.clone(),
                        success: false,
                        error: Some("Flow cancelled".to_string()),
                        flow_state: state_clone.clone(),
                        ticket: Some(flow_ticket.clone()),
                        cancelled: true,
                    });
                }
                Err(_) => {
                    // Timeout
                    error!(
                        "[OAuth] Timeout waiting for callback for {}",
                        server_id_clone
                    );

                    if let Some(log_manager) = &log_manager_clone {
                        let log = ServerLog::new(
                            LogLevel::Error,
                            LogSource::OAuth,
                            format!("OAuth callback timeout after {}s", timeout.as_secs()),
                        )
                        .with_metadata(serde_json::json!({"timeout_seconds": timeout.as_secs()}));
                        let _ = log_manager
                            .append(&space_id_str_clone, &server_id_clone, log)
                            .await;
                    }

                    let _ = completion_tx.send(OAuthCompleteEvent {
                        space_id,
                        server_id: server_id_clone.clone(),
                        success: false,
                        error: Some(format!("Timeout after {}s", timeout.as_secs())),
                        flow_state: state_clone.clone(),
                        ticket: Some(flow_ticket.clone()),
                        cancelled: false,
                    });
                }
            }

            // Cleanup — only remove active_by_server if it still points to this flow
            // so a cancelled flow never deletes a newly started replacement flow.
            oauth_states.remove(&state_clone);
            active_by_server.remove_if(&(space_id_for_cleanup, server_id_for_cleanup), |_, v| {
                v == &state_clone
            });
            // A redirect arriving after a timeout finds no flow (an expired
            // sign-in) instead of a dead one.
            pending_by_state.remove(&state_clone);
            info!("[OAuth] Callback handler completed for {}", server_id_clone);
        });

        Ok(OAuthInitResult::Initiated { auth_url })
    }

    /// Record the redirect URI a pre-registered app just accepted, so the next
    /// sign-in warns only if the callback port changes again. Only a port
    /// change is recorded: when the saved redirect host differs, the user chose
    /// another one while this sign-in ran, and it stays.
    async fn record_accepted_redirect_uri(
        backend_oauth_repo: &dyn OutboundOAuthRepository,
        space_id: Uuid,
        server_id: &str,
        client_id: &str,
        redirect_uri: &str,
    ) {
        match backend_oauth_repo.get(&space_id, server_id).await {
            Ok(Some(mut reg))
                if reg.user_configured
                    && reg.client_id == client_id
                    && reg.redirect_uri.as_deref().is_none_or(|saved| {
                        url::Url::parse(saved)
                            .ok()
                            .map(|u| u.host_str().map(str::to_owned))
                            == url::Url::parse(redirect_uri)
                                .ok()
                                .map(|u| u.host_str().map(str::to_owned))
                    }) =>
            {
                reg.redirect_uri = Some(redirect_uri.to_string());
                reg.updated_at = chrono::Utc::now();
                if let Err(e) = backend_oauth_repo.save(&reg).await {
                    warn!(
                        "[OAuth] Failed to record redirect URI for {}/{}: {}",
                        space_id, server_id, e
                    );
                }
            }
            Ok(_) => {}
            Err(e) => warn!(
                "[OAuth] Failed to read registration of {}/{}: {}",
                space_id, server_id, e
            ),
        }
    }

    /// Log and build the error for a sign-in superseded while it was starting.
    /// The error downcasts to [`FlowSuperseded`] (see [`is_superseded`]).
    async fn superseded(
        &self,
        space_id: &str,
        server_id: &str,
        reason: FlowSuperseded,
    ) -> anyhow::Error {
        let msg = format!("OAuth sign-in stopped: {}", reason);
        info!("[OAuth] {} ({}/{})", msg, space_id, server_id);
        self.log(space_id, server_id, LogLevel::Info, msg.clone(), None)
            .await;
        anyhow::Error::new(reason).context(msg)
    }

    /// Extract state parameter from auth URL
    fn extract_state_from_url(url: &str) -> Option<String> {
        url::Url::parse(url)
            .ok()?
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.to_string())
    }

    /// Get the AuthorizationManager from a completed OAuth flow
    pub async fn get_authorized_manager(
        &self,
        space_id: Uuid,
        server_id: &str,
    ) -> Option<AuthorizationManager> {
        // Lookup state by space+server
        let key = (space_id, server_id.to_string());
        let state_key = self.active_by_server.get(&key).map(|r| r.value().clone())?;

        if let Some((_, state_arc)) = self.oauth_states.remove(&state_key) {
            let state = Arc::try_unwrap(state_arc).ok()?.into_inner();
            state.into_authorization_manager()
        } else {
            None
        }
    }
}

impl Default for OutboundOAuthManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod token_error_tests {
    use super::OutboundOAuthManager;
    use rmcp::transport::auth::AuthError;

    fn exchange_error(msg: &str) -> AuthError {
        AuthError::TokenExchangeFailed(msg.to_string())
    }

    #[test]
    fn invalid_client_is_read_from_the_error_code() {
        for msg in [
            "Server returned error response: invalid_client",
            "Server returned error response: invalid_client: bad client secret",
            "Server returned error response: invalid_client (see https://auth.example/e)",
        ] {
            assert!(
                OutboundOAuthManager::is_invalid_client(&exchange_error(msg)),
                "{msg}"
            );
        }
    }

    #[test]
    fn invalid_client_elsewhere_in_the_message_is_not_the_code() {
        for msg in [
            "Server returned error response: invalid_grant: code issued to invalid_client 42",
            "Server returned error response: invalid_grant (see https://auth.example/invalid_client)",
            "Server returned error response: invalid_client_metadata",
            "server returned empty error response",
        ] {
            assert!(
                !OutboundOAuthManager::is_invalid_client(&exchange_error(msg)),
                "{msg}"
            );
        }
        assert!(!OutboundOAuthManager::is_invalid_client(
            &AuthError::RegistrationFailed("invalid_client".to_string())
        ));
    }
}

#[cfg(test)]
mod resource_param_tests {
    use rmcp::transport::auth::{AuthorizationManager, AuthorizationMetadata};

    /// The gateway delegates authorize-URL construction entirely to rmcp's
    /// `AuthorizationManager::get_authorization_url` (via `create_auth_manager` /
    /// `start_oauth_flow`). rmcp appends the RFC 8707 `resource` parameter itself, so the
    /// gateway must NOT add a second one. This guards against re-introducing the removed
    /// `add_resource_parameter` wrapper, which produced `?resource=...&resource=...` —
    /// rejected by strict authorization servers (e.g. Supabase) and broke OAuth login.
    #[tokio::test]
    async fn authorize_url_has_exactly_one_resource_param() {
        let base_url = "https://mcp.example.test/";

        let mut manager = AuthorizationManager::new(base_url)
            .await
            .expect("construct AuthorizationManager");

        // `AuthorizationMetadata` is `#[non_exhaustive]` in rmcp 1.5, so it can't be
        // built with a struct literal from outside the crate. Deserialize it instead.
        let metadata: AuthorizationMetadata = serde_json::from_value(serde_json::json!({
            "authorization_endpoint": "https://auth.example.test/authorize",
            "token_endpoint": "https://auth.example.test/token",
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"],
        }))
        .expect("build AuthorizationMetadata");
        manager.set_metadata(metadata);
        manager
            .configure_client_id("test-client")
            .expect("configure client id");

        let auth_url = manager
            .get_authorization_url(&["openid"])
            .await
            .expect("generate authorization url");

        let parsed = url::Url::parse(&auth_url).expect("authorize url should parse");
        let resource_values: Vec<String> = parsed
            .query_pairs()
            .filter(|(k, _)| k == "resource")
            .map(|(_, v)| v.into_owned())
            .collect();

        assert_eq!(
            resource_values.len(),
            1,
            "authorize URL must carry exactly one RFC 8707 resource param, \
             got {resource_values:?} in {auth_url}"
        );
        assert_eq!(resource_values[0], base_url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_bind_errors_other_than_addr_in_use_mean_ipv6_is_unavailable_on_unix() {
        let in_use = std::io::Error::from(std::io::ErrorKind::AddrInUse);
        assert!(
            !is_ipv6_loopback_unavailable(&in_use),
            "another listener holding [::1] must never be ignored"
        );
        assert!(is_ipv6_loopback_unavailable(&std::io::Error::from(
            std::io::ErrorKind::AddrNotAvailable
        )));
        #[cfg(unix)]
        for code in [libc::EACCES, libc::EPERM, libc::EAFNOSUPPORT] {
            assert!(is_ipv6_loopback_unavailable(
                &std::io::Error::from_raw_os_error(code)
            ));
        }
        #[cfg(unix)]
        assert!(!is_ipv6_loopback_unavailable(
            &std::io::Error::from_raw_os_error(libc::EADDRINUSE)
        ));
    }

    #[tokio::test]
    async fn an_ipv6_refusal_on_every_port_falls_back_to_ipv4_but_a_taken_port_does_not() {
        // Windows reports a port held exclusively by another process and a
        // policy refusing all IPv6 binds the same way (WSAEACCES).
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(
            ipv6_loopback_refused(&denied(), || async { Err(denied()) }).await,
            "IPv6 refused on every port: listen on 127.0.0.1 only"
        );
        assert!(
            !ipv6_loopback_refused(&denied(), || async { Ok(()) }).await,
            "only this port is refused on [::1]: another process may hold it"
        );
        assert!(
            !ipv6_loopback_refused(
                &std::io::Error::from(std::io::ErrorKind::AddrInUse),
                || async { panic!("AddrInUse never needs a probe") }
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_port_held_on_ipv6_loopback_only_is_refused() {
        let Ok(v6) = tokio::net::TcpListener::bind(("::1", 0)).await else {
            return; // no IPv6 loopback on this host
        };
        let port = v6.local_addr().unwrap().port();
        assert!(
            OutboundOAuthManager::bind_loopback_pair(port)
                .await
                .is_err(),
            "a callback for localhost could reach the other listener"
        );
    }

    #[tokio::test]
    async fn an_accepted_redirect_records_a_port_change_but_keeps_a_newer_host() {
        use crate::pool::credential_store::tests::MockOAuthRepo;
        use mcpmux_core::OutboundOAuthRegistration;
        let repo = MockOAuthRepo::new();
        let space_id = Uuid::new_v4();
        let saved = |redirect: &str| {
            OutboundOAuthRegistration::new(
                space_id,
                "srv",
                "https://mcp.example.com/",
                "cid",
                redirect,
            )
            .with_user_configured(true)
        };
        let stored = || async {
            repo.get(&space_id, "srv")
                .await
                .unwrap()
                .unwrap()
                .redirect_uri
                .clone()
                .unwrap()
        };

        // The callback port moved: the URI the app accepted is recorded
        repo.save(&saved("http://localhost:45819/oauth2redirect"))
            .await
            .unwrap();
        OutboundOAuthManager::record_accepted_redirect_uri(
            &repo,
            space_id,
            "srv",
            "cid",
            "http://localhost:50123/oauth2redirect",
        )
        .await;
        assert_eq!(stored().await, "http://localhost:50123/oauth2redirect");

        // The user switched to 127.0.0.1 while a localhost sign-in ran: kept
        repo.save(&saved("http://127.0.0.1:50123/oauth2redirect"))
            .await
            .unwrap();
        OutboundOAuthManager::record_accepted_redirect_uri(
            &repo,
            space_id,
            "srv",
            "cid",
            "http://localhost:50123/oauth2redirect",
        )
        .await;
        assert_eq!(stored().await, "http://127.0.0.1:50123/oauth2redirect");
    }

    #[tokio::test]
    async fn a_flow_is_active_until_it_is_cancelled() {
        let manager = OutboundOAuthManager::new();
        let space_id = Uuid::new_v4();
        let _callback = manager.register_pending_flow(
            "state-1".to_string(),
            space_id,
            "srv".to_string(),
            "https://mcp.example.com/".to_string(),
        );
        let url = "https://auth.example.com/authorize?client_id=c&state=state-1";

        assert!(manager.is_flow_active(space_id, "srv", url));
        assert!(!manager.is_flow_active(
            space_id,
            "srv",
            "https://auth.example.com/authorize?state=other"
        ));
        assert!(!manager.is_flow_active(space_id, "other", url));

        manager.cancel_flow_for_space(space_id, "srv");
        assert!(!manager.is_flow_active(space_id, "srv", url));
    }

    #[tokio::test]
    async fn superseded_errors_are_recognised_through_their_context() {
        let manager = OutboundOAuthManager::new();
        let err = manager
            .superseded(&Uuid::new_v4().to_string(), "srv", FlowSuperseded)
            .await;
        assert!(is_superseded(&err));
        assert!(err.to_string().starts_with("OAuth sign-in stopped"));
        assert!(!is_superseded(&anyhow::anyhow!("OAuth sign-in stopped")));
    }
}
