//! Outbound OAuth Registration - McpMux's OAuth credentials with backend servers
//!
//! OUTBOUND: McpMux acting as OAuth CLIENT connecting TO backend MCP servers

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;
use zeroize::Zeroize;

use crate::branding;

/// Cached OAuth metadata from server discovery.
///
/// Stored during initial OAuth flow to avoid re-discovery on reconnect.
/// RMCP's metadata discovery can fail for servers that don't follow the exact
/// MCP spec path conventions (e.g., Cloudflare serves metadata at root, not path-suffixed).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOAuthMetadata {
    /// Authorization endpoint URL (required)
    pub authorization_endpoint: String,
    /// Token endpoint URL (required)  
    pub token_endpoint: String,
    /// Dynamic client registration endpoint (optional)
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    /// Issuer identifier (optional)
    #[serde(default)]
    pub issuer: Option<String>,
    /// JWKS URI for token validation (optional)
    #[serde(default)]
    pub jwks_uri: Option<String>,
    /// Supported scopes (optional)
    #[serde(default)]
    pub scopes_supported: Option<Vec<String>>,
    /// Supported response types (optional)
    #[serde(default)]
    pub response_types_supported: Option<Vec<String>>,
    /// Additional fields from discovery (for forward compatibility)
    #[serde(default, flatten)]
    pub additional_fields: HashMap<String, serde_json::Value>,
}

/// McpMux's OUTBOUND OAuth client registration WITH a backend MCP server.
///
/// When connecting to OAuth-protected servers (e.g., Cloudflare, Atlassian),
/// McpMux registers as an OAuth client with them via DCR.
///
/// This stores:
/// - The client_id McpMux received from their DCR
/// - The redirect_uri used during DCR (includes port)
/// - The server_url for AuthorizationManager creation
///
/// The redirect_uri is stored to detect port changes across app restarts.
/// If the callback server port changes, we must re-DCR since OAuth providers
/// validate redirect_uri exactly.
///
/// Separate from tokens (in credentials table) so:
/// - Logout clears tokens but keeps registration
/// - Re-auth uses existing client_id without new DCR (if port matches)
#[derive(Clone, Serialize, Deserialize)]
pub struct OutboundOAuthRegistration {
    /// Unique ID for this registration
    pub id: Uuid,

    /// Space ID
    pub space_id: Uuid,

    /// Server ID (from registry)
    pub server_id: String,

    /// Base URL used for OAuth discovery
    pub server_url: String,

    /// Client ID from Dynamic Client Registration
    pub client_id: String,

    /// Client secret from Dynamic Client Registration, when the authorization
    /// server issued one (a confidential client). It must be sent on every token
    /// request, including refreshes after an app restart. Stored encrypted, and
    /// never serialized.
    #[serde(default, skip_serializing)]
    pub client_secret: Option<String>,

    /// When `client_secret` expires (RFC 7591 `client_secret_expires_at`); `None`
    /// when it never expires or the server didn't say
    #[serde(default)]
    pub client_secret_expires_at: Option<DateTime<Utc>>,

    /// How the server registered the client to authenticate at the token endpoint
    /// (RFC 7591 `token_endpoint_auth_method`, e.g. `client_secret_post`); `None`
    /// when the server didn't say
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,

    /// Redirect URI used during DCR (e.g., "http://127.0.0.1:9876/callback")
    /// Must match when reusing client_id, otherwise re-DCR is needed.
    #[serde(default)]
    pub redirect_uri: Option<String>,

    /// Cached OAuth metadata from initial discovery.
    /// Stored to avoid RMCP's metadata discovery failures on non-spec-compliant servers.
    #[serde(default)]
    pub metadata: Option<StoredOAuthMetadata>,

    /// Whether this client was supplied by the user (pre-registered OAuth app /
    /// MCP Connector) rather than registered dynamically via DCR/CIMD.
    /// User-configured clients skip CIMD/DCR and are never silently deleted or
    /// replaced on port changes, token expiry, or `invalid_client` errors.
    #[serde(default)]
    pub user_configured: bool,

