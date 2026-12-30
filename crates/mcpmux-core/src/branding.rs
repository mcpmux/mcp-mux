//! Centralized branding constants
//!
//! All product naming comes from this module.
//! Generated from branding.toml at build time.
//!
//! # Usage
//!
//! ```rust
//! use mcpmux_core::branding;
//!
//! // Access constants directly
//! println!("App: {}", branding::DISPLAY_NAME);
//!
//! // Use helper functions
//! let prefix = branding::deep_link_prefix(); // "mcpmux://"
//! let url = branding::api_url("/v1/servers");
//! ```

// Include generated constants from build.rs
include!(concat!(env!("OUT_DIR"), "/branding_generated.rs"));

/// Get the deep link URL prefix (e.g., "mcpmux://")
pub fn deep_link_prefix() -> String {
    format!("{}://", DEEP_LINK_SCHEME)
}

/// Check if a URL is a deep link for this app
pub fn is_deep_link(url: &str) -> bool {
    url.starts_with(&format!("{}://", DEEP_LINK_SCHEME))
}

/// Get the full API URL for a path
///
/// # Example
/// ```ignore
/// let url = branding::api_url("/v1/servers");
/// // Returns: "https://api.mcpmux.com/v1/servers"
/// ```
pub fn api_url(path: &str) -> String {
    format!("https://{}/{}", API_DOMAIN, path.trim_start_matches('/'))
}

/// Get the schema URL for a schema name
///
/// # Example
/// ```ignore
/// let url = branding::schema_url("server-definition.json");
/// // Returns: "https://mcpmux.com/schemas/server-definition.json"
/// ```
pub fn schema_url(schema_name: &str) -> String {
    format!("https://{}/schemas/{}", DOMAIN, schema_name)
}

/// Get the window title with suffix
///
/// # Example
/// ```ignore
/// let title = branding::window_title("Settings");
/// // Returns: "McpMux — Settings"
/// ```
pub fn window_title(suffix: &str) -> String {
    format!("{} — {}", DISPLAY_NAME, suffix)
}

/// Get the OAuth callback URI using loopback interface redirect
///
/// Per RFC 8252 Section 7.3, loopback interface redirection uses:
/// `http://127.0.0.1:{port}/oauth2redirect`
///
/// This is the most compatible method for native app OAuth as:
/// - Enterprise security systems don't block loopback addresses
/// - No custom URL scheme registration required
/// - Works universally across all OAuth providers
///
/// The port is dynamic and assigned at runtime. This function returns
/// the base path pattern; the full URL with port is constructed during
/// the OAuth flow.
///
/// Note: We use 127.0.0.1 (not localhost) per RFC 8252 recommendation
/// to avoid DNS resolution issues and firewall interference.
///
/// # Example
/// ```ignore
/// let path = branding::oauth_callback_path();
/// // Returns: "/oauth2redirect"
/// // Full URL example: "http://127.0.0.1:9876/oauth2redirect"
/// ```
pub fn oauth_callback_path() -> &'static str {
    "/oauth2redirect"
}

/// Get the OAuth client name for outbound DCR registration
///
/// This is a simple, user-friendly name shown during OAuth consent.
/// Uses a single consistent name (not per-server) to keep DCR registrations clean.
///
/// # Example
/// ```ignore
/// let name = branding::outbound_oauth_client_name();
/// // Returns: "McpMux"
/// ```
pub fn outbound_oauth_client_name() -> &'static str {
    DISPLAY_NAME
}

/// Build the OAuth client name for DCR with optional space name
///
/// When a space name is provided, returns "McpMux (Space Name)" to help users
/// identify which space a registration belongs to when viewing authorized apps.
///
/// # Example
/// ```ignore
/// let name = branding::outbound_oauth_client_name_for_space(Some("Work"));
/// // Returns: "McpMux (Work)"
///
/// let name = branding::outbound_oauth_client_name_for_space(None);
/// // Returns: "McpMux"
/// ```
pub fn outbound_oauth_client_name_for_space(space_name: Option<&str>) -> String {
    match space_name {
        Some(name) if !name.is_empty() => format!("{} ({})", DISPLAY_NAME, name),
        _ => DISPLAY_NAME.to_string(),
    }
}

/// Get the Client ID Metadata Document (CIMD) URL for outbound OAuth
///
/// When a remote authorization server advertises
/// `client_id_metadata_document_supported: true`, this URL is sent as the
/// `client_id` instead of performing Dynamic Client Registration. The server
/// fetches the document to verify the client's name and loopback redirect URIs,
/// so the document must stay published at exactly this URL.
///
/// # Example
/// ```ignore
/// let url = branding::outbound_oauth_client_metadata_url();
/// // Returns: "https://mcpmux.com/oauth/client-metadata.json"
/// ```
pub fn outbound_oauth_client_metadata_url() -> String {
    format!("https://{}/oauth/client-metadata.json", DOMAIN)
}

