//! Socket-backed [`InstalledServerRepository`].
//!
//! The control protocol deliberately never echoes secret *values* back — it
//! exposes only the *keys* a server has configured. That is the right default
//! for an operator CLI talking to a daemon over a local socket, but the
//! desktop app renders the configured inputs in its UI, so it needs the
//! values.
//!
//! The protocol therefore grows two read methods that return the full row
//! (`servers.list-full` and `servers.get`) and one write method that accepts
//! a full row (`servers.save`). The daemon answers them from its own
//! in-memory state, so the desktop and the daemon keep one source of truth.

use async_trait::async_trait;
use mcpmux_control::{
    server_fields, Method, ServersRemoveParams, ServersSaveParams, ServersTargetParams,
};
use mcpmux_core::domain::InstalledServer;
use mcpmux_core::repository::{InstalledServerRepository, RepoResult};
use uuid::Uuid;

use super::{parse_uuid, uuid_str, Remote};

/// An [`InstalledServerRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteInstalledServerRepository {
    remote: Remote,
}

impl RemoteInstalledServerRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }

    /// List the full rows for a space (or every space when `None`).
    async fn list_full(&self, space_id: Option<&str>) -> RepoResult<Vec<InstalledServer>> {
        self.remote
            .call_list(
                Method::ServersListFull,
                mcpmux_control::ServersListParams {
                    space_id: space_id.map(str::to_string),
                },
            )
            .await
    }
}

#[async_trait]
impl InstalledServerRepository for RemoteInstalledServerRepository {
    async fn list(&self) -> RepoResult<Vec<InstalledServer>> {
        self.list_full(None).await
    }

    async fn list_for_space(&self, space_id: &str) -> RepoResult<Vec<InstalledServer>> {
        self.list_full(Some(space_id)).await
    }

    async fn list_by_server_id(&self, server_id: &str) -> RepoResult<Vec<InstalledServer>> {
        let all = self.list().await?;
        Ok(all
            .into_iter()
            .filter(|s| s.server_id == server_id)
            .collect())
    }

    async fn list_by_source_file(
        &self,
        file_path: &std::path::Path,
    ) -> RepoResult<Vec<InstalledServer>> {
        let all = self.list().await?;
        let wanted = file_path.to_string_lossy().to_string();
        Ok(all
            .into_iter()
            .filter(|s| match &s.source {
                mcpmux_core::domain::InstallationSource::UserConfig { file_path: path } => {
                    path.to_string_lossy() == wanted
                }
                _ => false,
            })
            .collect())
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<InstalledServer>> {
        self.remote
            .call_optional(
                Method::ServersGet,
                mcpmux_control::ServersGetParams { id: uuid_str(id) },
            )
            .await
    }

    async fn get_by_server_id(
        &self,
        space_id: &str,
        server_id: &str,
    ) -> RepoResult<Option<InstalledServer>> {
        let all = self.list_for_space(space_id).await?;
        Ok(all.into_iter().find(|s| s.server_id == server_id))
    }

    async fn install(&self, server: &InstalledServer) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServersSave,
                ServersSaveParams {
                    server: server.clone(),
                    fields: Vec::new(),
                },
            )
            .await?;
        Ok(())
    }

    async fn update(&self, server: &InstalledServer) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServersSave,
                ServersSaveParams {
                    server: server.clone(),
                    fields: Vec::new(),
                },
            )
            .await?;
        Ok(())
    }

    async fn uninstall(&self, id: &Uuid) -> RepoResult<()> {
        // The protocol addresses servers by (space, server_id); the id alone is
        // not enough to build the call, so resolve it first.
        let server = self
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("installed server {} not found", id))?;
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServersRemove,
                ServersRemoveParams {
                    server_id: server.server_id.clone(),
                    space_id: Some(server.space_id.clone()),
                },
            )
            .await?;
        Ok(())
    }

    async fn list_enabled(&self, space_id: &str) -> RepoResult<Vec<InstalledServer>> {
        Ok(self
            .list_for_space(space_id)
            .await?
            .into_iter()
            .filter(|s| s.enabled)
            .collect())
    }

    async fn list_enabled_all(&self) -> RepoResult<Vec<InstalledServer>> {
        Ok(self
            .list()
            .await?
            .into_iter()
            .filter(|s| s.enabled)
            .collect())
    }

    async fn set_enabled(&self, id: &Uuid, enabled: bool) -> RepoResult<()> {
        let server = self
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("installed server {} not found", id))?;
        let method = if enabled {
            Method::ServersEnable
        } else {
            Method::ServersDisable
        };
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                method,
                ServersTargetParams {
                    server_id: server.server_id.clone(),
                    space_id: Some(server.space_id.clone()),
                },
            )
            .await?;
        Ok(())
    }

    async fn set_oauth_connected(&self, id: &Uuid, connected: bool) -> RepoResult<()> {
        let mut server = self
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("installed server {} not found", id))?;
        server.oauth_connected = connected;
        self.save_fields(&server, &[server_fields::OAUTH_CONNECTED])
            .await
    }

    async fn update_inputs(
        &self,
        id: &Uuid,
        input_values: std::collections::HashMap<String, String>,
    ) -> RepoResult<()> {
        let mut server = self
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("installed server {} not found", id))?;
        server.input_values = input_values;
        self.save_fields(&server, &[server_fields::INPUT_VALUES])
            .await
    }

    async fn update_cached_definition(
        &self,
        id: &Uuid,
        server_name: Option<String>,
        cached_definition: Option<String>,
    ) -> RepoResult<()> {
        let mut server = self
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("installed server {} not found", id))?;
        server.server_name = server_name;
        server.cached_definition = cached_definition;
        self.save_fields(&server, &[server_fields::CACHED_DEFINITION])
            .await
    }
}

impl RemoteInstalledServerRepository {
    /// Write only `fields` of `server`: the daemon leaves every other column
    /// as it has it, so this cannot undo a concurrent change (an OAuth flow
    /// completing, the CLI disabling the server) made since `server` was read.
    async fn save_fields(&self, server: &InstalledServer, fields: &[&str]) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ServersSave,
                ServersSaveParams {
                    server: server.clone(),
                    fields: fields.iter().map(|f| f.to_string()).collect(),
                },
            )
            .await?;
        Ok(())
    }
}

/// Parse a space id coming from the UI.
pub fn parse_space(space_id: &str) -> RepoResult<Uuid> {
    parse_uuid(space_id)
}
