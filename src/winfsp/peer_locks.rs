//! Resolve only inodes which this client actually tried to write. The
//! observer is advisory. It must never take, renew or release a flock.
use super::control::protocol::{LockState, LockView};
use crate::meta::{MetaStore, client::MetaClient};
use redis::AsyncCommands;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::time::timeout;

const MAX_WATCHES: usize = 64;
const MAX_AGE: Duration = Duration::from_secs(86400);
const RECENT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct PeerQuery {
    client: redis::Client,
    connection: Arc<tokio::sync::Mutex<Option<redis::aio::MultiplexedConnection>>>,
    meta: Arc<MetaClient<dyn MetaStore>>,
    label: Option<String>,
}

// MountRuntimeInfo is Debug. Never print a Redis connection string.
impl std::fmt::Debug for PeerQuery {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("PeerQuery")
    }
}

fn display_name(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

impl PeerQuery {
    pub(super) fn new(url: &str, meta: Arc<MetaClient<dyn MetaStore>>) -> Option<Self> {
        Some(Self {
            client: redis::Client::open(url).ok()?,
            connection: Default::default(),
            meta,
            label: std::env::var("BREWFS_WINFSP_LOCK_LABEL")
                .ok()
                .map(|s| display_name(&s))
                .filter(|s| !s.is_empty()),
        })
    }

    /// A label is opt-in. Do not publish Windows login names or file paths.
    pub(super) async fn advertise(&self) {
        let Some(label) = &self.label else { return };
        loop {
            if let Some(sid) = self.meta.session_id().await {
                let _ = timeout(Duration::from_secs(3), async {
                    let mut conn = self.client.get_multiplexed_async_connection().await?;
                    conn.set_ex::<_, _, ()>(format!("winfsp:label:{sid}"), label, 600)
                        .await
                })
                .await;
                tokio::time::sleep(Duration::from_secs(240)).await;
            } else {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }

    // One batched lookup per refresh, no key scans. Confirm our own session
    // first so a different or freshly reset DB cannot signal a release.
    async fn inspect(&self, inodes: &[i64]) -> Option<Vec<Option<String>>> {
        let sid = self.meta.session_id().await?;
        // Only the observer uses this connection. Dropping a failed or
        // timed-out probe discards it so the next snapshot can reconnect.
        let mut slot = self.connection.lock().await;
        let mut conn = match slot.take() {
            Some(connection) => connection,
            None => self.client.get_multiplexed_async_connection().await.ok()?,
        };
        let _: f64 = conn.zscore("allsessions", sid.to_string()).await.ok()?;
        let mut pipe = redis::pipe();
        for ino in inodes {
            pipe.cmd("HKEYS").arg(format!("flock:{ino}"));
        }
        let keys: Vec<Vec<String>> = pipe.query_async(&mut conn).await.ok()?;
        if keys.len() != inodes.len() {
            return None;
        }
        let mut result = Vec::with_capacity(keys.len());
        let mut owners = Vec::new();
        let mut labels = redis::pipe();
        for fields in keys {
            // A read flock also blocks an exclusive write. Never infer
            // release from missing display metadata or an unknown owner.
            if fields.is_empty() {
                result.push(None);
                continue;
            }
            if let [field] = fields.as_slice()
                && let Some((id, _)) = field.split_once(':')
                && let Ok(id) = uuid::Uuid::parse_str(id)
            {
                owners.push(result.len());
                labels.cmd("HGET").arg("sessioninfos").arg(id.to_string());
                labels.cmd("GET").arg(format!("winfsp:label:{id}"));
            }
            result.push(Some(String::new()));
        }
        if !owners.is_empty()
            && let Ok(data) = labels.query_async::<Vec<Option<String>>>(&mut conn).await
        {
            for (index, pair) in owners
                .into_iter()
                .zip(data.chunks(2).filter(|pair| pair.len() == 2))
            {
                let info = pair[0]
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
                let host = info
                    .as_ref()
                    .and_then(|v| v["host_name"].as_str())
                    .map(display_name)
                    .unwrap_or_default();
                let pid = info.as_ref().and_then(|v| v["process_id"].as_u64());
                let label = pair[1].as_deref().map(display_name).unwrap_or_default();
                let mut parts = vec![label, host];
                if let Some(pid) = pid {
                    parts.push(format!("PID {pid}"));
                }
                parts.retain(|s| !s.is_empty());
                result[index] = Some(parts.join(" · "));
            }
        }
        *slot = Some(conn);
        Some(result)
    }
}

struct Record {
    view: LockView,
    changed: Instant,
    revision: u64,
}

#[derive(Default)]
pub(super) struct Conflicts {
    pub(super) wake: Arc<tokio::sync::Notify>,
    queue: Mutex<VecDeque<Record>>,
    last_probe: tokio::sync::Mutex<Option<Instant>>,
    sequence: std::sync::atomic::AtomicU64,
}

impl Conflicts {
    pub(super) fn record(&self, ino: i64, path: &str) {
        self.push(ino, path, LockState::Blocked);
    }

    pub(super) fn stale(&self, ino: i64, path: &str) {
        self.push(ino, path, LockState::VersionConflict);
    }

    fn push(&self, ino: i64, path: &str, state: LockState) {
        // Notify coalesces retries. An older conflict may be dormant after
        // a local handoff, so retries must also wake a sleeping observer.
        let mut rows = self.queue.lock().expect("lock history");
        self.wake.notify_one();
        let revision = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if let Some(index) = rows.iter().position(|row| row.view.ino == ino) {
            let mut old = rows.remove(index).expect("existing lock");
            if state == LockState::VersionConflict
                && old.view.state == state
                && old.view.path == path
                && old.changed.elapsed() < Duration::from_secs(3)
            {
                rows.push_front(old);
                return;
            }
            if state == LockState::Blocked
                && matches!(old.view.state, LockState::Blocked | LockState::Unknown)
            {
                old.revision = revision;
                old.changed = Instant::now();
                old.view.path = path.to_owned();
                old.view.state = LockState::Blocked;
                rows.push_front(old);
                return;
            }
        }
        rows.truncate(MAX_WATCHES - 1);
        rows.push_front(Record {
            revision,
            changed: Instant::now(),
            view: LockView {
                ino,
                path: path.to_owned(),
                state,
                owner: String::new(),
                since_ms: chrono::Utc::now().timestamp_millis(),
                event: revision,
            },
        });
    }

    fn apply(&self, pending: &[(i64, u64)], result: Option<Vec<Option<String>>>) {
        let mut rows = self.queue.lock().expect("lock history");
        for (i, (ino, revision)) in pending.iter().enumerate() {
            let Some(row) = rows
                .iter_mut()
                .find(|r| r.view.ino == *ino && r.revision == *revision)
            else {
                continue;
            };
            match result.as_ref().and_then(|v| v.get(i)) {
                None => {
                    row.view.state = LockState::Unknown;
                    row.view.owner.clear();
                }
                Some(Some(owner)) => {
                    row.view.state = LockState::Blocked;
                    row.view.owner.clone_from(owner);
                }
                Some(None) => {
                    row.view.state = LockState::Released;
                    row.changed = Instant::now();
                }
            }
        }
    }

    pub(super) async fn snapshot(&self, query: Option<&PeerQuery>) -> Vec<LockView> {
        let mut last = self.last_probe.lock().await;
        let pending: Vec<_> = {
            let mut rows = self.queue.lock().expect("lock history");
            rows.retain(|r| {
                r.changed.elapsed()
                    < if matches!(
                        r.view.state,
                        LockState::Released | LockState::VersionConflict
                    ) {
                        RECENT
                    } else {
                        MAX_AGE
                    }
            });
            rows.iter()
                // A stale document is not a live flock. A free lock must
                // never turn the Save As warning into an all-clear.
                .filter(|r| matches!(r.view.state, LockState::Blocked | LockState::Unknown))
                .map(|r| (r.view.ino, r.revision))
                .collect()
        };
        if !pending.is_empty() && last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            let ids: Vec<_> = pending.iter().map(|p| p.0).collect();
            let result = match query {
                Some(query) => timeout(Duration::from_millis(1200), query.inspect(&ids))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            self.apply(&pending, result);
            *last = Some(Instant::now());
        }
        self.queue
            .lock()
            .expect("lock history")
            .iter()
            .map(|r| r.view.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicts_require_an_explicit_release_and_ignore_racing_retries() {
        let history = Conflicts::default();
        history.record(4, "/file");
        history.record(4, "/file");
        history.apply(&[(4, 1)], Some(vec![None]));
        assert_eq!(
            history.queue.lock().unwrap()[0].view.state,
            LockState::Blocked
        );
        history.apply(&[(4, 2)], None);
        assert_eq!(
            history.queue.lock().unwrap()[0].view.state,
            LockState::Unknown
        );
        history.apply(&[(4, 2)], Some(vec![Some("editor".into())]));
        assert_eq!(history.queue.lock().unwrap()[0].view.owner, "editor");
        history.apply(&[(4, 2)], Some(vec![None]));
        assert_eq!(
            history.queue.lock().unwrap()[0].view.state,
            LockState::Released
        );
        history.record(4, "/file");
        let rows = history.queue.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].view.event, 3);
    }

    #[test]
    fn stale_save_replaces_a_pending_probe_and_coalesces_retries() {
        let history = Conflicts::default();
        history.record(7, "/example");
        history.stale(7, "/example");
        history.stale(7, "/example");
        history.apply(&[(7, 1)], Some(vec![None]));
        let rows = history.queue.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].view.event, 2);
        assert_eq!(rows[0].view.state, LockState::VersionConflict);
    }

    #[test]
    fn conflict_history_is_bounded() {
        let history = Conflicts::default();
        for i in 1..100 {
            history.record(i, "/item");
        }
        assert_eq!(history.queue.lock().unwrap().len(), MAX_WATCHES);
    }
}
