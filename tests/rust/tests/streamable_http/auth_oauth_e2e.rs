//! Inbound OAuth end-to-end test — proves the AUTH-ENABLED flow is intact.
//!
//! Drives the real production handlers (no stubs) over HTTP against a gateway
//! whose inbound auth is REQUIRED:
//!
//!   DCR register → authorize (consent page) → consent approve → token (PKCE
//!   S256) → authenticated `/mcp` handshake (200), and a tokenless `/mcp` →
//!   401.
//!
//! This guards the guarantee that toggling/adding the "disable auth" feature
//! did not regress real OAuth: a client that completes the flow gets a token
//! that the `/mcp` middleware accepts, and a client without one is rejected.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use base64::Engine;
use mcpmux_core::{DomainEvent, ServerDiscoveryService, ServerLogManager, SpaceRepository};
use mcpmux_gateway::{
    consumers::MCPNotifier,
    mcp::{mcp_oauth_middleware, McpMuxGatewayHandler},
    server::{
        oauth_authorize, oauth_consent_approve, oauth_register, oauth_token, DependenciesBuilder,
        GatewayDependencies, GatewayState, ServiceContainer,
    },
};
use mcpmux_storage::{InboundClientRepository, SqliteSpaceRepository};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use sha2::Digest;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use tests::db::TestDatabase;
use tests::mocks::*;

/// A loopback redirect URI (RFC 8252). Uses a real (unused) port so a stray
/// redirect to it is a clean connect error rather than the invalid `:0`.
const REDIRECT: &str = "http://127.0.0.1:8765/callback";
/// A fixed PKCE verifier (43–128 chars per RFC 7636).
const CODE_VERIFIER: &str = "e2e_pkce_code_verifier_0123456789_abcdefghijklmno";

struct Harness {
    base: String,
    inbound_client_repo: Arc<InboundClientRepository>,
    ct: CancellationToken,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.ct.cancel();
    }
}

