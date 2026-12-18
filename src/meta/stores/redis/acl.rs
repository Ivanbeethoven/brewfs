//! Redis atomic access/mode snapshots and ACL changes.
use super::*;
use crate::meta::{layer::InodePermissions, posix_acl::PosixAcl};

pub(super) const ACCESS: &str = "system.posix_acl_access";
pub(super) const DEFAULT: &str = "system.posix_acl_default";

fn errno(n: i32) -> MetaError {
    MetaError::Io(std::io::Error::from_raw_os_error(n))
}

pub(super) fn decode(bytes: &[u8]) -> Result<PosixAcl, MetaError> {
    PosixAcl::decode(bytes).map_err(|e| MetaError::Internal(e.into()))
}

type Snapshot = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

impl RedisMetaStore {
    pub(super) async fn acl_snapshot(
        &self,
        ino: i64,
    ) -> Result<Option<InodePermissions>, MetaError> {
        let x = self.xattr_key(ino);
        let (raw, access_acl, control_acl): Snapshot = redis::pipe()
            .atomic()
            .get(self.node_key(ino))
            .hget(&x, ACCESS)
            .hget(&x, "system.brewfs.acl")
            .query_async(&mut self.conn.clone())
            .await
            .map_err(redis_err)?;
        let Some(bytes) = raw else { return Ok(None) };
        let node: StoredNode =
            serde_json::from_slice(&bytes).map_err(|e| MetaError::Internal(e.to_string()))?;
        Ok(Some(InodePermissions {
            attr: node.as_file_attr(),
            access_acl,
            control_acl,
        }))
    }

    /// Compare both fields. Mode alone cannot distinguish two named ACLs
    /// with the same mask; timestamps can also coincide.
    pub(super) async fn cas_acl(
        &self,
        ino: i64,
        raw: &[u8],
        node: &StoredNode,
        name: &str,
        old: Option<&[u8]>,
        next: Option<&[u8]>,
    ) -> Result<bool, MetaError> {
        let data = serde_json::to_vec(node).map_err(|e| MetaError::Internal(e.to_string()))?;
        redis::Script::new(
            r#"
            if redis.call('GET',KEYS[1]) ~= ARGV[1] then return 0 end
            local prev=redis.call('HGET',KEYS[2],ARGV[3])
            if ARGV[4]=='1' then
                if prev ~= ARGV[5] then return 0 end
            elseif prev then return 0 end
            if ARGV[6]=='1' then redis.call('HSET',KEYS[2],ARGV[3],ARGV[7])
            else redis.call('HDEL',KEYS[2],ARGV[3]) end
            redis.call('SET',KEYS[1],ARGV[2])
            return 1
        "#,
        )
        .key(self.node_key(ino))
        .key(self.xattr_key(ino))
        .arg(raw)
        .arg(data)
        .arg(name)
        .arg(u8::from(old.is_some()))
        .arg(old.unwrap_or_default())
        .arg(u8::from(next.is_some()))
        .arg(next.unwrap_or_default())
        .invoke_async(&mut self.conn.clone())
        .await
        .map_err(redis_err)
    }

    pub(super) async fn update_acl(
        &self,
        ino: i64,
        name: &str,
        value: Option<&[u8]>,
        flags: u32,
        uid: u32,
        groups: &[u32],
    ) -> Result<(), MetaError> {
        if !matches!(name, ACCESS | DEFAULT) || flags > 2 {
            return Err(errno(libc::EINVAL));
        }
        let acl = match value {
            None | Some([]) | Some([2, 0, 0, 0]) => None,
            Some(bytes) => Some(PosixAcl::decode(bytes).map_err(|_| errno(libc::EINVAL))?),
        };
        for _ in 0..32 {
            let (raw, old): (Option<Vec<u8>>, Option<Vec<u8>>) = redis::pipe()
                .atomic()
                .get(self.node_key(ino))
                .hget(self.xattr_key(ino), name)
                .query_async(&mut self.conn.clone())
                .await
                .map_err(redis_err)?;
            let raw = raw.ok_or(MetaError::NotFound(ino))?;
            let mut node: StoredNode =
                serde_json::from_slice(&raw).map_err(|e| MetaError::Internal(e.to_string()))?;
            if node.kind == NodeKind::Symlink {
                return Err(MetaError::NotSupported("symlink ACL".into()));
            }
            if uid != 0 && node.attr.uid != uid {
                return Err(errno(libc::EPERM));
            }
            if flags == 1 && old.is_some() {
                return Err(errno(libc::EEXIST));
            }
            if flags == 2 && old.is_none() {
                #[cfg(unix)]
                return Err(errno(libc::ENODATA));
                #[cfg(not(unix))]
                return Err(MetaError::NotFound(ino));
            }
            if name == DEFAULT && acl.is_some() && node.kind != NodeKind::Dir {
                return Err(errno(libc::EACCES));
            }
            let mut next = acl.as_ref().map(PosixAcl::encode);
            if name == ACCESS
                && let Some(acl) = &acl
            {
                node.attr.mode = (node.attr.mode & !0o777) | acl.mode_bits();
                if uid != 0 && !groups.contains(&node.attr.gid) {
                    node.attr.mode &= !0o2000;
                }
                if !acl.is_extended() {
                    next = None;
                }
            }
            node.attr.ctime = current_time();
            if self
                .cas_acl(ino, &raw, &node, name, old.as_deref(), next.as_deref())
                .await?
            {
                self.invalidate_nodes(&[ino]).await;
                return Ok(());
            }
        }
        Err(MetaError::MaxRetriesExceeded)
    }
}
