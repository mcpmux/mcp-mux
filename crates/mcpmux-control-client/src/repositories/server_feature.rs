//! Socket-backed [`ServerFeatureRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    Method, ServerFeaturesDeleteParams, ServerFeaturesUpsertParams, ServersFeaturesParams,
    ServersGetFeatureParams, ServersListFullParams,
};
use mcpmux_core::domain::{InstalledServer, ServerFeature};
use mcpmux_core::repository::{RepoResult, ServerFeatureRepository};
use uuid::Uuid;

use super::{uuid_str, Remote};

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
        // The protocol addresses features per server; the Space-wide view is
        // the union of every server installed in the Space.
        let servers: Vec<InstalledServer> = self
            .remote
            .call_list(
                Method::ServersListFull,
                ServersListFullParams {
                    space_id: Some(space_id.to_string()),
                },
            )
            .await?;
        let mut out = Vec::new();
        for server in servers {
            out.extend(self.list_for_server(space_id, &server.server_id).await?);
        }
        Ok(out)
    }

    async fn list_for_server(
        &self,
        space_id: &str,
        server_id: &str,
    ) -> RepoResult<Vec<ServerFeature>> {
        self.remote
            .call_list(
                Method::ServersFeatures,
                ServersFeaturesParams {
                    server_id: server_id.to_string(),
                    space_id: Some(space_id.to_string()),
                    feature_type: None,
                    full: true,
                },
            )
            .await
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<ServerFeature>> {
        self.remote
            .call_optional(
                Method::ServersGetFeature,
                ServersGetFeatureParams { id: uuid_str(id) },
            )
            .await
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
