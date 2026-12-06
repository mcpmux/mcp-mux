//! OAuth Middleware for rmcp Integration
//!
//! This middleware extracts OAuth Bearer tokens, verifies JWTs, resolves spaces,
//! and injects OAuthContext into request extensions for use by ServerHandler.
//!
//! Uses TraceContext from logging_middleware for request correlation.

use axum::{
    body::Body,
    http::{header, Request, Response, StatusCode},
    middleware::Next,
    response::IntoResponse,
};
use std::sync::Arc;
use tracing::{debug, info, warn};

use super::origin_guard::is_allowed_origin;
use crate::auth::validate_access_token;
use crate::logging::TraceContext;
use crate::server::ServiceContainer;

/// Largest `/mcp` request body read into memory (tool arguments included).
pub const MAX_MCP_REQUEST_BODY: usize = 32 * 1024 * 1024;

/// Synthetic client identity used when system-wide inbound auth is disabled and
/// a connection arrives without a (valid) Bearer token. The resolver confines it
/// to the default Space.
use crate::services::ANONYMOUS_CLIENT_ID;

/// OAuth middleware for MCP endpoints using rmcp
///
/// Extracts Bearer token → Verifies JWT → Resolves space → Injects OAuthContext
pub async fn mcp_oauth_middleware(
    axum::extract::State(services): axum::extract::State<Arc<ServiceContainer>>,
    mut request: Request<Body>,
    next: Next,
) -> Response<Body> {
    // Skip auth for OPTIONS (CORS preflight)
    if request.method() == axum::http::Method::OPTIONS {
        return next.run(request).await;
    }

    // Get or create trace context from upstream middleware
    let trace_id = request
        .extensions()
        .get::<TraceContext>()
        .map(|ctx| ctx.trace_id.clone())
        .unwrap_or_else(|| "??????".to_string());

    // Keep web pages out: a browser tab can reach localhost, and it marks its
    // requests with an `Origin` header native MCP clients never send. Checked
    // before auth so it holds whether or not access keys are required.
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let public_base_url = services.gateway_state.read().await.public_base_url.clone();
        let allowed = origin
            .to_str()
            .is_ok_and(|o| is_allowed_origin(o, public_base_url.as_deref()));
        if !allowed {
            warn!(
                trace_id = %trace_id,
                origin = ?origin,
                "Blocked a browser request from a web page"
            );
            return (
                StatusCode::FORBIDDEN,
                "McpMux only accepts connections from apps on this computer; \
                 requests from web pages are blocked.",
            )
                .into_response();
        }
    }

    // Advertise the address the client actually reached us on (or the configured
    // public base URL) so a gateway bound to 0.0.0.0 returns a resource-metadata
    // URL the remote client can resolve — see `effective_base_url`.
    let base_url = {
        let state = services.gateway_state.read().await;
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok());
        crate::server::effective_base_url(
            state.public_base_url.as_deref(),
            state.network_bind,
            host,
            &state.base_url,
        )
    };

    // System-wide inbound auth can be disabled (localhost-only convenience):
    // when off, a connection is accepted without a Bearer token and routed by
    // the workspace header / default space. A valid token is still honored when
    // present, so flipping the setting never breaks an already-configured
    // client. Default is auth-required.
    let require_auth = !services.gateway_state.read().await.auth_disabled();

    let auth_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let token = auth_header
        .as_deref()
        .and_then(|v| v.strip_prefix("Bearer "));

    // Verify the Bearer token whenever one is present. Only access tokens are
    // accepted, and only while their client is still registered and approved:
    // deleting a client in the desktop app cuts off its tokens immediately.
    let claims = match token {
        Some(token) => {
            let jwt_secret = {
                let state = services.gateway_state.read().await;
                state.get_jwt_secret().map(|s| s.to_vec())
            };
            match jwt_secret {
                Some(secret) => validate_access_token(token, &secret),
                None => {
                    warn!(trace_id = %trace_id, "JWT secret not configured");
                    None
                }
            }
        }
        None => None,
    };
    let claims = match claims {
        Some(claims) => match services
            .dependencies
            .inbound_client_repo
            .get_client(&claims.client_id)
            .await
        {
            Ok(Some(client)) if client.approved => Some(claims),
            Ok(_) => {
                warn!(
                    trace_id = %trace_id,
                    client_id = %claims.client_id,
                    "Rejected a token for a client that is unknown or not approved"
                );
                None
            }
            Err(e) => {
                warn!(trace_id = %trace_id, "Client lookup failed: {}", e);
                None
            }
        },
        None => None,
    };

    // If there's no valid JWT, a presented Bearer may instead be a long-lived
    // API key (host-issued, for headless/remote clients) — validate it directly
    // to a client_id so a remote client can authenticate with no interactive
    // consent (the OAuth consent deep link only works on the host).
    let api_key_client_id = if claims.is_none() {
        match token {
            Some(tok) => match services
                .dependencies
                .inbound_client_repo
                .validate_api_key(tok)
                .await
            {
                Ok(result) => result.map(|auth| auth.client_id),
                Err(e) => {
                    warn!(trace_id = %trace_id, "API key validation error: {}", e);
                    None
                }
            },
            None => None,
        }
    } else {
        None
    };

    // Resolve (client_id, space_id) from the authenticated identity (JWT or API
    // key); when auth is disabled, fall back to an anonymous identity on the
    // default space.
    let authed_client_id = claims.map(|c| c.client_id).or(api_key_client_id);
    let (client_id, space_id) = if let Some(cid) = authed_client_id {
        match services
            .space_resolver_service
            .resolve_space_for_client(&cid)
            .await
        {
            Ok(id) => (cid, id),
            Err(e) => {
                warn!(
                    trace_id = %trace_id,
                    client_id = %cid,
                    "Failed to resolve space: {}", e
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to resolve space: {}", e),
                )
                    .into_response();
            }
        }
    } else if require_auth {
        // No valid token and auth is required → 401 with the specific reason.
        let msg = match auth_header.as_deref() {
            None => "Missing Authorization header",
            Some(v) if !v.starts_with("Bearer ") => "Authorization header must use Bearer scheme",
            _ => "Invalid token",
        };
        warn!(trace_id = %trace_id, "{}", msg);
        return unauthorized_response(&base_url, msg);
    } else {
        // Auth disabled → accept anonymously on the default space. Routing
        // still prefers the workspace header (pinned below) → binding.
        match services.dependencies.space_repo.get_default().await {
            Ok(Some(space)) => (ANONYMOUS_CLIENT_ID.to_string(), space.id),
            Ok(None) => {
                warn!(trace_id = %trace_id, "Auth disabled but no default space configured");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "No default space configured",
                )
                    .into_response();
            }
            Err(e) => {
                warn!(trace_id = %trace_id, "Failed to resolve default space: {}", e);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to resolve default space: {}", e),
                )
                    .into_response();
            }
        }
    };

    // Inject OAuth context via custom headers (rmcp will preserve these)
    request.headers_mut().insert(
        "x-mcpmux-client-id",
        client_id.parse().expect("valid header value"),
    );
    request.headers_mut().insert(
        "x-mcpmux-space-id",
        space_id.to_string().parse().expect("valid header value"),
    );

    // Pin an explicit workspace root advertised by the client via the
    // `X-Mcpmux-Workspace` header (injected by McpMux's per-workspace client
    // configs). It shadows the client's MCP-reported roots in the resolver, so
    // a connection routes to its workspace binding even when the client never
    // reports `roots` or reports a stale one (e.g. Cursor sharing one MCP host
    // across windows). Unlike client/space id above, this header is
    // client-asserted — the same trust model as MCP roots: any approved local
    // client can claim any binding (see FeatureSetResolver trust model). Keyed
    // by the `mcp-session-id` the client echoes on every post-initialize
    // request (the same key the handler stores reported roots under).
    let pin = {
        let headers = request.headers();
        let sid = headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let ws = headers
            .get("x-mcpmux-workspace")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        sid.zip(ws)
    };
    // Extract MCP method from body if POST
    let mcp_method = if request.method() == axum::http::Method::POST {
        use axum::body::to_bytes;

        let (parts, body) = request.into_parts();

        match to_bytes(body, MAX_MCP_REQUEST_BODY).await {
            Ok(body_bytes) => {
                let method = crate::server::logging_middleware::extract_mcp_method(&body_bytes);

                // Log single consolidated entry line
                info!(
                    trace_id = %trace_id,
                    client = %&client_id[..client_id.len().min(12)],
                    space = %&space_id.to_string()[..8],
                    method = method.as_deref().unwrap_or("-"),
                    "→ MCP"
                );

                // Reconstruct the request
                request = axum::http::Request::from_parts(parts, Body::from(body_bytes));
                method
            }
            Err(e) => {
                warn!(trace_id = %trace_id, "Failed to read body: {}", e);
                let too_large = std::error::Error::source(&e)
                    .is_some_and(|s| s.is::<http_body_util::LengthLimitError>());
                if too_large {
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!("MCP request body exceeds {MAX_MCP_REQUEST_BODY} bytes"),
                    )
                        .into_response();
                }
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to read request body: {}", e),
                )
                    .into_response();
            }
        }
    } else {
        // GET request (SSE stream)
        debug!(trace_id = %trace_id, "SSE stream request");
        None
    };

    // Pin just before the request goes on, and take a new pin back if the
    // request fails: rmcp rejects made-up session ids, which must not fill
    // the pin map. Never pin on `server/discover` probes either.
    let newly_pinned = if mcp_method.as_deref() == Some("server/discover") {
        false
    } else {
        match &pin {
            Some((sid, ws)) => services.session_roots.set_pinned(sid, ws),
            None => false,
        }
    };

    let response = next.run(request).await;

    if newly_pinned && !response.status().is_success() {
        if let Some((sid, _)) = &pin {
            services.session_roots.unpin(sid);
        }
    }

    // Log errors only
    let status = response.status();
    if status.is_server_error() || status.is_client_error() {
        warn!(
            trace_id = %trace_id,
            status = %status,
            client = %client_id,
            method = mcp_method.as_deref().unwrap_or("-"),
            "← MCP error"
        );
    }

    response
}

/// Generate unauthorized response with RFC 9728 protected-resource discovery.
fn unauthorized_response(base_url: &str, message: &str) -> Response<Body> {
    let resource_metadata_url = format!(
        "{}/.well-known/oauth-protected-resource/mcp",
        base_url.trim_end_matches('/')
    );
    let www_authenticate = format!(
        r#"Bearer realm="McpMux Gateway", error="invalid_token", error_description="{}", resource_metadata="{}""#,
        message, resource_metadata_url
    );
    let body = serde_json::json!({
        "error": "invalid_token",
        "error_description": message,
        "resource_metadata": resource_metadata_url,
    });

    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, www_authenticate)],
        axum::Json(body),
    )
        .into_response()
}
