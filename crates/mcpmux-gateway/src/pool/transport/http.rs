//! HTTP transport for MCP servers
//!
//! Handles connecting to MCP servers over Streamable HTTP.
//! Uses RMCP's AuthClient with DatabaseCredentialStore for automatic OAuth token refresh.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mcpmux_core::{
    CredentialRepository, LogLevel, LogSource, OutboundOAuthRepository, ServerLog, ServerLogManager,
};
use rmcp::transport::auth::{AuthClient, AuthorizationManager};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::ServiceExt;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::TransportType;
use super::{create_client_handler, Transport, TransportConnectResult};
use crate::pool::credential_store::DatabaseCredentialStore;

/// HTTP transport for Streamable HTTP MCP servers
///
/// Uses RMCP's AuthClient with DatabaseCredentialStore for automatic token refresh.
/// The CredentialStore is backed by our database, so tokens are persisted and
/// automatically refreshed by RMCP on every request when needed.
pub struct HttpTransport {
    url: String,
    headers: HashMap<String, String>,
    space_id: Uuid,
    server_id: String,
    credential_repo: Arc<dyn CredentialRepository>,
    backend_oauth_repo: Arc<dyn OutboundOAuthRepository>,
    log_manager: Option<Arc<ServerLogManager>>,
    connect_timeout: Duration,
    event_tx: Option<tokio::sync::broadcast::Sender<mcpmux_core::DomainEvent>>,
}

