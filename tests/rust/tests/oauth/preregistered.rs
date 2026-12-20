//! Pre-registered (user-supplied) OAuth client integration tests (issue #306)
//!
//! Remote MCP servers such as HubSpot Remote MCP (`https://mcp.hubspot.com/`) do
//! not support Dynamic Client Registration (RFC 7591) or Client ID Metadata
//! Documents (CIMD). Users create an OAuth app / MCP Connector with the provider,
//! register McpMux's loopback Redirect URL (`http://localhost:<port>/oauth2redirect`),
//! and store the resulting `client_id` + optional `client_secret` in McpMux.

use std::sync::Arc;
use std::time::Duration;

use mcpmux_core::{
    branding, CredentialRepository, CredentialType, OutboundOAuthRegistration,
    OutboundOAuthRepository, SpaceRepository,
};
use mcpmux_gateway::{OAuthCompleteEvent, OAuthInitResult, OutboundOAuthManager};
use mcpmux_storage::{
    generate_master_key, Database, FieldEncryptor, SqliteCredentialRepository,
    SqliteOutboundOAuthRepository, SqliteSpaceRepository,
};
use tests::fixtures;
use tests::mocks::{MockCredentialRepository, MockOutboundOAuthRepository};
use tokio::sync::Mutex;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const SERVER_ID: &str = "hubspot";
const USER_CLIENT_ID: &str = "hs-preregistered-client-id";
const USER_CLIENT_SECRET: &str = "hs-preregistered-client-secret";

/// Mount HubSpot-like RFC 9728 + RFC 8414 metadata:
/// - No `registration_endpoint` (no DCR)
/// - No `client_id_metadata_document_supported` (no CIMD)
/// - `token_endpoint_auth_methods_supported: ["client_secret_post"]`
/// - `code_challenge_methods_supported: ["S256"]`
/// - `scopes_supported: []`
async fn mount_hubspot_like_metadata(mock_server: &MockServer, overrides: serde_json::Value) {
    let base = mock_server.uri();

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "resource": base,
            "authorization_servers": [base],
            "scopes_supported": [],
        })))
        .mount(mock_server)
        .await;

    let mut metadata = serde_json::json!({
        "issuer": base,
        "authorization_endpoint": format!("{}/oauth/authorize/user", base),
        "token_endpoint": format!("{}/oauth/v3/token", base),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["client_secret_post"],
        "scopes_supported": [],
    });
    for (key, value) in overrides.as_object().unwrap() {
        metadata[key] = value.clone();
    }

    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(metadata))
        .mount(mock_server)
        .await;
}

/// Strictly validates `client_secret_post` authentication (credentials in form body,
/// no `Authorization` header).
struct ClientSecretPostAuth {
    client_id: &'static str,
    client_secret: &'static str,
}

impl wiremock::Match for ClientSecretPostAuth {
    fn matches(&self, request: &Request) -> bool {
        let authorization = request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        let body = String::from_utf8_lossy(&request.body);
        authorization.is_none()
            && body.contains(&format!("client_id={}", self.client_id))
            && body.contains(&format!("client_secret={}", self.client_secret))
    }
}

/// Strictly validates public client authentication (`client_id` in form body,
/// no `client_secret`, no `Authorization` header).
struct PublicClientAuth {
    client_id: &'static str,
}

impl wiremock::Match for PublicClientAuth {
    fn matches(&self, request: &Request) -> bool {
        let authorization = request
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        let body = String::from_utf8_lossy(&request.body);
        authorization.is_none()
            && body.contains(&format!("client_id={}", self.client_id))
            && !body.contains("client_secret=")
    }
}

