//! One Redis flock per writable inode and mount. Local handles retain their
//! normal Windows sharing rules. Read handles never acquire a writer lock.
use crate::meta::MetaStore;
use crate::meta::file_lock::FileLockType;
use crate::meta::store::MetaError;
use crate::winfsp_versions::{Document, Versions};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

// The backend adds the session ID to this owner. Keep it separate from
// ordinary per-handle lock owners.
const OWNER: i64 = 0x5746_5350;
const SHARDS: usize = 64;

pub(super) struct Permit {
    writers: Arc<Writers>,
    runtime: tokio::runtime::Handle,
    ino: i64,
    saved: Option<Document>,
}

impl Permit {
    pub(super) fn new(writers: Arc<Writers>, runtime: tokio::runtime::Handle, ino: i64) -> Self {
        Self {
            writers,
            runtime,
            ino,
            saved: None,
        }
    }

    pub(super) async fn flushed(&self, document: &Document) {
        self.writers
            .versions
            .saved(self.writers.store.as_ref(), document, self.ino)
            .await;
    }

    pub(super) fn saved(&mut self, document: Document) {
        self.saved = Some(document);
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let writers = self.writers.clone();
        let ino = self.ino;
        let saved = self.saved.take();
        let finish = async move {
            if let Some(key) = saved {
                writers
                    .versions
                    .saved(writers.store.as_ref(), &key, ino)
                    .await;
            }
            writers.release(ino).await;
        };
        // Normal WinFsp callbacks run on dispatcher threads. A deferred
        // close already runs inside Tokio and must not nest block_on.
        if tokio::runtime::Handle::try_current().is_ok() {
            self.runtime.spawn(finish);
        } else {
            self.runtime.block_on(finish);
        }
    }
}

pub(super) struct Writers {
    store: Arc<dyn MetaStore>,
    counts: [Mutex<HashMap<i64, (usize, i64)>>; SHARDS],
    pub(super) conflicts: super::peer_locks::Conflicts,
    pub(super) versions: Versions,
}

impl Writers {
    pub(super) fn new(store: Arc<dyn MetaStore>) -> Self {
        Self {
            store,
            counts: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            conflicts: Default::default(),
            versions: Versions::default(),
        }
    }

    pub(super) async fn acquire(&self, ino: i64) -> Result<(), MetaError> {
        // Serialize the last unlock with a racing new open. Do not hold
        // a global map lock over a Redis round trip.
        let mut counts = self.counts[ino as usize % SHARDS].lock().await;
        if let Some((count, _)) = counts.get_mut(&ino) {
            *count += 1;
            return Ok(());
        }
        self.store
            .set_flock(ino, OWNER, false, FileLockType::Write)
            .await?;
        counts.insert(ino, (1, chrono::Utc::now().timestamp_millis()));
        Ok(())
    }

    // Never wait behind a Redis round trip or keep a shard locked during rendering.
    pub(super) fn local(&self) -> (Vec<(i64, i64)>, bool) {
        let mut rows = Vec::new();
        let mut partial = false;
        for shard in &self.counts {
            let Ok(counts) = shard.try_lock() else {
                partial = true;
                continue;
            };
            for (&ino, &(_, since)) in counts.iter() {
                if rows.len() >= 128 {
                    return (rows, true);
                }
                rows.push((ino, since));
            }
        }
        (rows, partial)
    }

    pub(super) async fn release(&self, ino: i64) {
        let mut counts = self.counts[ino as usize % SHARDS].lock().await;
        let Some((count, _)) = counts.get_mut(&ino) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            counts.remove(&ino);
            // Removing our own session's field is idempotent. Never unlock
            // another session or treat an unavailable server as a free lock.
            if let Err(error) = self
                .store
                .set_flock(ino, OWNER, false, FileLockType::UnLock)
                .await
            {
                tracing::warn!(ino, %error, "WinFsp writer unlock failed, retrying");
                if let Err(error) = self
                    .store
                    .set_flock(ino, OWNER, false, FileLockType::UnLock)
                    .await
                {
                    tracing::warn!(ino, %error, "WinFsp writer lock may remain until session cleanup");
                }
            }
        }
    }
}