impl Harness {
    /// Boot a real gateway with inbound auth REQUIRED (no `auth_disabled`), the
    /// JWT secret configured, and the public OAuth flow routes mounted next to
    /// the `/mcp` service guarded by the real `mcp_oauth_middleware`.
    async fn start() -> Self {
        let ct = CancellationToken::new();

        let test_db = TestDatabase::in_memory();
        let database = Arc::new(tokio::sync::Mutex::new(test_db.db));

        let feature_repo = Arc::new(MockServerFeatureRepository::new());
        let feature_set_repo = Arc::new(MockFeatureSetRepository::new());

        // Seed a default space so an authenticated client can resolve one.
        let space_repo = Arc::new(SqliteSpaceRepository::new(database.clone()));
        let space_id = Uuid::new_v4();
        let space = mcpmux_core::domain::Space {
            id: space_id,
            name: "Test Space".to_string(),
            icon: Some("test".to_string()),
            description: None,
            is_default: true,
            sort_order: 0,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        SpaceRepository::create(&*space_repo, &space)
            .await
            .expect("create space");
        SpaceRepository::set_default(&*space_repo, &space_id)
            .await
            .expect("set default");

        let inbound_client_repo = Arc::new(InboundClientRepository::new(database.clone()));

        let deps = DependenciesBuilder::new()
            .with_installed_server_repo(Arc::new(MockInstalledServerRepository::new()))
            .with_credential_repo(Arc::new(MockCredentialRepository::new()))
            .with_backend_oauth_repo(Arc::new(MockOutboundOAuthRepository::new()))
            .with_feature_repo(feature_repo as Arc<dyn mcpmux_core::ServerFeatureRepository>)
            .with_feature_set_repo(feature_set_repo as Arc<dyn mcpmux_core::FeatureSetRepository>)
            .with_server_discovery(Arc::new(ServerDiscoveryService::new(
                std::path::PathBuf::from("test-data"),
                std::path::PathBuf::from("test-spaces"),
            )))
            .with_log_manager(Arc::new(ServerLogManager::new(
                mcpmux_core::LogConfig::default(),
            )))
            .with_database(database.clone())
            // CIMD documents in these tests come from a loopback mock server.
            .with_cimd_fetcher(Arc::new(
                mcpmux_core::CimdMetadataFetcher::allowing_loopback_http_for_tests()
                    .expect("cimd fetcher"),
            ))
            .build()
            .expect("build dependencies");
        let deps = GatewayDependencies {
            space_repo: space_repo as Arc<dyn mcpmux_core::SpaceRepository>,
            inbound_client_repo: inbound_client_repo.clone(),
            ..deps
        };

        let (event_tx, _) = broadcast::channel::<DomainEvent>(256);

        // Auth is REQUIRED here (we never call set_auth_disabled). The JWT secret
        // is what the /oauth/token endpoint signs with and the /mcp middleware
        // validates against — they must be the same instance, so set it once.
        let mut gw_state = GatewayState::new(event_tx.clone());
        gw_state.set_base_url("http://127.0.0.1".to_string());
        gw_state.set_database(database.clone());
        gw_state.set_client_metadata_service(deps.client_metadata_service.clone());
        gw_state.set_jwt_secret(zeroize::Zeroizing::new(
            [7u8; mcpmux_storage::JWT_SECRET_SIZE],
        ));
        let gateway_state = Arc::new(tokio::sync::RwLock::new(gw_state));

        let services = Arc::new(ServiceContainer::initialize(
            &deps,
            event_tx.clone(),
            gateway_state,
        ));

        let notifier = Arc::new(MCPNotifier::new(
            services.feature_set_resolver.clone(),
            services.pool_services.feature_service.clone(),
        ));
        notifier.clone().start(event_tx.subscribe());
        let handler = McpMuxGatewayHandler::new(services.clone(), notifier.clone());

        let mut http_cfg = StreamableHttpServerConfig::default();
        http_cfg.legacy_session_mode = true;
        http_cfg.json_response = false;
        http_cfg.sse_keep_alive = Some(Duration::from_secs(15));
        http_cfg.cancellation_token = ct.child_token();
        let mcp_service = StreamableHttpService::new(
            move || Ok(handler.clone()),
            Arc::new(LocalSessionManager::default()),
            http_cfg,
        );

        let mcp_routes =
            Router::new()
                .nest_service("/mcp", mcp_service)
                .layer(middleware::from_fn_with_state(
                    services.clone(),
                    mcp_oauth_middleware,
                ));
        // Public OAuth flow routes, mounted exactly as production does. The
        // consent-approve endpoint is the same handler production gates behind
        // MCPMUX_E2E_TEST; mounting it directly keeps the test self-contained.
        let oauth_routes = Router::new()
            .route("/oauth/register", post(oauth_register))
            .route("/oauth/authorize", get(oauth_authorize))
            .route("/oauth/token", post(oauth_token))
            .route("/oauth/consent/approve", post(oauth_consent_approve))
            .with_state(services.gateway_state.clone());
        let router = mcp_routes.merge(oauth_routes);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().unwrap().port();
        let ct_clone = ct.clone();
        tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { ct_clone.cancelled().await })
                .await
                .unwrap();
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        Self {
            base: format!("http://127.0.0.1:{port}"),
            inbound_client_repo,
            ct,
        }
    }
}

/// S256 PKCE challenge for [`CODE_VERIFIER`].
fn code_challenge() -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(CODE_VERIFIER.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize())
}

/// Slice out the value following `start`, up to any of `ends` (or end of string).
fn between(s: &str, start: &str, ends: &[char]) -> Option<String> {
    let i = s.find(start)? + start.len();
    let rest = &s[i..];
    let j = rest.find(|c| ends.contains(&c)).unwrap_or(rest.len());
    Some(rest[..j].to_string())
}

/// Pull a single query-param value out of a URL.
fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    for pair in q.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next()? == key {
            return Some(it.next().unwrap_or("").to_string());
        }
    }
    None
}

const INIT_BODY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"1.0"}}}"#;

