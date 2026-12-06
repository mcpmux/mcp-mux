//! CredentialProfileService - central credential management with runtime resolution
//!
//! Profile secrets live exclusively in `credential_profiles` (single source of truth)
//! and are resolved dynamically by the gateway at transport construction time.
//! Mutations return the affected linked server installations so callers can emit
//! domain events and reconnect/disconnect running servers immediately.

use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

use crate::domain::{CredentialProfile, CredentialProfileSummary, InstalledServer};
use crate::repository::{CredentialProfileRepository, InstalledServerRepository};

const MAX_PROFILE_NAME_LEN: usize = 128;
const MAX_SERVER_ID_LEN: usize = 256;
const MAX_KEY_NAME_LEN: usize = 256;

/// Result of updating a credential profile's secret values.
pub struct ProfileUpdateResult {
    /// Non-sensitive summary of the updated profile.
    pub summary: CredentialProfileSummary,
    /// Server installations referencing this profile that need live reconnection.
    pub affected_servers: Vec<InstalledServer>,
}

/// Service for managing centralized credential profiles.
pub struct CredentialProfileService {
    profile_repo: Arc<dyn CredentialProfileRepository>,
    installed_server_repo: Arc<dyn InstalledServerRepository>,
}

impl CredentialProfileService {
    /// Create a new CredentialProfileService.
    pub fn new(
        profile_repo: Arc<dyn CredentialProfileRepository>,
        installed_server_repo: Arc<dyn InstalledServerRepository>,
    ) -> Self {
        Self {
            profile_repo,
            installed_server_repo,
        }
    }