fn query_param(url: &url::Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

async fn complete_callback(
    auth_url: &url::Url,
    events: &mut tokio::sync::broadcast::Receiver<OAuthCompleteEvent>,
) -> OAuthCompleteEvent {
    let redirect_uri = query_param(auth_url, "redirect_uri").expect("redirect_uri param");
    let state = query_param(auth_url, "state").expect("state param");
    let mut callback = url::Url::parse(&redirect_uri).unwrap();
    callback
        .query_pairs_mut()
        .append_pair("code", "hubspot-auth-code")
        .append_pair("state", &state);

    let response = reqwest::get(callback.as_str())
        .await
        .expect("loopback callback should be reachable");
    assert!(
        response.status().is_success(),
        "callback returned {}",
        response.status()
    );

    tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .expect("OAuth flow should complete within timeout")
        .expect("completion event")
}

#[tokio::test]
async fn non_dcr_server_fails_without_preregistered_client() {
    let mock_server = MockServer::start().await;
    mount_hubspot_like_metadata(&mock_server, serde_json::json!({})).await;

    let manager = OutboundOAuthManager::new();
    let err = manager
        .start_oauth_flow(
            Arc::new(MockCredentialRepository::new()),
            Arc::new(MockOutboundOAuthRepository::new()),
            Uuid::new_v4(),
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .expect_err("non-DCR / non-CIMD server without user client must fail");

    assert!(
        err.to_string()
            .contains("Dynamic client registration not supported"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn hubspot_like_preregistered_confidential_client_full_flow_and_rotated_refresh() {
    let mock_server = MockServer::start().await;
    mount_hubspot_like_metadata(&mock_server, serde_json::json!({})).await;

    // Code exchange: requires client_secret_post + PKCE code_verifier; returns short-lived token
    // so the next access triggers a refresh, along with refresh-token-1.
    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(ClientSecretPostAuth {
            client_id: USER_CLIENT_ID,
            client_secret: USER_CLIENT_SECRET,
        })
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("code_verifier="))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "hs-access-1",
            "token_type": "Bearer",
            "expires_in": 1,
            "refresh_token": "hs-refresh-1",
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    // First refresh: requires client_secret_post + hs-refresh-1; rotates to hs-refresh-2!
    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(ClientSecretPostAuth {
            client_id: USER_CLIENT_ID,
            client_secret: USER_CLIENT_SECRET,
        })
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=hs-refresh-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "hs-access-2",
            "token_type": "Bearer",
            "expires_in": 1,
            "refresh_token": "hs-refresh-2",
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    // Second refresh: must send rotated hs-refresh-2; omits refresh_token in response so
    // McpMux must preserve hs-refresh-2.
    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(ClientSecretPostAuth {
            client_id: USER_CLIENT_ID,
            client_secret: USER_CLIENT_SECRET,
        })
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=hs-refresh-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "hs-access-3",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    // Use real encrypted SQLite repositories end-to-end
    let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
    let key = generate_master_key().unwrap();
    let encryptor = Arc::new(FieldEncryptor::new(&key).unwrap());
    let space_repo = SqliteSpaceRepository::new(Arc::clone(&db));
    let space = fixtures::test_space("HubSpot Space");
    SpaceRepository::create(&space_repo, &space).await.unwrap();

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(SqliteCredentialRepository::new(
        Arc::clone(&db),
        Arc::clone(&encryptor),
    ));
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(
        SqliteOutboundOAuthRepository::new(Arc::clone(&db), Arc::clone(&encryptor)),
    );

    // Save pre-registered client (with localhost redirect_uri and Auto auth method)
    let registration = OutboundOAuthRegistration::new(
        space.id,
        SERVER_ID,
        mock_server.uri(),
        USER_CLIENT_ID,
        branding::oauth_localhost_callback_uri_with_port(branding::DEFAULT_OAUTH_CALLBACK_PORT),
    )
    .with_client_secret(Some(USER_CLIENT_SECRET.to_string()))
    .with_user_configured(true);
    oauth_repo.save(&registration).await.unwrap();

    let manager = OutboundOAuthManager::new();
    let mut events = manager.subscribe();

    let init = manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space.id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .expect("start_oauth_flow should succeed with pre-registered client");

    let auth_url = match init {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };

    assert_eq!(
        query_param(&auth_url, "client_id").as_deref(),
        Some(USER_CLIENT_ID)
    );
    assert_eq!(
        query_param(&auth_url, "code_challenge_method").as_deref(),
        Some("S256")
    );
    assert!(query_param(&auth_url, "code_challenge").is_some());

    let redirect_uri = query_param(&auth_url, "redirect_uri").expect("redirect_uri");
    assert!(
        redirect_uri.starts_with("http://localhost:") && redirect_uri.ends_with("/oauth2redirect"),
        "expected localhost redirect_uri for HubSpot-style client, got {redirect_uri}"
    );

    // Complete browser callback over localhost and exchange code using client_secret_post
    let completion = complete_callback(&auth_url, &mut events).await;
    assert!(completion.success, "OAuth failed: {:?}", completion.error);

    // Registration keeps user_configured=true, encrypted secret, and cached metadata
    let stored = oauth_repo
        .get(&space.id, SERVER_ID)
        .await
        .unwrap()
        .expect("registration still stored");
    assert!(stored.user_configured);
    assert_eq!(stored.client_id, USER_CLIENT_ID);
    assert_eq!(stored.client_secret.as_deref(), Some(USER_CLIENT_SECRET));
    assert!(stored.metadata.is_some());

    // Simulate app restart (fresh OutboundOAuthManager): refreshes using client_secret_post
    // and persists rotated refresh token `hs-refresh-2`
    let refreshed_token_1 = OutboundOAuthManager::new()
        .get_access_token(
            cred_repo.clone(),
            oauth_repo.clone(),
            space.id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .expect("post-restart token refresh with client_secret_post should succeed");
    assert_eq!(refreshed_token_1, "hs-access-2");

    let saved_refresh = cred_repo
        .get(&space.id, SERVER_ID, &CredentialType::RefreshToken)
        .await
        .unwrap()
        .expect("rotated refresh token persisted");
    assert_eq!(saved_refresh.value, "hs-refresh-2");

    // Second refresh after restart uses rotated `hs-refresh-2`, and when response omits
    // refresh_token, preserves `hs-refresh-2`.
    let refreshed_token_2 = OutboundOAuthManager::new()
        .get_access_token(
            cred_repo.clone(),
            oauth_repo.clone(),
            space.id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .expect("second refresh with rotated refresh token should succeed");
    assert_eq!(refreshed_token_2, "hs-access-3");

    let preserved_refresh = cred_repo
        .get(&space.id, SERVER_ID, &CredentialType::RefreshToken)
        .await
        .unwrap()
        .expect("refresh token preserved when omitted by server");
    assert_eq!(preserved_refresh.value, "hs-refresh-2");
}

#[tokio::test]
async fn preregistered_public_client_without_secret_completes_pkce_flow() {
    let mock_server = MockServer::start().await;
    mount_hubspot_like_metadata(
        &mock_server,
        serde_json::json!({
            "token_endpoint_auth_methods_supported": ["none"],
        }),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(PublicClientAuth {
            client_id: "public-app-id",
        })
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("code_verifier="))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "pub-access-1",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();

    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                SERVER_ID,
                mock_server.uri(),
                "public-app-id",
                "http://localhost:45819/oauth2redirect",
            )
            .with_user_configured(true),
        )
        .await
        .unwrap();

    let manager = OutboundOAuthManager::new();
    let mut events = manager.subscribe();
    let auth_url = match manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .unwrap()
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };

    let completion = complete_callback(&auth_url, &mut events).await;
    assert!(
        completion.success,
        "public client flow failed: {:?}",
        completion.error
    );

    let access = cred_repo
        .get(&space_id, SERVER_ID, &CredentialType::AccessToken)
        .await
        .unwrap()
        .expect("access token saved");
    assert_eq!(access.value, "pub-access-1");
}

#[tokio::test]
async fn preregistered_explicit_auth_method_override_honored() {
    let mock_server = MockServer::start().await;
    // Server advertises BOTH basic and post — rmcp would default to Basic unless overridden.
    mount_hubspot_like_metadata(
        &mock_server,
        serde_json::json!({
            "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
        }),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(ClientSecretPostAuth {
            client_id: USER_CLIENT_ID,
            client_secret: USER_CLIENT_SECRET,
        })
        .and(body_string_contains("grant_type=authorization_code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "override-access-1",
            "token_type": "Bearer",
            "expires_in": 1,
            "refresh_token": "override-refresh-1",
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(ClientSecretPostAuth {
            client_id: USER_CLIENT_ID,
            client_secret: USER_CLIENT_SECRET,
        })
        .and(body_string_contains("grant_type=refresh_token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "override-access-2",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();

    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                SERVER_ID,
                mock_server.uri(),
                USER_CLIENT_ID,
                "http://localhost:45819/oauth2redirect",
            )
            .with_client_secret(Some(USER_CLIENT_SECRET.to_string()))
            .with_token_endpoint_auth_method(Some("client_secret_post".to_string()))
            .with_user_configured(true),
        )
        .await
        .unwrap();

    let manager = OutboundOAuthManager::new();
    let mut events = manager.subscribe();
    let auth_url = match manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .unwrap()
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };

    let completion = complete_callback(&auth_url, &mut events).await;
    assert!(
        completion.success,
        "override flow failed: {:?}",
        completion.error
    );

    let refreshed = OutboundOAuthManager::new()
        .get_access_token(
            cred_repo,
            oauth_repo,
            space_id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .expect("refresh with explicit client_secret_post override should succeed");
    assert_eq!(refreshed, "override-access-2");
}

#[tokio::test]
async fn user_configured_client_is_never_deleted_on_invalid_client_or_port_change() {
    let mock_server = MockServer::start().await;
    mount_hubspot_like_metadata(&mock_server, serde_json::json!({})).await;

    // Code exchange rejects with invalid_client (e.g. user rotated secret in provider console)
    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": "invalid_client",
            "error_description": "Client secret mismatch",
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();

    // Seed an expired access token without refresh token so stale token cleanup is observable
    cred_repo
        .save(&mcpmux_core::Credential::access_token(
            space_id,
            SERVER_ID,
            "stale-access-token",
            Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        ))
        .await
        .unwrap();

    // Intentionally save with a mismatched port (59999) to also prove port changes don't delete it
    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                SERVER_ID,
                mock_server.uri(),
                USER_CLIENT_ID,
                "http://localhost:59999/oauth2redirect",
            )
            .with_client_secret(Some(USER_CLIENT_SECRET.to_string()))
            .with_user_configured(true),
        )
        .await
        .unwrap();

    let manager = OutboundOAuthManager::new();
    let mut events = manager.subscribe();
    let auth_url = match manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .expect("mismatched port must keep user-configured client and bind live port")
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };
    assert_eq!(
        query_param(&auth_url, "client_id").as_deref(),
        Some(USER_CLIENT_ID)
    );

    // Code exchange fails with invalid_client: stale tokens are cleared, registration is KEPT
    let completion = complete_callback(&auth_url, &mut events).await;
    assert!(!completion.success);
    assert!(
        completion
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("invalid_client"),
        "expected invalid_client error, got {:?}",
        completion.error
    );

    assert!(
        cred_repo
            .get(&space_id, SERVER_ID, &CredentialType::AccessToken)
            .await
            .unwrap()
            .is_none(),
        "stale tokens should be cleared on invalid_client"
    );

    let still_present = oauth_repo
        .get(&space_id, SERVER_ID)
        .await
        .unwrap()
        .expect("user_configured registration MUST NOT be deleted on invalid_client");
    assert!(still_present.user_configured);
    assert_eq!(still_present.client_id, USER_CLIENT_ID);
    assert_eq!(
        still_present.client_secret.as_deref(),
        Some(USER_CLIENT_SECRET)
    );
    assert_eq!(
        still_present.redirect_uri.as_deref(),
        Some("http://localhost:59999/oauth2redirect"),
        "the registered redirect URI is kept until a sign-in with the new one succeeds"
    );
}

#[tokio::test]
async fn user_configured_client_skips_cimd_and_dcr_and_clearing_reverts_to_discovery() {
    let mock_server = MockServer::start().await;
    let base = mock_server.uri();
    mount_hubspot_like_metadata(
        &mock_server,
        serde_json::json!({
            "client_id_metadata_document_supported": true,
            "registration_endpoint": format!("{base}/register"),
            "token_endpoint_auth_methods_supported": ["client_secret_post", "none"],
        }),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "client_id": "dcr-id",
        })))
        .expect(0)
        .mount(&mock_server)
        .await;

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();

    // 1. With user_configured client: skips BOTH CIMD and DCR
    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                SERVER_ID,
                base.clone(),
                USER_CLIENT_ID,
                "http://localhost:45819/oauth2redirect",
            )
            .with_user_configured(true),
        )
        .await
        .unwrap();

    let manager = OutboundOAuthManager::new();
    let custom_url = match manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            SERVER_ID,
            &base,
        )
        .await
        .unwrap()
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };
    assert_eq!(
        query_param(&custom_url, "client_id").as_deref(),
        Some(USER_CLIENT_ID)
    );
    assert!(query_param(&custom_url, "redirect_uri")
        .unwrap()
        .starts_with("http://localhost:"));

    // 2. Clear custom client: reverts to automatic CIMD discovery (and 127.0.0.1 redirect URI)
    manager.cancel_flow_for_space(space_id, SERVER_ID);
    oauth_repo.delete(&space_id, SERVER_ID).await.unwrap();

    let cimd_url = match manager
        .start_oauth_flow(cred_repo, oauth_repo, space_id, SERVER_ID, &base)
        .await
        .unwrap()
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };
    assert_eq!(
        query_param(&cimd_url, "client_id").as_deref(),
        Some(branding::outbound_oauth_client_metadata_url().as_str())
    );
    assert!(query_param(&cimd_url, "redirect_uri")
        .unwrap()
        .starts_with("http://127.0.0.1:"));
}

