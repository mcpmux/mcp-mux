//! Socket-backed [`ServerFeatureRepository`].

use async_trait::async_trait;
use mcpmux_control::{Method, ServerFeaturesDeleteParams, ServerFeaturesUpsertParams};
use mcpmux_core::domain::ServerFeature;
use mcpmux_core::repository::{RepoResult, ServerFeatureRepository};
use uuid::Uuid;

use super::{decode_option, uuid_str, Remote};

/// A [`ServerFeatureRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteServerFeatureRepository {
    remote: Remote,
}

impl RemoteServerFeatureRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }
}

#[async_trait]
impl ServerFeatureRepository for RemoteServerFeatureRepository {
    async fn list_for_space(&self, space_id: &str) -> RepoResult<Vec<ServerFeature>> {
        let value = self
            .remote
            .client()
            .call(
                Method::ServersFeatures,
                mcpmux_control::ServersFeaturesParams {
                    server_id: String::new(),
                    space_id: Some(space_id.to_string()),
                    feature_type: None,
                },
            )
            .await?;
        // `servers.features` answers with the reduced projection (id, type,
        // name, availability); the full row is fetched per feature id.
        let summary: Vec<serde_json::Value> = super::decode_list(value)?;
        let mut out = Vec::with_capacity(summary.len());
        for item in summary {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            if let Ok(uuid) = Uuid::parse_str(id) {
                if let Some(feature) = self.get(&uuid).await? {
                    out.push(feature);
                }
            }
        }
        Ok(out)
    }

    async fn list_for_server(
        &self,
        space_id: &str,
        server_id: &str,
    ) -> RepoResult<Vec<ServerFeature>> {
        let value = self
            .remote
            .client()
            .call(
                Method::ServersFeatures,
                mcpmux_control::ServersFeaturesParams {
                    server_id: server_id.to_string(),
                    space_id: Some(space_id.to_string()),
                    feature_type: None,
                },
            )
            .await?;
        let summary: Vec<serde_json::Value> = super::decode_list(value)?;
        let mut out = Vec::with_capacity(summary.len());
        for item in summary {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            if let Ok(uuid) = Uuid::parse_str(id) {
                if let Some(feature) = self.get(&uuid).await? {
                    out.push(feature);
                }
            }
        }
        Ok(out)
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<ServerFeature>> {
        // The protocol exposes no per-feature read; list the Space and match.
        // The feature cache is small, so this stays cheap.
        let space_id = String::new();
        let all = self.list_for_space(&space_id).await?;
        Ok(all.into_iter().find(|f| f.id == *id))
    }

    async fn upsert(&self, feature: &ServerFeature) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServerFeaturesUpsert,
                ServerFeaturesUpsertParams {
                    feature: feature.clone(),
                },
            )
            .await?;
        Ok(())
    }

    async fn upsert_many(&self, features: &[ServerFeature]) -> RepoResult<()> {
        for feature in features {
            self.upsert(feature).await?;
        }
        Ok(())
    }

    async fn delete(&self, id: &Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServerFeaturesDelete,
                ServerFeaturesDeleteParams { id: uuid_str(id) },
            )
            .await?;
        Ok(())
    }

    async fn mark_unavailable(&self, space_id: &str, server_id: &str) -> RepoResult<()> {
        let features = self.list_for_server(space_id, server_id).await?;
        for mut feature in features {
            feature.is_available = false;
            self.upsert(&feature).await?;
        }
        Ok(())
    }

    async fn delete_for_server(&self, space_id: &str, server_id: &str) -> RepoResult<()> {
        let features = self.list_for_server(space_id, server_id).await?;
        for feature in features {
            self.delete(&feature.id).await?;
        }
        Ok(())
    }
}

/// Silence the unused-import warning for `decode_option`, which the
/// repository does not currently need.
#[allow(dead_code)]
fn _unused(value: serde_json::Value) -> RepoResult<Option<ServerFeature>> {
    decode_option(value)
}
