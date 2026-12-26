//! Flatten a quiescent native workspace to one self-contained metadata layer.
//! Resolve each logical key separately. Never read, upload, or copy file blocks.
use super::digest::CanonicalLayerDelta;
use super::error::WorkspaceError;
use super::ids::LayerId;
use super::model::*;
use super::resolver::{resolve_acl, resolve_dentry, resolve_extents, resolve_inode, resolve_xattr};
use std::collections::{BTreeMap, BTreeSet};

fn group<K: Ord, V>(rows: Vec<V>, key: impl Fn(&V) -> K) -> BTreeMap<K, Vec<V>> {
    let mut groups = BTreeMap::new();
    for row in rows {
        groups.entry(key(&row)).or_insert_with(Vec::new).push(row);
    }
    groups
}

pub(super) fn flatten(
    chain: &[LayerRecord],
    layer_id: LayerId,
    input: CanonicalLayerDelta,
) -> Result<CanonicalLayerDelta, WorkspaceError> {
    let mut result = CanonicalLayerDelta::default();
    let mut inodes = BTreeMap::new();
    for (ino, rows) in group(input.inodes, |row| row.ino) {
        if let Some(resolved) = resolve_inode(chain, &rows, ino)? {
            inodes.insert(ino, resolved.inode);
        }
    }
    // Follow only names reachable from the root. Unlinked but still-open
    // inodes and descendants of removed directories must not pin old data.
    let mut directories = BTreeMap::<i64, Vec<_>>::new();
    for ((parent, name), rows) in group(input.dentries, |r| (r.parent_ino, r.name.clone())) {
        if let Some(entry) = resolve_dentry(chain, &rows, parent, &name)? {
            directories.entry(parent).or_default().push((name, entry));
        }
    }
    let mut todo = vec![1];
    let mut live = BTreeSet::new();
    while let Some(ino) = todo.pop() {
        let inode = inodes.get(&ino).ok_or_else(|| {
            WorkspaceError::CorruptMetadata(format!(
                "missing reachable inode {ino} during workspace snapshot"
            ))
        })?;
        if !live.insert(ino) {
            if inode.kind == 1 {
                return Err(WorkspaceError::CorruptMetadata(
                    "directory cycle or hard link".into(),
                ));
            }
            continue;
        }
        if inode.kind != 1 && (ino == 1 || directories.contains_key(&ino)) {
            return Err(WorkspaceError::CorruptMetadata(
                "invalid snapshot directory".into(),
            ));
        }
        for (name, entry) in directories.remove(&ino).unwrap_or_default() {
            todo.push(entry.ino);
            result.dentries.push(DentryDelta::put(
                layer_id,
                ino,
                name,
                entry.ino,
                entry.entry_type,
                0,
            ));
        }
    }
    for (ino, mut inode) in inodes {
        if live.contains(&ino) {
            inode.layer_id = layer_id;
            result.inodes.push(inode);
        }
    }
    for ((ino, name), rows) in group(input.xattrs, |r| (r.ino, r.name.clone())) {
        if live.contains(&ino)
            && let Some(value) = resolve_xattr(chain, &rows, ino, &name)?
        {
            result.xattrs.push(XattrDelta {
                layer_id,
                ino,
                name,
                op: ValueOp::Put,
                value: Some(value.value),
                sequence: 0,
            });
        }
    }
    for ((ino, acl_type, acl_id), rows) in group(input.acls, |r| (r.ino, r.acl_type, r.acl_id)) {
        if live.contains(&ino)
            && let Some(value) = resolve_acl(chain, &rows, ino, acl_type, acl_id)?
        {
            result.acls.push(AclDelta {
                layer_id,
                ino,
                acl_type,
                acl_id,
                op: ValueOp::Put,
                value: Some(value.value),
                sequence: 0,
            });
        }
    }
    for ((ino, chunk), rows) in group(input.extents, |r| (r.ino, r.chunk_index)) {
        if !live.contains(&ino) {
            continue;
        }
        let end = rows.iter().try_fold(0u64, |end, row| {
            row.logical_offset
                .checked_add(row.length)
                .map(|n| n.max(end))
                .ok_or_else(|| WorkspaceError::CorruptMetadata("snapshot extent overflow".into()))
        })?;
        // Resolve holes before dropping them. With no parent, absence is zero.
        for extent in resolve_extents(chain, &rows, ino, chunk, 0..end)? {
            if let ExtentKind::Data {
                slice_id,
                slice_offset,
            } = extent.kind
            {
                result.extents.push(DataExtentDelta::data(
                    layer_id,
                    ino,
                    chunk,
                    extent.logical_offset,
                    extent.length,
                    slice_id,
                    slice_offset,
                    0,
                ));
            }
        }
    }
    let sequences = result
        .dentries
        .iter_mut()
        .map(|r| &mut r.sequence)
        .chain(result.inodes.iter_mut().map(|r| &mut r.sequence))
        .chain(result.xattrs.iter_mut().map(|r| &mut r.sequence))
        .chain(result.acls.iter_mut().map(|r| &mut r.sequence))
        .chain(result.extents.iter_mut().map(|r| &mut r.sequence));
    for (seq, sequence) in sequences.zip(1..) {
        *seq = sequence;
    }
    Ok(result)
}
