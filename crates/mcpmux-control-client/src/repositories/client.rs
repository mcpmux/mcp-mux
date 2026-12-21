//! Socket-backed [`InboundMcpClientRepository`].
//!
//! This is the desktop's client list (`mcpmux_core::Client` rows), served by
//! the `legacy-clients.*` methods. It is not the OAuth / API-key client table
//! that `clients.*` manage: those rows have a different shape and id scheme.

use async_trait::async_trait;
use mcpmux_control::{LegacyClientsDeleteParams, LegacyClientsSaveParams, Method};
use mcpmux_core::domain::Client;
use mcpmux_core::repository::{InboundMcpClientRepository, RepoResult};
use uuid::Uuid;

use super::{uuid_str, Remote};

/// An [`InboundMcpClientRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteInboundMcpClientRepository {
    remote: Remote,
}

impl RemoteInboundMcpClientRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }

    async fn save(&self, client: &Client) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::LegacyClientsSave,
                LegacyClientsSaveParams {
                    client: client.clone(),
                },
            )
            .await?;
        Ok(())
    }
}

#[async_trait]
impl InboundMcpClientRepository for RemoteInboundMcpClientRepository {
    async fn list(&self) -> RepoResult<Vec<Client>> {
        self.remote
            .call_list(Method::LegacyClientsList, serde_json::json!({}))
            .await
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<Client>> {
        // The list is a handful of IDE presets, so filtering it stays cheap.
        Ok(self.list().await?.into_iter().find(|c| c.id == *id))
    }

    async fn get_by_access_key(&self, _key: &str) -> RepoResult<Option<Client>> {
        // Access keys never leave the daemon (`Client::access_key` is not
        // serialized), and only the daemon's gateway authenticates with them.
        Err(super::unsupported("looking up a client by access key"))
    }

    async fn create(&self, client: &Client) -> RepoResult<()> {
        self.save(client).await
    }

    async fn update(&self, client: &Client) -> RepoResult<()> {
        self.save(client).await
    }

    async fn delete(&self, id: &Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::LegacyClientsDelete,
                LegacyClientsDeleteParams { id: uuid_str(id) },
            )
            .await?;
        Ok(())
    }
}
