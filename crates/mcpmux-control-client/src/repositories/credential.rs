//! Socket-backed [`CredentialRepository`].
//!
//! [`mcpmux_core::domain::Credential`] has no serde derives on purpose: it
//! carries a secret. The control protocol therefore defines an explicit wire
//! type, and this repository converts between the two.

use async_trait::async_trait;
use mcpmux_control::{
    CredentialWire, CredentialWireList, CredentialsClearTokensParams, CredentialsDeleteAllParams,
    CredentialsDeleteParams, CredentialsGetParams, CredentialsListParams, CredentialsSaveParams,
    Method,
};
use mcpmux_core::domain::{Credential, CredentialType};
use mcpmux_core::repository::{CredentialRepository, RepoResult};
use uuid::Uuid;

use super::{parse_uuid, Remote};

/// A [`CredentialRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteCredentialRepository {
    remote: Remote,
}

impl RemoteCredentialRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }

    /// Convert a wire credential into the domain type.
    fn from_wire(wire: &CredentialWire) -> RepoResult<Credential> {
        let credential_type = CredentialType::parse(&wire.credential_type)
            .ok_or_else(|| anyhow::anyhow!("unknown credential type '{}'", wire.credential_type))?;
        let now = chrono::Utc::now();
        Ok(Credential {
            space_id: parse_uuid(&wire.space_id)?,
            server_id: wire.server_id.clone(),
            credential_type,
            value: wire.value.clone(),
            expires_at: wire.expires_at,
            token_type: wire.token_type.clone(),
            scope: wire.scope.clone(),
            created_at: wire.created_at.unwrap_or(now),
            updated_at: wire.updated_at.unwrap_or(now),
            last_used: wire.last_used,
        })
    }

    /// Convert a domain credential into the wire type.
    fn to_wire(credential: &Credential) -> CredentialWire {
        CredentialWire {
            space_id: credential.space_id.to_string(),
            server_id: credential.server_id.clone(),
            credential_type: credential.credential_type.as_str().to_string(),
            value: credential.value.clone(),
            expires_at: credential.expires_at,
            token_type: credential.token_type.clone(),
            scope: credential.scope.clone(),
            created_at: Some(credential.created_at),
            updated_at: Some(credential.updated_at),
            last_used: credential.last_used,
        }
    }
}

#[async_trait]
impl CredentialRepository for RemoteCredentialRepository {
    async fn get(
        &self,
        space_id: &Uuid,
        server_id: &str,
        credential_type: &CredentialType,
    ) -> RepoResult<Option<Credential>> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialsGet,
                CredentialsGetParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                    credential_type: credential_type.as_str().to_string(),
                },
            )
            .await?;
        let wire = value
            .get("credential")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if wire.is_null() {
            return Ok(None);
        }
        let wire: CredentialWire = serde_json::from_value(wire)?;
        Ok(Some(Self::from_wire(&wire)?))
    }

    async fn get_all(&self, space_id: &Uuid, server_id: &str) -> RepoResult<Vec<Credential>> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialsList,
                CredentialsListParams {
                    space_id: space_id.to_string(),
                    server_id: Some(server_id.to_string()),
                },
            )
            .await?;
        let list: CredentialWireList = serde_json::from_value(value)?;
        list.credentials
            .iter()
            .map(Self::from_wire)
            .collect::<RepoResult<Vec<_>>>()
    }

    async fn save(&self, credential: &Credential) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialsSave,
                CredentialsSaveParams {
                    credential: Self::to_wire(credential),
                },
            )
            .await?;
        Ok(())
    }

    async fn delete(
        &self,
        space_id: &Uuid,
        server_id: &str,
        credential_type: &CredentialType,
    ) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialsDelete,
                CredentialsDeleteParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                    credential_type: credential_type.as_str().to_string(),
                },
            )
            .await?;
        Ok(())
    }

    async fn delete_all(&self, space_id: &Uuid, server_id: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialsDeleteAll,
                CredentialsDeleteAllParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                },
            )
            .await?;
        Ok(())
    }

    async fn clear_tokens(&self, space_id: &Uuid, server_id: &str) -> RepoResult<bool> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialsClearTokens,
                CredentialsClearTokensParams {
                    space_id: space_id.to_string(),
                    server_id: server_id.to_string(),
                },
            )
            .await?;
        Ok(value
            .get("cleared")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }

    async fn list_for_space(&self, space_id: &Uuid) -> RepoResult<Vec<Credential>> {
        let value: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::CredentialsList,
                CredentialsListParams {
                    space_id: space_id.to_string(),
                    server_id: None,
                },
            )
            .await?;
        let list: CredentialWireList = serde_json::from_value(value)?;
        list.credentials
            .iter()
            .map(Self::from_wire)
            .collect::<RepoResult<Vec<_>>>()
    }
}
