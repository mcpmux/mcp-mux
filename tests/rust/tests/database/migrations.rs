//! Migration tests

use mcpmux_storage::Database;
use tests::db::TestDatabase;

#[test]
fn test_migrations_run_successfully() {
    // Database::open runs migrations automatically
    let test_db = TestDatabase::new();

    // If we get here, migrations succeeded
    assert!(test_db.db_path().exists());
}

#[test]
fn test_migrations_are_idempotent() {
    let test_db = TestDatabase::new();

    // Opening the same database again should not fail
    let db2 = Database::open(test_db.db_path());
    assert!(db2.is_ok());
}

#[test]
fn test_database_creates_file() {
    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let db_path = temp_dir.path().join("mcpmux.db");

    // Initially no database file
    assert!(!db_path.exists());

    // Open database (creates file)
    let _db = Database::open(&db_path).expect("Failed to open database");

    // Now database file should exist
    assert!(db_path.exists());
}

#[test]
fn test_in_memory_database() {
    // In-memory database should also run migrations
    let db = Database::open_in_memory().expect("Failed to open in-memory database");

    // Verify it's usable (we can't really check much else)
    drop(db);
}

/// Migration 017 must drop feature_set_members that point at a feature or
/// feature set that no longer exists (orphans from the pre-refactor member
/// identity), while keeping members that still resolve.
#[test]
fn test_017_purges_orphaned_feature_set_members() {
    let test_db = TestDatabase::new();
    let conn = test_db.db.connection();

    // Seed a space, a custom FS, one live feature, and three members:
    //   m1 — valid feature member (points to the live feature)        → keep
    //   m2 — orphaned feature member (old "server/tool" identity)     → purge
    //   m3 — composition member pointing at a deleted FS              → purge
    conn.execute_batch(
        "INSERT INTO spaces (id,name,icon,description,is_default,sort_order,created_at,updated_at)
           VALUES ('s1','S','x','',0,0,datetime('now'),datetime('now'));
         INSERT INTO feature_sets
           (id,name,description,icon,space_id,feature_set_type,server_id,is_builtin,is_deleted,created_at,updated_at)
           VALUES ('fs1','FS','','','s1','custom',NULL,0,0,datetime('now'),datetime('now'));
         INSERT INTO server_features
           (id,space_id,server_id,feature_type,feature_name,discovered_at,last_seen_at,is_available)
           VALUES ('feat-live','s1','srv','tool','do_thing',datetime('now'),datetime('now'),1);
         INSERT INTO feature_set_members (id,feature_set_id,member_type,member_id,mode,created_at) VALUES
           ('m1','fs1','feature','feat-live','include',datetime('now')),
           ('m2','fs1','feature','srv/do_thing','include',datetime('now')),
           ('m3','fs1','feature_set','fs-gone','include',datetime('now'));",
    )
    .expect("seed failed");

    // Re-apply migration 017 (idempotent) to exercise the purge on the seeded orphans.
    conn.execute_batch(include_str!(
        "../../../../crates/mcpmux-storage/src/migrations/017_purge_orphaned_feature_set_members.sql"
    ))
    .expect("migration 017 failed");

    let remaining: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT member_id FROM feature_set_members WHERE feature_set_id='fs1' ORDER BY member_id")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };

    assert_eq!(
        remaining,
        vec!["feat-live".to_string()],
        "only the still-resolvable feature member should survive the purge"
    );
}