    /// Validate and trim a profile name.
    fn validate_name(name: &str) -> anyhow::Result<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            anyhow::bail!("Credential profile name cannot be empty");
        }
        if trimmed.len() > MAX_PROFILE_NAME_LEN {
            anyhow::bail!(
                "Credential profile name exceeds maximum length of {MAX_PROFILE_NAME_LEN} characters"
            );
        }
        Ok(trimmed.to_string())
    }

    /// Validate and trim a server ID.
    fn validate_server_id(server_id: &str) -> anyhow::Result<String> {
        let trimmed = server_id.trim();
        if trimmed.is_empty() {
            anyhow::bail!("Server ID cannot be empty");
        }
        if trimmed.len() > MAX_SERVER_ID_LEN {
            anyhow::bail!("Server ID exceeds maximum length of {MAX_SERVER_ID_LEN} characters");
        }
        Ok(trimmed.to_string())
    }

    /// Validate and normalize profile key-value pairs.
    ///
    /// Rejects empty/whitespace-only keys and duplicate keys that collide after trimming.
    fn normalize_values(
        values: HashMap<String, String>,
    ) -> anyhow::Result<HashMap<String, String>> {
        let mut normalized = HashMap::with_capacity(values.len());
        for (raw_key, value) in values {
            let key = raw_key.trim();
            if key.is_empty() {
                anyhow::bail!("Secret key name cannot be empty");
            }
            if key.len() > MAX_KEY_NAME_LEN {
                anyhow::bail!(
                    "Secret key name '{key}' exceeds maximum length of {MAX_KEY_NAME_LEN} characters"
                );
            }
            if normalized.contains_key(key) {
                anyhow::bail!("Duplicate secret key '{key}'");
            }
            normalized.insert(key.to_string(), value);
        }
        Ok(normalized)
    }

    /// List all credential profiles as non-sensitive summaries without decrypting secrets.
    pub async fn list_summaries(&self) -> anyhow::Result<Vec<CredentialProfileSummary>> {
        let mut summaries = self.profile_repo.list_summaries().await?;
        summaries.sort_by_key(|a| a.name.to_lowercase());
        Ok(summaries)
    }

    /// List credential profile summaries for a specific MCP server definition ID without decrypting secrets.
    pub async fn list_summaries_for_server(
        &self,
        server_id: &str,
    ) -> anyhow::Result<Vec<CredentialProfileSummary>> {
        let trimmed = server_id.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut summaries = self.profile_repo.list_summaries_for_server(trimmed).await?;
        summaries.sort_by_key(|a| a.name.to_lowercase());
        Ok(summaries)
    }

    /// Get a non-sensitive summary for a single profile without decrypting secrets.
    pub async fn get_summary(&self, id: &Uuid) -> anyhow::Result<Option<CredentialProfileSummary>> {
        self.profile_repo.get_summary(id).await
    }

    /// Get a full credential profile by ID (decrypts secret values).
    pub async fn get(&self, id: &Uuid) -> anyhow::Result<Option<CredentialProfile>> {
        self.profile_repo.get(id).await
    }

    /// Create and persist a new credential profile.
    pub async fn create(
        &self,
        name: impl Into<String>,
        server_id: impl Into<String>,
        server_name: Option<String>,
        values: HashMap<String, String>,
    ) -> anyhow::Result<CredentialProfileSummary> {
        let name_str = name.into();
        let name_trimmed = Self::validate_name(&name_str)?;
        let server_id_str = server_id.into();
        let server_id_trimmed = Self::validate_server_id(&server_id_str)?;
        let normalized_values = Self::normalize_values(values)?;

        let mut profile =
            CredentialProfile::new(name_trimmed, server_id_trimmed, normalized_values);
        if let Some(sn) = server_name {
            let trimmed_sn = sn.trim();
            if !trimmed_sn.is_empty() {
                profile = profile.with_server_name(trimmed_sn);
            }
        }

        self.profile_repo.save(&profile).await?;
        Ok(profile.to_summary(0))
    }

    /// Rename a credential profile without modifying its secrets or reconnecting linked servers.
    pub async fn rename(
        &self,
        id: &Uuid,
        name: impl Into<String>,
    ) -> anyhow::Result<CredentialProfileSummary> {
        let name_str = name.into();
        let name_trimmed = Self::validate_name(&name_str)?;

        let renamed = self
            .profile_repo
            .rename(id, &name_trimmed, chrono::Utc::now())
            .await?;
        if !renamed {
            anyhow::bail!("Credential profile not found: {id}");
        }

        self.profile_repo
            .get_summary(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Credential profile not found: {id}"))
    }

    /// Update an existing credential profile's name and secret values.
    ///
    /// Secrets are NOT copied into `installed_servers.input_values`; instead, the
    /// gateway resolves them dynamically at connection time, and the returned
    /// `affected_servers` list identifies every linked server that should be
    /// reconnected to pick up the rotated values.
    pub async fn update(
        &self,
        id: &Uuid,
        name: impl Into<String>,
        values: HashMap<String, String>,
    ) -> anyhow::Result<ProfileUpdateResult> {
        let existing = self
            .profile_repo
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Credential profile not found: {id}"))?;

        let name_str = name.into();
        let name_trimmed = Self::validate_name(&name_str)?;
        let normalized_values = Self::normalize_values(values)?;

        let mut updated = existing;
        updated.name = name_trimmed;
        updated.values = normalized_values;
        updated.updated_at = chrono::Utc::now();

        self.profile_repo.save(&updated).await?;

        let affected_servers = self
            .installed_server_repo
            .list_by_credential_profile(id)
            .await?;
        let summary = self
            .profile_repo
            .get_summary(id)
            .await?
            .unwrap_or_else(|| updated.to_summary(affected_servers.len()));

        Ok(ProfileUpdateResult {
            summary,
            affected_servers,
        })
    }

    /// Delete a credential profile by ID.
    ///
    /// Returns the server installations that were linked to this profile prior to
    /// deletion so callers can disconnect/disable them and revoke access immediately.
    pub async fn delete(&self, id: &Uuid) -> anyhow::Result<Vec<InstalledServer>> {
        let affected_servers = self
            .installed_server_repo
            .list_by_credential_profile(id)
            .await?;
        self.profile_repo.delete(id).await?;
        Ok(affected_servers)
    }
}
