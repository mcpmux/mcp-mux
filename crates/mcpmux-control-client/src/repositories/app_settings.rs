//! Socket-backed [`AppSettingsRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    Method, SettingsDeleteParams, SettingsGetParams, SettingsListParams, SettingsSetParams,
};
use mcpmux_core::repository::{AppSettingsRepository, RepoResult};

use super::Remote;

/// An [`AppSettingsRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteAppSettingsRepository {
    remote: Remote,
}

impl RemoteAppSettingsRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }
}

#[async_trait]
impl AppSettingsRepository for RemoteAppSettingsRepository {
    async fn get(&self, key: &str) -> RepoResult<Option<String>> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::SettingsGet,
                SettingsGetParams {
                    key: key.to_string(),
                },
            )
            .await?;
        Ok(value
            .get("value")
            .and_then(|v| v.as_str())
            .map(str::to_string))
    }

    async fn set(&self, key: &str, value: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::SettingsSet,
                SettingsSetParams {
                    key: key.to_string(),
                    value: value.to_string(),
                },
            )
            .await?;
        Ok(())
    }

    async fn delete(&self, key: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::SettingsDelete,
                SettingsDeleteParams {
                    key: key.to_string(),
                },
            )
            .await?;
        Ok(())
    }

    async fn list(&self) -> RepoResult<Vec<(String, String)>> {
        self.remote
            .call_list(Method::SettingsList, SettingsListParams::default())
            .await
    }

    async fn list_by_prefix(&self, prefix: &str) -> RepoResult<Vec<(String, String)>> {
        self.remote
            .call_list(
                Method::SettingsList,
                SettingsListParams {
                    prefix: Some(prefix.to_string()),
                },
            )
            .await
    }
}