/// Get the homepage URL McpMux reports as `client_uri` for outbound OAuth
///
/// Sent in Dynamic Client Registration (RFC 7591) so a consent page can link to
/// McpMux. Must match `client_uri` in the published Client ID Metadata Document.
///
/// # Example
/// ```ignore
/// let url = branding::outbound_oauth_client_uri();
/// // Returns: "https://mcpmux.com"
/// ```
pub fn outbound_oauth_client_uri() -> String {
    format!("https://{}", DOMAIN)
}

/// Get the logo URL McpMux reports as `logo_uri` for outbound OAuth
///
/// Sent in Dynamic Client Registration (RFC 7591) so the authorization server's
/// consent page shows McpMux's logo. Must match `logo_uri` in the published
/// Client ID Metadata Document.
///
/// # Example
/// ```ignore
/// let url = branding::outbound_oauth_logo_uri();
/// // Returns: "https://mcpmux.com/logo.svg"
/// ```
pub fn outbound_oauth_logo_uri() -> String {
    format!("https://{}/logo.svg", DOMAIN)
}

/// Default preferred port for OAuth callbacks (adjacent to gateway port)
///
/// Uses a high port number to avoid conflicts:
/// - Adjacent to gateway port (45818) for easy identification
/// - Well above common service ports (0-10000)
/// - Falls back to dynamic port if unavailable, then persists that port
pub const DEFAULT_OAUTH_CALLBACK_PORT: u16 = 45819;

/// Loopback host constants for outbound OAuth callback URLs.
///
/// CIMD and DCR use `127.0.0.1` per RFC 8252 Section 7.3 (matching the
/// published Client ID Metadata Document). Pre-registered (user-supplied)
/// OAuth apps often require `localhost` because providers like HubSpot reject
/// raw IP addresses in registered redirect URLs.
pub const OAUTH_CALLBACK_HOST_LOCALHOST: &str = "localhost";
pub const OAUTH_CALLBACK_HOST_LOOPBACK_IP: &str = "127.0.0.1";

/// Validate and canonicalize a loopback host choice for an outbound OAuth
/// redirect URI. Only `"localhost"` and `"127.0.0.1"` are accepted.
pub fn normalize_oauth_callback_host(host: &str) -> Option<&'static str> {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case(OAUTH_CALLBACK_HOST_LOCALHOST) {
        Some(OAUTH_CALLBACK_HOST_LOCALHOST)
    } else if trimmed == OAUTH_CALLBACK_HOST_LOOPBACK_IP {
        Some(OAUTH_CALLBACK_HOST_LOOPBACK_IP)
    } else {
        None
    }
}

/// Build a complete OAuth callback URI for a specific loopback host and port.
pub fn oauth_callback_uri_for_host(host: &str, port: u16) -> String {
    let canonical = normalize_oauth_callback_host(host).unwrap_or(OAUTH_CALLBACK_HOST_LOOPBACK_IP);
    format!("http://{}:{}{}", canonical, port, oauth_callback_path())
}

/// Build a complete OAuth callback URI using `localhost` (for pre-registered
/// OAuth clients on providers that reject raw IP addresses such as HubSpot).
pub fn oauth_localhost_callback_uri_with_port(port: u16) -> String {
    oauth_callback_uri_for_host(OAUTH_CALLBACK_HOST_LOCALHOST, port)
}

/// Build a complete OAuth callback URI for loopback redirect
///
/// # Arguments
/// * `port` - The ephemeral port the callback server is listening on
///
/// # Example
/// ```ignore
/// let uri = branding::oauth_callback_uri_with_port(9876);
/// // Returns: "http://127.0.0.1:9876/oauth2redirect"
/// ```
pub fn oauth_callback_uri_with_port(port: u16) -> String {
    oauth_callback_uri_for_host(OAUTH_CALLBACK_HOST_LOOPBACK_IP, port)
}

// =============================================================================
// Gateway Port Service (re-exports)
// =============================================================================

pub use crate::service::{
    allocate_dynamic_port, is_port_available, GatewayPortService, PortAllocationError,
    PortResolution, DEFAULT_GATEWAY_PORT,
};

// =============================================================================
// App Settings (re-exports)
// =============================================================================