/// Live smoke test against real HubSpot Remote MCP (`https://mcp.hubspot.com/`).
/// Marked `#[ignore]` so offline CI runs stay deterministic; run explicitly with:
/// `cargo test --test oauth live_hubspot -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn live_hubspot_remote_mcp_discovery_and_preregistered_authorize_url() {
    let hubspot_url = "https://mcp.hubspot.com/";
    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();
    let manager = OutboundOAuthManager::new();

    // 1. Without pre-registered client, HubSpot fails with DCR-not-supported
    let err = manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            "hubspot",
            hubspot_url,
        )
        .await
        .expect_err("live HubSpot should reject automatic DCR/CIMD");
    assert!(
        err.to_string()
            .contains("Dynamic client registration not supported"),
        "unexpected live HubSpot error: {err}"
    );

    // 2. With pre-registered client credentials, McpMux discovers HubSpot's real AS metadata
    //    and constructs a valid PKCE S256 authorization URL using http://localhost:<port>/oauth2redirect
    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                "hubspot",
                hubspot_url,
                "example-hubspot-client-id",
                "http://localhost:45819/oauth2redirect",
            )
            .with_client_secret(Some("example-hubspot-client-secret".to_string()))
            .with_user_configured(true),
        )
        .await
        .unwrap();

    let auth_url = match manager
        .start_oauth_flow(
            cred_repo,
            oauth_repo.clone(),
            space_id,
            "hubspot",
            hubspot_url,
        )
        .await
        .expect("live HubSpot discovery with pre-registered client should succeed")
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };

    assert_eq!(
        auth_url.origin().ascii_serialization(),
        "https://mcp.hubspot.com"
    );
    assert_eq!(auth_url.path(), "/oauth/authorize/user");
    assert_eq!(
        query_param(&auth_url, "client_id").as_deref(),
        Some("example-hubspot-client-id")
    );
    assert_eq!(
        query_param(&auth_url, "code_challenge_method").as_deref(),
        Some("S256")
    );
    assert!(query_param(&auth_url, "code_challenge").is_some());
    let redirect = query_param(&auth_url, "redirect_uri").unwrap();
    assert!(
        redirect.starts_with("http://localhost:") && redirect.ends_with("/oauth2redirect"),
        "unexpected live HubSpot redirect_uri: {redirect}"
    );

    let cached = oauth_repo
        .get(&space_id, "hubspot")
        .await
        .unwrap()
        .expect("cached HubSpot registration");
    assert!(cached.user_configured);
    assert_eq!(
        cached.metadata.as_ref().unwrap().token_endpoint,
        "https://mcp.hubspot.com/oauth/v3/token"
    );
    assert_eq!(
        cached.client_secret.as_deref(),
        Some("example-hubspot-client-secret")
    );
}

