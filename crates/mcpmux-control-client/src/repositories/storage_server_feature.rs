//! Socket-backed [`mcpmux_storage::ServerFeatureRepository`].
//!
//! The desktop's feature commands use the storage-level trait, whose methods
//! address features by string id and name rather than by `Uuid`. This
//! implementation maps those calls onto the control protocol.
//!
//! The storage and core `ServerFeature` types are near-identical — the
//! storage one keys the feature by string id and has no server alias — so
//! the conversion happens here.

use async_trait::async_trait;
use mcpmux_control::{Method, ServersFeaturesParams};
use mcpmux_core::domain::ServerFeature as CoreFeature;

use super::Remote;

/// A [`mcpmux_storage::ServerFeatureRepository`] backed by the daemon's
/// control protocol.
#[derive(Clone)]
pub struct RemoteStorageServerFeatureRepository {
    remote: Remote,
}

impl RemoteStorageServerFeatureRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }

    /// Convert a core feature into the storage shape.
    fn to_storage(feature: &CoreFeature) -> mcpmux_storage::ServerFeature {
        mcpmux_storage::ServerFeature {
            id: feature.id.to_string(),
            space_id: feature.space_id.clone(),
            server_id: feature.server_id.clone(),
            feature_type: match feature.feature_type {
                mcpmux_core::domain::FeatureType::Tool => mcpmux_storage::FeatureType::Tool,
                mcpmux_core::domain::FeatureType::Prompt => mcpmux_storage::FeatureType::Prompt,
                mcpmux_core::domain::FeatureType::Resource => mcpmux_storage::FeatureType::Resource,
            },
            feature_name: feature.feature_name.clone(),
            display_name: feature.display_name.clone(),
            description: feature.description.clone(),
            raw_json: feature.raw_json.clone(),
            discovered_at: feature.discovered_at,
            last_seen_at: feature.last_seen_at,
            is_available: feature.is_available,
        }
    }

    /// Convert the storage shape into the core feature.
    fn to_core(feature: &mcpmux_storage::ServerFeature) -> anyhow::Result<CoreFeature> {
        Ok(CoreFeature {
            id: uuid::Uuid::parse_str(&feature.id)?,
            space_id: feature.space_id.clone(),
            server_id: feature.server_id.clone(),
            server_alias: None,
            feature_type: match feature.feature_type {
                mcpmux_storage::FeatureType::Tool => mcpmux_core::domain::FeatureType::Tool,
                mcpmux_storage::FeatureType::Prompt => mcpmux_core::domain::FeatureType::Prompt,
                mcpmux_storage::FeatureType::Resource => mcpmux_core::domain::FeatureType::Resource,
            },
            feature_name: feature.feature_name.clone(),
            display_name: feature.display_name.clone(),
            description: feature.description.clone(),
            raw_json: feature.raw_json.clone(),
            discovered_at: feature.discovered_at,
            last_seen_at: feature.last_seen_at,
            is_available: feature.is_available,
        })
    }

    /// List the features of a server, optionally filtered by type.
    async fn list_features(
        &self,
        space_id: &str,
        server_id: &str,
        feature_type: Option<mcpmux_storage::FeatureType>,
    ) -> anyhow::Result<Vec<mcpmux_storage::ServerFeature>> {
        let value = self
            .remote
            .client()
            .call(
                Method::ServersFeatures,
                ServersFeaturesParams {
                    server_id: server_id.to_string(),
                    space_id: Some(space_id.to_string()),
                    feature_type: feature_type.map(|t| t.as_str().to_string()),
                },
            )
            .await?;
        let summary: Vec<serde_json::Value> = super::decode_list(value)?;
        let mut out = Vec::with_capacity(summary.len());
        for item in summary {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            if let Ok(uuid) = uuid::Uuid::parse_str(id) {
                if let Some(feature) = self.get_core(&uuid).await? {
                    out.push(Self::to_storage(&feature));
                }
            }
        }
        Ok(out)
    }

    /// Read one core feature by id.
    async fn get_core(&self, id: &uuid::Uuid) -> anyhow::Result<Option<CoreFeature>> {
        let value = self
            .remote
            .client()
            .call(
                Method::ServersGetFeature,
                mcpmux_control::ServersGetFeatureParams { id: id.to_string() },
            )
            .await?;
        if value.is_null() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(value)?))
    }
}