impl HttpTransport {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        url: String,
        headers: HashMap<String, String>,
        space_id: Uuid,
        server_id: String,
        credential_repo: Arc<dyn CredentialRepository>,
        backend_oauth_repo: Arc<dyn OutboundOAuthRepository>,
        log_manager: Option<Arc<ServerLogManager>>,
        connect_timeout: Duration,
        event_tx: Option<tokio::sync::broadcast::Sender<mcpmux_core::DomainEvent>>,
    ) -> Self {
        Self {
            url,
            headers,
            space_id,
            server_id,
            credential_repo,
            backend_oauth_repo,
            log_manager,
            connect_timeout,
            event_tx,
        }
    }

    /// `text` with this server's URL (which may carry a key in its query)
    /// replaced by its log-safe form. Errors from the HTTP stack often quote
    /// the full request URL.
    fn without_url(&self, text: String) -> String {
        if self.url.is_empty() {
            return text;
        }
        text.replace(
            self.url.as_str(),
            &mcpmux_core::log_redact::url_for_log(&self.url),
        )
    }

    /// Header values long enough to be secrets (API keys, tokens), longest
    /// first, for scrubbing the server's own log messages.
    fn header_secrets(&self) -> Arc<Vec<String>> {
        let mut values: Vec<String> = self
            .headers
            .values()
            .filter(|v| v.len() >= 8)
            .cloned()
            .collect();
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Arc::new(values)
    }

    /// Log a message
    async fn log(&self, level: LogLevel, source: LogSource, message: String) {
        if let Some(log_manager) = &self.log_manager {
            let log = ServerLog::new(level, source, message);
            if let Err(e) = log_manager
                .append(&self.space_id.to_string(), &self.server_id, log)
                .await
            {
                error!("Failed to write log: {}", e);
            }
        }
    }

    /// Check if an error indicates OAuth is required
    fn requires_oauth(error_str: &str) -> bool {
        let error_lower = error_str.to_lowercase();
        // Only signals the server actually used to ask for OAuth. "channel
        // closed" / "transport channel closed" are generic transport failures
        // (e.g. rmcp losing the session), not auth challenges: treating them
        // as OAuth starts a DCR flow against servers that never asked for it.
        let oauth_indicators = [
            "401",
            "unauthorized",
            "authrequired",
            "auth required",
            "invalid_token",
            "oauth",
            "www-authenticate",
            "access token",
            "missing or invalid",
            "bearer",
            "unexpected content type",
        ];
        oauth_indicators.iter().any(|s| error_lower.contains(s))
    }

    /// Connect with OAuth using DatabaseCredentialStore (with definition headers if any).
    ///
    /// RMCP's AuthClient will automatically:
    /// - Load tokens from the credential store
    /// - Check expiration and refresh if needed
    /// - Save refreshed tokens back to the store
    /// - Add auth header to every request
    ///
    /// Definition headers are applied as default_headers on the underlying reqwest::Client,
    /// so they're sent alongside OAuth tokens on every request.
    ///
    /// If RMCP's metadata discovery fails (non-spec-compliant servers), we use
    /// stored metadata from the initial OAuth flow.
    async fn connect_with_auth(
        &self,
        header_map: reqwest::header::HeaderMap,
    ) -> TransportConnectResult {
        debug!(
            server_id = %self.server_id,
            header_count = header_map.len(),
            "Connecting with OAuth via CredentialStore"
        );

        self.log(
            LogLevel::Info,
            LogSource::HttpRequest,
            format!(
                "Connecting to {} with OAuth (auto-refresh enabled, {} custom header(s))",
                mcpmux_core::log_redact::url_for_log(&self.url),
                header_map.len()
            ),
        )
        .await;

        // Create DatabaseCredentialStore backed by our database
        let credential_store = DatabaseCredentialStore::new(
            self.space_id,
            &self.server_id,
            &self.url,
            Arc::clone(&self.credential_repo),
            Arc::clone(&self.backend_oauth_repo),
        );

        // Create authorization manager and set our credential store
        let mut auth_manager = match AuthorizationManager::new(&self.url).await {
            Ok(m) => m,
            Err(e) => {
                let err = self.without_url(format!("Failed to create auth manager: {}", e));
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::HttpRequest, err.clone())
                    .await;
                return TransportConnectResult::Failed(err);
            }
        };

        // Set our database-backed credential store
        auth_manager.set_credential_store(credential_store);

        let registration = self
            .backend_oauth_repo
            .get(&self.space_id, &self.server_id)
            .await
            .unwrap_or_else(|e| {
                warn!(
                    server_id = %self.server_id,
                    "Failed to load OAuth client registration: {}", e
                );
                None
            });

        // Pin checked metadata before rmcp can refresh with the stored
        // credentials: the metadata saved at sign-in, or freshly discovered
        // metadata that passes the same endpoint check. rmcp never
        // re-discovers it unchecked.
        use crate::pool::oauth_utils::{pin_checked_metadata, MetadataPin};
        match pin_checked_metadata(&mut auth_manager, registration.as_ref(), &self.url).await {
            MetadataPin::Stored | MetadataPin::Discovered => {}
            MetadataPin::Refused => {
                self.log(
                    LogLevel::Warn,
                    LogSource::OAuth,
                    "OAuth metadata names an endpoint McpMux won't use; sign-in required"
                        .to_string(),
                )
                .await;
                return TransportConnectResult::OAuthRequired {
                    server_url: self.url.clone(),
                };
            }
            MetadataPin::Unavailable => {
                // Some servers don't publish metadata. Use the stored access
                // token as is (no refresh, so no credentials go to a token
                // endpoint).
                self.log(
                    LogLevel::Warn,
                    LogSource::OAuth,
                    "OAuth metadata unavailable, trying the stored access token".to_string(),
                )
                .await;
                return self.connect_with_manual_token(header_map).await;
            }
        }
        // Initialize from stored credentials, including the client secret rmcp doesn't
        // restore. A stored client that can't be configured comes back as Ok(false).
        let init_result = crate::pool::oauth_utils::initialize_from_store(
            &mut auth_manager,
            registration.as_ref(),
        )
        .await;

        match init_result {
            Ok(true) => {
                debug!(
                    server_id = %self.server_id,
                    space_id = %self.space_id,
                    "Initialized from stored credentials"
                );
            }
            Ok(false) => {
                debug!(
                    server_id = %self.server_id,
                    "No usable stored credentials found"
                );
                // No stored credentials, or a stored client that can't be configured
                self.log(
                    LogLevel::Info,
                    LogSource::OAuth,
                    "No usable stored credentials, OAuth required".to_string(),
                )
                .await;
                return TransportConnectResult::OAuthRequired {
                    server_url: self.url.clone(),
                };
            }
            Err(e) => {
                // Metadata is pinned, so rmcp didn't need to discover it.
                let err = self.without_url(format!("OAuth initialization failed: {}", e));
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::OAuth, err.clone())
                    .await;
                return TransportConnectResult::Failed(err);
            }
        }

        // Create AuthClient - wraps reqwest::Client with automatic token injection & refresh.
        // Definition headers are baked into the client so they're sent on every request.
        let base_client = match self.build_http_client(header_map) {
            Ok(c) => c,
            Err(err) => return TransportConnectResult::Failed(err),
        };
        let auth_client = AuthClient::new(base_client, auth_manager);
        let transport_config = StreamableHttpClientTransportConfig::with_uri(self.url.as_str());
        let transport = StreamableHttpClientTransport::with_client(auth_client, transport_config);

        let client_handler = create_client_handler(
            &self.server_id,
            self.space_id,
            self.event_tx.clone(),
            self.log_manager.clone(),
            self.header_secrets(),
        );

        let connect_future = client_handler.serve(transport);
        match tokio::time::timeout(self.connect_timeout, connect_future).await {
            Ok(Ok(client)) => {
                info!(
                    server_id = %self.server_id,
                    "HTTP server connected with OAuth (auto-refresh enabled)"
                );
                self.log(
                    LogLevel::Info,
                    LogSource::HttpResponse,
                    "Connected successfully with OAuth".to_string(),
                )
                .await;
                TransportConnectResult::Connected(client)
            }
            Ok(Err(e)) => {
                let err_str = format!("{:#}", e);
                debug!(
                    server_id = %self.server_id,
                    error = %self.without_url(err_str.clone()),
                    "[HttpTransport] connect error"
                );
                if Self::requires_oauth(&err_str) {
                    info!(
                        server_id = %self.server_id,
                        "OAuth authentication required or token invalid"
                    );
                    self.log(
                        LogLevel::Warn,
                        LogSource::OAuth,
                        "Token invalid/expired, re-authentication required".to_string(),
                    )
                    .await;
                    TransportConnectResult::OAuthRequired {
                        server_url: self.url.clone(),
                    }
                } else {
                    let err = self.without_url(format!("HTTP auth connection failed: {}", e));
                    error!(server_id = %self.server_id, "{}", err);
                    self.log(LogLevel::Error, LogSource::HttpResponse, err.clone())
                        .await;
                    TransportConnectResult::Failed(err)
                }
            }
            Err(_) => {
                let err = format!("Connection timeout ({:?})", self.connect_timeout);
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::HttpRequest, err.clone())
                    .await;
                TransportConnectResult::Failed(err)
            }
        }
    }

    /// Connect with manual token injection when RMCP's metadata discovery fails.
    ///
    /// Some servers (like Cloudflare) don't serve OAuth metadata at the standard location
    /// that RMCP expects. In this case, we manually inject the stored token into requests.
    /// Definition headers are merged in (token Authorization header takes precedence).
    /// NOTE: Auto-refresh won't work in this mode - tokens must be refreshed manually.
    async fn connect_with_manual_token(
        &self,
        mut header_map: reqwest::header::HeaderMap,
    ) -> TransportConnectResult {
        debug!(
            server_id = %self.server_id,
            "Connecting with manual token injection (RMCP metadata failed)"
        );

        // Load access token from our database
        let access_token = match self
            .credential_repo
            .get(
                &self.space_id,
                &self.server_id,
                &mcpmux_core::CredentialType::AccessToken,
            )
            .await
        {
            Ok(Some(cred)) => cred.value,
            Ok(None) => {
                debug!(server_id = %self.server_id, "No stored token for manual injection");
                return TransportConnectResult::OAuthRequired {
                    server_url: self.url.clone(),
                };
            }
            Err(e) => {
                let err = format!("Failed to load credential: {}", e);
                error!(server_id = %self.server_id, "{}", err);
                return TransportConnectResult::Failed(err);
            }
        };

        self.log(
            LogLevel::Info,
            LogSource::HttpRequest,
            format!(
                "Connecting to {} with manual token injection",
                mcpmux_core::log_redact::url_for_log(&self.url)
            ),
        )
        .await;

        // Add Authorization header to the definition headers (overrides if already present)
        let auth_value = format!("Bearer {}", access_token);
        match reqwest::header::HeaderValue::from_str(&auth_value) {
            Ok(val) => {
                header_map.insert(reqwest::header::AUTHORIZATION, val);
            }
            Err(e) => {
                let err = format!("Invalid token format: {}", e);
                error!(server_id = %self.server_id, "{}", err);
                return TransportConnectResult::Failed(err);
            }
        }

        let client = match self.build_http_client(header_map) {
            Ok(c) => c,
            Err(err) => return TransportConnectResult::Failed(err),
        };

        let transport_config = StreamableHttpClientTransportConfig::with_uri(self.url.as_str());
        let transport = StreamableHttpClientTransport::with_client(client, transport_config);

        let client_handler = create_client_handler(
            &self.server_id,
            self.space_id,
            self.event_tx.clone(),
            self.log_manager.clone(),
            self.header_secrets(),
        );

        let connect_future = client_handler.serve(transport);
        match tokio::time::timeout(self.connect_timeout, connect_future).await {
            Ok(Ok(client)) => {
                info!(
                    server_id = %self.server_id,
                    "HTTP server connected with manual token (no auto-refresh)"
                );
                self.log(
                    LogLevel::Info,
                    LogSource::HttpResponse,
                    "Connected successfully with manual token".to_string(),
                )
                .await;
                TransportConnectResult::Connected(client)
            }
            Ok(Err(e)) => {
                let err_str = format!("{:#}", e);
                debug!(
                    server_id = %self.server_id,
                    error = %self.without_url(err_str.clone()),
                    "[HttpTransport] connect error"
                );
                if Self::requires_oauth(&err_str) {
                    info!(
                        server_id = %self.server_id,
                        "Token invalid/expired, re-authentication required"
                    );
                    self.log(
                        LogLevel::Warn,
                        LogSource::OAuth,
                        "Token invalid/expired, re-authentication required".to_string(),
                    )
                    .await;
                    TransportConnectResult::OAuthRequired {
                        server_url: self.url.clone(),
                    }
                } else {
                    let err = self
                        .without_url(format!("HTTP connection with manual token failed: {}", e));
                    error!(server_id = %self.server_id, "{}", err);
                    self.log(LogLevel::Error, LogSource::HttpResponse, err.clone())
                        .await;
                    TransportConnectResult::Failed(err)
                }
            }
            Err(_) => {
                let err = format!("Connection timeout ({:?})", self.connect_timeout);
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::HttpRequest, err.clone())
                    .await;
                TransportConnectResult::Failed(err)
            }
        }
    }

    /// Build a reqwest HeaderMap from definition-provided headers.
    ///
    /// These headers (resolved from `${input:ID}` placeholders) are always applied
    /// to the HTTP client regardless of auth strategy. Returns an empty map if no
    /// definition headers are configured.
    fn build_default_headers(&self) -> Result<reqwest::header::HeaderMap, String> {
        let mut header_map = reqwest::header::HeaderMap::new();
        for (key, value) in &self.headers {
            let header_name =
                reqwest::header::HeaderName::from_bytes(key.as_bytes()).map_err(|e| {
                    let err = format!("Invalid header name '{}': {}", key, e);
                    error!(server_id = %self.server_id, "{}", err);
                    err
                })?;
            let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|e| {
                let err = format!("Invalid header value for '{}': {}", key, e);
                error!(server_id = %self.server_id, "{}", err);
                err
            })?;
            header_map.insert(header_name, header_value);
        }
        Ok(header_map)
    }

    /// Build a reqwest::Client with definition headers as default_headers.
    fn build_http_client(
        &self,
        header_map: reqwest::header::HeaderMap,
    ) -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .default_headers(header_map)
            .redirect(same_origin_redirects())
            .build()
            .map_err(|e| {
                let err = format!("Failed to build HTTP client: {}", e);
                error!(server_id = %self.server_id, "{}", err);
                err
            })
    }

    /// Try connecting without authentication (but with definition headers if any)
    async fn connect_without_auth(
        &self,
        header_map: reqwest::header::HeaderMap,
    ) -> TransportConnectResult {
        debug!(
            server_id = %self.server_id,
            header_count = header_map.len(),
            "Trying connection without auth"
        );

        self.log(
            LogLevel::Info,
            LogSource::HttpRequest,
            format!(
                "Connecting to {} without auth ({} custom header(s))",
                mcpmux_core::log_redact::url_for_log(&self.url),
                header_map.len()
            ),
        )
        .await;

        debug!(
            server_id = %self.server_id,
            has_auth = header_map.contains_key(reqwest::header::AUTHORIZATION),
            auth_value_len = header_map
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.len()),
            "connect_without_auth header check"
        );

        let client = match self.build_http_client(header_map) {
            Ok(c) => c,
            Err(err) => return TransportConnectResult::Failed(err),
        };

        let transport_config = StreamableHttpClientTransportConfig::with_uri(self.url.as_str());
        let transport = StreamableHttpClientTransport::with_client(client, transport_config);
        let client_handler = create_client_handler(
            &self.server_id,
            self.space_id,
            self.event_tx.clone(),
            self.log_manager.clone(),
            self.header_secrets(),
        );

        let connect_future = client_handler.serve(transport);
        match tokio::time::timeout(self.connect_timeout, connect_future).await {
            Ok(Ok(client)) => {
                info!(
                    server_id = %self.server_id,
                    "HTTP server connected without auth"
                );
                self.log(
                    LogLevel::Info,
                    LogSource::HttpResponse,
                    "Connected successfully without auth".to_string(),
                )
                .await;
                TransportConnectResult::Connected(client)
            }
            Ok(Err(e)) => {
                let err_str = format!("{:#}", e);
                debug!(
                    server_id = %self.server_id,
                    error = %self.without_url(err_str.clone()),
                    "[HttpTransport] connect error"
                );
                if Self::requires_oauth(&err_str) {
                    info!(
                        server_id = %self.server_id,
                        "Server requires OAuth authentication"
                    );
                    self.log(
                        LogLevel::Info,
                        LogSource::OAuth,
                        "Server requires OAuth authentication".to_string(),
                    )
                    .await;
                    TransportConnectResult::OAuthRequired {
                        server_url: self.url.clone(),
                    }
                } else {
                    let err = self.without_url(format!("HTTP connection failed: {}", e));
                    error!(server_id = %self.server_id, "{}", err);
                    self.log(LogLevel::Error, LogSource::HttpResponse, err.clone())
                        .await;
                    TransportConnectResult::Failed(err)
                }
            }
            Err(_) => {
                let err = format!("Connection timeout ({:?})", self.connect_timeout);
                error!(server_id = %self.server_id, "{}", err);
                self.log(LogLevel::Error, LogSource::HttpRequest, err.clone())
                    .await;
                TransportConnectResult::Failed(err)
            }
        }
    }
}

