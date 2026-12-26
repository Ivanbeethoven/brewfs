//! Per-file upload monitoring for the WinFsp mount.
//!
//! The monitor samples the writer's read-only upload snapshots every
//! `BREWFS_WINFSP_UPLOAD_SAMPLE_MS` (default 100 ms) and also consumes writer
//! eviction events so a file that finishes between two samples is still
//! recorded. It keeps a bounded history of finished files and exposes the
//! mount's status over the local control pipe.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use dashmap::DashMap;
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{interval, timeout};
use tokio_util::sync::CancellationToken;

use crate::chunk::store::BlockStore;
use crate::fs::FileSystem;
use crate::meta::MetaStore;
use crate::vfs::io::upload_events::{
    UploadCancelOutcome, UploadCancelState, UploadEventSink, WriterRemovalReason,
    WriterRemovedEvent,
};
use crate::vfs::io::{FileUploadSnapshot, UploadState};
use crate::winfsp::control::protocol::{
    BackendHealth, CancelResult, InstanceStatus, MonitorRequest, MonitorResponse, UploadPhase,
    UploadSlicesView, UploadView, UploadsPayload, UploadsSummary,
};
use crate::winfsp::control::registry::InstanceRecord;
use crate::winfsp::control::server::ControlHandler;

const SAMPLE_ENV: &str = "BREWFS_WINFSP_UPLOAD_SAMPLE_MS";
const DEFAULT_SAMPLE_MS: u64 = 100;
const MIN_SAMPLE_MS: u64 = 20;
const MAX_SAMPLE_MS: u64 = 5_000;
const SUMMARY_WINDOW: Duration = Duration::from_secs(60);
const HISTORY_CAP: usize = 512;
const HISTORY_TTL: Duration = Duration::from_secs(600);
const RECENT_FINISHED_ROWS: usize = 20;
const META_PROBE_INTERVAL: Duration = Duration::from_secs(5);
const META_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const BACKEND_STALE: Duration = Duration::from_secs(3);
const CACHE_SCAN_INTERVAL: Duration = Duration::from_secs(10);
const MAX_CACHE_SCAN_ENTRIES: usize = 200_000;

fn unix_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn sample_interval() -> Duration {
    let ms = std::env::var(SAMPLE_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_SAMPLE_MS)
        .clamp(MIN_SAMPLE_MS, MAX_SAMPLE_MS);
    Duration::from_millis(ms)
}

/// Best-effort mapping from inode to the VFS path currently referring to it.
/// Maintained by the WinFsp adapter on open/create/rename; pruned by the
/// monitor once a writer has been evicted.
#[derive(Default)]
pub(crate) struct PathRegistry {
    paths: DashMap<i64, String>,
}

impl PathRegistry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn insert(&self, ino: i64, path: impl Into<String>) {
        self.paths.insert(ino, path.into());
    }

    pub(crate) fn get(&self, ino: i64) -> Option<String> {
        self.paths.get(&ino).map(|entry| entry.value().clone())
    }

    pub(crate) fn remove(&self, ino: i64) {
        self.paths.remove(&ino);
    }

    pub(crate) fn len(&self) -> usize {
        self.paths.len()
    }

    /// Update paths after a rename (`old_path` -> `new_path`), including
    /// tracked files below a renamed directory.
    pub(crate) fn rename_prefix(&self, old_path: &str, new_path: &str) {
        if old_path == new_path {
            return;
        }
        let old_prefix = format!("{old_path}/");
        let new_prefix = format!("{new_path}/");
        let updates: Vec<(i64, String)> = self
            .paths
            .iter()
            .filter_map(|entry| {
                let path = entry.value();
                if path == old_path {
                    Some((*entry.key(), new_path.to_string()))
                } else {
                    path.strip_prefix(&old_prefix)
                        .map(|rest| (*entry.key(), format!("{new_prefix}{rest}")))
                }
            })
            .collect();
        for (ino, path) in updates {
            self.paths.insert(ino, path);
        }
    }
}

/// Read-only view of the upload stack used by [`UploadMonitor`].
#[async_trait]
pub(crate) trait UploadSource: Send + Sync + 'static {
    async fn snapshots(&self) -> Vec<FileUploadSnapshot>;
    async fn probe_meta(&self) -> Result<(), String>;
    async fn trash(&self, ino: Option<i64>) -> MonitorResponse;

    /// Cancel the upload for `ino`. The WinFsp build implements the full
    /// epoch/token/discard/unlink sequence (see `FileSystem::cancel_upload`).
    async fn cancel_upload(
        &self,
        _ino: i64,
        _path: Option<&str>,
    ) -> anyhow::Result<UploadCancelOutcome> {
        anyhow::bail!("upload cancellation is not available in this build")
    }
}

/// Upload source backed by a mounted [`FileSystem`].
pub(crate) struct FsUploadSource<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    fs: Arc<FileSystem<S, dyn MetaStore>>,
    permissions: u32,
}

impl<S> FsUploadSource<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    pub(crate) fn new(fs: Arc<FileSystem<S, dyn MetaStore>>, permissions: u32) -> Self {
        Self { fs, permissions }
    }
}

