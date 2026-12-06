//! CredentialProfile integration tests
//!
//! Tests for central credential profiles:
//! - CRUD operations with row-bound encrypted storage & immutable `server_id`
//! - Unconditional refusal of tampered, moved, or plaintext values
//! - Zero-decryption summaries with Space blast-radius (`usages`)
//! - Preservation across server uninstalls
//! - True revocation on profile deletion (no secret duplication in `installed_servers`)
//! - WAL ciphertext erasure on rotation and deletion (MMX-28)
//! - Single-point rotation resolved live at gateway transport resolution time
//! - `ServerAppService::update_config` validation and duplicate-key stripping

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tests::fixtures;
use tokio::sync::Mutex;

use mcpmux_core::application::ServerAppService;
use mcpmux_core::repository::{
    CredentialProfileRepository, InstalledServerRepository, SpaceRepository,
};
use mcpmux_core::service::CredentialProfileService;
use mcpmux_core::{
    create_shared_event_bus, CredentialProfile, InputDefinition, InstalledServer, TransportConfig,
    TransportMetadata,
};
use mcpmux_gateway::pool::transport::resolution::{
    missing_required_inputs, resolve_transport_config,
};
use mcpmux_gateway::pool::transport::ResolvedTransport;
use mcpmux_storage::{
    generate_master_key, Database, FieldEncryptor, SqliteCredentialProfileRepository,
    SqliteInstalledServerRepository, SqliteSpaceRepository,
};

struct TestContext {
    db: Arc<Mutex<Database>>,
    _enc: Arc<FieldEncryptor>,
    profile_repo: Arc<SqliteCredentialProfileRepository>,
    server_repo: Arc<SqliteInstalledServerRepository>,
    space_repo: Arc<SqliteSpaceRepository>,
    dir: tempfile::TempDir,
}

async fn setup() -> TestContext {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("mcpmux.db");
    let db = Arc::new(Mutex::new(Database::open(&db_path).unwrap()));
    let master_key = generate_master_key().unwrap();
    let enc = Arc::new(FieldEncryptor::new(&master_key).unwrap());

    let profile_repo = Arc::new(SqliteCredentialProfileRepository::new(
        Arc::clone(&db),
        Arc::clone(&enc),
    ));
    let server_repo = Arc::new(SqliteInstalledServerRepository::new(
        Arc::clone(&db),
        Arc::clone(&enc),
    ));
    let space_repo = Arc::new(SqliteSpaceRepository::new(Arc::clone(&db)));

    TestContext {
        db,
        _enc: enc,
        profile_repo,
        server_repo,
        space_repo,
        dir,
    }
}

