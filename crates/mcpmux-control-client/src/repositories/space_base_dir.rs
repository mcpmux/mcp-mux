//! Socket-backed [`SpaceBaseDirRepository`].

use async_trait::async_trait;
use mcpmux_control::{BaseDirsAddParams, BaseDirsListParams, BaseDirsRemoveParams, Method};
use mcpmux_core::domain::SpaceBaseDir;
use mcpmux_core::repository::{RepoResult, SpaceBaseDirRepository};
use uuid::Uuid;

use super::{uuid_str, Remote};

/// A [`SpaceBaseDirRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteSpaceBaseDirRepository {
    remote: Remote,
}

impl RemoteSpaceBaseDirRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }

    /// Base dirs of one Space.
    async fn list_for(&self, space_id: &str) -> RepoResult<Vec<SpaceBaseDir>> {
        self.remote
            .call_list(
                Method::BaseDirsList,
                BaseDirsListParams {
                    space_id: space_id.to_string(),
                },
            )
            .await
    }
}

#[async_trait]
impl SpaceBaseDirRepository for RemoteSpaceBaseDirRepository {
    async fn list_all(&self) -> RepoResult<Vec<SpaceBaseDir>> {
        // The protocol lists per Space; the daemon knows the default Space.
        // Collect every Space's dirs so the result matches `list_all`.
        let spaces: Vec<mcpmux_core::domain::Space> = self
            .remote
            .call_list(Method::SpacesList, serde_json::json!({}))
            .await?;
        let mut all = Vec::new();
        for space in spaces {
            all.extend(self.list_for(&uuid_str(&space.id)).await?);
        }
        Ok(all)
    }

    async fn list_by_space(&self, space_id: &Uuid) -> RepoResult<Vec<SpaceBaseDir>> {
        self.list_for(&uuid_str(space_id)).await
    }

    async fn add(&self, space_id: &Uuid, path: &str) -> RepoResult<SpaceBaseDir> {
        self.remote
            .call(
                Method::BaseDirsAdd,
                BaseDirsAddParams {
                    space_id: uuid_str(space_id),
                    path: path.to_string(),
                },
            )
            .await
    }

    async fn remove(&self, id: &str) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::BaseDirsRemove,
                BaseDirsRemoveParams { id: id.to_string() },
            )
            .await?;
        Ok(())
    }

    async fn find_space_for_root(&self, root: &str) -> RepoResult<Option<Uuid>> {
        // The SQLite repository's rule: the longest base dir that contains
        // `root` on a path-segment boundary (`/work` holds `/work/app`, not
        // `/work-old`).
        if root.trim().is_empty() {
            return Ok(None);
        }
        let all = self.list_all().await?;
        Ok(all
            .into_iter()
            .filter(|d| mcpmux_core::path_is_within(root, &d.path))
            .max_by_key(|d| d.path.len())
            .and_then(|d| Uuid::parse_str(&d.space_id).ok()))
    }
}