#[async_trait]
impl<S> UploadSource for FsUploadSource<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    async fn snapshots(&self) -> Vec<FileUploadSnapshot> {
        self.fs.upload_snapshots().await
    }

    async fn probe_meta(&self) -> Result<(), String> {
        match timeout(META_PROBE_TIMEOUT, self.fs.stat_fs()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err(format!(
                "metadata probe timed out after {META_PROBE_TIMEOUT:?}"
            )),
        }
    }

    async fn trash(&self, ino: Option<i64>) -> MonitorResponse {
        use crate::control::protocol::ControlResponse;
        if self.permissions & super::permission::TRASH == 0 {
            return MonitorResponse::error(
                "permission_denied",
                "trash management requires the trash capability",
            );
        }
        let meta = self.fs.meta_layer();
        let result = match ino {
            None => meta.list_trash_for_control().await,
            Some(ino) => meta.restore_trash_for_control(&ino.to_string()).await,
        };
        match result {
            ControlResponse::Trash { entries } => MonitorResponse::Trash { entries },
            ControlResponse::TrashRestored { entry_id } => {
                MonitorResponse::TrashRestored { entry_id }
            }
            ControlResponse::Error { code, message } => MonitorResponse::error(code, message),
            _ => MonitorResponse::error("unexpected_response", "invalid trash response"),
        }
    }
    async fn cancel_upload(
        &self,
        ino: i64,
        path: Option<&str>,
    ) -> anyhow::Result<UploadCancelOutcome> {
        anyhow::ensure!(
            self.permissions & super::permission::DELETE != 0,
            "upload cancellation requires delete permission"
        );
        self.fs.cancel_upload(ino as u64, path).await
    }
}

/// Static information about one mounted instance.
#[derive(Debug, Clone)]
pub(crate) struct InstanceInfo {
    pub pid: u32,
    pub version: String,
    pub mount_point: String,
    pub pipe_name: String,
    pub started_at: SystemTime,
    pub started_at_ms: i64,
    pub cache_root: Option<String>,
    pub data_backend: String,
    pub meta_backend: String,
}

impl InstanceInfo {
    pub(crate) fn new(
        pid: u32,
        version: impl Into<String>,
        mount_point: impl Into<String>,
        pipe_name: impl Into<String>,
        cache_root: Option<String>,
        data_backend: impl Into<String>,
        meta_backend: impl Into<String>,
    ) -> Self {
        let started_at = SystemTime::now();
        Self {
            pid,
            version: version.into(),
            mount_point: mount_point.into(),
            pipe_name: pipe_name.into(),
            started_at,
            started_at_ms: unix_ms(started_at),
            cache_root,
            data_backend: data_backend.into(),
            meta_backend: meta_backend.into(),
        }
    }

    pub(crate) fn record(&self) -> InstanceRecord {
        InstanceRecord::new(
            self.pid,
            self.version.clone(),
            self.mount_point.clone(),
            self.pipe_name.clone(),
            self.started_at_ms,
            self.cache_root.clone(),
            self.data_backend.clone(),
            self.meta_backend.clone(),
        )
    }
}

#[derive(Default)]
struct TerminalCounters {
    completed_total: u64,
    last_completed_at_ms: Option<i64>,
    last_upload_done_at_ms: Option<i64>,
    last_terminal: Option<(UploadPhase, i64)>,
}

struct TrackedFile {
    ino: i64,
    path: Option<String>,
    snapshot: FileUploadSnapshot,
    state: UploadPhase,
    /// Explicit override used while a cancellation is being processed.
    state_override: Option<UploadPhase>,
    first_seen_ms: i64,
    started_at_ms: i64,
    updated_at_ms: i64,
    upload_done_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
    total_bytes: u64,
    confirmed_bytes: u64,
    rate_bytes_per_sec: f64,
    last_sample_instant: Instant,
    terminal_recorded: bool,
    last_error: Option<String>,
}

fn phase_from_snapshot(state: UploadState) -> UploadPhase {
    match state {
        UploadState::Writing => UploadPhase::Writing,
        UploadState::Uploading => UploadPhase::Uploading,
        UploadState::Committing => UploadPhase::Committing,
        UploadState::Done => UploadPhase::Done,
        UploadState::Failed => UploadPhase::Failed,
        UploadState::Cancelling => UploadPhase::Cancelling,
        UploadState::Cancelled => UploadPhase::Cancelled,
    }
}

fn compute_total(snapshot: &FileUploadSnapshot) -> u64 {
    snapshot.logical_size.max(
        snapshot
            .committed_size
            .saturating_add(snapshot.uncommitted_written_bytes),
    )
}

fn compute_confirmed(snapshot: &FileUploadSnapshot, total: u64) -> u64 {
    let from_committed = snapshot
        .committed_size
        .saturating_sub(snapshot.committed_pending_bytes);
    from_committed
        .saturating_add(snapshot.uncommitted_uploaded_bytes)
        .min(total)
}