pub use crate::service::{keys as settings_keys, AppSettingsService};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constants_populated() {
        assert!(!DISPLAY_NAME.is_empty());
        assert!(IDENTIFIER.starts_with("com."));
        assert!(!DEEP_LINK_SCHEME.is_empty());
        assert!(!DOMAIN.is_empty());
        assert!(!API_DOMAIN.is_empty());
        assert!(!KEYCHAIN_SERVICE.is_empty());
        assert!(!LOG_PREFIX.is_empty());
    }

    #[test]
    fn test_deep_link_prefix() {
        let prefix = deep_link_prefix();
        assert!(prefix.ends_with("://"));
        assert_eq!(prefix, format!("{}://", DEEP_LINK_SCHEME));
    }

    #[test]
    fn test_is_deep_link() {
        let scheme = DEEP_LINK_SCHEME;
        assert!(is_deep_link(&format!("{}://authorize", scheme)));
        assert!(is_deep_link(&format!("{}://callback?code=123", scheme)));
        assert!(!is_deep_link("https://example.com"));
        assert!(!is_deep_link("http://localhost:3000"));
    }

    #[test]
    fn test_api_url() {
        let url = api_url("/v1/servers");
        assert!(url.starts_with("https://"));
        assert!(url.contains(API_DOMAIN));
        assert!(url.ends_with("/v1/servers"));

        // Test without leading slash
        let url2 = api_url("v1/servers");
        assert_eq!(url, url2);
    }

    #[test]
    fn test_schema_url() {
        let url = schema_url("server-definition.json");
        assert!(url.starts_with("https://"));
        assert!(url.contains(DOMAIN));
        assert!(url.contains("/schemas/"));
        assert!(url.ends_with("server-definition.json"));
    }

    #[test]
    fn test_window_title() {
        let title = window_title("Settings");
        assert!(title.contains(DISPLAY_NAME));
        assert!(title.contains("Settings"));
    }

    #[test]
    fn test_oauth_callback_path() {
        let path = oauth_callback_path();
        assert!(path.starts_with('/'));
        assert_eq!(path, "/oauth2redirect");
    }

    #[test]
    fn test_oauth_callback_uri_with_port() {
        let uri = oauth_callback_uri_with_port(9876);
        assert!(uri.starts_with("http://127.0.0.1:"));
        assert!(uri.contains(":9876"));
        assert!(uri.ends_with("/oauth2redirect"));
        assert_eq!(uri, "http://127.0.0.1:9876/oauth2redirect");
    }

    #[test]
    fn test_oauth_callback_host_helpers() {
        assert_eq!(
            oauth_localhost_callback_uri_with_port(45819),
            "http://localhost:45819/oauth2redirect"
        );
        assert_eq!(
            oauth_callback_uri_for_host("LOCALHOST", 45819),
            "http://localhost:45819/oauth2redirect"
        );
        assert_eq!(
            oauth_callback_uri_for_host("127.0.0.1", 45819),
            "http://127.0.0.1:45819/oauth2redirect"
        );
        // Arbitrary hosts are rejected and fall back safely to loopback IP
        assert_eq!(normalize_oauth_callback_host("evil.example"), None);
        assert_eq!(normalize_oauth_callback_host("0.0.0.0"), None);
        assert_eq!(
            oauth_callback_uri_for_host("evil.example", 45819),
            "http://127.0.0.1:45819/oauth2redirect"
        );
    }

    #[test]
    fn test_outbound_oauth_client_metadata_url() {
        // SEP-991 / CIMD: the client_id must be an https URL with a non-root path
        // and no query or fragment
        let url = outbound_oauth_client_metadata_url();
        assert_eq!(
            url,
            format!("https://{}/oauth/client-metadata.json", DOMAIN)
        );
        let path = url
            .strip_prefix(&format!("https://{}", DOMAIN))
            .expect("https scheme on the branding domain");
        assert!(path.len() > 1 && path.starts_with('/'));
        assert!(!url.contains('?') && !url.contains('#'));
    }

    #[test]
    fn test_outbound_oauth_client_identity_matches_published_metadata() {
        // DCR sends these as client_uri / logo_uri, and CIMD servers read them from
        // the published document (mcpmux.discover.ui/public/oauth/client-metadata.json),
        // so a consent page shows the same identity either way. The document lives in
        // another repo, so its values are copied here: change both together.
        // A rebranded build publishes its own document.
        if DOMAIN != "mcpmux.com" {
            return;
        }
        assert_eq!(outbound_oauth_client_uri(), "https://mcpmux.com");
        assert_eq!(outbound_oauth_logo_uri(), "https://mcpmux.com/logo.svg");
        assert_eq!(
            outbound_oauth_client_metadata_url(),
            "https://mcpmux.com/oauth/client-metadata.json"
        );
    }

    #[test]
    fn test_default_gateway_port_reexport() {
        assert_eq!(DEFAULT_GATEWAY_PORT, 45818);
    }
}
