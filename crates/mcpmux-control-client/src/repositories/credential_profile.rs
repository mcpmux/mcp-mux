//! Socket-backed [`CredentialProfileRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    CredentialProfilesDeleteParams, CredentialProfilesGetParams, CredentialProfilesListParams,
    CredentialProfilesRenameParams, CredentialProfilesSaveParams,
    CredentialProfilesUsageCountParams, Method,
};
use mcpmux_core::domain::{CredentialProfile, CredentialProfileSummary};
use mcpmux_core::repository::{CredentialProfileRepository, RepoResult};
use uuid::Uuid;

use super::{parse_uuid, Remote};

/// A [`CredentialProfileRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteCredentialProfileRepository {
    remote: Remote,
}

impl RemoteCredentialProfileRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }
}

#[async_trait]
impl CredentialProfileRepository for RemoteCredentialProfileRepository {
    async fn list(&self) -> RepoResult<Vec<CredentialProfile>> {
        // The protocol lists summaries only; the full rows are fetched one by
        // one. Profiles are few, so this stays cheap.
        let summaries: Vec<CredentialProfileSummary> = self
            .remote
            .call_list(
                Method::CredentialProfilesList,
                CredentialProfilesListParams::default(),
            )
            .await?;
        let mut out = Vec::with_capacity(summaries.len());
        for summary in summaries {
            if let Some(profile) = self.get(&summary.id).await? {
                out.push(profile);
            }
        }
        Ok(out)
    }

    async fn list_for_server(&self, server_id: &str) -> RepoResult<Vec<CredentialProfile>> {
        let summaries: Vec<CredentialProfileSummary> = self
            .remote
            .call_list(
                Method::CredentialProfilesList,
                CredentialProfilesListParams {
                    server_id: Some(server_id.to_string()),
                },
            )
            .await?;
        let mut out = Vec::with_capacity(summaries.len());
        for summary in summaries {
            if let Some(profile) = self.get(&summary.id).await? {
                out.push(profile);
            }
        }
        Ok(out)
    }

    async fn list_summaries(&self) -> RepoResult<Vec<CredentialProfileSummary>> {
        self.remote
            .call_list(
                Method::CredentialProfilesList,
                CredentialProfilesListParams::default(),
            )
            .await
    }

    async fn list_summaries_for_server(
        &self,
        server_id: &str,
    ) -> RepoResult<Vec<CredentialProfileSummary>> {
        self.remote
            .call_list(
                Method::CredentialProfilesList,
                CredentialProfilesListParams {
                    server_id: Some(server_id.to_string()),
                },
            )
            .await
    }

    async fn get_summary(&self, id: &Uuid) -> RepoResult<Option<CredentialProfileSummary>> {
        Ok(self
            .list_summaries()
            .await?
            .into_iter()
            .find(|s| s.id == *id))
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<CredentialProfile>> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialProfilesGet,
                CredentialProfilesGetParams { id: id.to_string() },
            )
            .await?;
        let profile = value
            .get("profile")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if profile.is_null() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(profile)?))
    }

    async fn save(&self, profile: &CredentialProfile) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialProfilesSave,
                CredentialProfilesSaveParams {
                    profile: profile.clone(),
                },
            )
            .await?;
        Ok(())
    }

    async fn rename(
        &self,
        id: &Uuid,
        name: &str,
        _updated_at: chrono::DateTime<chrono::Utc>,
    ) -> RepoResult<bool> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialProfilesRename,
                CredentialProfilesRenameParams {
                    id: id.to_string(),
                    name: name.to_string(),
                },
            )
            .await?;
        Ok(value
            .get("renamed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }

    async fn delete(&self, id: &Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialProfilesDelete,
                CredentialProfilesDeleteParams { id: id.to_string() },
            )
            .await?;
        Ok(())
    }

    async fn count_usages(&self, id: &Uuid) -> RepoResult<usize> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialProfilesUsageCount,
                CredentialProfilesUsageCountParams { id: id.to_string() },
            )
            .await?;
        Ok(value.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize)
    }
}

/// Keep the unused-import warning away while documenting the parse helper.
#[allow(dead_code)]
fn _parse(id: &str) -> RepoResult<Uuid> {
    parse_uuid(id)
}