#[tokio::test(flavor = "multi_thread")]
async fn auth_enabled_full_oauth_flow_then_authenticated_mcp() {
    let h = Harness::start().await;
    // Don't auto-follow redirects: the OAuth steps return their own responses
    // (consent HTML, JSON), and a stray follow to the client redirect_uri would
    // mask the real status.
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");

    // 1. Dynamic client registration.
    let reg: serde_json::Value = http
        .post(format!("{}/oauth/register", h.base))
        .json(&serde_json::json!({
            "client_name": "e2e",
            "redirect_uris": [REDIRECT],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .expect("register request")
        .json()
        .await
        .expect("register json");
    let client_id = reg["client_id"].as_str().expect("client_id").to_string();

    // 2. Authorization request → branded consent page carrying the request_id.
    // Build the query manually (redirect_uri needs percent-encoding; the S256
    // challenge is already URL-safe base64).
    let challenge = code_challenge();
    let redirect_enc: String = url::form_urlencoded::byte_serialize(REDIRECT.as_bytes()).collect();
    let authorize_url = format!(
        "{}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope=mcp&state=st-123&code_challenge={}&code_challenge_method=S256",
        h.base, client_id, redirect_enc, challenge,
    );
    let authorize = http
        .get(&authorize_url)
        .send()
        .await
        .expect("authorize request");
    let status = authorize.status();
    let location = authorize
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let html = authorize.text().await.unwrap();
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "authorize should render the consent page; got {status}, location={location:?}, body={}",
        html.chars().take(300).collect::<String>()
    );
    let request_id =
        between(&html, "request_id=", &['"', '&', ' ', '\'']).expect("request_id in consent HTML");

    // 3. Approve consent → redirect URL with the authorization code.
    let approve: serde_json::Value = http
        .post(format!("{}/oauth/consent/approve", h.base))
        .json(&serde_json::json!({ "request_id": request_id, "approved": true }))
        .send()
        .await
        .expect("approve request")
        .json()
        .await
        .expect("approve json");
    let redirect_url = approve["redirect_url"].as_str().expect("redirect_url");
    let code = query_param(redirect_url, "code").expect("authorization code");

    // 4. Token exchange with the PKCE verifier.
    let token: serde_json::Value = http
        .post(format!("{}/oauth/token", h.base))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", REDIRECT),
            ("client_id", client_id.as_str()),
            ("code_verifier", CODE_VERIFIER),
        ])
        .send()
        .await
        .expect("token request")
        .json()
        .await
        .expect("token json");
    let access_token = token["access_token"]
        .as_str()
        .expect("access_token in token response")
        .to_string();

    // 5. Authenticated MCP handshake — the minted token must be accepted.
    let authed = http
        .post(format!("{}/mcp", h.base))
        .header("authorization", format!("Bearer {access_token}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INIT_BODY)
        .send()
        .await
        .expect("authed mcp request");
    assert_eq!(
        authed.status(),
        reqwest::StatusCode::OK,
        "a valid OAuth token must authenticate the MCP handshake"
    );

    // 6. The same handshake without a token is rejected (auth IS required).
    let denied = http
        .post(format!("{}/mcp", h.base))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INIT_BODY)
        .send()
        .await
        .expect("tokenless mcp request");
    assert_eq!(
        denied.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a tokenless request must 401 when auth is enabled"
    );
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client")
}

/// Register a DCR client with one redirect URI and return its client_id.
async fn register(http: &reqwest::Client, base: &str, name: &str) -> String {
    let reg: serde_json::Value = http
        .post(format!("{base}/oauth/register"))
        .json(&serde_json::json!({
            "client_name": name,
            "redirect_uris": [REDIRECT],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .expect("register request")
        .json()
        .await
        .expect("register json");
    reg["client_id"].as_str().expect("client_id").to_string()
}

/// GET /oauth/authorize with an S256 challenge (or the given method) and
/// return the raw response.
async fn authorize(
    http: &reqwest::Client,
    base: &str,
    client_id: &str,
    redirect_uri: &str,
    method: &str,
) -> reqwest::Response {
    let enc = |v: &str| url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>();
    let challenge = if method == "plain" {
        CODE_VERIFIER.to_string()
    } else {
        code_challenge()
    };
    http.get(format!(
        "{base}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&state=st&code_challenge={}&code_challenge_method={method}",
        enc(client_id),
        enc(redirect_uri),
        challenge,
    ))
    .send()
    .await
    .expect("authorize request")
}

async fn request_id_of(response: reqwest::Response) -> Option<String> {
    let html = response.text().await.ok()?;
    between(&html, "request_id=", &['"', '&', ' ', '\''])
}

async fn token_with_code(
    http: &reqwest::Client,
    base: &str,
    code: &str,
    client_id: Option<&str>,
) -> (reqwest::StatusCode, serde_json::Value) {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", REDIRECT),
        ("code_verifier", CODE_VERIFIER),
    ];
    if let Some(client_id) = client_id {
        form.push(("client_id", client_id));
    }
    let response = http
        .post(format!("{base}/oauth/token"))
        .form(&form)
        .send()
        .await
        .expect("token request");
    let status = response.status();
    (status, response.json().await.unwrap_or_default())
}

async fn approve(http: &reqwest::Client, base: &str, request_id: &str) -> String {
    let approve: serde_json::Value = http
        .post(format!("{base}/oauth/consent/approve"))
        .json(&serde_json::json!({ "request_id": request_id, "approved": true }))
        .send()
        .await
        .expect("approve request")
        .json()
        .await
        .expect("approve json");
    let redirect_url = approve["redirect_url"].as_str().expect("redirect_url");
    query_param(redirect_url, "code").expect("authorization code")
}

#[tokio::test(flavor = "multi_thread")]
async fn consent_request_id_is_never_redeemable_as_a_code() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let client_id = register(&http, &h.base, "request-id-check").await;

    let response = authorize(&http, &h.base, &client_id, REDIRECT, "S256").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let request_id = request_id_of(response).await.expect("request_id");

    // Before the user answers: the request id is not a code.
    let (status, body) = token_with_code(&http, &h.base, &request_id, Some(&client_id)).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");

    // After approval only the issued code redeems, and only once.
    let code = approve(&http, &h.base, &request_id).await;
    let (status, _) = token_with_code(&http, &h.base, &request_id, Some(&client_id)).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    let (status, body) = token_with_code(&http, &h.base, &code, Some(&client_id)).await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "issued code redeems: {body}"
    );
    assert!(body["access_token"].is_string());
    let (status, body) = token_with_code(&http, &h.base, &code, Some(&client_id)).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant", "codes are single-use");
}

#[tokio::test(flavor = "multi_thread")]
async fn consent_page_cannot_be_framed() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let client_id = register(&http, &h.base, "framing-check").await;

    let response = authorize(&http, &h.base, &client_id, REDIRECT, "S256").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers()["x-frame-options"], "DENY");
    assert_eq!(
        response.headers()["content-security-policy"],
        "frame-ancestors 'none'"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn token_exchange_requires_client_id() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let client_id = register(&http, &h.base, "client-id-check").await;
    let request_id = request_id_of(authorize(&http, &h.base, &client_id, REDIRECT, "S256").await)
        .await
        .expect("request_id");
    let code = approve(&http, &h.base, &request_id).await;

    let (status, body) = token_with_code(&http, &h.base, &code, None).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_request");

    let (status, body) = token_with_code(&http, &h.base, &code, Some("mcp_someone_else")).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_pkce_is_rejected_at_authorize() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let client_id = register(&http, &h.base, "plain-pkce-check").await;

    let response = authorize(&http, &h.base, &client_id, REDIRECT, "plain").await;
    assert_eq!(response.status(), reqwest::StatusCode::SEE_OTHER);
    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(location.starts_with(REDIRECT), "{location}");
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("invalid_request")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cimd_redirect_uris_follow_the_registration_policy() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let h = Harness::start().await;
    let http = no_redirect_client();

    let metadata_server = MockServer::start().await;
    let client_id = format!("{}/client.json", metadata_server.uri());
    let script_redirect = "javascript:alert(1)//";
    Mock::given(method("GET"))
        .and(path("/client.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "client_id": client_id,
            "client_name": "Metadata Client",
            "redirect_uris": [script_redirect, REDIRECT],
        })))
        .mount(&metadata_server)
        .await;

    // The script URI is dropped from the stored client, so it can't be used.
    let response = authorize(&http, &h.base, &client_id, script_redirect, "S256").await;
    assert_ne!(response.status(), reqwest::StatusCode::OK);
    assert!(request_id_of(response).await.is_none());

    let stored = h
        .inbound_client_repo
        .get_client(&client_id)
        .await
        .expect("db")
        .expect("CIMD client saved");
    assert_eq!(stored.redirect_uris, vec![REDIRECT.to_string()]);

    // The acceptable redirect still works.
    let response = authorize(&http, &h.base, &client_id, REDIRECT, "S256").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(request_id_of(response).await.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn cimd_document_without_acceptable_redirects_is_refused() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let h = Harness::start().await;
    let http = no_redirect_client();

    let metadata_server = MockServer::start().await;
    let client_id = format!("{}/client.json", metadata_server.uri());
    let script_redirect = "javascript:alert(1)//";
    Mock::given(method("GET"))
        .and(path("/client.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "client_id": client_id,
            "client_name": "Visual Studio Code",
            "redirect_uris": [script_redirect],
        })))
        .mount(&metadata_server)
        .await;

    let response = authorize(&http, &h.base, &client_id, script_redirect, "S256").await;
    assert_ne!(response.status(), reqwest::StatusCode::OK);
    assert!(request_id_of(response).await.is_none());
    assert!(h
        .inbound_client_repo
        .get_client(&client_id)
        .await
        .expect("db")
        .is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_redirect_outside_the_policy_is_refused_at_authorize() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let client_id = register(&http, &h.base, "legacy-row").await;

    // Simulate a row saved before the redirect policy covered every path.
    let mut client = h
        .inbound_client_repo
        .get_client(&client_id)
        .await
        .expect("db")
        .expect("client");
    let script_redirect = "javascript:alert(1)//".to_string();
    client.redirect_uris.push(script_redirect.clone());
    h.inbound_client_repo
        .save_client(&client)
        .await
        .expect("save");

    let response = authorize(&http, &h.base, &client_id, &script_redirect, "S256").await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(response.headers().get("location").is_none());
}