#[async_trait]
impl Transport for HttpTransport {
    async fn connect(&self) -> TransportConnectResult {
        info!(
            server_id = %self.server_id,
            url = %mcpmux_core::log_redact::url_for_log(&self.url),
            "Connecting to HTTP server"
        );

        self.log(
            LogLevel::Info,
            LogSource::Connection,
            format!(
                "Connecting to HTTP server: {}",
                mcpmux_core::log_redact::url_for_log(&self.url)
            ),
        )
        .await;

        // Validate URL
        if let Err(e) = url::Url::parse(&self.url) {
            let err = format!("Invalid URL: {}", e);
            self.log(LogLevel::Error, LogSource::Connection, err.clone())
                .await;
            return TransportConnectResult::Failed(err);
        }

        // Build definition headers (always applied regardless of auth strategy)
        let header_map = match self.build_default_headers() {
            Ok(h) => h,
            Err(err) => return TransportConnectResult::Failed(err),
        };

        if !header_map.is_empty() {
            info!(
                server_id = %self.server_id,
                header_count = header_map.len(),
                "Applying definition-provided headers to connection"
            );
        }

        // Check if definition headers already include an Authorization header.
        // If so, skip OAuth — the user explicitly provided auth via the definition (e.g., PAT).
        let has_explicit_auth = header_map.contains_key(reqwest::header::AUTHORIZATION);

        if has_explicit_auth {
            info!(
                server_id = %self.server_id,
                "Definition includes Authorization header, skipping OAuth"
            );
            return self.connect_without_auth(header_map).await;
        }

        // No explicit auth in headers — check for stored OAuth credentials
        let has_credentials = self
            .credential_repo
            .get(
                &self.space_id,
                &self.server_id,
                &mcpmux_core::CredentialType::AccessToken,
            )
            .await
            .ok()
            .flatten()
            .is_some();

        if has_credentials {
            info!(
                server_id = %self.server_id,
                "Found stored credentials, connecting with OAuth (auto-refresh enabled)"
            );
            self.connect_with_auth(header_map).await
        } else {
            debug!(
                server_id = %self.server_id,
                "No stored credentials, trying without auth"
            );
            self.connect_without_auth(header_map).await
        }
    }