impl TrackedFile {
    fn new(
        ino: i64,
        snapshot: FileUploadSnapshot,
        path: Option<String>,
        now_ms: i64,
        now: Instant,
    ) -> Self {
        let last_error = snapshot.last_error.clone();
        Self {
            ino,
            path,
            snapshot: FileUploadSnapshot { ino, ..snapshot },
            state: UploadPhase::Writing,
            state_override: None,
            first_seen_ms: now_ms,
            started_at_ms: 0,
            updated_at_ms: now_ms,
            upload_done_at_ms: None,
            completed_at_ms: None,
            finished_at_ms: None,
            total_bytes: 0,
            confirmed_bytes: 0,
            rate_bytes_per_sec: 0.0,
            last_sample_instant: now,
            terminal_recorded: false,
            last_error,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &mut self,
        snapshot: FileUploadSnapshot,
        path: Option<String>,
        now_ms: i64,
        now: Instant,
        counters: &mut TerminalCounters,
        state_override: Option<UploadPhase>,
    ) {
        if let Some(path) = path {
            self.path = Some(path);
        }
        let snapshot_phase = phase_from_snapshot(snapshot.state);
        let effective_override = state_override.or(self.state_override);
        let state = effective_override.unwrap_or(snapshot_phase);

        let total = compute_total(&snapshot);
        let confirmed = compute_confirmed(&snapshot, total);

        let elapsed = now.saturating_duration_since(self.last_sample_instant);
        let dt = elapsed.as_secs_f64();
        if dt > 0.0005 && self.first_seen_ms != now_ms {
            let delta = confirmed.saturating_sub(self.confirmed_bytes) as f64;
            let instant_rate = delta / dt;
            self.rate_bytes_per_sec = if self.rate_bytes_per_sec <= 0.0 {
                instant_rate
            } else {
                self.rate_bytes_per_sec * 0.7 + instant_rate * 0.3
            };
        }
        self.last_sample_instant = now;
        self.confirmed_bytes = confirmed;
        self.total_bytes = total;
        self.state = state;
        self.updated_at_ms = now_ms.max(snapshot.updated_at_ms);

        if self.started_at_ms == 0 {
            self.started_at_ms = if snapshot.started_at_ms > 0 {
                snapshot.started_at_ms
            } else {
                self.first_seen_ms
            };
        }

        let upload_settled = snapshot.pending_upload_bytes == 0
            && snapshot.inflight_bytes == 0
            && matches!(state, UploadPhase::Committing | UploadPhase::Done);
        if upload_settled {
            if self.upload_done_at_ms.is_none() {
                self.upload_done_at_ms = Some(now_ms);
                counters.last_upload_done_at_ms = Some(now_ms);
            }
        } else if matches!(state, UploadPhase::Writing | UploadPhase::Uploading) {
            self.upload_done_at_ms = None;
        }

        match state {
            UploadPhase::Done => {
                if self.completed_at_ms.is_none() {
                    self.completed_at_ms = Some(now_ms);
                }
                if self.finished_at_ms.is_none() {
                    self.finished_at_ms = Some(now_ms);
                }
                if !self.terminal_recorded {
                    self.terminal_recorded = true;
                    counters.completed_total = counters.completed_total.saturating_add(1);
                    counters.last_completed_at_ms = Some(now_ms);
                    counters.last_terminal = Some((UploadPhase::Done, now_ms));
                }
            }
            UploadPhase::Failed | UploadPhase::Cancelled => {
                if self.finished_at_ms.is_none() {
                    self.finished_at_ms = Some(now_ms);
                }
                if !self.terminal_recorded {
                    self.terminal_recorded = true;
                    counters.last_terminal = Some((state, now_ms));
                }
            }
            _ => {
                self.completed_at_ms = None;
                self.finished_at_ms = None;
                self.terminal_recorded = false;
            }
        }

        self.last_error = snapshot.last_error.clone();
        self.snapshot = snapshot;
    }

    fn to_view(&self) -> UploadView {
        let snapshot = &self.snapshot;
        let progress = if self.total_bytes == 0 {
            if self.state == UploadPhase::Done {
                1.0
            } else {
                0.0
            }
        } else {
            (self.confirmed_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        };
        let eta_ms = if self.state.is_pending() && self.rate_bytes_per_sec > 1024.0 {
            let remaining = self.total_bytes.saturating_sub(self.confirmed_bytes);
            if remaining == 0 {
                Some(0)
            } else {
                Some((remaining as f64 / self.rate_bytes_per_sec * 1000.0).round() as u64)
            }
        } else {
            None
        };
        let name = self
            .path
            .as_deref()
            .and_then(|path| path.rsplit(['/', '\\']).next())
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        UploadView {
            ino: self.ino,
            path: self.path.clone(),
            name,
            state: self.state,
            logical_size: snapshot.logical_size,
            committed_size: snapshot.committed_size,
            total_bytes: self.total_bytes,
            confirmed_bytes: self.confirmed_bytes,
            uploaded_bytes: snapshot.uploaded_bytes,
            pending_upload_bytes: snapshot.pending_upload_bytes,
            inflight_bytes: snapshot.inflight_bytes,
            staged_bytes: snapshot.staged_bytes,
            written_bytes: snapshot.written_bytes,
            progress,
            rate_bytes_per_sec: self.rate_bytes_per_sec,
            eta_ms,
            chunks: snapshot.chunks,
            slices: UploadSlicesView {
                writable: snapshot.slices.writable,
                readonly: snapshot.slices.readonly,
                uploaded: snapshot.slices.uploaded,
                failed: snapshot.slices.failed,
                committed: snapshot.slices.committed,
            },
            metadata_committed: snapshot.metadata_committed,
            active_handles: snapshot.active_handles,
            last_error: self.last_error.clone(),
            started_at_ms: self.started_at_ms,
            updated_at_ms: self.updated_at_ms,
            upload_done_at_ms: self.upload_done_at_ms,
            completed_at_ms: self.completed_at_ms,
            finished_at_ms: self.finished_at_ms,
        }
    }
}

struct MonitorState {
    active: BTreeMap<i64, TrackedFile>,
    history: VecDeque<TrackedFile>,
    counters: TerminalCounters,
    backend: BackendHealth,
    cache_bytes: Option<u64>,
    last_sample_ms: i64,
}

impl MonitorState {
    fn new() -> Self {
        Self {
            active: BTreeMap::new(),
            history: VecDeque::new(),
            counters: TerminalCounters::default(),
            backend: BackendHealth::default(),
            cache_bytes: None,
            last_sample_ms: 0,
        }
    }
}

fn prune_history(history: &mut VecDeque<TrackedFile>, now_ms: i64) {
    let ttl_ms = HISTORY_TTL.as_millis() as i64;
    while history.len() > HISTORY_CAP {
        history.pop_back();
    }
    while let Some(back) = history.back() {
        match back.finished_at_ms {
            Some(finished) if now_ms.saturating_sub(finished) > ttl_ms => {
                history.pop_back();
            }
            _ => break,
        }
    }
}

fn push_history(history: &mut VecDeque<TrackedFile>, tracked: TrackedFile, now_ms: i64) {
    if let Some(position) = history.iter().position(|entry| entry.ino == tracked.ino) {
        history.remove(position);
    }
    history.push_front(tracked);
    prune_history(history, now_ms);
}

struct MonitorEventSink {
    tx: mpsc::UnboundedSender<WriterRemovedEvent>,
}

impl UploadEventSink for MonitorEventSink {
    fn on_writer_removed(&self, event: WriterRemovedEvent) {
        let _ = self.tx.send(event);
    }
}

/// Upload monitor for one mount; also the control-plane request handler.
pub(crate) struct UploadMonitor {
    writers: Option<Arc<super::writers::Writers>>,
    peer: Option<super::peer_locks::PeerQuery>,
    source: Arc<dyn UploadSource>,
    paths: Arc<PathRegistry>,
    info: InstanceInfo,
    state: RwLock<MonitorState>,
    backend_probe_lock: Mutex<()>,
    shutdown: CancellationToken,
    removed_tx: mpsc::UnboundedSender<WriterRemovedEvent>,
    removed_rx: Mutex<Option<mpsc::UnboundedReceiver<WriterRemovedEvent>>>,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    started: AtomicBool,
    sample_interval: Duration,
}

impl UploadMonitor {
    pub(crate) fn new(
        source: Arc<dyn UploadSource>,
        paths: Arc<PathRegistry>,
        info: InstanceInfo,
        writers: Option<Arc<super::writers::Writers>>,
        peer: Option<super::peer_locks::PeerQuery>,
    ) -> Arc<Self> {
        let (removed_tx, removed_rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            source,
            paths,
            info,
            writers,
            peer,
            state: RwLock::new(MonitorState::new()),
            backend_probe_lock: Mutex::new(()),
            shutdown: CancellationToken::new(),
            removed_tx,
            removed_rx: Mutex::new(Some(removed_rx)),
            tasks: std::sync::Mutex::new(Vec::new()),
            started: AtomicBool::new(false),
            sample_interval: sample_interval(),
        })
    }

    /// Event sink to install on the writer so evictions reach the monitor.
    pub(crate) fn event_sink(self: &Arc<Self>) -> Arc<dyn UploadEventSink> {
        Arc::new(MonitorEventSink {
            tx: self.removed_tx.clone(),
        })
    }

    pub(super) fn tray_wake(&self) -> Arc<tokio::sync::Notify> {
        self.writers
            .as_ref()
            .map(|w| w.conflicts.wake.clone())
            .unwrap_or_default()
    }

    pub(crate) fn info(&self) -> &InstanceInfo {
        &self.info
    }

    pub(crate) fn sample_interval(&self) -> Duration {
        self.sample_interval
    }

    /// Spawn the sampling, metadata-probe and cache-scan tasks. Idempotent.
    pub(crate) fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut tasks = Vec::new();
        if let Some(peer) = self.peer.clone() {
            let shutdown = self.shutdown.clone();
            tasks.push(tokio::spawn(async move {
                tokio::select! {
                    _ = shutdown.cancelled() => {},
                    _ = peer.advertise() => {},
                }
            }));
        }

        if let Ok(mut guard) = self.removed_rx.try_lock() {
            let rx = guard.take();
            if let Some(rx) = rx {
                let monitor = Arc::clone(self);
                let shutdown = self.shutdown.clone();
                let sample_interval = self.sample_interval;
                tasks.push(tokio::spawn(async move {
                    monitor.sampler_loop(rx, shutdown, sample_interval).await;
                }));
            }
        }

        {
            let monitor = Arc::clone(self);
            let shutdown = self.shutdown.clone();
            tasks.push(tokio::spawn(async move {
                let mut ticker = interval(META_PROBE_INTERVAL);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = ticker.tick() => {
                            monitor.refresh_backend().await;
                        }
                    }
                }
            }));
        }

        if let Some(cache_root) = self.info.cache_root.clone() {
            let monitor = Arc::clone(self);
            let shutdown = self.shutdown.clone();
            let cache_root = PathBuf::from(cache_root);
            tasks.push(tokio::spawn(async move {
                let mut ticker = interval(CACHE_SCAN_INTERVAL);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = ticker.tick() => {
                            let root = cache_root.clone();
                            let bytes = tokio::task::spawn_blocking(move || cache_usage(&root))
                                .await
                                .ok()
                                .flatten();
                            if let Some(bytes) = bytes {
                                monitor.state.write().await.cache_bytes = Some(bytes);
                            }
                        }
                    }
                }
            }));
        }

        if let Ok(mut guard) = self.tasks.lock() {
            guard.extend(tasks);
        }
    }

    /// Cancel background tasks and wait for the sampler to stop.
    pub(crate) async fn shutdown(&self) {
        self.shutdown.cancel();
        let handles: Vec<JoinHandle<()>> = match self.tasks.lock() {
            Ok(mut guard) => guard.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        for handle in handles {
            handle.abort();
        }
    }

    async fn sampler_loop(
        self: Arc<Self>,
        mut rx: mpsc::UnboundedReceiver<WriterRemovedEvent>,
        shutdown: CancellationToken,
        sample_interval: Duration,
    ) {
        let mut ticker = interval(sample_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(event) = rx.recv() => {
                    self.apply_removal(event).await;
                }
                _ = ticker.tick() => {
                    self.sample_once().await;
                }
            }
        }
    }

    async fn sample_once(&self) {
        let snapshots = self.source.snapshots().await;
        let now = SystemTime::now();
        let now_ms = unix_ms(now);
        let now_instant = Instant::now();

        let mut state = self.state.write().await;
        {
            let MonitorState {
                active,
                history,
                counters,
                ..
            } = &mut *state;
            let mut seen = std::collections::HashSet::with_capacity(snapshots.len());
            for snapshot in snapshots {
                let ino = snapshot.ino;
                seen.insert(ino);
                let path = self.paths.get(ino);
                match active.get_mut(&ino) {
                    Some(tracked) => {
                        tracked.apply(snapshot, path, now_ms, now_instant, counters, None);
                    }
                    None => {
                        if let Some(position) = history.iter().position(|entry| entry.ino == ino) {
                            history.remove(position);
                        }
                        let mut tracked = TrackedFile::new(
                            ino,
                            snapshot.clone(),
                            path.clone(),
                            now_ms,
                            now_instant,
                        );
                        tracked.apply(snapshot, path, now_ms, now_instant, counters, None);
                        active.insert(ino, tracked);
                    }
                }
            }

            let disappeared: Vec<i64> = active
                .keys()
                .copied()
                .filter(|ino| !seen.contains(ino))
                .collect();
            let mut moved = Vec::new();
            for ino in disappeared {
                if let Some(mut tracked) = active.remove(&ino) {
                    if !tracked.state.is_terminal() {
                        tracked.state = UploadPhase::Cancelled;
                        tracked.finished_at_ms = Some(now_ms);
                        if !tracked.terminal_recorded {
                            tracked.terminal_recorded = true;
                            counters.last_terminal = Some((UploadPhase::Cancelled, now_ms));
                        }
                    }
                    self.paths.remove(ino);
                    moved.push(tracked);
                }
            }
            for tracked in moved {
                push_history(history, tracked, now_ms);
            }
            prune_history(history, now_ms);
        }
        state.last_sample_ms = now_ms;
    }

    async fn apply_removal(&self, event: WriterRemovedEvent) {
        let now = SystemTime::now();
        let now_ms = unix_ms(now);
        let now_instant = Instant::now();
        let path = self.paths.get(event.ino);
        let ino = event.ino;

        let mut state = self.state.write().await;
        {
            let MonitorState {
                active,
                history,
                counters,
                ..
            } = &mut *state;
            let existing = active.remove(&ino).or_else(|| {
                history
                    .iter()
                    .position(|entry| entry.ino == ino)
                    .map(|position| history.remove(position).expect("position in history"))
            });
            let override_state = match event.reason {
                WriterRemovalReason::Discarded => {
                    let snapshot_phase = phase_from_snapshot(event.snapshot.state);
                    if snapshot_phase == UploadPhase::Done {
                        None
                    } else {
                        Some(UploadPhase::Cancelled)
                    }
                }
                WriterRemovalReason::CleanupEvicted => None,
            };
            let mut tracked = existing.unwrap_or_else(|| {
                TrackedFile::new(
                    ino,
                    event.snapshot.clone(),
                    path.clone(),
                    now_ms,
                    now_instant,
                )
            });
            tracked.apply(
                event.snapshot,
                path,
                now_ms,
                now_instant,
                counters,
                override_state,
            );
            if !tracked.state.is_terminal() {
                tracked.state = UploadPhase::Cancelled;
                tracked.finished_at_ms = Some(now_ms);
                if !tracked.terminal_recorded {
                    tracked.terminal_recorded = true;
                    counters.last_terminal = Some((UploadPhase::Cancelled, now_ms));
                }
            }
            self.paths.remove(ino);
            push_history(history, tracked, now_ms);
        }
    }

    async fn refresh_backend(&self) {
        let _probe_guard = self.backend_probe_lock.lock().await;
        let started = Instant::now();
        let result = self.source.probe_meta().await;
        let latency_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let now_ms = unix_ms(SystemTime::now());
        let health = match result {
            Ok(()) => BackendHealth {
                meta_ok: true,
                meta_latency_ms: Some(latency_ms),
                meta_error: None,
                checked_at_ms: now_ms,
            },
            Err(error) => BackendHealth {
                meta_ok: false,
                meta_latency_ms: Some(latency_ms),
                meta_error: Some(error),
                checked_at_ms: now_ms,
            },
        };
        self.state.write().await.backend = health;
    }

    async fn refresh_backend_if_stale(&self) {
        let now_ms = unix_ms(SystemTime::now());
        let checked = self.state.read().await.backend.checked_at_ms;
        if checked == 0 || now_ms.saturating_sub(checked) > BACKEND_STALE.as_millis() as i64 {
            self.refresh_backend().await;
        }
    }

    fn build_summary(state: &MonitorState, now_ms: i64) -> UploadsSummary {
        let window_ms = SUMMARY_WINDOW.as_millis() as i64;
        let cutoff = now_ms.saturating_sub(window_ms);
        let mut summary = UploadsSummary {
            window_ms: SUMMARY_WINDOW.as_millis() as u64,
            active: state.active.len() as u32,
            pending: 0,
            writing: 0,
            uploading: 0,
            committing: 0,
            failed: 0,
            cancelled: 0,
            completed_total: state.counters.completed_total,
            finished_recent: 0,
            total_bytes: 0,
            confirmed_bytes: 0,
            pending_upload_bytes: 0,
            inflight_bytes: 0,
            staged_bytes: 0,
            progress: 0.0,
            last_upload_done_at_ms: state.counters.last_upload_done_at_ms,
            last_completed_at_ms: state.counters.last_completed_at_ms,
            all_done_at_ms: None,
            last_error: None,
        };
        let mut last_error: Option<(i64, String)> = None;

        for tracked in state.active.values() {
            if tracked.state.is_pending() {
                summary.pending = summary.pending.saturating_add(1);
            }
            match tracked.state {
                UploadPhase::Writing => summary.writing = summary.writing.saturating_add(1),
                UploadPhase::Uploading => summary.uploading = summary.uploading.saturating_add(1),
                UploadPhase::Committing => {
                    summary.committing = summary.committing.saturating_add(1)
                }
                UploadPhase::Failed => summary.failed = summary.failed.saturating_add(1),
                UploadPhase::Cancelled => summary.cancelled = summary.cancelled.saturating_add(1),
                _ => {}
            }
            if tracked.finished_at_ms.is_some_and(|at| at >= cutoff) {
                summary.finished_recent = summary.finished_recent.saturating_add(1);
            }
            summary.total_bytes = summary.total_bytes.saturating_add(tracked.total_bytes);
            summary.confirmed_bytes = summary
                .confirmed_bytes
                .saturating_add(tracked.confirmed_bytes);
            summary.pending_upload_bytes = summary
                .pending_upload_bytes
                .saturating_add(tracked.snapshot.pending_upload_bytes);
            summary.inflight_bytes = summary
                .inflight_bytes
                .saturating_add(tracked.snapshot.inflight_bytes);
            summary.staged_bytes = summary
                .staged_bytes
                .saturating_add(tracked.snapshot.staged_bytes);
            if let Some(error) = &tracked.last_error {
                let at = tracked.updated_at_ms;
                if last_error.as_ref().is_none_or(|(best, _)| at >= *best) {
                    last_error = Some((at, error.clone()));
                }
            }
        }

        for tracked in state.history.iter() {
            let finished = tracked.finished_at_ms.unwrap_or(0);
            if finished < cutoff {
                break;
            }
            summary.finished_recent = summary.finished_recent.saturating_add(1);
            match tracked.state {
                UploadPhase::Failed => summary.failed = summary.failed.saturating_add(1),
                UploadPhase::Cancelled => summary.cancelled = summary.cancelled.saturating_add(1),
                _ => {}
            }
            summary.total_bytes = summary.total_bytes.saturating_add(tracked.total_bytes);
            summary.confirmed_bytes = summary
                .confirmed_bytes
                .saturating_add(tracked.confirmed_bytes);
            if let Some(error) = &tracked.last_error {
                if last_error
                    .as_ref()
                    .is_none_or(|(best, _)| finished >= *best)
                {
                    last_error = Some((finished, error.clone()));
                }
            }
        }

        summary.progress = if summary.total_bytes == 0 {
            if summary.pending == 0 && summary.failed == 0 {
                1.0
            } else {
                0.0
            }
        } else {
            (summary.confirmed_bytes as f64 / summary.total_bytes as f64).clamp(0.0, 1.0)
        };
        summary.all_done_at_ms = if summary.pending == 0 && summary.failed == 0 {
            match state.counters.last_terminal {
                Some((UploadPhase::Done, at)) => Some(at),
                _ => None,
            }
        } else {
            None
        };
        summary.last_error = last_error.map(|(_, error)| error);
        summary
    }

    async fn build_status(&self) -> InstanceStatus {
        self.refresh_backend_if_stale().await;
        let state = self.state.read().await;
        let now_ms = unix_ms(SystemTime::now());
        let summary = Self::build_summary(&state, now_ms);
        let active: Vec<UploadView> = state.active.values().map(TrackedFile::to_view).collect();
        let recent_finished: Vec<UploadView> = state
            .history
            .iter()
            .take(RECENT_FINISHED_ROWS)
            .map(TrackedFile::to_view)
            .collect();
        InstanceStatus {
            pid: self.info.pid,
            version: self.info.version.clone(),
            mount_point: self.info.mount_point.clone(),
            pipe_name: self.info.pipe_name.clone(),
            started_at_ms: self.info.started_at_ms,
            uptime_ms: now_ms.saturating_sub(self.info.started_at_ms).max(0) as u64,
            cache_root: self.info.cache_root.clone(),
            cache_bytes: state.cache_bytes,
            data_backend: self.info.data_backend.clone(),
            meta_backend: self.info.meta_backend.clone(),
            backend: state.backend.clone(),
            uploads: summary,
            active,
            recent_finished,
            generated_at_ms: now_ms,
        }
    }

    async fn build_uploads(&self, include_completed: bool) -> UploadsPayload {
        let state = self.state.read().await;
        let now_ms = unix_ms(SystemTime::now());
        let summary = Self::build_summary(&state, now_ms);
        let mut files: Vec<UploadView> = state.active.values().map(TrackedFile::to_view).collect();
        if include_completed {
            files.extend(state.history.iter().map(TrackedFile::to_view));
        }
        UploadsPayload {
            generated_at_ms: now_ms,
            summary,
            files,
        }
    }

    async fn find_view(&self, ino: i64) -> Option<UploadView> {
        let state = self.state.read().await;
        state
            .active
            .get(&ino)
            .map(TrackedFile::to_view)
            .or_else(|| {
                state
                    .history
                    .iter()
                    .find(|entry| entry.ino == ino)
                    .map(TrackedFile::to_view)
            })
    }

    async fn resolve_ino(&self, ino: Option<i64>, path: Option<&str>) -> Option<i64> {
        if let Some(ino) = ino {
            return Some(ino);
        }
        let path = path?;
        let normalized = path.trim();
        let state = self.state.read().await;
        if let Some((ino, _)) = state
            .active
            .iter()
            .find(|(_, tracked)| tracked.path.as_deref() == Some(normalized))
        {
            return Some(*ino);
        }
        if let Some(entry) = state
            .history
            .iter()
            .find(|tracked| tracked.path.as_deref() == Some(normalized))
        {
            return Some(entry.ino);
        }
        // Fall back to the path registry so a pending cancel can address a
        // file that has not been observed by the sampler yet.
        self.paths
            .paths
            .iter()
            .find(|entry| entry.value() == normalized)
            .map(|entry| *entry.key())
    }

    async fn handle_cancel(&self, ino: Option<i64>, path: Option<&str>) -> MonitorResponse {
        let Some(ino) = self.resolve_ino(ino, path).await else {
            return MonitorResponse::error(
                "not_found",
                "no upload matches the requested inode/path",
            );
        };
        let tracked_path = {
            let state = self.state.read().await;
            state
                .active
                .get(&ino)
                .map(|tracked| tracked.path.clone())
                .or_else(|| {
                    state
                        .history
                        .iter()
                        .find(|entry| entry.ino == ino)
                        .map(|entry| entry.path.clone())
                })
        }
        .flatten()
        .or_else(|| self.paths.get(ino));

        let current = {
            let state = self.state.read().await;
            state
                .active
                .get(&ino)
                .map(|tracked| tracked.state)
                .or_else(|| {
                    state
                        .history
                        .iter()
                        .find(|entry| entry.ino == ino)
                        .map(|entry| entry.state)
                })
        };

        if current.is_none() && tracked_path.is_none() {
            return MonitorResponse::error(
                "not_found",
                "no upload matches the requested inode/path",
            );
        }

        if current == Some(UploadPhase::Done) {
            return MonitorResponse::Cancel {
                result: CancelResult {
                    ino,
                    path: tracked_path,
                    accepted: false,
                    state: UploadPhase::Done,
                    already_completed: true,
                    message: "upload already completed".to_string(),
                },
            };
        }
        if matches!(
            current,
            Some(UploadPhase::Cancelling | UploadPhase::Cancelled)
        ) {
            return MonitorResponse::Cancel {
                result: CancelResult {
                    ino,
                    path: tracked_path,
                    accepted: true,
                    state: current.unwrap_or(UploadPhase::Cancelling),
                    already_completed: false,
                    message: "upload cancellation already requested".to_string(),
                },
            };
        }

        // Show `cancelling` while the writer drains and cleans up.
        {
            let mut state = self.state.write().await;
            if let Some(tracked) = state.active.get_mut(&ino) {
                tracked.state_override = Some(UploadPhase::Cancelling);
                tracked.state = UploadPhase::Cancelling;
            }
        }

        match self
            .source
            .cancel_upload(ino, tracked_path.as_deref())
            .await
        {
            Ok(outcome) => {
                let final_state = match outcome.state {
                    UploadCancelState::Cancelling => UploadPhase::Cancelling,
                    UploadCancelState::Cancelled => UploadPhase::Cancelled,
                    UploadCancelState::Done => UploadPhase::Done,
                };
                {
                    let mut state = self.state.write().await;
                    if let Some(tracked) = state.active.get_mut(&ino) {
                        tracked.state_override = Some(final_state);
                        tracked.state = final_state;
                    }
                    if let Some(tracked) = state.history.iter_mut().find(|entry| entry.ino == ino) {
                        tracked.state = final_state;
                    }
                }
                MonitorResponse::Cancel {
                    result: CancelResult {
                        ino,
                        path: tracked_path,
                        accepted: outcome.accepted,
                        state: final_state,
                        already_completed: outcome.already_completed,
                        message: outcome.message,
                    },
                }
            }
            Err(error) => {
                let mut state = self.state.write().await;
                if let Some(tracked) = state.active.get_mut(&ino) {
                    tracked.state_override = None;
                    tracked.state = phase_from_snapshot(tracked.snapshot.state);
                }
                drop(state);
                MonitorResponse::error("cancel_failed", error.to_string())
            }
        }
    }
}