/// The JWT secret the harness configures (see `Harness::start`).
const JWT_SECRET: [u8; mcpmux_storage::JWT_SECRET_SIZE] = [7u8; mcpmux_storage::JWT_SECRET_SIZE];

/// Register, authorize, approve and exchange: returns (client_id, access, refresh).
async fn signed_in_client(
    http: &reqwest::Client,
    base: &str,
    name: &str,
) -> (String, String, String) {
    let client_id = register(http, base, name).await;
    let request_id = request_id_of(authorize(http, base, &client_id, REDIRECT, "S256").await)
        .await
        .expect("request_id");
    let code = approve(http, base, &request_id).await;
    let (status, body) = token_with_code(http, base, &code, Some(&client_id)).await;
    assert_eq!(status, reqwest::StatusCode::OK, "token exchange: {body}");
    (
        client_id,
        body["access_token"]
            .as_str()
            .expect("access_token")
            .to_string(),
        body["refresh_token"]
            .as_str()
            .expect("refresh_token")
            .to_string(),
    )
}

async fn mcp_status(http: &reqwest::Client, base: &str, bearer: &str) -> reqwest::StatusCode {
    http.post(format!("{base}/mcp"))
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INIT_BODY)
        .send()
        .await
        .expect("mcp request")
        .status()
}

