//! One optional label per workspace. Only the existing lease authorizes a
//! writer. No new heartbeat or I/O-path registration traffic.
use super::*;

fn resume_key(request: uuid::Uuid) -> Vec<u8> {
    format!("native/resume/{request}").into_bytes()
}

fn client_key(workspace: WorkspaceId) -> Vec<u8> {
    format!("native/client/{workspace}").into_bytes()
}

impl<B: WorkspaceKvBackend> KvWorkspaceStore<B> {
    pub(crate) fn with_client(
        mut self,
        label: Option<String>,
        request: Option<uuid::Uuid>,
    ) -> Self {
        self.client_label = label;
        self.resume_id = request;
        self
    }

    pub(super) async fn request_resume(
        &self,
        id: WorkspaceId,
        request_id: uuid::Uuid,
        client: String,
    ) -> Result<WorkspaceResume, WorkspaceError> {
        self.require_admin_access()?;
        let mut txn = self.topology_txn();
        let key = resume_key(request_id);
        if let Some(prior) = txn.read::<WorkspaceResume>(key.clone()).await? {
            if prior.workspace_id != id || prior.client != client {
                return Err(conflict("resume ID belongs to another client or workspace"));
            }
            return Ok(prior);
        }
        let ws = txn
            .read_workspace(id)
            .await?
            .ok_or(WorkspaceError::WorkspaceNotFound(id))?;
        let now = self.now_ns().await?;
        if ws.state != WorkspaceState::Active {
            return Err(WorkspaceError::Fenced);
        }
        if let Some(lease) = ws.active_lease {
            let current = txn
                .read_lease(id, lease)
                .await?
                .ok_or(WorkspaceError::Fenced)?;
            if current.expires_at_ns > now {
                return Err(WorkspaceError::Busy);
            }
        }
        self.ensure_no_live_shared_sessions_in_txn(&mut txn, id, now)
            .await?;
        let head = txn
            .read_layer(ws.head_layer_id)
            .await?
            .ok_or(WorkspaceError::Fenced)?;
        if head.state != LayerState::Writable
            || head.owner_workspace_id != Some(id)
            || txn.read_raw(packed_current_key(id)).await?.is_some()
        {
            return Err(WorkspaceError::Fenced);
        }
        let request = WorkspaceResume {
            request_id,
            workspace_id: id,
            client,
            head_layer_id: ws.head_layer_id,
            head_epoch: ws.head_epoch,
            next_sequence: head.next_sequence,
            updated_at_ns: ws.updated_at_ns,
            expires_at_ns: checked_expiry(now, 120_000_000_000)?,
            consumed_by: None,
        };
        txn.put(key, &request)?;
        txn.deadline = Some(request.expires_at_ns);
        if !txn.commit().await? {
            return Err(WorkspaceError::Busy);
        }
        self.backend.flush_metadata().await?;
        Ok(request)
    }

    // A resume request conveys no data credentials or writer rights. Consume
    // it once, inside the ordinary exclusive-lease CAS, never before or after.
    pub(super) async fn bind_client(
        &self,
        txn: &mut TopologyTxn<'_, B>,
        lease: &SnapshotLease,
        workspace: &WorkspaceRecord,
        head: &LayerRecord,
        now: i64,
    ) -> Result<(), WorkspaceError> {
        if let Some(request_id) = self.resume_id {
            let key = resume_key(request_id);
            let mut ticket = txn
                .read::<WorkspaceResume>(key.clone())
                .await?
                .ok_or(WorkspaceError::Fenced)?;
            if ticket.request_id != request_id
                || ticket.workspace_id != lease.workspace_id
                || self.client_label.as_ref() != Some(&ticket.client)
                || ticket.head_layer_id != workspace.head_layer_id
                || ticket.head_epoch != workspace.head_epoch
                || ticket.updated_at_ns != workspace.updated_at_ns
                || ticket.next_sequence != head.next_sequence
                || ticket.consumed_by.is_some()
                || ticket.expires_at_ns <= now
            {
                return Err(WorkspaceError::Fenced);
            }
            txn.deadline = Some(lease.expires_at_ns.min(ticket.expires_at_ns));
            ticket.consumed_by = Some(lease.lease_id);
            txn.put(key, &ticket)?;
        }
        let Some(name) = &self.client_label else {
            return Ok(());
        };
        if name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return Err(conflict(
                "client label must be 1..128 bytes without control characters",
            ));
        }
        let key = client_key(lease.workspace_id);
        txn.read_raw(key.clone()).await?;
        txn.put(key, &(lease.lease_id, lease.holder_generation, name))
    }

    pub(super) async fn live_clients(&self) -> Result<Vec<WorkspaceClient>, WorkspaceError> {
        self.require_admin_access()?;
        let mut clients = Vec::new();
        // The scan supplies routing hints only. Validate each observed owner
        // against the lease, client label and backend clock in one read.
        for ws in self.list_workspaces().await? {
            let Some(lease_id) = ws.active_lease else {
                continue;
            };
            let id = ws.workspace_id;
            let keys = [workspace_key(id), lease_key(id, lease_id), client_key(id)];
            let (rows, now) = self
                .backend
                .get_many_consistent_with_time_bounded(&keys, topology_point_limits(keys.len()))
                .await?;
            let [workspace, lease, label] = rows.as_slice() else {
                return Err(WorkspaceError::Fenced);
            };
            let (Some(workspace), Some(lease)) = (workspace, lease) else {
                continue;
            };
            let current: WorkspaceRecord = decode(workspace)?;
            let record: SnapshotLease = decode(lease)?;
            if current.workspace_id != id
                || current.state != WorkspaceState::Active
                || current.active_lease != Some(lease_id)
                || record.workspace_id != id
                || record.lease_id != lease_id
                || record.state != LeaseState::Active
                || !record.writable
                || record.expires_at_ns <= now
            {
                continue;
            }
            let client = label
                .as_deref()
                .map(decode::<(LeaseId, u64, String)>)
                .transpose()?
                .filter(|(lease, generation, _)| {
                    *lease == lease_id && *generation == record.holder_generation
                })
                .map(|(_, _, name)| name);
            clients.push(WorkspaceClient {
                workspace_id: id,
                client,
                lease_id,
                holder_generation: record.holder_generation,
                expires_at_ns: record.expires_at_ns,
            });
        }
        Ok(clients)
    }
}