#[async_trait]
impl ControlHandler for UploadMonitor {
    async fn handle(&self, request: MonitorRequest) -> MonitorResponse {
        match request {
            MonitorRequest::Ping => MonitorResponse::Pong {
                pid: self.info.pid,
                version: self.info.version.clone(),
            },
            MonitorRequest::ListLocks => {
                use super::control::protocol::{LockState, LockStatus, LockView};
                let mut status = LockStatus {
                    pid: self.info.pid,
                    mount_point: self.info.mount_point.clone(),
                    started_at_ms: self.info.started_at_ms,
                    enabled: self.writers.is_some(),
                    partial: false,
                    entries: Vec::new(),
                };
                if let Some(writers) = &self.writers {
                    status.entries = writers.conflicts.snapshot(self.peer.as_ref()).await;
                    let (local, partial) = writers.local();
                    status.partial = partial;
                    for (ino, since_ms) in local {
                        status.entries.retain(|row| {
                            row.ino != ino || row.state == LockState::VersionConflict
                        });
                        status.entries.push(LockView {
                            ino,
                            since_ms,
                            event: 0,
                            state: LockState::Mine,
                            path: self
                                .paths
                                .get(ino)
                                .unwrap_or_else(|| format!("inode {ino}")),
                            owner: String::new(),
                        });
                    }
                }
                MonitorResponse::Locks { status }
            }
            MonitorRequest::GetStatus => MonitorResponse::Status {
                status: Box::new(self.build_status().await),
            },
            MonitorRequest::ListUploads { include_completed } => {
                let payload = self.build_uploads(include_completed).await;
                MonitorResponse::Uploads {
                    payload: Box::new(payload),
                }
            }
            MonitorRequest::GetUpload { ino } => {
                let state = self.state.read().await;
                let now_ms = unix_ms(SystemTime::now());
                let summary = Self::build_summary(&state, now_ms);
                drop(state);
                let file = self.find_view(ino).await;
                MonitorResponse::Upload { file, summary }
            }
            MonitorRequest::ListTrash => self.source.trash(None).await,
            MonitorRequest::RestoreTrash { ino } => self.source.trash(Some(ino)).await,
            MonitorRequest::CancelUpload { ino, path } => {
                self.handle_cancel(ino, path.as_deref()).await
            }
        }
    }
}