/// S1: Changing a server's URL to a different origin after saving pre-registered
/// credentials must fail BEFORE contacting the new origin so `client_secret`
/// can never be exfiltrated to an attacker/redirected endpoint.
#[tokio::test]
async fn preregistered_client_refuses_origin_change_without_sending_secret() {
    let mock_server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&mock_server)
        .await;

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();

    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                SERVER_ID,
                "https://mcp.hubspot.com/",
                USER_CLIENT_ID,
                "http://localhost:45819/oauth2redirect",
            )
            .with_client_secret(Some(USER_CLIENT_SECRET.to_string()))
            .with_user_configured(true),
        )
        .await
        .unwrap();

    let manager = OutboundOAuthManager::new();
    let err = manager
        .start_oauth_flow(
            cred_repo,
            oauth_repo,
            space_id,
            SERVER_ID,
            &mock_server.uri(),
        )
        .await
        .expect_err("origin change must be rejected before discovery or token exchange");
    assert!(
        err.to_string().contains("origin changed"),
        "unexpected error: {err}"
    );
}

/// C3: When a pre-registered (`user_configured = true`) row's encrypted secret
/// fails decryption (e.g. after a master key reset), `start_oauth_flow` must
/// return an explicit actionable error and MUST NOT silently fall back to DCR
/// or overwrite the row.
#[tokio::test]
async fn unreadable_user_configured_secret_fails_explicitly_without_dcr_fallback() {
    let mock_server = MockServer::start().await;
    let base = mock_server.uri();
    mount_hubspot_like_metadata(
        &mock_server,
        serde_json::json!({
            "registration_endpoint": format!("{}/register", base),
        }),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&mock_server)
        .await;

    let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
    let space = fixtures::test_space("Key Reset Space");
    SqliteSpaceRepository::new(Arc::clone(&db))
        .create(&space)
        .await
        .unwrap();

    let key1 = Arc::new(FieldEncryptor::new(&generate_master_key().unwrap()).unwrap());
    let repo1 = SqliteOutboundOAuthRepository::new(Arc::clone(&db), key1);
    OutboundOAuthRepository::save(
        &repo1,
        &OutboundOAuthRegistration::new(
            space.id,
            SERVER_ID,
            &base,
            USER_CLIENT_ID,
            "http://localhost:45819/oauth2redirect",
        )
        .with_client_secret(Some(USER_CLIENT_SECRET.to_string()))
        .with_user_configured(true),
    )
    .await
    .unwrap();

    // Rotate master key so `get()` fails decryption while `get_summary()` still works
    let key2 = Arc::new(FieldEncryptor::new(&generate_master_key().unwrap()).unwrap());
    let cred_repo2: Arc<dyn CredentialRepository> = Arc::new(SqliteCredentialRepository::new(
        Arc::clone(&db),
        Arc::clone(&key2),
    ));
    let oauth_repo2: Arc<dyn OutboundOAuthRepository> =
        Arc::new(SqliteOutboundOAuthRepository::new(Arc::clone(&db), key2));

    let manager = OutboundOAuthManager::new();
    let err = manager
        .start_oauth_flow(cred_repo2, oauth_repo2.clone(), space.id, SERVER_ID, &base)
        .await
        .expect_err("undecryptable user_configured row must fail explicitly");
    assert!(
        err.to_string().contains("could not be decrypted"),
        "expected decryption error, got: {err}"
    );

    // The user_configured row must still be intact (never overwritten by DCR)
    let summary = oauth_repo2
        .get_summary(&space.id, SERVER_ID)
        .await
        .unwrap()
        .expect("summary still exists");
    assert!(summary.user_configured);
    assert_eq!(summary.client_id, USER_CLIENT_ID);
}