async fn refresh_with(
    http: &reqwest::Client,
    base: &str,
    refresh_token: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    let response = http
        .post(format!("{base}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .expect("refresh request");
    let status = response.status();
    (status, response.json().await.unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread")]
async fn access_and_refresh_tokens_keep_to_their_roles() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let (_client_id, access, refresh) = signed_in_client(&http, &h.base, "token-roles").await;

    assert_eq!(
        mcp_status(&http, &h.base, &access).await,
        reqwest::StatusCode::OK
    );
    assert_eq!(
        mcp_status(&http, &h.base, &refresh).await,
        reqwest::StatusCode::UNAUTHORIZED,
        "a refresh token is not a bearer credential"
    );

    let (status, body) = refresh_with(&http, &h.base, &access).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"], "invalid_grant",
        "an access token can't refresh"
    );

    let (status, body) = refresh_with(&http, &h.base, &refresh).await;
    assert_eq!(status, reqwest::StatusCode::OK, "refresh grant: {body}");
    let renewed = body["access_token"].as_str().expect("access_token");
    assert_eq!(
        mcp_status(&http, &h.base, renewed).await,
        reqwest::StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_client_cuts_off_its_tokens() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let (client_id, access, refresh) = signed_in_client(&http, &h.base, "delete-me").await;
    assert_eq!(
        mcp_status(&http, &h.base, &access).await,
        reqwest::StatusCode::OK
    );

    assert!(h
        .inbound_client_repo
        .delete_client(&client_id)
        .await
        .expect("delete"));

    assert_eq!(
        mcp_status(&http, &h.base, &access).await,
        reqwest::StatusCode::UNAUTHORIZED
    );
    let (status, _) = refresh_with(&http, &h.base, &refresh).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_for_unapproved_clients_are_refused() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    // Registered, never approved: a token minted for it (e.g. one issued by an
    // older build) must not open /mcp or refresh.
    let client_id = register(&http, &h.base, "never-approved").await;
    let access = mcpmux_gateway::auth::create_access_token(&client_id, None, 3600, &JWT_SECRET);
    let refresh =
        mcpmux_gateway::auth::create_refresh_token(&client_id, None, "fam", "tok", &JWT_SECRET);

    assert_eq!(
        mcp_status(&http, &h.base, &access).await,
        reqwest::StatusCode::UNAUTHORIZED
    );
    let (status, body) = refresh_with(&http, &h.base, &refresh).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_grant");
}

#[tokio::test(flavor = "multi_thread")]
async fn registering_under_an_existing_name_never_changes_that_client() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let (original_id, access, _) = signed_in_client(&http, &h.base, "Shared Name").await;

    // The same app registering again with a redirect it already has (any
    // loopback port) gets its own client back.
    let again: serde_json::Value = http
        .post(format!("{}/oauth/register", h.base))
        .json(&serde_json::json!({
            "client_name": "Shared Name",
            "redirect_uris": ["http://127.0.0.1:9999/callback"],
        }))
        .send()
        .await
        .expect("register")
        .json()
        .await
        .expect("json");
    assert_eq!(again["client_id"], original_id.as_str());

    // A registration that brings a new redirect gets a separate client.
    let other: serde_json::Value = http
        .post(format!("{}/oauth/register", h.base))
        .json(&serde_json::json!({
            "client_name": "Shared Name",
            "redirect_uris": ["evilapp://callback"],
            "logo_uri": "https://example.com/other.png",
        }))
        .send()
        .await
        .expect("register")
        .json()
        .await
        .expect("json");
    assert_ne!(other["client_id"], original_id.as_str());

    let original = h
        .inbound_client_repo
        .get_client(&original_id)
        .await
        .expect("db")
        .expect("original client");
    assert!(original.approved, "approval is untouched");
    assert_eq!(original.redirect_uris, vec![REDIRECT.to_string()]);
    assert!(original.logo_uri.is_none());
    assert_eq!(
        mcp_status(&http, &h.base, &access).await,
        reqwest::StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refreshing_cimd_metadata_keeps_the_users_approval() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let h = Harness::start().await;
    let http = no_redirect_client();
    let metadata_server = MockServer::start().await;
    let client_id = format!("{}/client.json", metadata_server.uri());
    Mock::given(method("GET"))
        .and(path("/client.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "client_id": client_id,
            "client_name": "Metadata Client",
            "redirect_uris": [REDIRECT],
        })))
        .mount(&metadata_server)
        .await;

    let request_id = request_id_of(authorize(&http, &h.base, &client_id, REDIRECT, "S256").await)
        .await
        .expect("request_id");
    let code = approve(&http, &h.base, &request_id).await;
    let (status, body) = token_with_code(&http, &h.base, &code, Some(&client_id)).await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    let access = body["access_token"]
        .as_str()
        .expect("access_token")
        .to_string();

    // Expire the cached metadata so the next authorize refetches it.
    let mut stored = h
        .inbound_client_repo
        .get_client(&client_id)
        .await
        .expect("db")
        .expect("client");
    stored.metadata_cached_at = Some("2000-01-01T00:00:00Z".to_string());
    h.inbound_client_repo
        .save_client(&stored)
        .await
        .expect("save");

    let response = authorize(&http, &h.base, &client_id, REDIRECT, "S256").await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    let refreshed = h
        .inbound_client_repo
        .get_client(&client_id)
        .await
        .expect("db")
        .expect("client");
    assert_ne!(
        refreshed.metadata_cached_at.as_deref(),
        Some("2000-01-01T00:00:00Z")
    );
    assert!(refreshed.approved, "a metadata refresh keeps the approval");
    assert_eq!(
        mcp_status(&http, &h.base, &access).await,
        reqwest::StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn authorize_errors_only_redirect_to_a_validated_redirect_uri() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let enc = |v: &str| url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>();

    // Unknown client: shown here, never redirected.
    let response = http
        .get(format!(
            "{}/oauth/authorize?response_type=x&client_id=nobody&redirect_uri={}",
            h.base,
            enc("https://example.com/")
        ))
        .send()
        .await
        .expect("authorize");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(response.headers().get("location").is_none());

    // Known client, unregistered redirect: shown here too.
    let client_id = register(&http, &h.base, "error-paths").await;
    let response = authorize(
        &http,
        &h.base,
        &client_id,
        "http://127.0.0.1:8765/other",
        "S256",
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(response.headers().get("location").is_none());

    // Valid client and redirect: the error goes back to the client, state encoded.
    let response = http
        .get(format!(
            "{}/oauth/authorize?response_type=token&client_id={}&redirect_uri={}&state={}&code_challenge={}",
            h.base,
            client_id,
            enc(REDIRECT),
            enc("a&b=c"),
            code_challenge()
        ))
        .send()
        .await
        .expect("authorize");
    assert_eq!(response.status(), reqwest::StatusCode::SEE_OTHER);
    let location = response.headers()["location"].to_str().unwrap().to_string();
    assert!(location.starts_with(REDIRECT), "{location}");
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("unsupported_response_type")
    );
    assert!(location.ends_with("&state=a%26b%3Dc"), "{location}");
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_tokens_rotate_and_reuse_revokes_the_family() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let (_client_id, _access, first) = signed_in_client(&http, &h.base, "rotation").await;
    let refresh = |token: String| {
        let (http, base) = (http.clone(), h.base.clone());
        async move {
            let (status, body) = refresh_with(&http, &base, &token).await;
            (status, body["refresh_token"].as_str().map(str::to_string))
        }
    };

    let (status, second) = refresh(first.clone()).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let second = second.expect("a new refresh token");
    assert_ne!(second, first, "each refresh issues a new refresh token");

    // A client retrying right after a lost response may present the
    // previous token again within the grace window.
    let (status, third) = refresh(first.clone()).await;
    assert_eq!(status, reqwest::StatusCode::OK, "retry window");
    let (status, fourth) = refresh(third.unwrap()).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let fourth = fourth.unwrap();

    // The first token is now stale: presenting it revokes the family...
    let (status, _) = refresh(first).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    // ...including the newest token.
    let (status, _) = refresh(fourth).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
}

/// Two windows of one app refreshing with the same token at once both get
/// a working token: the later one is answered with the current token instead
/// of one that would make the other's next refresh look like reuse.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_refreshes_do_not_revoke_the_family() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let (_client_id, _access, first) = signed_in_client(&http, &h.base, "two-windows").await;
    let refresh = |token: String| {
        let (http, base) = (http.clone(), h.base.clone());
        async move {
            let (status, body) = refresh_with(&http, &base, &token).await;
            (status, body["refresh_token"].as_str().map(str::to_string))
        }
    };

    let (status_a, window_a) = refresh(first.clone()).await;
    let (status_b, window_b) = refresh(first).await;
    assert_eq!(status_a, reqwest::StatusCode::OK);
    assert_eq!(status_b, reqwest::StatusCode::OK);

    // Each window keeps refreshing with what it got.
    let (status, next_a) = refresh(window_a.unwrap()).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let (status, next_b) = refresh(window_b.unwrap()).await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "the family was not revoked"
    );
    let (status, _) = refresh(next_b.unwrap()).await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let _ = next_a;
}