    /// Scopes to request for a user-configured client, space-separated, as set
    /// in the user's OAuth app. `None` requests the scopes the server
    /// advertises (as for DCR/CIMD clients).
    #[serde(default)]
    pub scopes: Option<String>,

    /// When the client was registered
    pub created_at: DateTime<Utc>,

    /// Last update time
    pub updated_at: DateTime<Utc>,
}

/// Safe metadata summary of an outbound OAuth client registration.
///
/// Structurally omits `client_secret` (exposing only `has_client_secret`) so
/// IPC commands, CLI responses, and logs can inspect configuration without
/// ever decrypting or transmitting the secret.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboundOAuthClientSummary {
    pub space_id: Uuid,
    pub server_id: String,
    pub server_url: String,
    pub client_id: String,
    pub has_client_secret: bool,
    pub token_endpoint_auth_method: Option<String>,
    pub redirect_uri: Option<String>,
    pub user_configured: bool,
    /// Scope override of a user-configured client (space-separated), if any.
    #[serde(default)]
    pub scopes: Option<String>,
}

impl OutboundOAuthClientSummary {
    /// Loopback host preferred by this registration (`"localhost"` or `"127.0.0.1"`).
    pub fn callback_host(&self) -> &'static str {
        callback_host_from_redirect_uri(self.redirect_uri.as_deref(), self.user_configured)
    }
}

impl From<OutboundOAuthRegistration> for OutboundOAuthClientSummary {
    fn from(reg: OutboundOAuthRegistration) -> Self {
        Self {
            space_id: reg.space_id,
            server_id: reg.server_id.clone(),
            server_url: reg.server_url.clone(),
            client_id: reg.client_id.clone(),
            has_client_secret: reg.client_secret.is_some(),
            token_endpoint_auth_method: reg.token_endpoint_auth_method.clone(),
            redirect_uri: reg.redirect_uri.clone(),
            user_configured: reg.user_configured,
            scopes: reg.scopes.clone(),
        }
    }
}

/// Extract the loopback callback host (`"localhost"` or `"127.0.0.1"`) recorded
/// in `redirect_uri`, falling back to `"localhost"` for user-configured clients
/// and `"127.0.0.1"` for DCR/CIMD clients.
pub fn callback_host_from_redirect_uri(
    redirect_uri: Option<&str>,
    user_configured: bool,
) -> &'static str {
    if let Some(uri) = redirect_uri {
        if let Ok(parsed) = url::Url::parse(uri) {
            if let Some(host) = parsed.host_str() {
                if let Some(canonical) = branding::normalize_oauth_callback_host(host) {
                    return canonical;
                }
            }
        }
    }
    if user_configured {
        branding::OAUTH_CALLBACK_HOST_LOCALHOST
    } else {
        branding::OAUTH_CALLBACK_HOST_LOOPBACK_IP
    }
}

/// Maximum accepted length for a user-supplied pre-registered OAuth `client_id`.
pub const MAX_OAUTH_CLIENT_ID_LEN: usize = 2048;

/// Maximum accepted length for a user-supplied pre-registered OAuth `client_secret`.
pub const MAX_OAUTH_CLIENT_SECRET_LEN: usize = 4096;

