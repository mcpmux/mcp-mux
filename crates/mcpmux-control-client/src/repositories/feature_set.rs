//! Socket-backed [`FeatureSetRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    FeatureSetsAddMemberParams, FeatureSetsCreateParams, FeatureSetsDeleteParams,
    FeatureSetsGetParams, FeatureSetsListParams, FeatureSetsRemoveMemberParams,
    FeatureSetsUpdateParams, Method,
};
use mcpmux_core::domain::{FeatureSet, FeatureSetMember, MemberMode};
use mcpmux_core::repository::{FeatureSetRepository, RepoResult};

use super::{decode_option, Remote};

/// A [`FeatureSetRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteFeatureSetRepository {
    remote: Remote,
}

impl RemoteFeatureSetRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }
}

#[async_trait]
impl FeatureSetRepository for RemoteFeatureSetRepository {
    async fn list(&self) -> RepoResult<Vec<FeatureSet>> {
        self.remote
            .call_list(Method::FeatureSetsList, FeatureSetsListParams::default())
            .await
    }

    async fn list_by_space(&self, space_id: &str) -> RepoResult<Vec<FeatureSet>> {
        self.remote
            .call_list(
                Method::FeatureSetsList,
                FeatureSetsListParams {
                    space_id: Some(space_id.to_string()),
                },
            )
            .await
    }

    async fn get(&self, id: &str) -> RepoResult<Option<FeatureSet>> {
        let value = self
            .remote
            .client()
            .call(
                Method::FeatureSetsGet,
                FeatureSetsGetParams { id: id.to_string() },
            )
            .await?;
        decode_option(value)
    }

    async fn get_with_members(&self, id: &str) -> RepoResult<Option<FeatureSet>> {
        // `feature-sets.get` already resolves the members.
        self.get(id).await
    }

    async fn create(&self, feature_set: &FeatureSet) -> RepoResult<()> {
        let space_id = feature_set
            .space_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("a FeatureSet must belong to a Space"))?;
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::FeatureSetsCreate,
                FeatureSetsCreateParams {
                    space_id,
                    name: feature_set.name.clone(),
                    description: feature_set.description.clone(),
                    icon: feature_set.icon.clone(),
                },
            )
            .await?;
        Ok(())
    }

    async fn update(&self, feature_set: &FeatureSet) -> RepoResult<()> {
        // The protocol applies a partial update: `None` leaves the field
        // unchanged. The repository contract is "write this whole struct",
        // so send the current values — except for the optional fields, where
        // an absent value must not overwrite what is stored with `None`.
        let params = FeatureSetsUpdateParams {
            id: feature_set.id.clone(),
            name: Some(feature_set.name.clone()),
            description: feature_set.description.clone(),
            icon: feature_set.icon.clone(),
        };
        let _: serde_json::Value = self
            .remote
            .client()
            .call(Method::FeatureSetsUpdate, params)
            .await?;
        Ok(())
    }

    async fn delete(&self, id: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::FeatureSetsDelete,
                FeatureSetsDeleteParams { id: id.to_string() },
            )
            .await?;
        Ok(())
    }

    async fn get_starter_for_space(&self, space_id: &str) -> RepoResult<Option<FeatureSet>> {
        let sets = self.list_by_space(space_id).await?;
        Ok(sets
            .into_iter()
            .find(|fs| fs.feature_set_type == mcpmux_core::domain::FeatureSetType::Starter))
    }

    async fn ensure_builtin_for_space(&self, space_id: &str) -> RepoResult<()> {
        // The daemon seeds the built-in sets when a Space is created; asking
        // for them is idempotent and keeps the caller in sync.
        self.list_by_space(space_id).await.map(|_| ())
    }

    async fn add_feature_member(
        &self,
        feature_set_id: &str,
        feature_id: &str,
        mode: MemberMode,
    ) -> RepoResult<()> {
        let mode = match mode {
            MemberMode::Include => "include",
            MemberMode::Exclude => "exclude",
        };
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::FeatureSetsAddMember,
                FeatureSetsAddMemberParams {
                    feature_set_id: feature_set_id.to_string(),
                    server_id: String::new(),
                    space_id: None,
                    feature_type: None,
                    name: Some(feature_id.to_string()),
                    mode: Some(mode.to_string()),
                },
            )
            .await?;
        Ok(())
    }

    async fn remove_feature_member(
        &self,
        feature_set_id: &str,
        feature_id: &str,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::FeatureSetsRemoveMember,
                FeatureSetsRemoveMemberParams {
                    feature_set_id: feature_set_id.to_string(),
                    feature_id: feature_id.to_string(),
                    space_id: None,
                    by_name: false,
                    server_id: None,
                },
            )
            .await?;
        Ok(())
    }

    async fn get_feature_members(&self, feature_set_id: &str) -> RepoResult<Vec<FeatureSetMember>> {
        let fs = self
            .get(feature_set_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("FeatureSet not found: {feature_set_id}"))?;
        Ok(fs.members)
    }

    async fn set_auto_include(&self, feature_set_id: &str, enabled: bool) -> RepoResult<()> {
        let mut fs = self
            .get(feature_set_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("FeatureSet not found: {feature_set_id}"))?;
        fs.auto_include = enabled;
        self.update(&fs).await
    }
}