/// B6: When `registration.metadata` is `None`, token refresh discovers & pins
/// metadata via `pin_checked_metadata` and must still apply the explicit
/// `token_endpoint_auth_method` override (`client_secret_post`) even when the
/// authorization server advertises both `client_secret_basic` and `client_secret_post`.
#[tokio::test]
async fn preregistered_refresh_with_none_metadata_honors_client_secret_post() {
    let mock_server = MockServer::start().await;
    let base = mock_server.uri();
    mount_hubspot_like_metadata(
        &mock_server,
        serde_json::json!({
            "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
        }),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(ClientSecretPostAuth {
            client_id: USER_CLIENT_ID,
            client_secret: USER_CLIENT_SECRET,
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "refreshed-post-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&mock_server)
        .await;

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();

    // Save registration with metadata = None and explicit client_secret_post
    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                SERVER_ID,
                &base,
                USER_CLIENT_ID,
                "http://localhost:45819/oauth2redirect",
            )
            .with_client_secret(Some(USER_CLIENT_SECRET.to_string()))
            .with_token_endpoint_auth_method(Some("client_secret_post".to_string()))
            .with_user_configured(true),
        )
        .await
        .unwrap();

    // Store expired access token + valid refresh token
    cred_repo
        .save(&mcpmux_core::Credential::access_token(
            space_id,
            SERVER_ID,
            "expired-access",
            Some(chrono::Utc::now() - chrono::Duration::seconds(60)),
        ))
        .await
        .unwrap();
    cred_repo
        .save(&mcpmux_core::Credential::refresh_token(
            space_id,
            SERVER_ID,
            "valid-refresh",
            None,
        ))
        .await
        .unwrap();

    let manager = OutboundOAuthManager::new();
    let token = manager
        .get_access_token(cred_repo, oauth_repo, space_id, SERVER_ID, &base)
        .await
        .expect("refresh should honor client_secret_post even with metadata=None");
    assert_eq!(token, "refreshed-post-token");
}

/// B1: An in-flight OAuth exchange or refresh finishing for an old `client_id`
/// must NEVER overwrite a newly saved `user_configured` registration or write
/// stale tokens for the wrong `client_id`.
#[tokio::test]
async fn stale_credential_store_save_cannot_clobber_user_configured_row() {
    use mcpmux_gateway::DatabaseCredentialStore;
    use rmcp::transport::auth::{CredentialStore, OAuthTokenResponse, StoredCredentials};

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();

    oauth_repo
        .save(
            &OutboundOAuthRegistration::new(
                space_id,
                SERVER_ID,
                "https://mcp.hubspot.com/",
                "new-user-client",
                "http://localhost:45819/oauth2redirect",
            )
            .with_client_secret(Some("new-user-secret".to_string()))
            .with_user_configured(true),
        )
        .await
        .unwrap();

    let store = DatabaseCredentialStore::new(
        space_id,
        SERVER_ID,
        "https://mcp.hubspot.com/",
        Arc::clone(&cred_repo),
        Arc::clone(&oauth_repo),
    );
    let stale_tokens: OAuthTokenResponse = serde_json::from_value(serde_json::json!({
        "access_token": "stale-old-access",
        "token_type": "Bearer",
        "expires_in": 3600,
    }))
    .unwrap();
    let stale = StoredCredentials::new(
        "old-dcr-client".to_string(),
        Some(stale_tokens),
        Vec::new(),
        None,
    );

    let err = store
        .save(stale)
        .await
        .expect_err("stale save for mismatched client_id must be rejected");
    assert!(
        err.to_string().contains("changed"),
        "unexpected error: {err}"
    );

    // User-configured registration and secret must be untouched, and stale token NOT written
    let current = oauth_repo
        .get(&space_id, SERVER_ID)
        .await
        .unwrap()
        .expect("registration still exists");
    assert!(current.user_configured);
    assert_eq!(current.client_id, "new-user-client");
    assert_eq!(current.client_secret.as_deref(), Some("new-user-secret"));
    assert!(cred_repo
        .get(&space_id, SERVER_ID, &CredentialType::AccessToken)
        .await
        .unwrap()
        .is_none());
}

/// B4: Protected DCR endpoints returning HTTP 401/403 (or 405/501) must be
/// classified as DCR-not-supported (`[dcr_not_supported]`) so Desktop UI and
/// CLI automatically guide the user to pre-registered OAuth client setup.
#[tokio::test]
async fn protected_dcr_endpoint_is_classified_as_dcr_not_supported() {
    for status in [401u16, 403u16, 405u16, 501u16] {
        let mock_server = MockServer::start().await;
        let base = mock_server.uri();
        mount_hubspot_like_metadata(
            &mock_server,
            serde_json::json!({
                "registration_endpoint": format!("{}/register", base),
            }),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(ResponseTemplate::new(status).set_body_string("registration restricted"))
            .mount(&mock_server)
            .await;

        let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
        let oauth_repo: Arc<dyn OutboundOAuthRepository> =
            Arc::new(MockOutboundOAuthRepository::new());
        let manager = OutboundOAuthManager::new();

        let err = manager
            .start_oauth_flow(cred_repo, oauth_repo, Uuid::new_v4(), SERVER_ID, &base)
            .await
            .expect_err("protected DCR endpoint should fail");
        let msg = err.to_string();
        assert!(
            msg.contains("[dcr_not_supported]")
                && msg.contains("Dynamic client registration not supported"),
            "HTTP {status} should include dcr_not_supported classification, got: {msg}"
        );
    }
}

/// C2 & S3: `shutdown_callback_server()` releases both IPv4 and IPv6 loopback
/// listeners immediately so a subsequent manager (e.g. after gateway restart)
/// rebinds the exact same preferred port; and when the preferred port is
/// busy, the dynamic fallback port is saved as the fallback (reused on the
/// next start) but never over the preferred `oauth.callback_port`.
#[tokio::test]
async fn callback_server_shutdown_releases_port_and_fallback_port_is_stable() {
    use mcpmux_core::AppSettingsRepository;
    use mcpmux_storage::SqliteAppSettingsRepository;

    // Pick a free high port to act as our persisted preferred port
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let preferred_port = probe.local_addr().unwrap().port();
    drop(probe);

    let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
    let settings_repo: Arc<dyn AppSettingsRepository> =
        Arc::new(SqliteAppSettingsRepository::new(Arc::clone(&db)));
    settings_repo
        .set("oauth.callback_port", &preferred_port.to_string())
        .await
        .unwrap();

    // 1. First manager binds preferred_port cleanly (and reports it via current_callback_port)
    let manager1 = OutboundOAuthManager::new().with_settings_repo(Arc::clone(&settings_repo));
    assert_eq!(manager1.current_callback_port().await, None);
    let port1 = manager1.ensure_callback_port().await.unwrap();
    assert_eq!(port1, preferred_port);
    assert_eq!(manager1.current_callback_port().await, Some(preferred_port));

    // Verify IPv6 loopback [::1] responds when IPv6 loopback is available on host
    if tokio::net::TcpListener::bind("[::1]:0").await.is_ok() {
        let v6_resp = reqwest::get(format!(
            "http://[::1]:{}/oauth2redirect?code=test&state=nonexistent",
            port1
        ))
        .await
        .expect("IPv6 loopback callback listener should respond");
        assert!(v6_resp.status().is_success());
    }

    // 2. While manager1 holds preferred_port (and default port 45819 is also
    //    occupied so dynamic allocation is guaranteed), manager2 falls back to
    //    a transient dynamic port AND MUST NOT overwrite oauth.callback_port.
    let _hold_default_v4 =
        tokio::net::TcpListener::bind(("127.0.0.1", branding::DEFAULT_OAUTH_CALLBACK_PORT))
            .await
            .ok();
    let manager2 = OutboundOAuthManager::new().with_settings_repo(Arc::clone(&settings_repo));
    let dynamic_port = manager2.ensure_callback_port().await.unwrap();
    assert_ne!(dynamic_port, preferred_port);
    assert_ne!(dynamic_port, branding::DEFAULT_OAUTH_CALLBACK_PORT);
    assert_eq!(
        settings_repo
            .get("oauth.callback_port")
            .await
            .unwrap()
            .as_deref(),
        Some(preferred_port.to_string().as_str()),
        "transient dynamic fallback port must never overwrite persisted oauth.callback_port"
    );
    assert_eq!(
        settings_repo
            .get("oauth.callback_fallback_port")
            .await
            .unwrap()
            .as_deref(),
        Some(dynamic_port.to_string().as_str()),
        "the dynamic port is saved as the fallback"
    );
    manager2.shutdown_callback_server().await;

    // 2b. While the preferred and default ports stay taken, the next start
    //     reuses the same fallback port instead of a new random one, so DCR
    //     clients and pre-registered apps keep a stable redirect URI.
    let manager2b = OutboundOAuthManager::new().with_settings_repo(Arc::clone(&settings_repo));
    assert_eq!(
        manager2b.ensure_callback_port().await.unwrap(),
        dynamic_port,
        "a fallback port must stay stable across restarts"
    );
    manager2b.shutdown_callback_server().await;
    drop(_hold_default_v4);

    // 3. Shutting down manager1 releases preferred_port immediately so manager3
    //    (simulating gateway restart) cleanly rebinds preferred_port
    manager1.shutdown_callback_server().await;
    assert_eq!(manager1.current_callback_port().await, None);

    let manager3 = OutboundOAuthManager::new().with_settings_repo(Arc::clone(&settings_repo));
    let port3 = manager3.ensure_callback_port().await.unwrap();
    assert_eq!(
        port3, preferred_port,
        "after shutdown_callback_server(), preferred port must be immediately rebindable"
    );
    manager3.shutdown_callback_server().await;
}

/// Checking whether the gateway may take a port, while the callback server
/// runs, asks that server for its port. A probe would find the server's own
/// port taken, wait for it, and save a new fallback port, moving the redirect
/// URL users register.
#[tokio::test]
async fn a_gateway_port_check_asks_the_running_callback_server() {
    use mcpmux_core::AppSettingsRepository;
    use mcpmux_storage::SqliteAppSettingsRepository;

    let pool = tests::services::test_pool_service();
    let live_port = pool.oauth_manager().ensure_callback_port().await.unwrap();

    let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
    let settings: Arc<dyn AppSettingsRepository> =
        Arc::new(SqliteAppSettingsRepository::new(Arc::clone(&db)));
    settings
        .set("oauth.callback_port", &live_port.to_string())
        .await
        .unwrap();
    let other_port = loop {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        if port != live_port && port != branding::DEFAULT_OAUTH_CALLBACK_PORT {
            break port;
        }
    };

    let started = std::time::Instant::now();
    assert!(
        mcpmux_runtime::is_reserved_for_oauth_callbacks(settings.as_ref(), Some(&pool), live_port)
            .await
    );
    assert!(
        !mcpmux_runtime::is_reserved_for_oauth_callbacks(
            settings.as_ref(),
            Some(&pool),
            other_port
        )
        .await
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "nothing is probed"
    );
    assert_eq!(
        settings.get("oauth.callback_fallback_port").await.unwrap(),
        None,
        "no new fallback port is saved"
    );
    assert!(
        mcpmux_runtime::is_reserved_for_oauth_callbacks(
            settings.as_ref(),
            Some(&pool),
            branding::DEFAULT_OAUTH_CALLBACK_PORT
        )
        .await
    );

    pool.oauth_manager().shutdown_callback_server().await;
}

/// S3: If another local process already holds `[::1]:{port}` (IPv6 loopback),
/// McpMux must not silently ignore `AddrInUse` and hand out that hijacked port
/// for `http://localhost:{port}/oauth2redirect`.
#[tokio::test]
async fn ipv6_loopback_addr_in_use_triggers_clean_port_fallback() {
    use mcpmux_core::AppSettingsRepository;
    use mcpmux_storage::SqliteAppSettingsRepository;

    // Skip cleanly on hosts where IPv6 loopback is disabled
    let Ok(v6_squatter) = tokio::net::TcpListener::bind("[::1]:0").await else {
        return;
    };
    let squatted_port = v6_squatter.local_addr().unwrap().port();
    // Ensure IPv4 on squatted_port is free (IPV6_V6ONLY behavior)
    if tokio::net::TcpListener::bind(("127.0.0.1", squatted_port))
        .await
        .is_err()
    {
        return;
    }

    let db = Arc::new(Mutex::new(Database::open_in_memory().unwrap()));
    let settings_repo: Arc<dyn AppSettingsRepository> =
        Arc::new(SqliteAppSettingsRepository::new(db));
    settings_repo
        .set("oauth.callback_port", &squatted_port.to_string())
        .await
        .unwrap();

    let manager = OutboundOAuthManager::new().with_settings_repo(settings_repo);
    let chosen_port = manager.ensure_callback_port().await.unwrap();
    assert_ne!(
        chosen_port, squatted_port,
        "must not hand out a port whose [::1] loopback socket is held by another process"
    );
    manager.shutdown_callback_server().await;
    drop(v6_squatter);
}

/// HubSpot-like metadata whose authorization-server document answers slowly,
/// so a sign-in spends a while in discovery.
async fn mount_slow_hubspot_like_metadata(mock_server: &MockServer, delay: Duration) {
    let base = mock_server.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "resource": base,
            "authorization_servers": [base],
            "scopes_supported": [],
        })))
        .mount(mock_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{}/oauth/authorize/user", base),
                    "token_endpoint": format!("{}/oauth/v3/token", base),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["client_secret_post"],
                    "scopes_supported": [],
                }))
                .set_delay(delay),
        )
        .mount(mock_server)
        .await;
}

