//! Socket-backed [`OutboundOAuthRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    Method, OutboundOauthDeleteParams, OutboundOauthGetParams, OutboundOauthListParams,
    OutboundOauthSaveParams, OutboundOauthWire,
};
use mcpmux_core::domain::{OutboundOAuthRegistration, StoredOAuthMetadata};
use mcpmux_core::repository::{OutboundOAuthRepository, RepoResult};
use uuid::Uuid;

use super::{parse_uuid, Remote};

/// An [`OutboundOAuthRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteOutboundOAuthRepository {
    remote: Remote,
}

impl RemoteOutboundOAuthRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }

    /// Convert a wire registration into the domain type.
    fn from_wire(wire: &OutboundOauthWire) -> RepoResult<OutboundOAuthRegistration> {
        let now = chrono::Utc::now();
        let metadata = match wire.metadata.clone() {
            Some(serde_json::Value::Null) | None => None,
            Some(value) => Some(
                serde_json::from_value::<StoredOAuthMetadata>(value)
                    .map_err(|e| anyhow::anyhow!("invalid OAuth metadata: {e}"))?,
            ),
        };
        Ok(OutboundOAuthRegistration {
            id: parse_uuid(&wire.id)?,
            space_id: parse_uuid(&wire.space_id)?,
            server_id: wire.server_id.clone(),
            server_url: wire.server_url.clone(),
            client_id: wire.client_id.clone(),
            client_secret: wire.client_secret.clone(),
            client_secret_expires_at: wire.client_secret_expires_at,
            token_endpoint_auth_method: wire.token_endpoint_auth_method.clone(),
            redirect_uri: wire.redirect_uri.clone(),
            metadata,
            created_at: wire.created_at.unwrap_or(now),
            updated_at: wire.updated_at.unwrap_or(now),
        })
    }

    /// Convert a domain registration into the wire type.
    fn to_wire(registration: &OutboundOAuthRegistration) -> OutboundOauthWire {
        OutboundOauthWire {
            id: registration.id.to_string(),
            space_id: registration.space_id.to_string(),
            server_id: registration.server_id.clone(),
            server_url: registration.server_url.clone(),
            client_id: registration.client_id.clone(),
            client_secret: registration.client_secret.clone(),
            has_client_secret: registration.client_secret.is_some(),
            client_secret_expires_at: registration.client_secret_expires_at,
            token_endpoint_auth_method: registration.token_endpoint_auth_method.clone(),
            redirect_uri: registration.redirect_uri.clone(),
            metadata: registration
                .metadata
                .as_ref()
                .map(|m| serde_json::to_value(m).unwrap_or(serde_json::Value::Null)),
            created_at: Some(registration.created_at),
            updated_at: Some(registration.updated_at),
        }
    }
}

#[async_trait]
impl OutboundOAuthRepository for RemoteOutboundOAuthRepository {
    async fn get(
        &self,
        space_id: &Uuid,
        server_id: &str,
    ) -> RepoResult<Option<OutboundOAuthRegistration>> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::OutboundOauthGet,
                OutboundOauthGetParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                },
            )
            .await?;
        let wire = value
            .get("registration")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if wire.is_null() {
            return Ok(None);
        }
        let wire: OutboundOauthWire = serde_json::from_value(wire)?;
        Ok(Some(Self::from_wire(&wire)?))
    }

    async fn save(&self, registration: &OutboundOAuthRegistration) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::OutboundOauthSave,
                OutboundOauthSaveParams {
                    registration: Self::to_wire(registration),
                },
            )
            .await?;
        Ok(())
    }

    async fn delete(&self, space_id: &Uuid, server_id: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::OutboundOauthDelete,
                OutboundOauthDeleteParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                },
            )
            .await?;
        Ok(())
    }

    async fn list_for_space(&self, space_id: &Uuid) -> RepoResult<Vec<OutboundOAuthRegistration>> {
        let wires: Vec<OutboundOauthWire> = self
            .remote
            .call_list(
                Method::OutboundOauthList,
                OutboundOauthListParams {
                    space_id: space_id.to_string(),
                },
            )
            .await?;
        wires
            .iter()
            .map(Self::from_wire)
            .collect::<RepoResult<Vec<_>>>()
    }
}
