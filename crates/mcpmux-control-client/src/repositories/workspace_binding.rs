//! Socket-backed [`WorkspaceBindingRepository`].

use async_trait::async_trait;
use mcpmux_control::{Method, WorkspacesBindParams, WorkspacesListParams, WorkspacesUnbindParams};
use mcpmux_core::domain::{BindingType, WorkspaceBinding};
use mcpmux_core::repository::{RepoResult, WorkspaceBindingRepository};
use uuid::Uuid;

use super::{uuid_str, Remote};

/// A [`WorkspaceBindingRepository`] backed by the daemon's control protocol.
#[derive(Clone)]
pub struct RemoteWorkspaceBindingRepository {
    remote: Remote,
}

impl RemoteWorkspaceBindingRepository {
    /// Build the repository on top of a shared control client.
    pub fn new(remote: Remote) -> Self {
        Self { remote }
    }
}

#[async_trait]
impl WorkspaceBindingRepository for RemoteWorkspaceBindingRepository {
    async fn list(&self) -> RepoResult<Vec<WorkspaceBinding>> {
        self.remote
            .call_list(Method::WorkspacesList, WorkspacesListParams::default())
            .await
    }

    async fn list_for_space(&self, space_id: &Uuid) -> RepoResult<Vec<WorkspaceBinding>> {
        self.remote
            .call_list(
                Method::WorkspacesList,
                WorkspacesListParams {
                    space_id: Some(uuid_str(space_id)),
                },
            )
            .await
    }

    async fn get(&self, id: &Uuid) -> RepoResult<Option<WorkspaceBinding>> {
        Ok(self.list().await?.into_iter().find(|b| b.id == *id))
    }

    async fn create(&self, binding: &WorkspaceBinding) -> RepoResult<()> {
        let binding_type = match binding.binding_type {
            BindingType::Path => "path",
            BindingType::Id => "id",
        };
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::WorkspacesBind,
                WorkspacesBindParams {
                    path: binding.workspace_root.clone(),
                    space_id: uuid_str(&binding.space_id),
                    feature_set_ids: binding.feature_set_ids.clone(),
                    binding_type: Some(binding_type.to_string()),
                    // Keep the caller's id; for an existing id the daemon
                    // updates that row in place.
                    id: Some(uuid_str(&binding.id)),
                },
            )
            .await?;
        Ok(())
    }

    async fn update(&self, binding: &WorkspaceBinding) -> RepoResult<()> {
        // `workspaces.bind` with the binding's id updates that row in one
        // write, root included, so a rejected edit leaves the old binding
        // intact and the id stays stable.
        self.create(binding).await
    }

    async fn delete(&self, id: &Uuid) -> RepoResult<()> {
        let _: serde_json::Value = self
            .remote
            .client()
            .call(
                Method::WorkspacesUnbind,
                WorkspacesUnbindParams { id: uuid_str(id) },
            )
            .await?;
        Ok(())
    }

    async fn find_exact_for_roots(
        &self,
        candidate_roots: &[String],
    ) -> RepoResult<Option<WorkspaceBinding>> {
        Ok(self.list().await?.into_iter().find(|b| {
            b.binding_type == BindingType::Path && candidate_roots.contains(&b.workspace_root)
        }))
    }

    async fn find_by_id_key(&self, key: &str) -> RepoResult<Option<WorkspaceBinding>> {
        Ok(self
            .list()
            .await?
            .into_iter()
            .find(|b| b.binding_type == BindingType::Id && b.workspace_root == key))
    }
}
