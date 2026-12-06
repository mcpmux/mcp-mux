//! SQLite implementation of CredentialProfileRepository.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mcpmux_core::{
    CredentialProfile, CredentialProfileRepository, CredentialProfileSummary,
    CredentialProfileUsage, RepoResult,
};
use rusqlite::{params, OptionalExtension};
use tokio::sync::Mutex;
use tracing::warn;
use uuid::Uuid;

use crate::{
    crypto::{binding, FieldEncryptor},
    Database,
};

/// Raw row data extracted from SQLite before decryption.
struct RawProfileRow {
    id: String,
    name: String,
    server_id: String,
    server_name: Option<String>,
    values_encrypted: String,
    created_at: String,
    updated_at: String,
}

/// Non-sensitive summary row extracted from SQLite without reading or decrypting secrets.
struct RawSummaryRow {
    id: String,
    name: String,
    server_id: String,
    server_name: Option<String>,
    input_keys_json: String,
    created_at: String,
    updated_at: String,
}

/// SQLite-backed implementation of `CredentialProfileRepository`.
pub struct SqliteCredentialProfileRepository {
    db: Arc<Mutex<Database>>,
    encryptor: Arc<FieldEncryptor>,
}

impl SqliteCredentialProfileRepository {
    /// Create a new SQLite credential profile repository.
    pub fn new(db: Arc<Mutex<Database>>, encryptor: Arc<FieldEncryptor>) -> Self {
        Self { db, encryptor }
    }

    /// Encrypt values as JSON, bound to this row id.
    fn encrypt_values(&self, id: &str, values: &HashMap<String, String>) -> Result<String> {
        let json = serde_json::to_string(values)?;
        let context = binding::credential_profile("values_encrypted", id);
        self.encryptor
            .encrypt_bound(&json, &context)
            .map_err(|e| anyhow::anyhow!("Failed to encrypt credential profile values: {e}"))
    }

    /// Decrypt values from stored bound ciphertext.
    ///
    /// `credential_profiles` is a post-binding table with no legacy rows, so
    /// plaintext JSON or unbound ciphertexts are unconditionally refused.
    fn decrypt_values(&self, id: &str, stored: &str) -> Result<HashMap<String, String>> {
        if !FieldEncryptor::is_bound(stored) {
            anyhow::bail!(
                "Credential profile values are not row-bound ciphertext; refusing to read"
            );
        }
        let context = binding::credential_profile("values_encrypted", id);
        let json = self.encryptor.decrypt_bound(stored, &context).map_err(|_| {
            anyhow::anyhow!(
                "Failed to decrypt credential profile values (wrong master key, or value was moved or tampered with)"
            )
        })?;
        serde_json::from_str(&json)
            .map_err(|e| anyhow::anyhow!("Corrupt decrypted credential profile JSON: {e}"))
    }

