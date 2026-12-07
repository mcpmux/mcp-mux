//! Socket-backed [`InboundMcpClientRepository`].

use async_trait::async_trait;
use mcpmux_control::{ClientsCreateParams, ClientsDeleteParams, Method};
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
}

#[async_trait]
impl InboundMcpClientRepository for RemoteInboundMcpClientRepository {
    async fn list(&self) -> RepoResult<Vec<Client>> {
        self.remote
            .call_list(Method::ClientsList, mcpmux_control::ClientsListParams {})
            .await
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<Client>> {
        // The protocol has no `clients.get`; list and filter. The collection
        // is small (a handful of IDE clients), so this stays cheap.
        Ok(self.list().await?.into_iter().find(|c| c.id == *id))
    }

    async fn get_by_access_key(&self, key: &str) -> RepoResult<Option<Client>> {
        Ok(self
            .list()
            .await?
            .into_iter()
            .find(|c| c.access_key.as_deref().map(|k| k == key).unwrap_or(false)))
    }

    async fn create(&self, client: &Client) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ClientsCreate,
                ClientsCreateParams {
                    name: client.name.clone(),
                    client_type: client.client_type.clone(),
                },
            )
            .await?;
        Ok(())
    }

    async fn update(&self, _client: &Client) -> RepoResult<()> {
        // The protocol exposes create/delete only; a rename would need a new
        // method. Report it instead of silently doing nothing.
        Err(super::unsupported("updating an inbound client"))
    }

    async fn delete(&self, id: &Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::ClientsDelete,
                ClientsDeleteParams { id: uuid_str(id) },
            )
            .await?;
        Ok(())
    }
}