fn user_client(space_id: Uuid, server_url: &str, client_id: &str) -> OutboundOAuthRegistration {
    OutboundOAuthRegistration::new(
        space_id,
        SERVER_ID,
        server_url,
        client_id,
        "http://localhost:45819/oauth2redirect",
    )
    .with_client_secret(Some(format!("{client_id}-secret")))
    .with_user_configured(true)
}

/// A Set or Clear of the pre-registered client while a sign-in is still in
/// metadata discovery supersedes that sign-in: it must neither write the old
/// client back over the new one, nor bring a cleared client back, nor open a
/// browser for the old client.
#[tokio::test]
async fn set_or_clear_during_discovery_supersedes_the_sign_in() {
    for clear in [false, true] {
        let mock_server = MockServer::start().await;
        mount_slow_hubspot_like_metadata(&mock_server, Duration::from_millis(500)).await;
        let base = mock_server.uri();

        let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
        let oauth_repo: Arc<dyn OutboundOAuthRepository> =
            Arc::new(MockOutboundOAuthRepository::new());
        let manager = Arc::new(OutboundOAuthManager::new());
        let space_id = Uuid::new_v4();
        oauth_repo
            .save(&user_client(space_id, &base, "client-a"))
            .await
            .unwrap();

        let flow = {
            let (manager, cred_repo, oauth_repo, base) = (
                manager.clone(),
                cred_repo.clone(),
                oauth_repo.clone(),
                base.clone(),
            );
            tokio::spawn(async move {
                manager
                    .start_oauth_flow(cred_repo, oauth_repo, space_id, SERVER_ID, &base)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;

        // What set/clear_preregistered_oauth_client do, in this order.
        {
            let _lock = manager.lock_client_registration(space_id, SERVER_ID).await;
            manager.cancel_flow_for_space(space_id, SERVER_ID);
            if clear {
                oauth_repo.delete(&space_id, SERVER_ID).await.unwrap();
            } else {
                oauth_repo
                    .save(&user_client(space_id, &base, "client-b"))
                    .await
                    .unwrap();
            }
        }

        let err = flow
            .await
            .unwrap()
            .expect_err("a superseded sign-in must not continue");
        assert!(err.to_string().contains("OAuth sign-in stopped"), "{err}");
        assert!(mcpmux_gateway::pool::is_superseded(&err));
        let stored = oauth_repo.get(&space_id, SERVER_ID).await.unwrap();
        if clear {
            assert!(stored.is_none(), "a cleared client must not come back");
        } else {
            let stored = stored.expect("new client kept");
            assert_eq!(stored.client_id, "client-b");
            assert_eq!(stored.client_secret.as_deref(), Some("client-b-secret"));
        }
        assert!(!manager.is_pending(space_id, SERVER_ID));
        manager.shutdown_callback_server().await;
    }
}

/// A sign-in that starts after Set/Clear cancelled the server's flow, but
/// reads the old client before Set/Clear writes, is superseded when Set/Clear
/// releases its lock: it can't write the old client back.
#[tokio::test]
async fn a_sign_in_starting_between_the_cancel_and_the_write_is_superseded() {
    for clear in [false, true] {
        let mock_server = MockServer::start().await;
        mount_slow_hubspot_like_metadata(&mock_server, Duration::from_millis(500)).await;
        let base = mock_server.uri();

        let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
        let oauth_repo: Arc<dyn OutboundOAuthRepository> =
            Arc::new(MockOutboundOAuthRepository::new());
        let manager = Arc::new(OutboundOAuthManager::new());
        let space_id = Uuid::new_v4();
        oauth_repo
            .save(&user_client(space_id, &base, "client-a"))
            .await
            .unwrap();

        // Set/Clear: lock, cancel...
        let lock = manager.lock_client_registration(space_id, SERVER_ID).await;
        manager.cancel_flow_for_space(space_id, SERVER_ID);

        // ...a sign-in starts and reads client-a...
        let flow = {
            let (manager, cred_repo, oauth_repo, base) = (
                manager.clone(),
                cred_repo.clone(),
                oauth_repo.clone(),
                base.clone(),
            );
            tokio::spawn(async move {
                manager
                    .start_oauth_flow(cred_repo, oauth_repo, space_id, SERVER_ID, &base)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;

        // ...then Set/Clear writes and releases.
        if clear {
            oauth_repo.delete(&space_id, SERVER_ID).await.unwrap();
        } else {
            oauth_repo
                .save(&user_client(space_id, &base, "client-b"))
                .await
                .unwrap();
        }
        drop(lock);

        let err = flow
            .await
            .unwrap()
            .expect_err("a sign-in that read the old client must not continue");
        assert!(mcpmux_gateway::pool::is_superseded(&err), "{err:#}");
        let stored = oauth_repo.get(&space_id, SERVER_ID).await.unwrap();
        if clear {
            assert!(stored.is_none(), "a cleared client must not come back");
        } else {
            assert_eq!(stored.expect("new client kept").client_id, "client-b");
        }
        manager.shutdown_callback_server().await;
    }
}

/// A sign-in superseded while it exchanges the code (e.g. the server was
/// disconnected) stores no tokens and reports a cancel, not a failure, so the
/// server's state stays what the disconnect set.
#[tokio::test]
async fn a_sign_in_superseded_during_the_code_exchange_reports_a_cancel() {
    let mock_server = MockServer::start().await;
    mount_hubspot_like_metadata(&mock_server, serde_json::json!({})).await;
    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "access_token": "late-access",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": "late-refresh",
                }))
                .set_delay(Duration::from_millis(800)),
        )
        .mount(&mock_server)
        .await;
    let base = mock_server.uri();

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let manager = Arc::new(OutboundOAuthManager::new());
    let mut events = manager.subscribe();
    let space_id = Uuid::new_v4();
    oauth_repo
        .save(&user_client(space_id, &base, "client-a"))
        .await
        .unwrap();

    let auth_url = match manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            SERVER_ID,
            &base,
        )
        .await
        .expect("sign-in starts")
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };

    let completion = {
        let auth_url = auth_url.clone();
        tokio::spawn(async move { complete_callback(&auth_url, &mut events).await })
    };
    // The token request is in flight: disconnect the server meanwhile.
    tokio::time::sleep(Duration::from_millis(300)).await;
    {
        let _lock = manager.lock_client_registration(space_id, SERVER_ID).await;
        manager.cancel_flow_for_space(space_id, SERVER_ID);
        cred_repo.clear_tokens(&space_id, SERVER_ID).await.unwrap();
    }

    let event = completion.await.unwrap();
    assert!(!event.success);
    assert!(event.cancelled, "superseded, not failed: {:?}", event.error);
    assert!(
        cred_repo
            .get(&space_id, SERVER_ID, &CredentialType::AccessToken)
            .await
            .unwrap()
            .is_none(),
        "no tokens stored after the disconnect"
    );
    manager.shutdown_callback_server().await;
}