    fn parse_timestamp(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now())
    }

    fn parse_row(&self, row: RawProfileRow) -> Result<CredentialProfile> {
        let id = Uuid::parse_str(&row.id)?;
        let values = self.decrypt_values(&row.id, &row.values_encrypted)?;
        let created_at = Self::parse_timestamp(&row.created_at);
        let updated_at = Self::parse_timestamp(&row.updated_at);

        Ok(CredentialProfile {
            id,
            name: row.name,
            server_id: row.server_id,
            server_name: row.server_name,
            values,
            created_at,
            updated_at,
        })
    }

    fn parse_rows_resilient(&self, rows: Vec<RawProfileRow>) -> Vec<CredentialProfile> {
        let mut profiles = Vec::with_capacity(rows.len());
        for row in rows {
            let row_id = row.id.clone();
            match self.parse_row(row) {
                Ok(profile) => profiles.push(profile),
                Err(e) => {
                    warn!(
                        profile_id = %row_id,
                        error = %e,
                        "[CredentialProfileRepository] Skipping unreadable credential profile row"
                    );
                }
            }
        }
        profiles
    }

    fn parse_summary_row(
        row: RawSummaryRow,
        usages: Vec<CredentialProfileUsage>,
    ) -> Result<CredentialProfileSummary> {
        let id = Uuid::parse_str(&row.id)?;
        let mut input_keys: Vec<String> =
            serde_json::from_str(&row.input_keys_json).unwrap_or_default();
        input_keys.sort();
        input_keys.dedup();
        let created_at = Self::parse_timestamp(&row.created_at);
        let updated_at = Self::parse_timestamp(&row.updated_at);

        Ok(CredentialProfileSummary {
            id,
            name: row.name,
            server_id: row.server_id,
            server_name: row.server_name,
            input_keys,
            usage_count: usages.len(),
            usages,
            created_at,
            updated_at,
        })
    }

    fn load_usages_map(
        conn: &rusqlite::Connection,
        profile_id_filter: Option<&str>,
    ) -> Result<HashMap<String, Vec<CredentialProfileUsage>>> {
        let mut map: HashMap<String, Vec<CredentialProfileUsage>> = HashMap::new();
        if let Some(pid) = profile_id_filter {
            let mut stmt = conn.prepare(
                "SELECT i.credential_profile_id, i.space_id, COALESCE(s.name, i.space_id), i.server_id, i.enabled
                 FROM installed_servers i
                 LEFT JOIN spaces s ON s.id = i.space_id
                 WHERE i.credential_profile_id = ?1
                 ORDER BY COALESCE(s.name, i.space_id) COLLATE NOCASE ASC, i.server_id ASC",
            )?;
            let rows = stmt.query_map(params![pid], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    CredentialProfileUsage {
                        space_id: row.get(1)?,
                        space_name: row.get(2)?,
                        server_id: row.get(3)?,
                        enabled: row.get(4)?,
                    },
                ))
            })?;
            for entry in rows {
                let (pid, usage) = entry?;
                map.entry(pid).or_default().push(usage);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT i.credential_profile_id, i.space_id, COALESCE(s.name, i.space_id), i.server_id, i.enabled
                 FROM installed_servers i
                 LEFT JOIN spaces s ON s.id = i.space_id
                 WHERE i.credential_profile_id IS NOT NULL
                 ORDER BY COALESCE(s.name, i.space_id) COLLATE NOCASE ASC, i.server_id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    CredentialProfileUsage {
                        space_id: row.get(1)?,
                        space_name: row.get(2)?,
                        server_id: row.get(3)?,
                        enabled: row.get(4)?,
                    },
                ))
            })?;
            for entry in rows {
                let (pid, usage) = entry?;
                map.entry(pid).or_default().push(usage);
            }
        }
        Ok(map)
    }

    const SELECT_COLS: &'static str =
        "id, name, server_id, server_name, values_encrypted, created_at, updated_at";

    const SUMMARY_COLS: &'static str =
        "id, name, server_id, server_name, input_keys_json, created_at, updated_at";

    fn extract_raw_row(row: &rusqlite::Row) -> rusqlite::Result<RawProfileRow> {
        Ok(RawProfileRow {
            id: row.get(0)?,
            name: row.get(1)?,
            server_id: row.get(2)?,
            server_name: row.get(3)?,
            values_encrypted: row.get(4)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
        })
    }

    fn extract_summary_row(row: &rusqlite::Row) -> rusqlite::Result<RawSummaryRow> {
        Ok(RawSummaryRow {
            id: row.get(0)?,
            name: row.get(1)?,
            server_id: row.get(2)?,
            server_name: row.get(3)?,
            input_keys_json: row.get(4)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
        })
    }
}

#[async_trait]
impl CredentialProfileRepository for SqliteCredentialProfileRepository {
    async fn list(&self) -> RepoResult<Vec<CredentialProfile>> {
        let db = self.db.lock().await;
        let mut stmt = db.connection().prepare(&format!(
            "SELECT {} FROM credential_profiles ORDER BY name COLLATE NOCASE ASC",
            Self::SELECT_COLS
        ))?;

        let raw_rows = stmt
            .query_map([], Self::extract_raw_row)?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(self.parse_rows_resilient(raw_rows))
    }

    async fn list_for_server(&self, server_id: &str) -> RepoResult<Vec<CredentialProfile>> {
        let db = self.db.lock().await;
        let mut stmt = db.connection().prepare(&format!(
            "SELECT {} FROM credential_profiles WHERE server_id = ?1 ORDER BY name COLLATE NOCASE ASC",
            Self::SELECT_COLS
        ))?;

        let raw_rows = stmt
            .query_map(params![server_id], Self::extract_raw_row)?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(self.parse_rows_resilient(raw_rows))
    }