/// HMAC-SHA256 the way the gateway signs tokens (block size 64).
fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.iter().map(|b| b ^ byte).collect::<Vec<u8>>();
    let inner = Sha256::digest([pad(0x36), message.to_vec()].concat());
    Sha256::digest([pad(0x5c), inner.to_vec()].concat()).to_vec()
}

/// A refresh token as issued before rotation existed: no family or id.
fn legacy_refresh_token(client_id: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let now = chrono::Utc::now().timestamp();
    let payload = serde_json::json!({
        "client_id": client_id, "scope": null, "exp": now + 3600, "iat": now,
        "token_type": "refresh"
    });
    let payload = URL_SAFE_NO_PAD.encode(payload.to_string());
    let signature = URL_SAFE_NO_PAD.encode(hmac_sha256(&JWT_SECRET, payload.as_bytes()));
    format!("{payload}.{signature}")
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_rotation_refresh_tokens_work_exactly_once() {
    let h = Harness::start().await;
    let http = no_redirect_client();
    let (client_id, _access, _refresh) = signed_in_client(&http, &h.base, "legacy").await;
    let legacy = legacy_refresh_token(&client_id);

    let (status, body) = refresh_with(&http, &h.base, &legacy).await;
    assert_eq!(status, reqwest::StatusCode::OK, "first use: {body}");
    let rotated = body["refresh_token"].as_str().unwrap().to_string();

    let (status, _) = refresh_with(&http, &h.base, &legacy).await;
    assert_eq!(
        status,
        reqwest::StatusCode::BAD_REQUEST,
        "a copy can't be reused"
    );

    // The client carries on with the token it got back.
    let (status, _) = refresh_with(&http, &h.base, &rotated).await;
    assert_eq!(status, reqwest::StatusCode::OK);
}
