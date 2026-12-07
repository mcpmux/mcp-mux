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