/// Migration 018 rewrites the auto-seeded Starter FS's now-stale "no special
/// routing role; delete freely" description (the Starter is the default
/// fallback again and can't be deleted), but only on rows that STILL match the
/// exact 014/015 seed text — a Starter an operator re-described keeps its copy.
#[test]
fn test_018_rewrites_stale_starter_description_only() {
    const STALE: &str = "Auto-created with this Space. Edit, rename, or delete freely — bindings and per-client grants pick FeatureSets explicitly, so this one has no special routing role.";
    const FRESH: &str = "Auto-created with this Space — the default set for folders you haven't explicitly mapped. Edit which tools it includes to change what they get. Its name is fixed and it can't be deleted.";

    let test_db = TestDatabase::new();
    let conn = test_db.db.connection();

    // Two builtin Starter rows: one still carrying the stale 014/015 copy
    // (should be rewritten), one an operator customized (must be left alone).
    conn.execute_batch(
        "INSERT INTO spaces (id,name,icon,description,is_default,sort_order,created_at,updated_at)
           VALUES ('s-stale','Stale','x','',0,0,datetime('now'),datetime('now')),
                  ('s-cust','Custom','x','',0,0,datetime('now'),datetime('now'));
         INSERT INTO feature_sets
           (id,name,description,icon,space_id,feature_set_type,server_id,is_builtin,is_deleted,created_at,updated_at)
           VALUES
           ('fs_default_s-stale','Starter',
            'Auto-created with this Space. Edit, rename, or delete freely — bindings and per-client grants pick FeatureSets explicitly, so this one has no special routing role.',
            '⭐','s-stale','starter',NULL,1,0,datetime('now'),datetime('now')),
           ('fs_default_s-cust','Starter','My own words','⭐','s-cust','starter',NULL,1,0,datetime('now'),datetime('now'));",
    )
    .expect("seed failed");

    // Re-apply migration 018 (idempotent) to exercise the rewrite.
    conn.execute_batch(include_str!(
        "../../../../crates/mcpmux-storage/src/migrations/018_starter_is_default_fallback_copy.sql"
    ))
    .expect("migration 018 failed");

    let desc = |id: &str| -> String {
        conn.query_row(
            "SELECT description FROM feature_sets WHERE id = ?",
            [id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };

    assert_eq!(
        desc("fs_default_s-stale"),
        FRESH,
        "stale copy should be rewritten"
    );
    assert_ne!(STALE, FRESH); // guard against the strings drifting equal
    assert_eq!(
        desc("fs_default_s-cust"),
        "My own words",
        "operator-customized copy must be preserved"
    );
}

// ---------------------------------------------------------------------------
// Upgrade path — applying NEW migrations to an EXISTING (older) on-disk DB.
//
// Every other test here uses a FRESH in-memory DB, where all migrations run at
// once — so they never catch a migration that fails to apply when a real user
// opens a database created by a previous release. These two do.
// ---------------------------------------------------------------------------

fn table_exists(db: &Database, name: &str) -> bool {
    db.connection()
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
            [name],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

fn column_exists(db: &Database, table: &str, column: &str) -> bool {
    let sql = format!("SELECT COUNT(*) > 0 FROM pragma_table_info('{table}') WHERE name=?1");
    db.connection()
        .query_row(&sql, [column], |r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

#[test]
fn test_new_schema_objects_exist_after_migration() {
    // A fresh migrate must produce every object the API-key + mapping features
    // depend on — a regression guard against a migration being dropped or broken.
    let db = Database::open_in_memory().expect("open");
    assert!(
        table_exists(&db, "inbound_client_api_keys"),
        "migration 020 must create inbound_client_api_keys"
    );
    assert!(
        column_exists(&db, "workspace_bindings", "binding_type"),
        "migration 021 must add workspace_bindings.binding_type"
    );
    assert!(
        column_exists(&db, "inbound_clients", "locked_space_id"),
        "migration 022 must add inbound_clients.locked_space_id"
    );
    assert!(
        column_exists(&db, "feature_sets", "auto_include"),
        "migration 023 must add feature_sets.auto_include"
    );
    assert!(
        column_exists(&db, "outbound_oauth_clients", "client_secret_encrypted"),
        "migration 024 must add outbound_oauth_clients.client_secret_encrypted"
    );
    for column in ["token_endpoint_auth_method", "client_secret_expires_at"] {
        assert!(
            column_exists(&db, "outbound_oauth_clients", column),
            "migration 025 must add outbound_oauth_clients.{column}"
        );
    }
    assert!(
        table_exists(&db, "credential_profiles"),
        "migration 027 must create credential_profiles"
    );
    assert!(
        column_exists(&db, "installed_servers", "credential_profile_id"),
        "migration 027 must add installed_servers.credential_profile_id"
    );
    assert!(
        column_exists(&db, "outbound_oauth_clients", "user_configured"),
        "migration 028 must add outbound_oauth_clients.user_configured"
    );
    assert!(
        column_exists(&db, "outbound_oauth_clients", "scopes"),
        "migration 029 must add outbound_oauth_clients.scopes"
    );
}

#[test]
fn test_pending_migrations_apply_to_an_existing_older_database() {
    // Reproduce the real upgrade that surfaced "no such table:
    // inbound_client_api_keys" in the field: a DB created before 020/021/022
    // existed, reopened by a newer build. The pending migrations MUST apply.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mcpmux.db");

    // 1. Fully migrate, then roll the schema back to a pre-020 state.
    {
        let db = Database::open(&path).expect("open");
        db.connection()
            .execute_batch(
                "DELETE FROM schema_migrations WHERE version >= 20;
                 DROP INDEX IF EXISTS idx_installed_servers_credential_profile;
                 ALTER TABLE installed_servers DROP COLUMN credential_profile_id;
                 DROP TABLE IF EXISTS credential_profiles;
                 DROP TABLE IF EXISTS inbound_client_api_keys;
                 ALTER TABLE workspace_bindings DROP COLUMN binding_type;
                 ALTER TABLE inbound_clients DROP COLUMN locked_space_id;
                 ALTER TABLE feature_sets DROP COLUMN auto_include;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN client_secret_encrypted;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN token_endpoint_auth_method;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN client_secret_expires_at;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN user_configured;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN scopes;",
            )
            .expect("roll schema back to pre-020");
        assert!(
            !table_exists(&db, "inbound_client_api_keys"),
            "precondition: the rolled-back DB is missing the table"
        );
    }

    // 2. Reopen — run_migrations() must re-apply 020..=029.
    let db = Database::open(&path).expect("reopen older DB");
    assert!(
        table_exists(&db, "inbound_client_api_keys"),
        "reopening an older DB must re-create inbound_client_api_keys"
    );
    assert!(column_exists(&db, "workspace_bindings", "binding_type"));
    assert!(column_exists(&db, "inbound_clients", "locked_space_id"));
    assert!(column_exists(&db, "feature_sets", "auto_include"));
    for column in [
        "client_secret_encrypted",
        "token_endpoint_auth_method",
        "client_secret_expires_at",
        "user_configured",
        "scopes",
    ] {
        assert!(column_exists(&db, "outbound_oauth_clients", column));
    }
    assert!(table_exists(&db, "credential_profiles"));
    assert!(column_exists(
        &db,
        "installed_servers",
        "credential_profile_id"
    ));
}

/// An outbound OAuth registration saved by a release without migrations 024 and 025
/// keeps its client_id after the upgrade, and reads back as a public client (no
/// secret, no auth method or secret expiry).
#[test]
fn test_024_and_025_keep_existing_outbound_oauth_registrations() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mcpmux.db");

    {
        let db = Database::open(&path).expect("open");
        db.connection()
            .execute_batch(
                "DELETE FROM schema_migrations WHERE version >= 24;
                 DROP INDEX IF EXISTS idx_installed_servers_credential_profile;
                 ALTER TABLE installed_servers DROP COLUMN credential_profile_id;
                 DROP TABLE IF EXISTS credential_profiles;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN client_secret_encrypted;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN token_endpoint_auth_method;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN client_secret_expires_at;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN user_configured;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN scopes;
                 INSERT INTO spaces (id, name, created_at, updated_at)
                     VALUES ('space-1', 'Old', datetime('now'), datetime('now'));
                 INSERT INTO outbound_oauth_clients
                     (id, space_id, server_id, server_url, client_id, redirect_uri,
                      created_at, updated_at)
                     VALUES ('reg-1', 'space-1', 'miro', 'https://mcp.miro.com/', 'old-client',
                             'http://127.0.0.1:45819/oauth2redirect',
                             datetime('now'), datetime('now'));",
            )
            .expect("roll back to pre-024 and seed a registration");
    }

    let db = Database::open(&path).expect("reopen older DB");
    let (client_id, secret, auth_method, expires_at, user_configured): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    ) = db
        .connection()
        .query_row(
            "SELECT client_id, client_secret_encrypted, token_endpoint_auth_method,
                    client_secret_expires_at, user_configured
             FROM outbound_oauth_clients WHERE server_id = 'miro'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .expect("registration survives the upgrade");
    assert_eq!(client_id, "old-client");
    assert_eq!(secret, None);
    assert_eq!(auth_method, None);
    assert_eq!(expires_at, None);
    assert_eq!(user_configured, 0);
}

/// Upgrading a database that already ran PR #299's migration 027 (`credential_profiles`)
/// must apply migration 028 (`outbound_oauth_user_configured`), preserving existing
/// credential profiles and setting `user_configured = 0` on existing OAuth clients.
#[test]
fn test_028_upgrade_from_027_preserves_credential_profiles_and_oauth_clients() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mcpmux.db");

    {
        let db = Database::open(&path).expect("open");
        db.connection()
            .execute_batch(
                "DELETE FROM schema_migrations WHERE version >= 28;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN user_configured;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN scopes;
                 INSERT INTO spaces (id, name, created_at, updated_at)
                     VALUES ('space-27', 'V27 Space', datetime('now'), datetime('now'));
                 INSERT INTO credential_profiles (id, name, server_id, values_encrypted, created_at, updated_at)
                     VALUES ('prof-1', 'Work Profile', 'github', 'enc-blob', datetime('now'), datetime('now'));
                 INSERT INTO outbound_oauth_clients
                     (id, space_id, server_id, server_url, client_id, redirect_uri, created_at, updated_at)
                     VALUES ('reg-27', 'space-27', 'cloudflare', 'https://mcp.cloudflare.com/', 'dcr-id',
                             'http://127.0.0.1:45819/oauth2redirect', datetime('now'), datetime('now'));",
            )
            .expect("roll back to v27 schema and seed rows");
        assert!(!column_exists(
            &db,
            "outbound_oauth_clients",
            "user_configured"
        ));
    }

    let db = Database::open(&path).expect("reopen DB to apply migration 028");
    assert!(column_exists(
        &db,
        "outbound_oauth_clients",
        "user_configured"
    ));

    let profile_name: String = db
        .connection()
        .query_row(
            "SELECT name FROM credential_profiles WHERE id = 'prof-1'",
            [],
            |r| r.get(0),
        )
        .expect("v27 credential profile survives upgrade");
    assert_eq!(profile_name, "Work Profile");

    let user_configured: i64 = db
        .connection()
        .query_row(
            "SELECT user_configured FROM outbound_oauth_clients WHERE id = 'reg-27'",
            [],
            |r| r.get(0),
        )
        .expect("existing OAuth registration survives upgrade");
    assert_eq!(user_configured, 0);
}

fn starter_auto_include(db: &Database) -> bool {
    db.connection()
        .query_row(
            "SELECT auto_include FROM feature_sets WHERE feature_set_type = 'starter' LIMIT 1",
            [],
            |r| r.get::<_, i32>(0),
        )
        .expect("default Space has a Starter")
        == 1
}

fn auth_disabled_setting(db: &Database) -> Option<String> {
    // No row → None (the only expected error here is "no rows").
    db.connection()
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'gateway.auth_disabled'",
            [],
            |r| r.get(0),
        )
        .ok()
}

/// Reopen `path` with migration 023 un-applied, after `seed` ran against the
/// pre-023 schema — i.e. what an upgrade from the previous release sees.
fn reapply_023(path: &std::path::Path, seed: &str) -> Database {
    {
        let db = Database::open(path).expect("open");
        db.connection()
            .execute_batch(&format!(
                "DELETE FROM schema_migrations WHERE version >= 23;
                 DROP INDEX IF EXISTS idx_installed_servers_credential_profile;
                 ALTER TABLE installed_servers DROP COLUMN credential_profile_id;
                 DROP TABLE IF EXISTS credential_profiles;
                 ALTER TABLE feature_sets DROP COLUMN auto_include;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN client_secret_encrypted;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN token_endpoint_auth_method;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN client_secret_expires_at;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN user_configured;
                 ALTER TABLE outbound_oauth_clients DROP COLUMN scopes;
                 DELETE FROM app_settings WHERE key = 'gateway.auth_disabled';
                 {seed}"
            ))
            .expect("roll back to pre-023 and seed");
    }
    Database::open(path).expect("reopen")
}

/// A brand-new install starts in "install, connect, use" mode: the Starter
/// includes every server's tools, and no auth choice is stored (the desktop
/// app reads a missing value as "off while loopback-only").
#[test]
fn test_023_fresh_install_gets_onboarding_defaults() {
    let db = Database::open_in_memory().expect("open");
    assert!(starter_auto_include(&db));
    assert_eq!(auth_disabled_setting(&db), None);
}

/// Upgrading an install that's in use keeps today's behavior: its Starter
/// selection is left alone (an empty Starter may be a deliberate "grant
/// nothing") and inbound auth is pinned on, so the upgrade can't silently
/// drop auth.
#[test]
fn test_023_upgrade_keeps_an_existing_installs_starter_and_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mcpmux.db");
    let db = reapply_023(
        &path,
        "INSERT INTO installed_servers (id, space_id, server_id, created_at, updated_at)
         SELECT 'inst-1', id, 'community.memory', datetime('now'), datetime('now')
           FROM spaces WHERE is_default = 1;",
    );
    assert!(!starter_auto_include(&db));
    assert_eq!(auth_disabled_setting(&db).as_deref(), Some("false"));
}

/// An auth choice the user already made survives the upgrade either way.
#[test]
fn test_023_upgrade_preserves_an_explicit_auth_choice() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mcpmux.db");
    let db = reapply_023(
        &path,
        "INSERT INTO installed_servers (id, space_id, server_id, created_at, updated_at)
         SELECT 'inst-1', id, 'community.memory', datetime('now'), datetime('now')
           FROM spaces WHERE is_default = 1;
         INSERT INTO app_settings (key, value, updated_at)
         VALUES ('gateway.auth_disabled', 'true', datetime('now'));",
    );
    assert_eq!(auth_disabled_setting(&db).as_deref(), Some("true"));
}

/// An install that was never used (no servers, no clients) upgrades like a
/// fresh one.
#[test]
fn test_023_upgrade_of_an_unused_install_gets_onboarding_defaults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mcpmux.db");
    let db = reapply_023(&path, "");
    assert!(starter_auto_include(&db));
    assert_eq!(auth_disabled_setting(&db), None);
}