/// Validate and trim a user-supplied pre-registered OAuth `client_id`.
pub fn validate_preregistered_client_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("client_id is required".to_string());
    }
    if trimmed.len() > MAX_OAUTH_CLIENT_ID_LEN {
        return Err(format!(
            "client_id exceeds maximum length of {MAX_OAUTH_CLIENT_ID_LEN} bytes"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("client_id must not contain control characters".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validate a user-supplied pre-registered OAuth `client_secret`.
///
/// Rejects empty/whitespace-only inputs and control characters (such as CR/LF
/// or NUL) while preserving internal characters verbatim.
pub fn validate_preregistered_client_secret(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err(
            "client_secret cannot be empty; omit it to keep existing or use clear_client_secret"
                .to_string(),
        );
    }
    if raw.len() > MAX_OAUTH_CLIENT_SECRET_LEN {
        return Err(format!(
            "client_secret exceeds maximum length of {MAX_OAUTH_CLIENT_SECRET_LEN} bytes"
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err("client_secret must not contain control characters".to_string());
    }
    // Spaces around a pasted secret are never part of it
    Ok(raw.trim().to_string())
}

/// Validate and normalize an optional `token_endpoint_auth_method` override.
///
/// `None`, empty, and `"auto"` map to `Ok(None)` (auto-detect from the
/// authorization server's advertised `token_endpoint_auth_methods_supported`).
pub fn normalize_token_endpoint_auth_method(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) if value.eq_ignore_ascii_case("auto") => Ok(None),
        Some(value) if value.eq_ignore_ascii_case("client_secret_post") => {
            Ok(Some("client_secret_post".to_string()))
        }
        Some(value) if value.eq_ignore_ascii_case("client_secret_basic") => {
            Ok(Some("client_secret_basic".to_string()))
        }
        Some(value) if value.eq_ignore_ascii_case("none") => Ok(Some("none".to_string())),
        Some(other) => Err(format!(
            "unsupported token_endpoint_auth_method '{other}'; expected auto, client_secret_post, client_secret_basic, or none"
        )),
    }
}

/// Validate that the resolved `token_endpoint_auth_method` is consistent with
/// whether a `client_secret` is present.
pub fn validate_auth_method_secret_combination(
    auth_method: Option<&str>,
    has_secret: bool,
) -> Result<(), String> {
    match auth_method {
        Some("client_secret_post") | Some("client_secret_basic") if !has_secret => Err(format!(
            "client_secret is required when token_endpoint_auth_method is '{}'",
            auth_method.unwrap_or_default()
        )),
        Some("none") if has_secret => Err(
            "token_endpoint_auth_method 'none' cannot be combined with a client_secret".to_string(),
        ),
        _ => Ok(()),
    }
}

/// Maximum accepted length for a pre-registered client's scope override.
pub const MAX_OAUTH_SCOPES_LEN: usize = 4096;

/// Validate and normalize a pre-registered client's scope override.
///
/// Accepts scopes separated by whitespace, as RFC 6749 §3.3 defines. Each must
/// be a scope token (printable ASCII except space, `"` and `\`), which may
/// contain a comma. A scope starting or ending with a comma is refused: that
/// is a list like `read, write`, which must be separated by spaces.
/// Duplicates are dropped, order is kept. Returns the space-separated scopes, or `None`
/// when there are none (request the scopes the server advertises).
pub fn normalize_preregistered_scopes(raw: &str) -> Result<Option<String>, String> {
    if raw.len() > MAX_OAUTH_SCOPES_LEN {
        return Err(format!(
            "scopes exceed maximum length of {MAX_OAUTH_SCOPES_LEN} bytes"
        ));
    }
    let mut scopes: Vec<&str> = Vec::new();
    for scope in raw.split_whitespace() {
        if scope.starts_with(',') || scope.ends_with(',') {
            return Err(format!(
                "scope '{}' starts or ends with a comma; separate scopes with spaces",
                scope.escape_debug()
            ));
        }
        if let Some(bad) = scope
            .chars()
            .find(|&c| !matches!(c, '\x21' | '\x23'..='\x5B' | '\x5D'..='\x7E'))
        {
            return Err(format!(
                "scope '{}' contains an invalid character {:?}",
                scope.escape_debug(),
                bad
            ));
        }
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    Ok((!scopes.is_empty()).then(|| scopes.join(" ")))
}

/// Validate and normalize an optional loopback `redirect_host` choice for a
/// pre-registered OAuth client. Defaults to `"localhost"` when omitted.
pub fn normalize_preregistered_redirect_host(
    raw: Option<&str>,
    default_host: &'static str,
) -> Result<&'static str, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(default_host),
        Some(value) => branding::normalize_oauth_callback_host(value).ok_or_else(|| {
            format!("unsupported redirect_host '{value}'; expected 'localhost' or '127.0.0.1'")
        }),
    }
}

impl OutboundOAuthRegistration {
    /// Create a new registration from DCR response
    pub fn new(
        space_id: Uuid,
        server_id: impl Into<String>,
        server_url: impl Into<String>,
        client_id: impl Into<String>,
        redirect_uri: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            space_id,
            server_id: server_id.into(),
            server_url: server_url.into(),
            client_id: client_id.into(),
            client_secret: None,
            client_secret_expires_at: None,
            token_endpoint_auth_method: None,
            redirect_uri: Some(redirect_uri.into()),
            metadata: None,
            user_configured: false,
            scopes: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Create a new registration with metadata
    pub fn with_metadata(
        space_id: Uuid,
        server_id: impl Into<String>,
        server_url: impl Into<String>,
        client_id: impl Into<String>,
        redirect_uri: impl Into<String>,
        metadata: StoredOAuthMetadata,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            space_id,
            server_id: server_id.into(),
            server_url: server_url.into(),
            client_id: client_id.into(),
            client_secret: None,
            client_secret_expires_at: None,
            token_endpoint_auth_method: None,
            redirect_uri: Some(redirect_uri.into()),
            metadata: Some(metadata),
            user_configured: false,
            scopes: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Mark whether this registration was supplied by the user (pre-registered)
    pub fn with_user_configured(mut self, user_configured: bool) -> Self {
        self.user_configured = user_configured;
        self
    }

    /// Set the scopes to request (space-separated); `None` requests the
    /// scopes the server advertises
    pub fn with_scopes(mut self, scopes: Option<String>) -> Self {
        self.scopes = scopes;
        self
    }

    /// The scope override of a user-configured client, split into scopes.
    /// `None` when the client has none, or isn't user-configured.
    pub fn scope_override(&self) -> Option<Vec<String>> {
        if !self.user_configured {
            return None;
        }
        self.scopes
            .as_deref()
            .map(|scopes| scopes.split_whitespace().map(str::to_string).collect())
            .filter(|scopes: &Vec<String>| !scopes.is_empty())
    }

    /// Loopback host preferred by this registration (`"localhost"` or `"127.0.0.1"`).
    pub fn callback_host(&self) -> &'static str {
        callback_host_from_redirect_uri(self.redirect_uri.as_deref(), self.user_configured)
    }

    /// Set the client secret issued by Dynamic Client Registration
    pub fn with_client_secret(mut self, client_secret: Option<String>) -> Self {
        self.client_secret = client_secret;
        self
    }

    /// Set when the client secret expires
    pub fn with_client_secret_expires_at(mut self, expires_at: Option<DateTime<Utc>>) -> Self {
        self.client_secret_expires_at = expires_at;
        self
    }

    /// Set the token endpoint auth method the server registered the client with
    pub fn with_token_endpoint_auth_method(mut self, method: Option<String>) -> Self {
        self.token_endpoint_auth_method = method;
        self
    }

    /// Whether the client secret has expired by `at`. A client without a secret
    /// or without an expiry never expires.
    pub fn client_secret_expired_by(&self, at: DateTime<Utc>) -> bool {
        self.client_secret.is_some()
            && self
                .client_secret_expires_at
                .is_some_and(|expires_at| expires_at <= at)
    }

    /// Check if this registration can be reused with the given redirect_uri
    pub fn matches_redirect_uri(&self, redirect_uri: &str) -> bool {
        self.redirect_uri
            .as_ref()
            .map(|r| r == redirect_uri)
            .unwrap_or(false)
    }
}

/// Redacts `client_secret` so the registration can be logged with `{:?}`.
impl std::fmt::Debug for OutboundOAuthRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundOAuthRegistration")
            .field("id", &self.id)
            .field("space_id", &self.space_id)
            .field("server_id", &self.server_id)
            .field("server_url", &self.server_url)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[redacted]"),
            )
            .field("client_secret_expires_at", &self.client_secret_expires_at)
            .field(
                "token_endpoint_auth_method",
                &self.token_endpoint_auth_method,
            )
            .field("redirect_uri", &self.redirect_uri)
            .field("metadata", &self.metadata)
            .field("user_configured", &self.user_configured)
            .field("scopes", &self.scopes)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// Wipes this copy of the secret. Best effort: copies made elsewhere (when it
/// was decrypted or deserialized, or handed to the OAuth libraries) are not.
impl Drop for OutboundOAuthRegistration {
    fn drop(&mut self) {
        if let Some(ref mut secret) = self.client_secret {
            secret.zeroize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_client_secret() {
        let reg = OutboundOAuthRegistration::new(
            Uuid::new_v4(),
            "server",
            "https://mcp.example.com/mcp",
            "client-123",
            "http://127.0.0.1:45819/oauth2redirect",
        )
        .with_client_secret(Some("s3cr3t-value".to_string()));

        let debug = format!("{:?}", reg);
        assert!(!debug.contains("s3cr3t-value"), "secret leaked: {debug}");
        assert!(debug.contains("[redacted]"));
        assert!(debug.contains("client-123"));
    }

    #[test]
    fn debug_output_shows_missing_client_secret_as_none() {
        let reg = OutboundOAuthRegistration::new(
            Uuid::new_v4(),
            "server",
            "https://mcp.example.com/mcp",
            "client-123",
            "http://127.0.0.1:45819/oauth2redirect",
        );

        assert!(format!("{:?}", reg).contains("client_secret: None"));
    }

    fn registration() -> OutboundOAuthRegistration {
        OutboundOAuthRegistration::new(
            Uuid::new_v4(),
            "server",
            "https://mcp.example.com/mcp",
            "client-123",
            "http://127.0.0.1:45819/oauth2redirect",
        )
    }

    #[test]
    fn serialization_omits_client_secret() {
        let reg = registration().with_client_secret(Some("s3cr3t-value".to_string()));

        let json = serde_json::to_string(&reg).unwrap();
        assert!(!json.contains("s3cr3t-value"), "secret serialized: {json}");
        assert!(!json.contains("\"client_secret\""));
        assert!(json.contains("client-123"));
    }

    #[test]
    fn client_secret_expiry() {
        let now = Utc::now();
        let hour = chrono::Duration::hours(1);
        let secret = Some("s3cr3t-value".to_string());

        // No secret, or a secret without an expiry, never expires
        assert!(!registration().client_secret_expired_by(now + hour));
        assert!(!registration()
            .with_client_secret(secret.clone())
            .client_secret_expired_by(now + hour));

        let expiring = registration()
            .with_client_secret(secret)
            .with_client_secret_expires_at(Some(now));
        assert!(!expiring.client_secret_expired_by(now - hour));
        assert!(expiring.client_secret_expired_by(now));
        assert!(expiring.client_secret_expired_by(now + hour));

        // An expiry without a secret (e.g. a stale field) doesn't count
        assert!(!registration()
            .with_client_secret_expires_at(Some(now - hour))
            .client_secret_expired_by(now));
    }

    #[test]
    fn callback_host_respects_redirect_uri_and_user_configured_default() {
        let dcr = registration();
        assert_eq!(dcr.callback_host(), "127.0.0.1");

        let user_localhost = OutboundOAuthRegistration::new(
            Uuid::new_v4(),
            "hubspot",
            "https://mcp.hubspot.com/",
            "client-id",
            "http://localhost:45819/oauth2redirect",
        )
        .with_user_configured(true);
        assert_eq!(user_localhost.callback_host(), "localhost");

        let user_ip = OutboundOAuthRegistration::new(
            Uuid::new_v4(),
            "custom",
            "https://mcp.example.com/",
            "client-id",
            "http://127.0.0.1:45819/oauth2redirect",
        )
        .with_user_configured(true);
        assert_eq!(user_ip.callback_host(), "127.0.0.1");

        let mut user_no_uri = user_localhost.clone();
        user_no_uri.redirect_uri = None;
        assert_eq!(user_no_uri.callback_host(), "localhost");
    }

    #[test]
    fn scope_override_normalization_and_use() {
        assert_eq!(normalize_preregistered_scopes("").unwrap(), None);
        assert_eq!(normalize_preregistered_scopes(" \t\n ").unwrap(), None);
        assert_eq!(
            normalize_preregistered_scopes(
                "crm.objects.contacts.read oauth\n crm.objects.contacts.read"
            )
            .unwrap()
            .as_deref(),
            Some("crm.objects.contacts.read oauth")
        );
        // A comma inside a scope token is part of it (RFC 6749 §3.3)...
        assert_eq!(
            normalize_preregistered_scopes("read:items,write openid")
                .unwrap()
                .as_deref(),
            Some("read:items,write openid")
        );
        // ...but a comma-separated list is refused rather than sent as one scope
        // ending in a comma
        assert!(normalize_preregistered_scopes("read, write").is_err());
        assert!(normalize_preregistered_scopes("read ,write").is_err());
        assert!(normalize_preregistered_scopes(",").is_err());
        assert_eq!(
            normalize_preregistered_scopes("api://app-id/user_impersonation offline_access")
                .unwrap()
                .as_deref(),
            Some("api://app-id/user_impersonation offline_access")
        );
        assert!(normalize_preregistered_scopes("bad\"scope").is_err());
        assert!(normalize_preregistered_scopes("caf\u{e9}").is_err());
        assert!(normalize_preregistered_scopes(&"a".repeat(MAX_OAUTH_SCOPES_LEN + 1)).is_err());

        let user = registration()
            .with_user_configured(true)
            .with_scopes(Some("a b".to_string()));
        assert_eq!(
            user.scope_override(),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        // Only a user-configured client's override counts
        let dcr = registration().with_scopes(Some("a b".to_string()));
        assert_eq!(dcr.scope_override(), None);
        assert_eq!(
            registration().with_user_configured(true).scope_override(),
            None
        );
    }

    #[test]
    fn summary_omits_raw_secret() {
        let reg = registration()
            .with_client_secret(Some("super-secret-value".to_string()))
            .with_user_configured(true);
        let summary = OutboundOAuthClientSummary::from(reg);
        assert!(summary.has_client_secret);
        assert!(summary.user_configured);
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains("super-secret-value"));
        assert!(json.contains("\"has_client_secret\":true"));
    }

    #[test]
    fn preregistered_validation_helpers() {
        assert_eq!(
            validate_preregistered_client_id("  abc-123  ").unwrap(),
            "abc-123"
        );
        assert!(validate_preregistered_client_id("   ").is_err());
        assert!(validate_preregistered_client_id("abc\ndef").is_err());

        assert_eq!(
            validate_preregistered_client_secret("s3cr3t!").unwrap(),
            "s3cr3t!"
        );
        assert!(validate_preregistered_client_secret("   ").is_err());
        assert!(validate_preregistered_client_secret("line1\nline2").is_err());

        assert_eq!(normalize_token_endpoint_auth_method(None).unwrap(), None);
        assert_eq!(
            normalize_token_endpoint_auth_method(Some("AUTO")).unwrap(),
            None
        );
        assert_eq!(
            normalize_token_endpoint_auth_method(Some("client_secret_post")).unwrap(),
            Some("client_secret_post".to_string())
        );
        assert_eq!(
            normalize_token_endpoint_auth_method(Some("client_secret_basic")).unwrap(),
            Some("client_secret_basic".to_string())
        );
        assert_eq!(
            normalize_token_endpoint_auth_method(Some("none")).unwrap(),
            Some("none".to_string())
        );
        assert!(normalize_token_endpoint_auth_method(Some("private_key_jwt")).is_err());

        assert!(validate_auth_method_secret_combination(None, false).is_ok());
        assert!(validate_auth_method_secret_combination(None, true).is_ok());
        assert!(validate_auth_method_secret_combination(Some("client_secret_post"), true).is_ok());
        assert!(
            validate_auth_method_secret_combination(Some("client_secret_post"), false).is_err()
        );
        assert!(validate_auth_method_secret_combination(Some("none"), false).is_ok());
        assert!(validate_auth_method_secret_combination(Some("none"), true).is_err());

        assert_eq!(
            normalize_preregistered_redirect_host(None, "localhost").unwrap(),
            "localhost"
        );
        assert_eq!(
            normalize_preregistered_redirect_host(Some("127.0.0.1"), "localhost").unwrap(),
            "127.0.0.1"
        );
        assert!(normalize_preregistered_redirect_host(Some("evil.example"), "localhost").is_err());
    }
}
