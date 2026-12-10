//! Socket-backed [`FeatureSetRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    FeatureSetsAddMemberParams, FeatureSetsDeleteParams, FeatureSetsGetParams,
    FeatureSetsListParams, FeatureSetsRemoveMemberParams, FeatureSetsSaveParams, Method,
};
use mcpmux_core::domain::{FeatureSet, FeatureSetMember, MemberMode};
use mcpmux_core::repository::{FeatureSetRepository, RepoResult};

use super::Remote;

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

impl RemoteFeatureSetRepository {
    /// Write the whole row — name, description, icon, members and
    /// `auto_include` — keeping the caller's id, as the SQLite repository
    /// does for both `create` and `update`.
    async fn save(&self, feature_set: &FeatureSet) -> RepoResult<()> {
        self.save_with(feature_set, false).await
    }

    async fn save_with(
        &self,
        feature_set: &FeatureSet,
        auto_include_toggle: bool,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::FeatureSetsSave,
                FeatureSetsSaveParams {
                    feature_set: feature_set.clone(),
                    auto_include_toggle,
                },
            )
            .await?;
        Ok(())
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
        self.remote
            .call_optional(
                Method::FeatureSetsGet,
                FeatureSetsGetParams { id: id.to_string() },
            )
            .await
    }

    async fn get_with_members(&self, id: &str) -> RepoResult<Option<FeatureSet>> {
        // `feature-sets.get` already resolves the members.
        self.get(id).await
    }

    async fn create(&self, feature_set: &FeatureSet) -> RepoResult<()> {
        if feature_set.space_id.is_none() {
            anyhow::bail!("a FeatureSet must belong to a Space");
        }
        self.save(feature_set).await
    }

    async fn update(&self, feature_set: &FeatureSet) -> RepoResult<()> {
        self.save(feature_set).await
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
                    name: None,
                    mode: Some(mode.to_string()),
                    feature_id: Some(feature_id.to_string()),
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
        self.save_with(&fs, true).await
    }
}
