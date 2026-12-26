//! Synchronous distributed workspace operations. Their receipts live in the
//! same catalog transaction as the result, independently of the HTTP process.
use super::*;
use crate::workspace::{
    catalog::{WorkspaceClient, WorkspaceResume},
    ids::SnapshotId,
    model::SnapshotRecord,
};

fn request_id(kind: &str, volume: Uuid, workspace: WorkspaceId, key: &str) -> Result<Uuid> {
    validate_key(key)?;
    let bytes = Sha256::digest(format!("brewfs/v1/{kind}/{volume}/{workspace}/{key}"));
    let mut id = [0; 16];
    id.copy_from_slice(&bytes[..16]);
    Ok(Uuid::from_bytes(id))
}

impl Manager {
    async fn lifecycle_catalog(&self, volume: Uuid) -> Result<Arc<CatalogConnection>> {
        let binding = self.binding(volume).await?;
        let connection = self.bound_catalog(volume).await?;
        if binding.view.volume_format != "workspace" || connection.raw_backend().is_none() {
            return Err(ManagerError::new(
                "unsupported",
                "this operation requires a distributed workspace volume",
            ));
        }
        self.claim_catalog(&binding.view.catalog_ref, false, connection, false, true)
            .await
    }

    pub async fn checkpoint(
        &self,
        volume: Uuid,
        workspace: WorkspaceId,
        key: &str,
        name: Option<String>,
    ) -> Result<SnapshotRecord> {
        let _admission = self.admit()?;
        if name.as_ref().is_some_and(|n| {
            n.trim().is_empty() || n.len() > 255 || n.chars().any(char::is_control)
        }) {
            return Err(invalid("invalid snapshot name"));
        }
        let id = SnapshotId::from(request_id("snapshot", volume, workspace, key)?);
        let _gate = self.inner.gate.lock().await;
        self.lifecycle_catalog(volume)
            .await?
            .store
            .snapshot_workspace(workspace, id, name)
            .await
            .map_err(catalog_error)
    }

    pub async fn resume(
        &self,
        volume: Uuid,
        workspace: WorkspaceId,
        key: &str,
        client: String,
    ) -> Result<WorkspaceResume> {
        let _admission = self.admit()?;
        if client.trim().is_empty() || client.len() > 128 || client.chars().any(char::is_control) {
            return Err(invalid("invalid client label"));
        }
        let id = request_id("resume", volume, workspace, key)?;
        let _gate = self.inner.gate.lock().await;
        self.lifecycle_catalog(volume)
            .await?
            .store
            .resume_workspace(workspace, id, client)
            .await
            .map_err(catalog_error)
    }

    pub async fn clients(&self, volume: Uuid) -> Result<Vec<WorkspaceClient>> {
        let _admission = self.admit()?;
        self.bound_catalog(volume)
            .await?
            .store
            .workspace_clients()
            .await
            .map_err(catalog_error)
    }

    pub async fn snapshots(&self, volume: Uuid) -> Result<Vec<SnapshotRecord>> {
        let _admission = self.admit()?;
        self.bound_catalog(volume)
            .await?
            .store
            .list_snapshots()
            .await
            .map_err(catalog_error)
    }
}
