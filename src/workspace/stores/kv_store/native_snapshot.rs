//! Metadata-only publication. The writer is never rotated, and the new
//! immutable layer and its GC pin become visible in the same catalog CAS.
use super::*;
use crate::workspace::snapshot::flatten;

impl<B: WorkspaceKvBackend> KvWorkspaceStore<B> {
    pub(super) async fn capture_native(
        &self,
        id: WorkspaceId,
        snapshot_id: SnapshotId,
        name: Option<String>,
    ) -> Result<SnapshotRecord, WorkspaceError> {
        self.require_admin_access()?;
        if snapshot_id.as_uuid().is_nil()
            || name.as_ref().is_some_and(|v| {
                v.trim().is_empty() || v.len() > 255 || v.chars().any(char::is_control)
            })
        {
            return Err(conflict("invalid snapshot ID or name"));
        }
        let receipt = format!("native/snapshot-source/{snapshot_id}").into_bytes();
        let mut txn = self.topology_txn();
        let original = txn
            .read::<(WorkspaceId, BaseRevision)>(receipt.clone())
            .await?;
        let existing = txn.read_snapshot(snapshot_id).await?;
        if let Some((source, revision)) = original {
            let record = existing.ok_or(WorkspaceError::SnapshotNotFound(snapshot_id))?;
            if source == id && record.name == name && record.revision == revision {
                return Ok(record);
            }
            return Err(conflict("snapshot ID belongs to another request"));
        }
        if existing.is_some() {
            return Err(conflict("snapshot ID already exists"));
        }
        if let Some(name) = &name {
            if txn.read_snapshot_name(name).await?.is_some() {
                return Err(conflict("snapshot name already exists"));
            }
            txn.put(snapshot_name_key(name), &snapshot_id)?;
        }
        let workspace = txn
            .read_workspace(id)
            .await?
            .ok_or(WorkspaceError::WorkspaceNotFound(id))?;
        if workspace.state != WorkspaceState::Active || workspace.active_lease.is_some() {
            return Err(WorkspaceError::Busy);
        }
        if workspace.upper_bucket.is_some() {
            return Err(conflict(
                "a metadata-only snapshot requires a shared object bucket",
            ));
        }
        let now = self.now_ns().await?;
        self.ensure_no_live_shared_sessions_in_txn(&mut txn, id, now)
            .await?;
        for key in [
            packed_current_key(id),
            packed_claim_key(id),
            packed_history_key(id, 1),
            packed_writer_authority::packed_writer_key(id),
        ] {
            if txn.read_raw(key).await?.is_some() {
                return Err(conflict(
                    "packed workspaces require the packed publication protocol",
                ));
            }
        }
        if txn
            .read::<SnapshotOpenRecord>(open_snapshot_key(id))
            .await?
            .is_some_and(|open| open.expires_at_ns > now || open.recovery_required)
            || txn
                .read::<SnapshotRecoveryRecord>(open_snapshot_recovery_key(id))
                .await?
                .is_some_and(|r| r.incomplete)
        {
            return Err(conflict("workspace has an open or recovering session"));
        }
        let head = txn
            .read_layer(workspace.head_layer_id)
            .await?
            .ok_or(WorkspaceError::Fenced)?;
        let parent = head.parent_layer_id.ok_or(WorkspaceError::Fenced)?;
        let base = txn
            .read_layer(parent)
            .await?
            .ok_or(WorkspaceError::Fenced)?;
        if head.state != LayerState::Writable
            || head.owner_workspace_id != Some(id)
            || head.depth != 2
            || base.depth != 1
            || base.parent_layer_id.is_some()
            || workspace.fork_base.as_ref() != Some(&revision_from_layer(&base)?)
        {
            return Err(WorkspaceError::Fenced);
        }
        // The prior reads of workspace, session authority, layer versions
        // and allocator all participate in the final CAS. A racing writer,
        // merge, discard or publication must cause a retry, never a torn view.
        let chain = [head, base];
        let mut input = CanonicalLayerDelta::default();
        for layer in &chain {
            let delta = self.layer_delta_unchecked(layer.layer_id).await?;
            input.dentries.extend(delta.dentries);
            input.inodes.extend(delta.inodes);
            input.xattrs.extend(delta.xattrs);
            input.acls.extend(delta.acls);
            input.extents.extend(delta.extents);
        }
        let layer_id = LayerId::new();
        let delta = flatten(&chain, layer_id, input)?;
        let digest = delta_digest(&delta)?;
        let next = txn
            .read_allocator("sealed_version")
            .await?
            .ok_or(WorkspaceError::Fenced)?;
        let version = u64::try_from(next).map_err(|_| WorkspaceError::Fenced)?;
        txn.put_allocator(
            "sealed_version",
            next.checked_add(1).ok_or(WorkspaceError::Fenced)?,
        )?;
        if txn.read_layer(layer_id).await?.is_some() {
            return Err(conflict("snapshot layer already exists"));
        }
        let mut writes = Vec::new();
        let mut slices = BTreeSet::new();
        let mut bytes = 0u64;
        for row in &delta.extents {
            if let ExtentKind::Data { slice_id, .. } = row.kind {
                slices.insert(slice_id);
                bytes = bytes
                    .checked_add(row.length)
                    .ok_or(WorkspaceError::Fenced)?;
            }
            writes.push(put(extent_key(row), row)?);
        }
        for row in &delta.dentries {
            writes.push(put(dentry_key(row), row)?);
        }
        for row in &delta.inodes {
            writes.push(put(inode_key(row), row)?);
        }
        for row in &delta.xattrs {
            writes.push(put(xattr_key(row), row)?);
        }
        for row in &delta.acls {
            writes.push(put(acl_key(row), row)?);
        }
        let layer = LayerRecord {
            layer_id,
            parent_layer_id: None,
            state: LayerState::Sealed,
            schema_version: WORKSPACE_SCHEMA_VERSION,
            sealed_version: Some(version),
            delta_digest: Some(digest),
            root_hash: Some(root_hash([0; 32], digest)),
            depth: 1,
            owner_workspace_id: None,
            next_sequence: writes.len() as u64 + 1,
            owned_slice_count: slices.len() as u64,
            owned_bytes: bytes,
            created_at_ns: now,
            sealed_at_ns: Some(now),
        };
        let record = SnapshotRecord {
            snapshot_id,
            name,
            revision: revision_from_layer(&layer)?,
            owner_id: workspace.owner_id,
            created_at_ns: now,
        };
        txn.put_layer(&layer)?;
        txn.put_snapshot(&record)?;
        txn.put(receipt, &(id, &record.revision))?;
        // Keep the existing bounded topology admission, including reverse
        // index and slice-owner checks. Refuse oversize input before publish.
        let keys = writes
            .iter()
            .map(|w| match w {
                KvWrite::Put { key, .. } | KvWrite::Delete { key } => key.clone(),
            })
            .collect::<Vec<_>>();
        txn.read_many_raw(&keys).await?;
        if keys
            .iter()
            .any(|k| !matches!(txn.checks.get(k), Some(None)))
        {
            return Err(conflict("unexpected rows in fresh snapshot layer"));
        }
        for write in writes {
            txn.put_checked(write)?;
        }
        if !txn.commit().await? {
            return Err(WorkspaceError::Busy);
        }
        self.backend.flush_metadata().await?;
        Ok(record)
    }
}