/// Mounts a token endpoint that grants tokens to any authorization code.
async fn mount_token_grant(mock_server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/oauth/v3/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "granted-access",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "granted-refresh",
        })))
        .mount(mock_server)
        .await;
}

/// The redirect URI a pre-registered client was saved with (the one the user
/// registered) is replaced by the active one only once a sign-in with it
/// succeeds, so the port-change warning repeats until the app accepts it.
#[tokio::test]
async fn preregistered_redirect_uri_is_updated_only_after_a_successful_sign_in() {
    const REGISTERED: &str = "http://localhost:59999/oauth2redirect";
    let mock_server = MockServer::start().await;
    mount_hubspot_like_metadata(&mock_server, serde_json::json!({})).await;
    mount_token_grant(&mock_server).await;
    let base = mock_server.uri();

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();
    let mut client = user_client(space_id, &base, "client-a");
    client.redirect_uri = Some(REGISTERED.to_string());
    oauth_repo.save(&client).await.unwrap();

    let manager = OutboundOAuthManager::new();
    let mut events = manager.subscribe();
    let auth_url = match manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            SERVER_ID,
            &base,
        )
        .await
        .expect("sign-in starts")
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };
    let active = query_param(&auth_url, "redirect_uri").unwrap();
    assert_ne!(active, REGISTERED);

    let stored = oauth_repo.get(&space_id, SERVER_ID).await.unwrap().unwrap();
    assert_eq!(stored.redirect_uri.as_deref(), Some(REGISTERED));
    assert!(stored.metadata.is_some(), "metadata is still cached");

    let completion = complete_callback(&auth_url, &mut events).await;
    assert!(completion.success, "{:?}", completion.error);
    let stored = oauth_repo.get(&space_id, SERVER_ID).await.unwrap().unwrap();
    assert_eq!(stored.redirect_uri.as_deref(), Some(active.as_str()));
    assert_eq!(stored.client_secret.as_deref(), Some("client-a-secret"));
    manager.shutdown_callback_server().await;
}