fn cache_usage(root: &Path) -> Option<u64> {
    if !root.exists() {
        return None;
    }
    let mut total = 0u64;
    let mut visited = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited = visited.saturating_add(1);
            if visited > MAX_CACHE_SCAN_ENTRIES {
                return Some(total);
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                if let Ok(metadata) = entry.metadata() {
                    total = total.saturating_add(metadata.len());
                }
            }
        }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::io::UploadSliceCounts;

    fn snapshot(ino: i64, state: UploadState) -> FileUploadSnapshot {
        FileUploadSnapshot {
            ino,
            logical_size: 1000,
            committed_size: 0,
            written_bytes: 1000,
            uploaded_bytes: 0,
            inflight_bytes: 0,
            pending_upload_bytes: 1000,
            staged_bytes: 0,
            committed_pending_bytes: 0,
            uncommitted_uploaded_bytes: 0,
            uncommitted_written_bytes: 1000,
            slices: UploadSliceCounts::default(),
            chunks: 1,
            metadata_committed: false,
            active_handles: true,
            state,
            last_error: None,
            started_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn tracking_marks_file_done_after_release_and_records_counters() {
        let now = Instant::now();
        let now_ms = 1_000_000i64;
        let mut counters = TerminalCounters::default();
        let mut tracked = TrackedFile::new(0, snapshot(7, UploadState::Writing), None, now_ms, now);
        tracked.apply(
            snapshot(7, UploadState::Writing),
            Some("/a.bin".to_string()),
            now_ms,
            now,
            &mut counters,
            None,
        );
        assert_eq!(tracked.state, UploadPhase::Writing);
        assert_eq!(counters.completed_total, 0);

        let mut done = snapshot(7, UploadState::Done);
        done.logical_size = 1000;
        done.committed_size = 1000;
        done.written_bytes = 0;
        done.pending_upload_bytes = 0;
        done.uncommitted_written_bytes = 0;
        done.metadata_committed = true;
        done.active_handles = false;
        tracked.apply(
            done,
            Some("/a.bin".to_string()),
            now_ms + 200,
            now + Duration::from_millis(200),
            &mut counters,
            None,
        );
        assert_eq!(tracked.state, UploadPhase::Done);
        assert_eq!(counters.completed_total, 1);
        assert_eq!(counters.last_completed_at_ms, Some(now_ms + 200));
        let view = tracked.to_view();
        assert_eq!(view.progress, 1.0);
        assert_eq!(view.name.as_deref(), Some("a.bin"));
    }

    #[test]
    fn confirmed_bytes_exclude_pending_committed_upload_bytes() {
        // Commit-before-upload: metadata committed for 1000 bytes, 400 uploaded.
        let mut snap = snapshot(3, UploadState::Uploading);
        snap.committed_size = 1000;
        snap.committed_pending_bytes = 600;
        snap.uncommitted_uploaded_bytes = 0;
        snap.uncommitted_written_bytes = 0;
        snap.written_bytes = 1000;
        snap.uploaded_bytes = 400;
        snap.pending_upload_bytes = 600;
        let total = compute_total(&snap);
        let confirmed = compute_confirmed(&snap, total);
        assert_eq!(total, 1000);
        assert_eq!(confirmed, 400);
    }

    #[test]
    fn confirmed_bytes_match_upload_before_commit_prefix() {
        // Upload-before-commit: 600 bytes committed, 400 bytes in a live slice.
        let mut snap = snapshot(4, UploadState::Uploading);
        snap.committed_size = 600;
        snap.committed_pending_bytes = 0;
        snap.uncommitted_uploaded_bytes = 100;
        snap.uncommitted_written_bytes = 400;
        snap.written_bytes = 400;
        snap.logical_size = 1000;
        snap.uploaded_bytes = 100;
        snap.pending_upload_bytes = 300;
        let total = compute_total(&snap);
        let confirmed = compute_confirmed(&snap, total);
        assert_eq!(total, 1000);
        assert_eq!(confirmed, 700);
    }

    #[test]
    fn path_registry_renames_file_and_directory_prefix() {
        let paths = PathRegistry::new();
        paths.insert(1, "/dir/a.bin");
        paths.insert(2, "/other/b.bin");
        paths.rename_prefix("/dir", "/moved");
        assert_eq!(paths.get(1).as_deref(), Some("/moved/a.bin"));
        assert_eq!(paths.get(2).as_deref(), Some("/other/b.bin"));
        paths.rename_prefix("/moved/a.bin", "/moved/c.bin");
        assert_eq!(paths.get(1).as_deref(), Some("/moved/c.bin"));
    }

    #[test]
    fn history_is_bounded_and_pruned_by_ttl() {
        let now = Instant::now();
        let mut state = MonitorState::new();
        for ino in 0..(HISTORY_CAP as i64 + 5) {
            let mut tracked = TrackedFile::new(
                ino,
                snapshot(ino, UploadState::Done),
                None,
                1_000_000 + ino,
                now,
            );
            tracked.state = UploadPhase::Done;
            tracked.finished_at_ms = Some(1_000_000 + ino);
            push_history(&mut state.history, tracked, 1_000_000 + ino);
        }
        assert_eq!(state.history.len(), HISTORY_CAP);
        // Newest first.
        assert_eq!(state.history.front().unwrap().ino, HISTORY_CAP as i64 + 4);
        prune_history(&mut state.history, 5_000_000);
        assert!(state.history.is_empty());
    }
}
