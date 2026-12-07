//! Socket-backed [`SpaceBuiltinConfigRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    BuiltinConfigGetParams, BuiltinConfigSetServerParams, BuiltinConfigSetToolParams, Method,
};
use mcpmux_core::repository::{RepoResult, SpaceBuiltinConfigRepository};

use super::Remote;

/// A [`SpaceBuiltinConfigRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteSpaceBuiltinConfigRepository {
    remote: Remote,
}

impl RemoteSpaceBuiltinConfigRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }

    /// Read both halves of the built-in configuration for one server.
    async fn read(
        &self,
        space_id: &str,
        server_id: &str,
    ) -> RepoResult<(Option<bool>, Vec<String>)> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::BuiltinConfigGet,
                BuiltinConfigGetParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                },
            )
            .await?;
        let server_enabled_override = value
            .get("server_enabled_override")
            .and_then(|v| v.as_bool());
        let disabled_tools = value
            .get("disabled_tools")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok((server_enabled_override, disabled_tools))
    }
}

#[async_trait]
impl SpaceBuiltinConfigRepository for RemoteSpaceBuiltinConfigRepository {
    async fn server_enabled_override(
        &self,
        space_id: &str,
        server_id: &str,
    ) -> RepoResult<Option<bool>> {
        Ok(self.read(space_id, server_id).await?.0)
    }

    async fn disabled_tools(&self, space_id: &str, server_id: &str) -> RepoResult<Vec<String>> {
        Ok(self.read(space_id, server_id).await?.1)
    }

    async fn set_server_enabled(
        &self,
        space_id: &str,
        server_id: &str,
        enabled: bool,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::BuiltinConfigSetServer,
                BuiltinConfigSetServerParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                    enabled,
                },
            )
            .await?;
        Ok(())
    }

    async fn set_tool_enabled(
        &self,
        space_id: &str,
        server_id: &str,
        tool_name: &str,
        enabled: bool,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::BuiltinConfigSetTool,
                BuiltinConfigSetToolParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                    tool_name: tool_name.to_string(),
                    enabled,
                },
            )
            .await?;
        Ok(())
    }
}