/// A logout (or disable, or client change) right after the exchange saved the
/// tokens, but before the sign-in reported success, gets a cancel: a success
/// would reconnect the server the user just logged out of.
#[tokio::test]
async fn a_logout_right_after_the_token_save_gets_a_cancel_not_a_success() {
    use mcpmux_gateway::pool::RegistrationGuards;

    let mock_server = MockServer::start().await;
    mount_hubspot_like_metadata(&mock_server, serde_json::json!({})).await;
    mount_token_grant(&mock_server).await;
    let base = mock_server.uri();

    let cred_repo: Arc<dyn CredentialRepository> = Arc::new(MockCredentialRepository::new());
    let oauth_repo: Arc<dyn OutboundOAuthRepository> = Arc::new(MockOutboundOAuthRepository::new());
    let space_id = Uuid::new_v4();
    oauth_repo
        .save(&user_client(space_id, &base, "client-a"))
        .await
        .unwrap();

    let manager = Arc::new(OutboundOAuthManager::new());
    let mut events = manager.subscribe();
    let auth_url = match manager
        .start_oauth_flow(
            cred_repo.clone(),
            oauth_repo.clone(),
            space_id,
            SERVER_ID,
            &base,
        )
        .await
        .expect("sign-in starts")
    {
        OAuthInitResult::Initiated { auth_url } => url::Url::parse(&auth_url).unwrap(),
        other => panic!("expected Initiated, got {other:?}"),
    };

    // Hold the lock (without superseding anything) so the token save queues.
    let held = RegistrationGuards::shared().lock(space_id, SERVER_ID).await;
    let completion = tokio::spawn(async move { complete_callback(&auth_url, &mut events).await });
    tokio::time::sleep(Duration::from_millis(400)).await;

    // The logout queues behind the save; the lock is fair (FIFO), so the
    // save goes first, then the logout, then the sign-in's success check.
    let logout = {
        let (manager, cred_repo) = (manager.clone(), cred_repo.clone());
        tokio::spawn(async move {
            let _lock = manager.lock_client_registration(space_id, SERVER_ID).await;
            manager.cancel_flow_for_space(space_id, SERVER_ID);
            cred_repo.delete_all(&space_id, SERVER_ID).await.unwrap();
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(held);

    logout.await.unwrap();
    let event = completion.await.unwrap();
    assert!(!event.success, "no success after the logout");
    assert!(event.cancelled, "{:?}", event.error);
    assert!(
        cred_repo
            .get(&space_id, SERVER_ID, &CredentialType::AccessToken)
            .await
            .unwrap()
            .is_none(),
        "the logout's delete is final"
    );
    manager.shutdown_callback_server().await;
}

/// A registration store that can't be read at all (e.g. SQLITE_BUSY), while
/// recording any write.
#[derive(Default)]
struct UnreadableOAuthRepo {
    writes: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl OutboundOAuthRepository for UnreadableOAuthRepo {
    async fn get(
        &self,
        _space_id: &Uuid,
        _server_id: &str,
    ) -> anyhow::Result<Option<OutboundOAuthRegistration>> {
        anyhow::bail!("database is locked")
    }

    async fn save(&self, _registration: &OutboundOAuthRegistration) -> anyhow::Result<()> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn delete(&self, _space_id: &Uuid, _server_id: &str) -> anyhow::Result<()> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn list_for_space(
        &self,
        _space_id: &Uuid,
    ) -> anyhow::Result<Vec<OutboundOAuthRegistration>> {
        anyhow::bail!("database is locked")
    }
}

/// When neither the registration nor its summary can be read, the stored row
/// may be the user's pre-registered client: the sign-in must fail instead of
/// registering a new DCR client over it.
#[tokio::test]
async fn unreadable_registration_and_summary_do_not_fall_back_to_dcr() {
    let mock_server = MockServer::start().await;
    let base = mock_server.uri();
    mount_hubspot_like_metadata(
        &mock_server,
        serde_json::json!({ "registration_endpoint": format!("{}/register", base) }),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "client_id": "dcr-client",
            "redirect_uris": ["http://127.0.0.1:45819/oauth2redirect"],
        })))
        .expect(0)
        .mount(&mock_server)
        .await;

    let oauth_repo = Arc::new(UnreadableOAuthRepo::default());
    let manager = OutboundOAuthManager::new();
    let err = manager
        .start_oauth_flow(
            Arc::new(MockCredentialRepository::new()),
            oauth_repo.clone(),
            Uuid::new_v4(),
            SERVER_ID,
            &base,
        )
        .await
        .expect_err("an unreadable registration must stop the sign-in");
    assert!(
        err.to_string().contains("Not registering a new client"),
        "{err}"
    );
    assert_eq!(
        oauth_repo.writes.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing may be written over the unreadable registration"
    );
    manager.shutdown_callback_server().await;
}