#[async_trait]
impl mcpmux_storage::ServerFeatureRepository for RemoteStorageServerFeatureRepository {
    async fn list_by_space(
        &self,
        space_id: &str,
    ) -> anyhow::Result<Vec<mcpmux_storage::ServerFeature>> {
        // The protocol addresses features per server; the Space-wide view is
        // the union of every server in the Space.
        let servers: Vec<mcpmux_core::domain::InstalledServer> = self
            .remote
            .call_list(
                Method::ServersListFull,
                mcpmux_control::ServersListFullParams {
                    space_id: Some(space_id.to_string()),
                },
            )
            .await?;
        let mut out = Vec::new();
        for server in servers {
            out.extend(
                self.list_features(space_id, &server.server_id, None)
                    .await?,
            );
        }
        Ok(out)
    }

    async fn list_by_server(
        &self,
        space_id: &str,
        server_id: &str,
    ) -> anyhow::Result<Vec<mcpmux_storage::ServerFeature>> {
        self.list_features(space_id, server_id, None).await
    }

    async fn list_by_type(
        &self,
        space_id: &str,
        server_id: &str,
        feature_type: mcpmux_storage::FeatureType,
    ) -> anyhow::Result<Vec<mcpmux_storage::ServerFeature>> {
        self.list_features(space_id, server_id, Some(feature_type))
            .await
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<mcpmux_storage::ServerFeature>> {
        let uuid = uuid::Uuid::parse_str(id)?;
        Ok(self.get_core(&uuid).await?.as_ref().map(Self::to_storage))
    }

    async fn get_by_name(
        &self,
        space_id: &str,
        server_id: &str,
        feature_type: mcpmux_storage::FeatureType,
        name: &str,
    ) -> anyhow::Result<Option<mcpmux_storage::ServerFeature>> {
        Ok(self
            .list_features(space_id, server_id, Some(feature_type))
            .await?
            .into_iter()
            .find(|f| f.feature_name == name))
    }

    async fn upsert(&self, feature: &mcpmux_storage::ServerFeature) -> anyhow::Result<()> {
        let core = Self::to_core(feature)?;
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServerFeaturesUpsert,
                mcpmux_control::ServerFeaturesUpsertParams { feature: core },
            )
            .await?;
        Ok(())
    }

    async fn upsert_many(&self, features: &[mcpmux_storage::ServerFeature]) -> anyhow::Result<()> {
        for feature in features {
            self.upsert(feature).await?;
        }
        Ok(())
    }

    async fn mark_unavailable_except(
        &self,
        space_id: &str,
        server_id: &str,
        feature_type: mcpmux_storage::FeatureType,
        available_names: &[String],
    ) -> anyhow::Result<()> {
        let features = self
            .list_features(space_id, server_id, Some(feature_type))
            .await?;
        for mut feature in features {
            if available_names.contains(&feature.feature_name) {
                continue;
            }
            feature.is_available = false;
            self.upsert(&feature).await?;
        }
        Ok(())
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServerFeaturesDelete,
                mcpmux_control::ServerFeaturesDeleteParams { id: id.to_string() },
            )
            .await?;
        Ok(())
    }

    async fn delete_by_server(&self, space_id: &str, server_id: &str) -> anyhow::Result<()> {
        let features = self.list_features(space_id, server_id, None).await?;
        for feature in features {
            self.delete(&feature.id).await?;
        }
        Ok(())
    }
}