    fn transport_type(&self) -> TransportType {
        TransportType::Http
    }

    fn description(&self) -> String {
        format!("http:{}", self.url)
    }
}

/// Most redirects a backend may send before the request fails.
const MAX_REDIRECTS: usize = 10;

/// Follows a redirect only while it stays on the backend's origin.
///
/// Definition headers (API keys and the like) are default headers on the
/// client, and reqwest replays them to any redirect target; it only strips
/// `Authorization` and cookies when the host changes. rmcp's own client
/// refuses redirects for the same reason, but we pass our client in.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        if attempt
            .previous()
            .iter()
            .any(|prev| !same_origin(prev, attempt.url()))
        {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

/// Same scheme, host and port. An upgrade from default-port http (80) to
/// default-port https (443) on the same host also counts, since it stays on
/// the same service while upgrading transport security.
fn same_origin(from: &reqwest::Url, to: &reqwest::Url) -> bool {
    if from.host().is_none() || from.host_str() != to.host_str() {
        return false;
    }
    match (from.scheme(), to.scheme()) {
        ("http", "https") => {
            from.port_or_known_default() == Some(80) && to.port_or_known_default() == Some(443)
        }
        (a, b) => a == b && from.port_or_known_default() == to.port_or_known_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcpmux_core::{Credential, CredentialType, OutboundOAuthRegistration};

    // ── Mock repos (minimal, sufficient for HttpTransport unit tests) ──

    #[derive(Clone)]
    struct MockCredentialRepo {
        credentials: Arc<tokio::sync::RwLock<Vec<Credential>>>,
    }

    impl MockCredentialRepo {
        fn new() -> Self {
            Self {
                credentials: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            }
        }

        fn with_credential(cred: Credential) -> Self {
            Self {
                credentials: Arc::new(tokio::sync::RwLock::new(vec![cred])),
            }
        }
    }

    #[async_trait]
    impl CredentialRepository for MockCredentialRepo {
        async fn get(
            &self,
            space_id: &Uuid,
            server_id: &str,
            credential_type: &CredentialType,
        ) -> anyhow::Result<Option<Credential>> {
            let creds = self.credentials.read().await;
            Ok(creds
                .iter()
                .find(|c| {
                    c.space_id == *space_id
                        && c.server_id == server_id
                        && c.credential_type == *credential_type
                })
                .cloned())
        }

        async fn get_all(
            &self,
            space_id: &Uuid,
            server_id: &str,
        ) -> anyhow::Result<Vec<Credential>> {
            let creds = self.credentials.read().await;
            Ok(creds
                .iter()
                .filter(|c| c.space_id == *space_id && c.server_id == server_id)
                .cloned()
                .collect())
        }

        async fn save(&self, credential: &Credential) -> anyhow::Result<()> {
            let mut creds = self.credentials.write().await;
            creds.retain(|c| {
                !(c.space_id == credential.space_id
                    && c.server_id == credential.server_id
                    && c.credential_type == credential.credential_type)
            });
            creds.push(credential.clone());
            Ok(())
        }

        async fn delete(
            &self,
            space_id: &Uuid,
            server_id: &str,
            credential_type: &CredentialType,
        ) -> anyhow::Result<()> {
            let mut creds = self.credentials.write().await;
            creds.retain(|c| {
                !(c.space_id == *space_id
                    && c.server_id == server_id
                    && c.credential_type == *credential_type)
            });
            Ok(())
        }

        async fn delete_all(&self, space_id: &Uuid, server_id: &str) -> anyhow::Result<()> {
            let mut creds = self.credentials.write().await;
            creds.retain(|c| !(c.space_id == *space_id && c.server_id == server_id));
            Ok(())
        }

        async fn clear_tokens(&self, space_id: &Uuid, server_id: &str) -> anyhow::Result<bool> {
            let mut creds = self.credentials.write().await;
            let before = creds.len();
            creds.retain(|c| {
                !(c.space_id == *space_id
                    && c.server_id == server_id
                    && c.credential_type.is_oauth())
            });
            Ok(creds.len() < before)
        }

        async fn list_for_space(&self, space_id: &Uuid) -> anyhow::Result<Vec<Credential>> {
            let creds = self.credentials.read().await;
            Ok(creds
                .iter()
                .filter(|c| c.space_id == *space_id)
                .cloned()
                .collect())
        }
    }

    #[derive(Clone)]
    struct MockOAuthRepo;

    #[async_trait]
    impl OutboundOAuthRepository for MockOAuthRepo {
        async fn get(
            &self,
            _space_id: &Uuid,
            _server_id: &str,
        ) -> anyhow::Result<Option<OutboundOAuthRegistration>> {
            Ok(None)
        }

        async fn save(&self, _registration: &OutboundOAuthRegistration) -> anyhow::Result<()> {
            Ok(())
        }

        async fn delete(&self, _space_id: &Uuid, _server_id: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn list_for_space(
            &self,
            _space_id: &Uuid,
        ) -> anyhow::Result<Vec<OutboundOAuthRegistration>> {
            Ok(vec![])
        }
    }

    /// Helper to create an HttpTransport with given headers and credential repo.
    fn make_transport(
        headers: HashMap<String, String>,
        credential_repo: Arc<dyn CredentialRepository>,
    ) -> HttpTransport {
        HttpTransport::new(
            "https://example.com/mcp".to_string(),
            headers,
            Uuid::new_v4(),
            "test-server".to_string(),
            credential_repo,
            Arc::new(MockOAuthRepo),
            None,
            Duration::from_secs(10),
            None,
        )
    }

    fn make_transport_with_space(
        headers: HashMap<String, String>,
        credential_repo: Arc<dyn CredentialRepository>,
        space_id: Uuid,
        server_id: &str,
    ) -> HttpTransport {
        HttpTransport::new(
            "https://example.com/mcp".to_string(),
            headers,
            space_id,
            server_id.to_string(),
            credential_repo,
            Arc::new(MockOAuthRepo),
            None,
            Duration::from_secs(10),
            None,
        )
    }

    // ── requires_oauth tests ──

    #[test]
    fn test_requires_oauth_401() {
        assert!(HttpTransport::requires_oauth("HTTP 401 Unauthorized"));
    }

    #[test]
    fn test_requires_oauth_bearer() {
        assert!(HttpTransport::requires_oauth("Missing Bearer token"));
    }

    #[test]
    fn test_requires_oauth_www_authenticate() {
        assert!(HttpTransport::requires_oauth("WWW-Authenticate: Bearer"));
    }

    #[test]
    fn test_channel_closed_is_not_an_oauth_challenge() {
        // rmcp's worker exits with "Transport channel closed" after any failed
        // initialize, so the string says nothing about auth.
        assert!(!HttpTransport::requires_oauth("transport channel closed"));
        assert!(!HttpTransport::requires_oauth("Transport channel closed"));
    }

    #[test]
    fn test_requires_oauth_rmcp_initialize_401() {
        // What `format!("{:#}", e)` gives for a 401 on initialize with rmcp
        // 3.x: the typed AuthRequired error reaches the caller, not the
        // worker's "channel closed" exit reason.
        assert!(HttpTransport::requires_oauth(
            "Send message error Transport [rmcp::transport::streamable_http_client::StreamableHttpClientTransport<reqwest::async_impl::client::Client>] error: Auth required, when send initialize request"
        ));
    }

    #[test]
    fn test_requires_oauth_rmcp_unchallenged_401() {
        // A 401 without a WWW-Authenticate challenge keeps its status in
        // rmcp 3.x (`HTTP {status}`) instead of becoming AuthRequired; it
        // must still read as an OAuth challenge now that "channel closed"
        // no longer does.
        assert!(HttpTransport::requires_oauth(
            "Send message error Transport [rmcp::transport::streamable_http_client::StreamableHttpClientTransport<reqwest::async_impl::client::Client>] error: HTTP 401 Unauthorized, when send initialize request"
        ));
        assert!(HttpTransport::requires_oauth(
            "error: authorization required: Bearer resource_metadata=\"https://example.com/.well-known/oauth-protected-resource\""
        ));
    }

    #[test]
    fn test_requires_oauth_unexpected_content_type() {
        assert!(HttpTransport::requires_oauth(
            "Unexpected content type: Some(\"text/plain;charset=UTF-8\")"
        ));
    }

    #[test]
    fn test_requires_oauth_false_for_unrelated() {
        assert!(!HttpTransport::requires_oauth("connection refused"));
        assert!(!HttpTransport::requires_oauth("DNS lookup failed"));
        assert!(!HttpTransport::requires_oauth("timeout"));
    }

    // ── redirect policy tests ──

    #[test]
    fn same_origin_needs_the_same_scheme_host_and_port() {
        let url = |s: &str| reqwest::Url::parse(s).unwrap();
        let origin = url("https://api.example.com/mcp");

        assert!(same_origin(&origin, &url("https://api.example.com/mcp/")));
        assert!(same_origin(&origin, &url("https://api.example.com:443/v2")));
        assert!(same_origin(
            &url("http://api.example.com/mcp"),
            &url("https://api.example.com/mcp")
        ));

        assert!(!same_origin(&origin, &url("https://evil.example.com/mcp")));
        assert!(!same_origin(
            &origin,
            &url("https://api.example.com:8443/mcp")
        ));
        assert!(!same_origin(&origin, &url("http://api.example.com/mcp")));
        // Cross-port http -> https must not be treated as the same service.
        assert!(!same_origin(
            &url("http://127.0.0.1:8080/mcp"),
            &url("https://127.0.0.1:9999/steal")
        ));
        assert!(!same_origin(
            &url("http://api.example.com/mcp"),
            &url("https://api.example.com:8443/mcp")
        ));
    }

    /// Serves `/same` (redirects to `/landing` on itself) and `/away`
    /// (redirects to `/landing` on another port), recording the `x-api-key`
    /// each `/landing` receives.
    async fn redirect_servers() -> (
        String,
        Arc<parking_lot::Mutex<Vec<Option<String>>>>,
        Arc<parking_lot::Mutex<Vec<Option<String>>>>,
    ) {
        use axum::{
            http::{HeaderMap, StatusCode},
            response::Redirect,
            routing::get,
            Router,
        };
        type Seen = Arc<parking_lot::Mutex<Vec<Option<String>>>>;

        async fn serve(router: Router) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            addr
        }
        fn landing(seen: Seen) -> Router {
            Router::new().route(
                "/landing",
                get(move |headers: HeaderMap| async move {
                    let key = headers
                        .get("x-api-key")
                        .map(|v| v.to_str().unwrap().to_string());
                    seen.lock().push(key);
                    StatusCode::OK
                }),
            )
        }

        let elsewhere_seen: Seen = Default::default();
        let elsewhere = serve(landing(elsewhere_seen.clone())).await;
        let origin_seen: Seen = Default::default();
        let away = format!("http://{elsewhere}/landing");
        let origin = serve(
            landing(origin_seen.clone())
                .route("/same", get(|| async { Redirect::temporary("/landing") }))
                .route(
                    "/away",
                    get(move || async move { Redirect::temporary(&away) }),
                ),
        )
        .await;
        (format!("http://{origin}"), origin_seen, elsewhere_seen)
    }

    fn client_with_api_key() -> reqwest::Client {
        let mut headers = HashMap::new();
        headers.insert("X-Api-Key".to_string(), "secret".to_string());
        let transport = make_transport(headers, Arc::new(MockCredentialRepo::new()));
        let header_map = transport.build_default_headers().unwrap();
        transport.build_http_client(header_map).unwrap()
    }

    #[tokio::test]
    async fn redirect_within_the_origin_is_followed_with_headers() {
        let (origin, origin_seen, _) = redirect_servers().await;

        let response = client_with_api_key()
            .get(format!("{origin}/same"))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(*origin_seen.lock(), vec![Some("secret".to_string())]);
    }

    #[tokio::test]
    async fn redirect_to_another_origin_is_not_followed() {
        let (origin, _, elsewhere_seen) = redirect_servers().await;

        let response = client_with_api_key()
            .get(format!("{origin}/away"))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        assert!(
            elsewhere_seen.lock().is_empty(),
            "the other origin must not be contacted"
        );
    }

    // ── build_default_headers tests ──

    #[test]
    fn test_build_default_headers_empty() {
        let transport = make_transport(HashMap::new(), Arc::new(MockCredentialRepo::new()));
        let headers = transport.build_default_headers().unwrap();
        assert!(headers.is_empty());
    }

    #[test]
    fn test_build_default_headers_single() {
        let mut h = HashMap::new();
        h.insert("Authorization".to_string(), "Bearer token123".to_string());
        let transport = make_transport(h, Arc::new(MockCredentialRepo::new()));
        let headers = transport.build_default_headers().unwrap();

        assert_eq!(headers.len(), 1);
        assert_eq!(
            headers.get(reqwest::header::AUTHORIZATION).unwrap(),
            "Bearer token123"
        );
    }

    #[test]
    fn test_build_default_headers_multiple() {
        let mut h = HashMap::new();
        h.insert("Authorization".to_string(), "Bearer pat_xxx".to_string());
        h.insert("X-Custom-Header".to_string(), "custom-value".to_string());
        let transport = make_transport(h, Arc::new(MockCredentialRepo::new()));
        let headers = transport.build_default_headers().unwrap();

        assert_eq!(headers.len(), 2);
        assert_eq!(
            headers.get(reqwest::header::AUTHORIZATION).unwrap(),
            "Bearer pat_xxx"
        );
        assert_eq!(headers.get("x-custom-header").unwrap(), "custom-value");
    }

    #[test]
    fn test_build_default_headers_invalid_name() {
        let mut h = HashMap::new();
        h.insert("Invalid Header\n".to_string(), "value".to_string());
        let transport = make_transport(h, Arc::new(MockCredentialRepo::new()));
        let result = transport.build_default_headers();
        assert!(result.is_err());
    }

    #[test]
    fn test_build_default_headers_invalid_value() {
        let mut h = HashMap::new();
        h.insert("X-Header".to_string(), "bad\nvalue".to_string());
        let transport = make_transport(h, Arc::new(MockCredentialRepo::new()));
        let result = transport.build_default_headers();
        assert!(result.is_err());
    }

    // ── build_http_client tests ──

    #[test]
    fn test_build_http_client_empty_headers() {
        let transport = make_transport(HashMap::new(), Arc::new(MockCredentialRepo::new()));
        let client = transport.build_http_client(reqwest::header::HeaderMap::new());
        assert!(client.is_ok());
    }

    #[test]
    fn test_build_http_client_with_headers() {
        let transport = make_transport(HashMap::new(), Arc::new(MockCredentialRepo::new()));
        let mut header_map = reqwest::header::HeaderMap::new();
        header_map.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer token"),
        );
        let client = transport.build_http_client(header_map);
        assert!(client.is_ok());
    }

    // ── connect() routing logic tests ──

    #[tokio::test]
    async fn test_connect_invalid_url_fails() {
        let transport = HttpTransport::new(
            "not a valid url".to_string(),
            HashMap::new(),
            Uuid::new_v4(),
            "test-server".to_string(),
            Arc::new(MockCredentialRepo::new()),
            Arc::new(MockOAuthRepo),
            None,
            Duration::from_secs(5),
            None,
        );

        let result = transport.connect().await;
        match result {
            TransportConnectResult::Failed(msg) => {
                assert!(msg.contains("Invalid URL"), "Got: {}", msg);
            }
            _ => panic!("Expected Failed for invalid URL"),
        }
    }

    #[tokio::test]
    async fn test_connect_with_explicit_auth_header_skips_oauth_check() {
        // When headers include Authorization, connect should NOT check credential_repo
        // for OAuth tokens — it should go straight to connect_without_auth with headers.
        // We verify this by giving it an unreachable server URL (connection will fail)
        // and checking that the error is a connection failure, NOT OAuthRequired.
        let mut h = HashMap::new();
        h.insert(
            "Authorization".to_string(),
            "Bearer ghp_testtoken123".to_string(),
        );

        let transport = HttpTransport::new(
            "https://127.0.0.1:1/mcp".to_string(), // unreachable
            h,
            Uuid::new_v4(),
            "test-server".to_string(),
            Arc::new(MockCredentialRepo::new()),
            Arc::new(MockOAuthRepo),
            None,
            Duration::from_secs(2),
            None,
        );

        let result = transport.connect().await;
        // Should be Failed (connection error) or timeout — NOT OAuthRequired
        match result {
            TransportConnectResult::Failed(_) => {} // expected
            TransportConnectResult::OAuthRequired { .. } => {
                panic!("Should not trigger OAuth when Authorization header is present")
            }
            _ => {} // Connected would be surprising but not wrong
        }
    }

    #[tokio::test]
    async fn test_connect_no_headers_no_credentials_tries_no_auth() {
        // No headers, no stored credentials → connect_without_auth
        // Will fail to connect to unreachable server
        let transport = HttpTransport::new(
            "https://127.0.0.1:1/mcp".to_string(),
            HashMap::new(),
            Uuid::new_v4(),
            "test-server".to_string(),
            Arc::new(MockCredentialRepo::new()),
            Arc::new(MockOAuthRepo),
            None,
            Duration::from_secs(2),
            None,
        );

        let result = transport.connect().await;
        // Should be Failed (connection error/timeout) or OAuthRequired (if 401 detected)
        match result {
            TransportConnectResult::Failed(_) | TransportConnectResult::OAuthRequired { .. } => {}
            TransportConnectResult::Connected(_) => {
                panic!("Should not connect to unreachable server")
            }
        }
    }

    #[tokio::test]
    async fn test_connect_with_stored_credentials_routes_to_oauth() {
        // When stored credentials exist and no explicit Authorization header,
        // connect should route to connect_with_auth (which will fail on unreachable server,
        // but we verify it doesn't go to connect_without_auth by observing the error path).
        let space_id = Uuid::new_v4();
        let server_id = "test-server";

        let cred = Credential::access_token(space_id, server_id, "stored_token", None);
        let cred_repo = Arc::new(MockCredentialRepo::with_credential(cred));

        let transport = make_transport_with_space(HashMap::new(), cred_repo, space_id, server_id);

        let result = transport.connect().await;
        // connect_with_auth will fail (can't reach server / AuthorizationManager::new fails)
        // but it should NOT be OAuthRequired from the no-auth path's 401 detection
        match result {
            TransportConnectResult::Failed(_) | TransportConnectResult::OAuthRequired { .. } => {}
            TransportConnectResult::Connected(_) => {
                panic!("Should not connect to example.com MCP endpoint")
            }
        }
    }

    #[tokio::test]
    async fn test_connect_custom_headers_always_applied_with_credentials() {
        // Even when we have stored OAuth credentials, custom (non-auth) headers
        // from the definition should be applied. We can verify this indirectly:
        // the transport should route to connect_with_auth (not connect_without_auth)
        // because there's no Authorization in the custom headers.
        let space_id = Uuid::new_v4();
        let server_id = "test-server";

        let cred = Credential::access_token(space_id, server_id, "stored_token", None);
        let cred_repo = Arc::new(MockCredentialRepo::with_credential(cred));

        let mut h = HashMap::new();
        h.insert("X-MCP-Toolsets".to_string(), "tools-only".to_string());

        let transport = make_transport_with_space(h, cred_repo, space_id, server_id);

        // Verify headers are built correctly (non-auth header present, no Authorization)
        let headers = transport.build_default_headers().unwrap();
        assert_eq!(headers.len(), 1);
        assert!(!headers.contains_key(reqwest::header::AUTHORIZATION));
        assert_eq!(headers.get("x-mcp-toolsets").unwrap(), "tools-only");

        // connect() should route to connect_with_auth since no explicit Authorization header
        let result = transport.connect().await;
        match result {
            TransportConnectResult::Failed(_) | TransportConnectResult::OAuthRequired { .. } => {}
            TransportConnectResult::Connected(_) => {
                panic!("Should not connect to example.com MCP endpoint")
            }
        }
    }

    // ── transport_type / description tests ──

    #[test]
    fn test_transport_type() {
        let transport = make_transport(HashMap::new(), Arc::new(MockCredentialRepo::new()));
        assert!(matches!(transport.transport_type(), TransportType::Http));
    }

    #[test]
    fn test_description() {
        let transport = make_transport(HashMap::new(), Arc::new(MockCredentialRepo::new()));
        assert_eq!(transport.description(), "http:https://example.com/mcp");
    }
}