    async fn list_summaries(&self) -> RepoResult<Vec<CredentialProfileSummary>> {
        let db = self.db.lock().await;
        let conn = db.connection();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM credential_profiles ORDER BY name COLLATE NOCASE ASC",
            Self::SUMMARY_COLS
        ))?;

        let raw_rows = stmt
            .query_map([], Self::extract_summary_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut usages_map = Self::load_usages_map(conn, None)?;

        let mut summaries = Vec::with_capacity(raw_rows.len());
        for row in raw_rows {
            let row_id = row.id.clone();
            let usages = usages_map.remove(&row_id).unwrap_or_default();
            match Self::parse_summary_row(row, usages) {
                Ok(summary) => summaries.push(summary),
                Err(e) => {
                    warn!(
                        profile_id = %row_id,
                        error = %e,
                        "[CredentialProfileRepository] Skipping corrupt summary row"
                    );
                }
            }
        }
        Ok(summaries)
    }

    async fn list_summaries_for_server(
        &self,
        server_id: &str,
    ) -> RepoResult<Vec<CredentialProfileSummary>> {
        let db = self.db.lock().await;
        let conn = db.connection();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM credential_profiles WHERE server_id = ?1 ORDER BY name COLLATE NOCASE ASC",
            Self::SUMMARY_COLS
        ))?;

        let raw_rows = stmt
            .query_map(params![server_id], Self::extract_summary_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut usages_map = Self::load_usages_map(conn, None)?;

        let mut summaries = Vec::with_capacity(raw_rows.len());
        for row in raw_rows {
            let row_id = row.id.clone();
            let usages = usages_map.remove(&row_id).unwrap_or_default();
            match Self::parse_summary_row(row, usages) {
                Ok(summary) => summaries.push(summary),
                Err(e) => {
                    warn!(
                        profile_id = %row_id,
                        error = %e,
                        "[CredentialProfileRepository] Skipping corrupt summary row"
                    );
                }
            }
        }
        Ok(summaries)
    }

    async fn get_summary(&self, id: &Uuid) -> RepoResult<Option<CredentialProfileSummary>> {
        let row_id = id.to_string();
        let db = self.db.lock().await;
        let conn = db.connection();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM credential_profiles WHERE id = ?1",
            Self::SUMMARY_COLS
        ))?;

        let raw = stmt
            .query_row(params![row_id], Self::extract_summary_row)
            .optional()?;
        let Some(row) = raw else {
            return Ok(None);
        };
        let mut usages_map = Self::load_usages_map(conn, Some(&row.id))?;
        let usages = usages_map.remove(&row.id).unwrap_or_default();
        Ok(Some(Self::parse_summary_row(row, usages)?))
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<CredentialProfile>> {
        let db = self.db.lock().await;
        let mut stmt = db.connection().prepare(&format!(
            "SELECT {} FROM credential_profiles WHERE id = ?1",
            Self::SELECT_COLS
        ))?;

        let row_id = id.to_string();
        let raw = stmt
            .query_row(params![row_id], Self::extract_raw_row)
            .optional()?;

        raw.map(|r| self.parse_row(r)).transpose()
    }

    async fn save(&self, profile: &CredentialProfile) -> RepoResult<()> {
        let row_id = profile.id.to_string();
        let encrypted_values = self.encrypt_values(&row_id, &profile.values)?;
        let mut input_keys: Vec<&str> = profile.values.keys().map(String::as_str).collect();
        input_keys.sort_unstable();
        let input_keys_json = serde_json::to_string(&input_keys)?;
        let created_at = profile.created_at.to_rfc3339();
        let updated_at = profile.updated_at.to_rfc3339();

        let db = self.db.lock().await;
        // `server_id` is intentionally excluded from `DO UPDATE SET` so a
        // profile cannot be reassigned to a different server after creation
        // while existing server installations link to it.
        db.connection().execute(
            "INSERT INTO credential_profiles
                (id, name, server_id, server_name, input_keys_json, values_encrypted, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                name = ?2,
                server_name = ?4,
                input_keys_json = ?5,
                values_encrypted = ?6,
                updated_at = ?8",
            params![
                row_id,
                profile.name,
                profile.server_id,
                profile.server_name,
                input_keys_json,
                encrypted_values,
                created_at,
                updated_at,
            ],
        )?;
        db.checkpoint_wal();

        Ok(())
    }

    async fn rename(&self, id: &Uuid, name: &str, updated_at: DateTime<Utc>) -> RepoResult<bool> {
        let row_id = id.to_string();
        let updated_at_str = updated_at.to_rfc3339();
        let db = self.db.lock().await;
        let rows = db.connection().execute(
            "UPDATE credential_profiles SET name = ?2, updated_at = ?3 WHERE id = ?1",
            params![row_id, name, updated_at_str],
        )?;
        if rows > 0 {
            db.checkpoint_wal();
        }
        Ok(rows > 0)
    }

    async fn delete(&self, id: &Uuid) -> RepoResult<()> {
        let row_id = id.to_string();
        let db = self.db.lock().await;
        db.connection().execute(
            "DELETE FROM credential_profiles WHERE id = ?1",
            params![row_id],
        )?;
        db.checkpoint_wal();
        Ok(())
    }

    async fn count_usages(&self, id: &Uuid) -> RepoResult<usize> {
        let row_id = id.to_string();
        let db = self.db.lock().await;
        let count: i64 = db.connection().query_row(
            "SELECT COUNT(*) FROM installed_servers WHERE credential_profile_id = ?1",
            params![row_id],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }
}
