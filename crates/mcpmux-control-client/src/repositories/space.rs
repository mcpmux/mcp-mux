//! Socket-backed [`SpaceRepository`].

use async_trait::async_trait;
use mcpmux_control::{
    Method, SpacesCreateParams, SpacesDeleteParams, SpacesGetParams, SpacesSetDefaultParams,
    SpacesUpdateParams,
};
use mcpmux_core::domain::Space;
use mcpmux_core::repository::{RepoResult, SpaceRepository};
use uuid::Uuid;

use super::{parse_uuid, uuid_str, Remote};

/// A [`SpaceRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteSpaceRepository {
    remote: Remote,
}

impl RemoteSpaceRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }
}

#[async_trait]
impl SpaceRepository for RemoteSpaceRepository {
    async fn list(&self) -> RepoResult<Vec<Space>> {
        self.remote
            .call_list(Method::SpacesList, serde_json::json!({}))
            .await
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<Space>> {
        self.remote
            .call_optional(
                Method::SpacesGet,
                SpacesGetParams {
                    space_id: uuid_str(id),
                },
            )
            .await
    }

    async fn create(&self, space: &Space) -> RepoResult<()> {
        let _: Space = self
            .remote
            .call(
                Method::SpacesCreate,
                SpacesCreateParams {
                    name: space.name.clone(),
                    icon: space.icon.clone(),
                    // Keep the id the caller generated: it is the one handed
                    // back to the UI.
                    id: Some(uuid_str(&space.id)),
                },
            )
            .await?;
        Ok(())
    }

    async fn update(&self, space: &Space) -> RepoResult<()> {
        let _: Space = self
            .remote
            .call(
                Method::SpacesUpdate,
                SpacesUpdateParams {
                    space_id: uuid_str(&space.id),
                    name: Some(space.name.clone()),
                    icon: Some(space.icon.clone()),
                    description: Some(space.description.clone()),
                },
            )
            .await?;
        Ok(())
    }

    async fn delete(&self, id: &Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::SpacesDelete,
                SpacesDeleteParams {
                    space_id: uuid_str(id),
                },
            )
            .await?;
        Ok(())
    }

    async fn get_default(&self) -> RepoResult<Option<Space>> {
        let spaces: Vec<Space> = self.list().await?;
        Ok(spaces.into_iter().find(|s| s.is_default))
    }

    async fn set_default(&self, id: &Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::SpacesSetDefault,
                SpacesSetDefaultParams {
                    space_id: uuid_str(id),
                },
            )
            .await?;
        Ok(())
    }
}

/// Convenience helper used by callers that only have the space id as a string.
pub fn parse_space_id(id: &str) -> RepoResult<Uuid> {
    parse_uuid(id)
}
