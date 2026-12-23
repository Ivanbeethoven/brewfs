//! Last content read by an application on this mount. Metadata probes and
//! failed save attempts are not reloads. No persistent state or content copies.
use crate::meta::MetaStore;
use crate::meta::store::{FileAttr, MetaError};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const LIMIT: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    ino: i64,
    size: u64,
    // ACL, named stream and attribute edits also change ctime. They must
    // not invalidate the current version of the ordinary data stream.
    mtime: i64,
}

impl From<&FileAttr> for Stamp {
    fn from(attr: &FileAttr) -> Self {
        Self {
            ino: attr.ino,
            size: attr.size,
            mtime: attr.mtime,
        }
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub(crate) struct Document {
    pid: u32,
    path: Arc<str>,
}

impl Document {
    pub(crate) fn new(pid: u32, path: &str, insensitive: bool) -> Self {
        Self {
            pid,
            path: if insensitive {
                path.to_ascii_lowercase().into()
            } else {
                path.into()
            },
        }
    }
}

#[derive(Default)]
struct History {
    entries: HashMap<Document, (Instant, Stamp)>,
    order: VecDeque<Document>,
}

#[derive(Default)]
pub(crate) struct Versions(Mutex<History>);

impl Versions {
    // Only called for the first successful data read on a handle. A late read
    // on an old handle must not roll back the version of a more recent reload.
    pub(crate) fn read(&self, key: Document, opened: Instant, attr: &FileAttr) {
        let mut history = self.0.lock().expect("document versions");
        if let Some(current) = history.entries.get_mut(&key) {
            if opened >= current.0 {
                *current = (opened, attr.into());
            }
            return;
        }
        if history.order.len() == LIMIT
            && let Some(old) = history.order.pop_front()
        {
            history.entries.remove(&old);
        }
        history.order.push_back(key.clone());
        history.entries.insert(key, (opened, attr.into()));
    }

    fn expected(&self, key: &Document) -> Option<Stamp> {
        self.0
            .lock()
            .expect("document versions")
            .entries
            .get(key)
            .map(|v| v.1)
    }

    // The caller holds the destination writer permit throughout the check
    // and the subsequent mutation. Never trust a pre-lock stat or a TTL hit.
    pub(crate) async fn matches(
        &self,
        store: &dyn MetaStore,
        key: &Document,
        ino: i64,
    ) -> Result<bool, MetaError> {
        let Some(expected) = self.expected(key) else {
            return Ok(true);
        };
        if expected.ino != ino {
            return Ok(false);
        }
        Ok(store
            .stat_uncached(ino)
            .await?
            .as_ref()
            .is_some_and(|attr| attr.nlink != 0 && Stamp::from(attr) == expected))
    }

    // Rebase only the saving process, before releasing its writer permit.
    // On an uncertain commit keep the old observation instead of authorizing
    // a subsequent overwrite. Blind writes do not incur a metadata read.
    pub(crate) async fn saved(&self, store: &dyn MetaStore, key: &Document, ino: i64) {
        if self.expected(key).is_none() {
            return;
        }
        if let Ok(Some(attr)) = store.stat_uncached(ino).await
            && attr.nlink != 0
        {
            self.read(key.clone(), Instant::now(), &attr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::store::FileType;
    use std::time::Duration;

    fn file(ino: i64) -> FileAttr {
        FileAttr {
            ino,
            size: 4,
            blocks: 1,
            kind: FileType::File,
            mode: 0o644,
            rdev: 0,
            uid: 1,
            gid: 1,
            atime: 0,
            mtime: 4,
            ctime: 4,
            nlink: 1,
        }
    }

    #[test]
    fn versions_are_per_editor_and_only_content_reads_rebase() {
        let versions = Versions::default();
        let a = Document::new(1, "/Team/Doc", true);
        let b = Document::new(2, "/team/doc", true);
        let mut attr = file(3);
        let opened = Instant::now();
        versions.read(a.clone(), opened, &attr);
        attr.atime += 1;
        attr.ctime += 1;
        assert_eq!(
            versions.expected(&Document::new(1, "/team/doc", true)),
            Some((&attr).into())
        );
        assert_eq!(
            versions.expected(&Document::new(1, "/Team/Doc", false)),
            None
        );
        assert_eq!(versions.expected(&b), None);
        attr.mtime += 1;
        versions.read(b, opened, &attr);
        assert_ne!(versions.expected(&a), Some((&attr).into()));
        versions.read(a.clone(), opened + Duration::from_secs(1), &attr);
        versions.read(a.clone(), opened, &file(9));
        assert_eq!(versions.expected(&a), Some((&attr).into()));
    }

    #[test]
    fn version_history_is_bounded_even_on_repeated_reads() {
        let versions = Versions::default();
        for pid in 1..=LIMIT as u32 + 1 {
            for _ in 0..2 {
                versions.read(Document::new(pid, "/a", false), Instant::now(), &file(1));
            }
        }
        assert_eq!(versions.expected(&Document::new(1, "/a", false)), None);
        let history = versions.0.lock().unwrap();
        assert_eq!((history.entries.len(), history.order.len()), (LIMIT, LIMIT));
    }
}