fn file_contains(path: &Path, needle: &[u8]) -> bool {
    std::fs::read(path)
        .map(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
        .unwrap_or(false)
}

fn nowhere_in_db_files(dir: &Path, needle: &str) {
    for name in ["mcpmux.db", "mcpmux.db-wal"] {
        assert!(
            !file_contains(&dir.join(name), needle.as_bytes()),
            "old ciphertext still present in {name}"
        );
    }
}

#[tokio::test]
async fn test_credential_profile_crud_rename_and_immutable_server_id() {
    let ctx = setup().await;

    let mut values = HashMap::new();
    values.insert("api_key".to_string(), "sk-live-123456789".to_string());
    values.insert(
        "endpoint".to_string(),
        "https://api.example.com".to_string(),
    );

    let profile = CredentialProfile::new("Work Profile", "com.example.mcp", values.clone())
        .with_server_name("Example MCP");
    let profile_id = profile.id;

    // 1. Save
    ctx.profile_repo.save(&profile).await.unwrap();

    // 2. Get by ID
    let loaded = ctx.profile_repo.get(&profile_id).await.unwrap().unwrap();
    assert_eq!(loaded.id, profile_id);
    assert_eq!(loaded.name, "Work Profile");
    assert_eq!(loaded.server_id, "com.example.mcp");
    assert_eq!(loaded.server_name.as_deref(), Some("Example MCP"));
    assert_eq!(loaded.values, values);

    // 3. Summary lists sorted keys without decrypting secrets
    let summaries = ctx.profile_repo.list_summaries().await.unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].input_keys, vec!["api_key", "endpoint"]);
    assert_eq!(summaries[0].usage_count, 0);
    assert!(summaries[0].usages.is_empty());

    // 4. List for server
    let for_srv = ctx
        .profile_repo
        .list_summaries_for_server("com.example.mcp")
        .await
        .unwrap();
    assert_eq!(for_srv.len(), 1);

    let for_other = ctx
        .profile_repo
        .list_summaries_for_server("com.other.mcp")
        .await
        .unwrap();
    assert!(for_other.is_empty());

    // 5. Rename leaves ciphertext untouched
    let ciphertext_before: String = ctx
        .db
        .lock()
        .await
        .connection()
        .query_row(
            "SELECT values_encrypted FROM credential_profiles WHERE id = ?1",
            [profile_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    let renamed = ctx
        .profile_repo
        .rename(&profile_id, "Renamed Work Profile", chrono::Utc::now())
        .await
        .unwrap();
    assert!(renamed);
    let ciphertext_after: String = ctx
        .db
        .lock()
        .await
        .connection()
        .query_row(
            "SELECT values_encrypted FROM credential_profiles WHERE id = ?1",
            [profile_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ciphertext_before, ciphertext_after);

    // 6. Update cannot reassign `server_id` (immutable after creation)
    let mut updated = ctx.profile_repo.get(&profile_id).await.unwrap().unwrap();
    updated.name = "Updated Work Profile".to_string();
    updated.server_id = "com.hijacked.mcp".to_string();
    updated
        .values
        .insert("api_key".to_string(), "sk-live-NEW-KEY".to_string());
    ctx.profile_repo.save(&updated).await.unwrap();

    let reloaded = ctx.profile_repo.get(&profile_id).await.unwrap().unwrap();
    assert_eq!(reloaded.name, "Updated Work Profile");
    assert_eq!(reloaded.server_id, "com.example.mcp");
    assert_eq!(reloaded.values.get("api_key").unwrap(), "sk-live-NEW-KEY");

    // 7. Delete
    ctx.profile_repo.delete(&profile_id).await.unwrap();
    let deleted = ctx.profile_repo.get(&profile_id).await.unwrap();
    assert!(deleted.is_none());
}

#[tokio::test]
async fn test_credential_profile_row_binding_and_no_plaintext_fallback() {
    let ctx = setup().await;

    let mut vals_a = HashMap::new();
    vals_a.insert("token".to_string(), "token_a".to_string());
    let profile_a = CredentialProfile::new("Profile A", "server-a", vals_a);

    let mut vals_b = HashMap::new();
    vals_b.insert("token".to_string(), "token_b".to_string());
    let profile_b = CredentialProfile::new("Profile B", "server-b", vals_b);

    ctx.profile_repo.save(&profile_a).await.unwrap();
    ctx.profile_repo.save(&profile_b).await.unwrap();

    // Tamper Profile B with Profile A's ciphertext
    ctx.db
        .lock()
        .await
        .connection()
        .execute(
            &format!(
                "UPDATE credential_profiles SET values_encrypted =
                   (SELECT values_encrypted FROM credential_profiles WHERE id = '{}')
                 WHERE id = '{}'",
                profile_a.id, profile_b.id
            ),
            [],
        )
        .unwrap();

    // Decrypting Profile B must FAIL because AEAD AAD was bound to Profile A's id
    assert!(ctx.profile_repo.get(&profile_b.id).await.is_err());

    // Even with a corrupted row, `list_summaries()` succeeds without decrypting secrets,
    // and `list()` gracefully skips the corrupt row rather than failing completely.
    let summaries = ctx.profile_repo.list_summaries().await.unwrap();
    assert_eq!(summaries.len(), 2);
    let readable = ctx.profile_repo.list().await.unwrap();
    assert_eq!(readable.len(), 1);
    assert_eq!(readable[0].id, profile_a.id);

    // Unconditional refusal of plaintext JSON (even when `requires_bound()` is false)
    ctx.db
        .lock()
        .await
        .connection()
        .execute(
            "UPDATE credential_profiles SET values_encrypted = '{\"token\":\"plaintext\"}' WHERE id = ?1",
            [profile_b.id.to_string()],
        )
        .unwrap();
    assert!(ctx.profile_repo.get(&profile_b.id).await.is_err());
}

#[tokio::test]
async fn test_wal_erasure_on_profile_rotation_and_deletion() {
    let ctx = setup().await;

    let profile = CredentialProfile::new(
        "Rotatable",
        "github",
        HashMap::from([(
            "GITHUB_TOKEN".to_string(),
            "ghp_old_secret_12345".to_string(),
        )]),
    );
    let profile_id = profile.id;
    ctx.profile_repo.save(&profile).await.unwrap();

    let old_ciphertext: String = ctx
        .db
        .lock()
        .await
        .connection()
        .query_row(
            "SELECT values_encrypted FROM credential_profiles WHERE id = ?1",
            [profile_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(file_contains(
        &ctx.dir.path().join("mcpmux.db"),
        old_ciphertext.as_bytes()
    ));

    // Rotate secret — old ciphertext must vanish from both DB and WAL
    let mut rotated = profile;
    rotated.values.insert(
        "GITHUB_TOKEN".to_string(),
        "ghp_new_secret_67890".to_string(),
    );
    ctx.profile_repo.save(&rotated).await.unwrap();
    nowhere_in_db_files(ctx.dir.path(), &old_ciphertext);

    let new_ciphertext: String = ctx
        .db
        .lock()
        .await
        .connection()
        .query_row(
            "SELECT values_encrypted FROM credential_profiles WHERE id = ?1",
            [profile_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(new_ciphertext, old_ciphertext);

    // Delete profile — new ciphertext must vanish from both DB and WAL
    ctx.profile_repo.delete(&profile_id).await.unwrap();
    nowhere_in_db_files(ctx.dir.path(), &new_ciphertext);
}

#[tokio::test]
async fn test_uninstall_server_preserves_central_credential_profile() {
    let ctx = setup().await;

    let space = fixtures::test_space("Test Space");
    ctx.space_repo.create(&space).await.unwrap();

    let mut values = HashMap::new();
    values.insert("api_key".to_string(), "permanent_secret".to_string());
    let profile = CredentialProfile::new("Central Account", "github", values);
    let profile_id = profile.id;
    ctx.profile_repo.save(&profile).await.unwrap();

    // Link server to profile WITHOUT copying secrets into `input_values`
    let server = InstalledServer::new(space.id.to_string(), "github")
        .with_credential_profile(Some(profile_id));
    let server_id = server.id;
    ctx.server_repo.install(&server).await.unwrap();

    let summary = ctx
        .profile_repo
        .get_summary(&profile_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.usage_count, 1);
    assert_eq!(summary.usages.len(), 1);
    assert_eq!(summary.usages[0].space_name, "Test Space");

    // Uninstall server
    ctx.server_repo.uninstall(&server_id).await.unwrap();
    assert!(ctx.server_repo.get(&server_id).await.unwrap().is_none());

    // Central credential profile MUST survive unchanged with 0 usages
    let surviving_profile = ctx.profile_repo.get(&profile_id).await.unwrap().unwrap();
    assert_eq!(surviving_profile.name, "Central Account");
    assert_eq!(
        surviving_profile.values.get("api_key").unwrap(),
        "permanent_secret"
    );
    assert_eq!(ctx.profile_repo.count_usages(&profile_id).await.unwrap(), 0);
}

#[tokio::test]
async fn test_single_point_rotation_and_deletion_resolve_dynamically_in_gateway() {
    let ctx = setup().await;

    let space_work = fixtures::test_space("Work");
    let space_client = fixtures::test_space("Client");
    ctx.space_repo.create(&space_work).await.unwrap();
    ctx.space_repo.create(&space_client).await.unwrap();

    let service = CredentialProfileService::new(
        Arc::clone(&ctx.profile_repo) as Arc<dyn CredentialProfileRepository>,
        Arc::clone(&ctx.server_repo) as Arc<dyn InstalledServerRepository>,
    );

    let created = service
        .create(
            "Shared API Key",
            "openai",
            Some("OpenAI".to_string()),
            HashMap::from([
                (
                    "OPENAI_API_KEY".to_string(),
                    "sk-v1-secret-value".to_string(),
                ),
                (
                    "EXTRA_TOKEN".to_string(),
                    "extra-v1-secret-value".to_string(),
                ),
            ]),
        )
        .await
        .unwrap();
    let profile_id = created.id;

    // Install linked servers across two Spaces with per-Space non-secret inputs only
    let s1 = InstalledServer::new(space_work.id.to_string(), "openai")
        .with_credential_profile(Some(profile_id))
        .with_inputs(HashMap::from([("ORG".to_string(), "work-org".to_string())]));
    let s1_id = s1.id;
    ctx.server_repo.install(&s1).await.unwrap();

    let s2 = InstalledServer::new(space_client.id.to_string(), "openai")
        .with_credential_profile(Some(profile_id))
        .with_inputs(HashMap::from([(
            "ORG".to_string(),
            "client-org".to_string(),
        )]));
    let s2_id = s2.id;
    ctx.server_repo.install(&s2).await.unwrap();

    let transport_def = TransportConfig::Stdio {
        command: "node".to_string(),
        args: vec!["server.js".to_string()],
        env: HashMap::from([(
            "OPENAI_API_KEY".to_string(),
            "${input:OPENAI_API_KEY}".to_string(),
        )]),
        metadata: TransportMetadata {
            inputs: vec![InputDefinition {
                id: "OPENAI_API_KEY".to_string(),
                label: "API Key".to_string(),
                r#type: "text".to_string(),
                required: true,
                secret: true,
                description: None,
                default: None,
                placeholder: None,
                obtain_url: None,
                obtain_instructions: None,
            }],
        },
    };

    // Summary reports both Spaces as blast radius
    let summary = service.get_summary(&profile_id).await.unwrap().unwrap();
    assert_eq!(summary.usage_count, 2);
    let space_names: Vec<&str> = summary
        .usages
        .iter()
        .map(|u| u.space_name.as_str())
        .collect();
    assert_eq!(space_names, vec!["Client", "Work"]);

    // 1. Rotate key AND remove EXTRA_TOKEN in one profile update
    let update_res = service
        .update(
            &profile_id,
            "Shared API Key (Rotated)",
            HashMap::from([(
                "OPENAI_API_KEY".to_string(),
                "sk-v2-rotated-value".to_string(),
            )]),
        )
        .await
        .unwrap();
    assert_eq!(update_res.affected_servers.len(), 2);

    // Secrets are NOT copied into installed_servers.input_values
    let s1_after = ctx.server_repo.get(&s1_id).await.unwrap().unwrap();
    let s2_after = ctx.server_repo.get(&s2_id).await.unwrap().unwrap();
    assert!(!s1_after.input_values.contains_key("OPENAI_API_KEY"));
    assert!(!s2_after.input_values.contains_key("OPENAI_API_KEY"));

    // Gateway runtime resolution resolves rotated value and omits deleted EXTRA_TOKEN
    let ResolvedTransport::Stdio { env, redact, .. } = resolve_transport_config(
        &transport_def,
        &s1_after,
        Some(ctx.profile_repo.as_ref()),
        None,
    )
    .await
    .unwrap() else {
        panic!("expected stdio transport");
    };
    assert_eq!(
        env.get("OPENAI_API_KEY").map(String::as_str),
        Some("sk-v2-rotated-value")
    );
    assert_eq!(env.get("ORG").map(String::as_str), Some("work-org"));
    assert!(!env.contains_key("EXTRA_TOKEN"));
    assert!(redact.contains(&"sk-v2-rotated-value".to_string()));

    // 2. Delete profile: returns affected servers and immediately revokes secrets
    let deleted_affected = service.delete(&profile_id).await.unwrap();
    assert_eq!(deleted_affected.len(), 2);

    let s1_revoked = ctx.server_repo.get(&s1_id).await.unwrap().unwrap();
    assert_eq!(s1_revoked.credential_profile_id, None);
    assert!(missing_required_inputs(&transport_def, &s1_revoked, None));

    let ResolvedTransport::Stdio {
        env: revoked_env, ..
    } = resolve_transport_config(
        &transport_def,
        &s1_revoked,
        Some(ctx.profile_repo.as_ref()),
        None,
    )
    .await
    .unwrap()
    else {
        panic!("expected stdio transport");
    };
    assert_ne!(
        revoked_env.get("OPENAI_API_KEY").map(String::as_str),
        Some("sk-v2-rotated-value")
    );
}

#[tokio::test]
async fn test_server_app_service_validates_profile_link_and_strips_duplicate_secrets() {
    let ctx = setup().await;
    let space = fixtures::test_space("Work");
    ctx.space_repo.create(&space).await.unwrap();

    let github_profile = CredentialProfile::new(
        "GitHub Work",
        "github",
        HashMap::from([("GITHUB_TOKEN".to_string(), "ghp_secret_12345".to_string())]),
    );
    let slack_profile = CredentialProfile::new(
        "Slack Work",
        "slack",
        HashMap::from([("SLACK_TOKEN".to_string(), "xoxb_secret_12345".to_string())]),
    );
    ctx.profile_repo.save(&github_profile).await.unwrap();
    ctx.profile_repo.save(&slack_profile).await.unwrap();

    let installed = InstalledServer::new(space.id.to_string(), "github");
    ctx.server_repo.install(&installed).await.unwrap();

    let bus = create_shared_event_bus();
    let app_service = ServerAppService::new(
        Arc::clone(&ctx.server_repo) as Arc<dyn InstalledServerRepository>,
        None,
        None,
        bus.sender(),
    )
    .with_credential_profile_repo(
        Arc::clone(&ctx.profile_repo) as Arc<dyn CredentialProfileRepository>
    );

    // Cross-server profile linkage MUST fail
    let cross_err = app_service
        .update_config(
            space.id,
            "github",
            HashMap::new(),
            None,
            None,
            None,
            Some(Some(slack_profile.id)),
        )
        .await;
    assert!(cross_err.is_err());

    // Valid link strips keys owned by the profile while keeping per-Space keys
    let linked = app_service
        .update_config(
            space.id,
            "github",
            HashMap::from([
                ("GITHUB_TOKEN".to_string(), "stale-local-copy".to_string()),
                ("GITHUB_ORG".to_string(), "mcpmux".to_string()),
            ]),
            None,
            None,
            None,
            Some(Some(github_profile.id)),
        )
        .await
        .unwrap();
    assert_eq!(linked.credential_profile_id, Some(github_profile.id));
    assert!(!linked.input_values.contains_key("GITHUB_TOKEN"));
    assert_eq!(
        linked.input_values.get("GITHUB_ORG").map(String::as_str),
        Some("mcpmux")
    );

    // Passing `None` for `credential_profile_id` preserves the existing link
    let preserved = app_service
        .update_config(
            space.id,
            "github",
            HashMap::from([("GITHUB_ORG".to_string(), "mcpmux-2".to_string())]),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(preserved.credential_profile_id, Some(github_profile.id));

    // Passing `Some(None)` explicitly unlinks
    let unlinked = app_service
        .update_config(
            space.id,
            "github",
            HashMap::from([("GITHUB_ORG".to_string(), "mcpmux-2".to_string())]),
            None,
            None,
            None,
            Some(None),
        )
        .await
        .unwrap();
    assert_eq!(unlinked.credential_profile_id, None);
}
