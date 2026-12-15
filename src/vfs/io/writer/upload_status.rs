//! Read-only per-file upload snapshots for the writer pipeline.
//!
//! This module is a child of `writer` so it can read the existing private
//! writer state without exposing it. It follows the same lock discipline as
//! `dirty_breakdown()` (`Shared::inner` first, then each slice mutex), never
//! mutates writer state, and never spawns or cancels work. Every field is
//! computed from a short copy of the live slice fields taken under that
//! slice's lock.

use super::{DataWriter, FileWriter, SliceStatus};
use crate::chunk::BlockStore;
use crate::meta::MetaLayer;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Coarse upload lifecycle for one file.
///
/// `Cancelling` and `Cancelled` are reserved for the P1 cancellation flow and
/// are intentionally never produced by the read-only snapshot scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadState {
    Writing,
    Uploading,
    Committing,
    Done,
    Failed,
    Cancelling,
    Cancelled,
}

/// Slice counts by `SliceStatus`, over both live slices and the
/// `recently_committed` grace window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UploadSliceCounts {
    pub writable: u32,
    pub readonly: u32,
    pub uploaded: u32,
    pub failed: u32,
    pub committed: u32,
}

/// Point-in-time upload view of one file tracked by a `DataWriter`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileUploadSnapshot {
    pub ino: i64,
    /// `inode.file_size()`.
    pub logical_size: u64,
    /// `inode.committed_size()`.
    pub committed_size: u64,
    /// Sum of tracked slice lengths (live slices and recently committed).
    pub written_bytes: u64,
    /// Sum of confirmed uploaded bytes, capped at each slice's length.
    pub uploaded_bytes: u64,
    /// Dispatched-but-unconfirmed bytes: `min(dispatched_end * block_size, len) - min(uploaded, len)`.
    pub inflight_bytes: u64,
    /// Bytes still waiting for confirmation, including undispatched data:
    /// `len - min(uploaded, len)`.
    pub pending_upload_bytes: u64,
    /// Already metadata-committed bytes that are not uploaded yet:
    /// `len - min(uploaded, len)` over slices in `Committed` state.
    pub committed_pending_bytes: u64,
    /// Confirmed uploaded bytes of slices that are not metadata-committed yet:
    /// `min(uploaded, len)` over slices whose state is not `Committed`.
    pub uncommitted_uploaded_bytes: u64,
    /// Tracked bytes of slices that are not metadata-committed yet:
    /// `len` over slices whose state is not `Committed`.
    pub uncommitted_written_bytes: u64,
    /// Bytes persisted to the local writeback stage, capped at each slice's length.
    pub staged_bytes: u64,
    pub slices: UploadSliceCounts,
    /// Number of chunks still tracked by the writer.
    pub chunks: u32,
    /// True when no chunk has any live slice (recently committed slices may
    /// still be retained for the overlay grace window).
    pub metadata_committed: bool,
    /// True while at least one write handle is still open (`released == false`).
    pub active_handles: bool,
    pub state: UploadState,
    /// First observed writeback error: `shared.writeback_error()` or the
    /// first slice-level error.
    pub last_error: Option<String>,
    /// Unix milliseconds of the earliest tracked slice creation, or 0 when
    /// no slice is tracked.
    pub started_at_ms: i64,
    /// Unix milliseconds of the latest tracked slice modification, or the
    /// current time when no slice is tracked.
    pub updated_at_ms: i64,
}

/// Maps monotonic slice timestamps to Unix milliseconds using one anchor.
#[derive(Debug, Clone, Copy)]
struct SnapshotClock {
    unix_ms: i64,
    mono: Instant,
}

impl SnapshotClock {
    fn now() -> Self {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            });
        Self {
            unix_ms,
            mono: Instant::now(),
        }
    }

    fn to_unix_ms(self, instant: Instant) -> i64 {
        let age_ms = self.mono.saturating_duration_since(instant).as_millis();
        let age_ms = i64::try_from(age_ms).unwrap_or(i64::MAX);
        self.unix_ms.saturating_sub(age_ms)
    }
}

/// Deterministic state from the snapshot aggregates.
///
/// Precedence: terminal error, then open write handles, then drained data
/// (`Done` vs `Committing`), then in-flight upload work.
fn resolve_upload_state(
    last_error: bool,
    active_handles: bool,
    pending_upload_bytes: u64,
    inflight_bytes: u64,
    metadata_committed: bool,
) -> UploadState {
    if last_error {
        UploadState::Failed
    } else if active_handles {
        UploadState::Writing
    } else if pending_upload_bytes == 0 && inflight_bytes == 0 {
        if metadata_committed {
            UploadState::Done
        } else {
            UploadState::Committing
        }
    } else {
        UploadState::Uploading
    }
}

/// Builds one read-only snapshot. The caller must not hold `Shared::inner`.
async fn snapshot_file<B, M>(writer: &FileWriter<B, M>, clock: SnapshotClock) -> FileUploadSnapshot
where
    B: BlockStore + Send + Sync + 'static,
    M: MetaLayer + Send + Sync + 'static,
{
    let shared = &writer.shared;
    let ino = shared.inode.ino();
    let logical_size = shared.inode.file_size();
    let committed_size = shared.inode.committed_size();
    let active_handles = !shared.released.load(Ordering::Acquire);
    let writeback_error = shared.writeback_error();

    let mut written_bytes = 0u64;
    let mut uploaded_bytes = 0u64;
    let mut inflight_bytes = 0u64;
    let mut pending_upload_bytes = 0u64;
    let mut committed_pending_bytes = 0u64;
    let mut uncommitted_uploaded_bytes = 0u64;
    let mut uncommitted_written_bytes = 0u64;
    let mut staged_bytes = 0u64;
    let mut slices = UploadSliceCounts::default();
    let mut first_slice_error: Option<String> = None;
    let mut started: Option<Instant> = None;
    let mut last_mod: Option<Instant> = None;

    let (chunk_count, metadata_committed) = {
        let guard = shared.inner.lock().await;
        let chunk_count = guard.chunks.len();
        let metadata_committed = guard.chunks.values().all(|chunk| chunk.slices.is_empty());

        for chunk in guard.chunks.values() {
            for slice in chunk.slices.iter().chain(chunk.recently_committed.iter()) {
                // Copy the fields we need while holding the slice lock once;
                // all aggregation below runs without any lock held.
                let (
                    status,
                    len,
                    block_size,
                    uploaded,
                    dispatched_end,
                    persisted,
                    err,
                    slice_started,
                    slice_last_mod,
                ) = {
                    let state = slice.lock();
                    (
                        state.state,
                        state.data.len(),
                        u64::from(state.data.block_size()),
                        state.uploaded,
                        state.dispatched_end as u64,
                        state.writeback_persisted_bytes,
                        state.err.clone(),
                        state.started,
                        state.last_mod,
                    )
                };

                let uploaded_capped = uploaded.min(len);
                let dispatched = dispatched_end.saturating_mul(block_size).min(len);
                let pending = len.saturating_sub(uploaded_capped);

                written_bytes = written_bytes.saturating_add(len);
                uploaded_bytes = uploaded_bytes.saturating_add(uploaded_capped);
                if !matches!(status, SliceStatus::Failed) {
                    inflight_bytes =
                        inflight_bytes.saturating_add(dispatched.saturating_sub(uploaded_capped));
                }
                pending_upload_bytes = pending_upload_bytes.saturating_add(pending);
                if matches!(status, SliceStatus::Committed) {
                    committed_pending_bytes = committed_pending_bytes.saturating_add(pending);
                } else {
                    uncommitted_uploaded_bytes =
                        uncommitted_uploaded_bytes.saturating_add(uploaded_capped);
                    uncommitted_written_bytes = uncommitted_written_bytes.saturating_add(len);
                }
                staged_bytes = staged_bytes.saturating_add(persisted.min(len));

                match status {
                    SliceStatus::Writable => slices.writable = slices.writable.saturating_add(1),
                    SliceStatus::Readonly => slices.readonly = slices.readonly.saturating_add(1),
                    SliceStatus::Uploaded => slices.uploaded = slices.uploaded.saturating_add(1),
                    SliceStatus::Failed => slices.failed = slices.failed.saturating_add(1),
                    SliceStatus::Committed => slices.committed = slices.committed.saturating_add(1),
                }

                if first_slice_error.is_none() {
                    first_slice_error = err;
                }
                started = Some(match started {
                    Some(current) => current.min(slice_started),
                    None => slice_started,
                });
                last_mod = Some(match last_mod {
                    Some(current) => current.max(slice_last_mod),
                    None => slice_last_mod,
                });
            }
        }

        (chunk_count, metadata_committed)
    };

    let last_error = writeback_error.or(first_slice_error);
    let state = resolve_upload_state(
        last_error.is_some(),
        active_handles,
        pending_upload_bytes,
        inflight_bytes,
        metadata_committed,
    );
    let started_at_ms = started.map_or(0, |instant| clock.to_unix_ms(instant));
    let updated_at_ms = last_mod.map_or(clock.unix_ms, |instant| clock.to_unix_ms(instant));

    FileUploadSnapshot {
        ino,
        logical_size,
        committed_size,
        written_bytes,
        uploaded_bytes,
        inflight_bytes,
        pending_upload_bytes,
        committed_pending_bytes,
        uncommitted_uploaded_bytes,
        uncommitted_written_bytes,
        staged_bytes,
        slices,
        chunks: u32::try_from(chunk_count).unwrap_or(u32::MAX),
        metadata_committed,
        active_handles,
        state,
        last_error,
        started_at_ms,
        updated_at_ms,
    }
}

impl<B, M> DataWriter<B, M>
where
    B: BlockStore + Send + Sync + 'static,
    M: MetaLayer + Send + Sync + 'static,
{
    /// Read-only upload snapshots for every file currently tracked by this
    /// writer, sorted by `ino` ascending.
    pub(crate) async fn upload_snapshots(&self) -> Vec<FileUploadSnapshot> {
        // Collect first so the DashMap is not held while awaiting per-file
        // inner locks (same pattern as `dirty_breakdown`).
        let writers: Vec<Arc<FileWriter<B, M>>> = self
            .files
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        let clock = SnapshotClock::now();
        let mut snapshots = Vec::with_capacity(writers.len());
        for writer in writers {
            snapshots.push(snapshot_file(&writer, clock).await);
        }
        snapshots.sort_by_key(|snapshot| snapshot.ino);
        snapshots
    }
}

impl<B, M> FileWriter<B, M>
where
    B: BlockStore + Send + Sync + 'static,
    M: MetaLayer + Send + Sync + 'static,
{
    /// Read-only upload snapshot for this file.
    pub(crate) async fn upload_snapshot(&self) -> FileUploadSnapshot {
        snapshot_file(self, SnapshotClock::now()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkLayout;
    use crate::chunk::store::{BlockKey, InMemoryBlockStore};
    use crate::meta::MetaLayer;
    use crate::meta::client::MetaClient;
    use crate::meta::factory::create_meta_store_from_url;
    use crate::meta::stores::DatabaseMetaStore;
    use crate::vfs::Inode;
    use crate::vfs::backend::Backend;
    use crate::vfs::cache::config::WriteBackMode;
    use crate::vfs::config::{ReadConfig, WriteConfig};
    use crate::vfs::io::reader::DataReader;
    use async_trait::async_trait;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    type TestMeta = MetaClient<DatabaseMetaStore>;

    struct WriterFixture<B> {
        writer: Arc<DataWriter<B, TestMeta>>,
        file_writer: Arc<FileWriter<B, TestMeta>>,
        meta: Arc<TestMeta>,
        ino: i64,
    }

    impl<B> WriterFixture<B>
    where
        B: BlockStore + Send + Sync + 'static,
    {
        /// Simulates the last write handle closing for this file.
        async fn release(&self) {
            let ino = u64::try_from(self.ino).expect("test inode numbers are non-negative");
            self.writer.release(ino).await;
        }
    }

    fn test_config(
        layout: ChunkLayout,
        freeze_min_bytes: u64,
        auto_flush_max_age: Duration,
        writeback_mode: WriteBackMode,
    ) -> Arc<WriteConfig> {
        Arc::new(
            WriteConfig::new(layout)
                .page_size(4 * 1024)
                .freeze_min_bytes(freeze_min_bytes)
                .auto_flush_max_age(auto_flush_max_age)
                .writeback_mode(writeback_mode)
                .upload_before_commit_prefix_split(false),
        )
    }

    async fn fixture<B>(
        store: Arc<B>,
        layout: ChunkLayout,
        freeze_min_bytes: u64,
        auto_flush_max_age: Duration,
    ) -> WriterFixture<B>
    where
        B: BlockStore + Send + Sync + 'static,
    {
        fixture_with_mode(
            store,
            layout,
            freeze_min_bytes,
            auto_flush_max_age,
            WriteBackMode::UploadBeforeCommit,
        )
        .await
    }

    async fn fixture_with_mode<B>(
        store: Arc<B>,
        layout: ChunkLayout,
        freeze_min_bytes: u64,
        auto_flush_max_age: Duration,
        writeback_mode: WriteBackMode,
    ) -> WriterFixture<B>
    where
        B: BlockStore + Send + Sync + 'static,
    {
        let meta_handle = create_meta_store_from_url("sqlite::memory:").await.unwrap();
        let meta = meta_handle.layer();
        let backend = Arc::new(Backend::new(store, meta.clone()));
        let ino = meta
            .create_file(1, "upload_status.txt".to_string())
            .await
            .unwrap();
        let reader = Arc::new(DataReader::new(
            Arc::new(ReadConfig::new(layout)),
            backend.clone(),
        ));
        let writer = Arc::new(DataWriter::new(
            test_config(layout, freeze_min_bytes, auto_flush_max_age, writeback_mode),
            backend,
            reader,
            None,
        ));
        let file_writer = writer.ensure_file(Inode::new(ino, 0));
        WriterFixture {
            writer,
            file_writer,
            meta,
            ino,
        }
    }

    /// Polls the DataWriter snapshot until `predicate` holds, failing the test
    /// after five seconds instead of hanging.
    async fn wait_for_snapshot<B>(
        writer: &Arc<DataWriter<B, TestMeta>>,
        ino: i64,
        predicate: impl Fn(&FileUploadSnapshot) -> bool,
    ) -> FileUploadSnapshot
    where
        B: BlockStore + Send + Sync + 'static,
    {
        timeout(Duration::from_secs(5), async {
            loop {
                let snapshots = writer.upload_snapshots().await;
                if let Some(snapshot) = snapshots.iter().find(|snapshot| snapshot.ino == ino)
                    && predicate(snapshot)
                {
                    return snapshot.clone();
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("upload snapshot did not reach the expected state in time")
    }

    fn unix_now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            })
    }

    fn strip_timestamps(mut snapshot: FileUploadSnapshot) -> FileUploadSnapshot {
        snapshot.started_at_ms = 0;
        snapshot.updated_at_ms = 0;
        snapshot
    }

    #[test]
    fn resolve_upload_state_follows_lead_semantics() {
        // Failure wins over every other signal, including open handles.
        assert_eq!(
            resolve_upload_state(true, true, 0, 0, true),
            UploadState::Failed
        );
        assert_eq!(
            resolve_upload_state(true, false, 10, 10, false),
            UploadState::Failed
        );
        // Open handles keep the file in Writing even after a complete flush.
        assert_eq!(
            resolve_upload_state(false, true, 0, 0, true),
            UploadState::Writing
        );
        assert_eq!(
            resolve_upload_state(false, true, 0, 0, false),
            UploadState::Writing
        );
        assert_eq!(
            resolve_upload_state(false, true, 10, 0, false),
            UploadState::Writing
        );
        // Released handles: drained data is Done or Committing.
        assert_eq!(
            resolve_upload_state(false, false, 0, 0, true),
            UploadState::Done
        );
        assert_eq!(
            resolve_upload_state(false, false, 0, 0, false),
            UploadState::Committing
        );
        // Pending or in-flight bytes mean an upload is still active.
        assert_eq!(
            resolve_upload_state(false, false, 10, 0, false),
            UploadState::Uploading
        );
        assert_eq!(
            resolve_upload_state(false, false, 0, 10, true),
            UploadState::Uploading
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unflushed_write_reports_writing_with_pending_bytes() {
        let layout = ChunkLayout {
            chunk_size: 64 * 1024,
            block_size: 4 * 1024,
        };
        let store = Arc::new(InMemoryBlockStore::new());
        // Large freeze threshold and age keep the freshly written slice writable.
        let fixture = fixture(store, layout, 4 * 1024 * 1024, Duration::from_secs(60)).await;
        let payload = vec![7u8; 8192];
        fixture.file_writer.write_at(0, &payload).await.unwrap();

        let snapshot = fixture.file_writer.upload_snapshot().await;
        let now_ms = unix_now_ms();
        assert_eq!(snapshot.ino, fixture.ino);
        assert_eq!(snapshot.logical_size, 8192);
        assert_eq!(snapshot.committed_size, 0);
        assert_eq!(snapshot.written_bytes, 8192);
        assert_eq!(snapshot.uploaded_bytes, 0);
        assert_eq!(snapshot.inflight_bytes, 0);
        assert_eq!(snapshot.pending_upload_bytes, 8192);
        assert_eq!(snapshot.committed_pending_bytes, 0);
        assert_eq!(snapshot.uncommitted_uploaded_bytes, 0);
        assert_eq!(snapshot.uncommitted_written_bytes, 8192);
        assert_eq!(snapshot.staged_bytes, 0);
        assert_eq!(
            snapshot.slices,
            UploadSliceCounts {
                writable: 1,
                readonly: 0,
                uploaded: 0,
                failed: 0,
                committed: 0,
            }
        );
        assert_eq!(snapshot.chunks, 1);
        assert!(!snapshot.metadata_committed);
        assert!(snapshot.active_handles);
        assert_eq!(snapshot.state, UploadState::Writing);
        assert_eq!(snapshot.last_error, None);
        assert!(snapshot.started_at_ms > 0);
        assert!(snapshot.started_at_ms <= snapshot.updated_at_ms);
        assert!(snapshot.updated_at_ms <= now_ms + 2);
        assert!(snapshot.updated_at_ms >= now_ms - 60_000);
        assert_eq!(
            snapshot.uploaded_bytes + snapshot.pending_upload_bytes,
            snapshot.written_bytes
        );
        assert_eq!(
            snapshot.committed_pending_bytes + snapshot.uncommitted_written_bytes,
            snapshot.written_bytes
        );

        let listed = timeout(Duration::from_secs(2), fixture.writer.upload_snapshots())
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            strip_timestamps(fixture.file_writer.upload_snapshot().await),
            strip_timestamps(listed[0].clone()),
            "FileWriter::upload_snapshot must reuse the DataWriter computation"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshots_are_sorted_by_ino() {
        let layout = ChunkLayout {
            chunk_size: 64 * 1024,
            block_size: 4 * 1024,
        };
        let store = Arc::new(InMemoryBlockStore::new());
        let fixture = fixture(store, layout, 4 * 1024 * 1024, Duration::from_secs(60)).await;
        let other_ino = fixture
            .meta
            .create_file(1, "upload_status_second.txt".to_string())
            .await
            .unwrap();
        assert_ne!(other_ino, fixture.ino);
        let other_writer = fixture.writer.ensure_file(Inode::new(other_ino, 0));
        fixture.file_writer.write_at(0, &[1u8; 1024]).await.unwrap();
        other_writer.write_at(0, &[2u8; 1024]).await.unwrap();

        let snapshots = timeout(Duration::from_secs(2), fixture.writer.upload_snapshots())
            .await
            .unwrap();
        let inos: Vec<i64> = snapshots.iter().map(|snapshot| snapshot.ino).collect();
        let mut expected = vec![fixture.ino, other_ino];
        expected.sort_unstable();
        assert_eq!(inos, expected);
        assert!(
            snapshots
                .iter()
                .all(|snapshot| snapshot.state == UploadState::Writing)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_then_release_transitions_to_done() {
        let layout = ChunkLayout {
            chunk_size: 16 * 1024,
            block_size: 4 * 1024,
        };
        let store = Arc::new(InMemoryBlockStore::new());
        let fixture = fixture(store, layout, 1024 * 1024, Duration::from_secs(60)).await;
        fixture
            .file_writer
            .write_at(0, &vec![3u8; 8192])
            .await
            .unwrap();
        timeout(Duration::from_secs(5), fixture.file_writer.flush())
            .await
            .expect("flush should finish")
            .unwrap();

        // The write handle is still open, so a fully flushed file stays Writing
        // until the last handle is released. Wait for commit/drain to settle.
        let flushed = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.pending_upload_bytes == 0
                && snapshot.inflight_bytes == 0
                && snapshot.metadata_committed
        })
        .await;
        assert!(
            flushed.active_handles,
            "flush() alone must not release the write handle"
        );
        assert_eq!(flushed.state, UploadState::Writing);
        assert_eq!(flushed.uploaded_bytes, flushed.written_bytes);
        assert_eq!(flushed.pending_upload_bytes, 0);
        assert_eq!(flushed.committed_pending_bytes, 0);
        assert_eq!(flushed.uncommitted_uploaded_bytes, 0);
        assert_eq!(flushed.uncommitted_written_bytes, 0);
        assert_eq!(flushed.inflight_bytes, 0);
        assert!(flushed.metadata_committed);
        assert_eq!(flushed.logical_size, 8192);
        assert_eq!(flushed.committed_size, 8192);
        assert_eq!(flushed.last_error, None);

        fixture.release().await;
        let done = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.state == UploadState::Done
        })
        .await;
        assert!(!done.active_handles);
        assert!(done.metadata_committed);
        assert_eq!(done.uploaded_bytes, done.written_bytes);
        assert_eq!(done.pending_upload_bytes, 0);
        assert_eq!(done.committed_pending_bytes, 0);
        assert_eq!(done.uncommitted_uploaded_bytes, 0);
        assert_eq!(done.uncommitted_written_bytes, 0);
        assert_eq!(done.inflight_bytes, 0);
        assert_eq!(done.logical_size, 8192);
        assert_eq!(done.committed_size, 8192);
        assert_eq!(done.last_error, None);
        assert_eq!(
            done.started_at_ms, 0,
            "drained upload-before-commit slices leave no tracked slice"
        );
        assert!(done.updated_at_ms > 0);

        let single = fixture.file_writer.upload_snapshot().await;
        assert_eq!(single.state, UploadState::Done);
        assert!(!single.active_handles);
    }

    struct BlockingStore {
        inner: InMemoryBlockStore,
        blocked: AtomicBool,
        notify: Notify,
    }

    impl BlockingStore {
        fn new(blocked: bool) -> Self {
            Self {
                inner: InMemoryBlockStore::new(),
                blocked: AtomicBool::new(blocked),
                notify: Notify::new(),
            }
        }

        fn unblock(&self) {
            self.blocked.store(false, Ordering::Release);
            self.notify.notify_waiters();
        }
    }

    #[async_trait]
    impl BlockStore for BlockingStore {
        async fn write_fresh_range(
            &self,
            key: BlockKey,
            offset: u64,
            data: &[u8],
        ) -> anyhow::Result<u64> {
            while self.blocked.load(Ordering::Acquire) {
                self.notify.notified().await;
            }
            self.inner.write_fresh_range(key, offset, data).await
        }

        async fn read_range(
            &self,
            key: BlockKey,
            offset: u64,
            buf: &mut [u8],
        ) -> anyhow::Result<()> {
            self.inner.read_range(key, offset, buf).await
        }

        async fn delete_range(&self, key: BlockKey, block_count: u64) -> anyhow::Result<()> {
            self.inner.delete_range(key, block_count).await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocked_upload_aggregates_bytes_across_slices_and_chunks() {
        let layout = ChunkLayout {
            chunk_size: 32 * 1024,
            block_size: 4 * 1024,
        };
        let store = Arc::new(BlockingStore::new(true));
        let fixture = fixture(store.clone(), layout, 4 * 1024, Duration::from_secs(60)).await;
        let total = 48 * 1024u64;
        // 48 KiB crosses a 32 KiB chunk boundary: one slice per chunk, both
        // frozen and dispatched while the store blocks every upload.
        fixture
            .file_writer
            .write_at(0, &vec![0x5Au8; total as usize])
            .await
            .unwrap();
        // Release the handle so in-flight work is reported as Uploading rather
        // than Writing (open handles take precedence).
        fixture.release().await;

        let snapshot = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.state == UploadState::Uploading && snapshot.inflight_bytes == total
        })
        .await;
        assert_eq!(snapshot.logical_size, total);
        assert_eq!(snapshot.committed_size, 0);
        assert_eq!(snapshot.written_bytes, total);
        assert_eq!(snapshot.uploaded_bytes, 0);
        assert_eq!(snapshot.pending_upload_bytes, total);
        assert_eq!(snapshot.committed_pending_bytes, 0);
        assert_eq!(snapshot.uncommitted_uploaded_bytes, 0);
        assert_eq!(snapshot.uncommitted_written_bytes, total);
        assert_eq!(snapshot.inflight_bytes, total);
        assert_eq!(
            snapshot.uploaded_bytes + snapshot.pending_upload_bytes,
            snapshot.written_bytes,
            "uploaded + pending must cover all tracked bytes"
        );
        assert!(snapshot.inflight_bytes <= snapshot.pending_upload_bytes);
        assert_eq!(snapshot.staged_bytes, 0);
        assert_eq!(
            snapshot.slices,
            UploadSliceCounts {
                writable: 0,
                readonly: 2,
                uploaded: 0,
                failed: 0,
                committed: 0,
            }
        );
        assert_eq!(snapshot.chunks, 2);
        assert!(!snapshot.metadata_committed);
        assert!(!snapshot.active_handles);
        assert_eq!(snapshot.last_error, None);
        assert!(snapshot.started_at_ms > 0);
        assert!(snapshot.started_at_ms <= snapshot.updated_at_ms);

        store.unblock();
        timeout(Duration::from_secs(5), fixture.file_writer.flush())
            .await
            .expect("flush should finish after unblocking")
            .unwrap();
        let done = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.state == UploadState::Done
        })
        .await;
        assert!(!done.active_handles);
        assert!(done.metadata_committed);
        assert_eq!(done.pending_upload_bytes, 0);
        assert_eq!(done.inflight_bytes, 0);
        assert_eq!(done.uploaded_bytes, done.written_bytes);
        // The two chunks may commit in either order and
        // `inode.committed_size()` is last-writer-wins, so only assert that
        // metadata for at least the first chunk has landed.
        assert!(done.committed_size >= layout.chunk_size);
        assert_eq!(done.logical_size, total);
        assert_eq!(done.last_error, None);
        assert_eq!(done.slices, UploadSliceCounts::default());
        assert_eq!(done.started_at_ms, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_before_upload_reports_committed_pending_until_upload_lands() {
        let layout = ChunkLayout {
            chunk_size: 16 * 1024,
            block_size: 4 * 1024,
        };
        let store = Arc::new(BlockingStore::new(true));
        let fixture = fixture_with_mode(
            store.clone(),
            layout,
            4 * 1024,
            Duration::from_secs(60),
            WriteBackMode::CommitBeforeUpload,
        )
        .await;
        let total = 8192u64;
        fixture
            .file_writer
            .write_at(0, &vec![4u8; total as usize])
            .await
            .unwrap();
        // Release before flush so the in-flight phase reports Uploading.
        fixture.release().await;
        timeout(Duration::from_secs(5), fixture.file_writer.flush())
            .await
            .expect("commit-before-upload flush should return while upload is blocked")
            .unwrap();

        let pending_commit = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.metadata_committed
                && snapshot.committed_pending_bytes == total
                && snapshot.inflight_bytes == total
        })
        .await;
        assert_eq!(pending_commit.logical_size, total);
        assert_eq!(pending_commit.committed_size, total);
        assert_eq!(pending_commit.written_bytes, total);
        assert_eq!(pending_commit.uploaded_bytes, 0);
        assert_eq!(pending_commit.pending_upload_bytes, total);
        assert_eq!(pending_commit.committed_pending_bytes, total);
        assert_eq!(pending_commit.uncommitted_uploaded_bytes, 0);
        assert_eq!(pending_commit.uncommitted_written_bytes, 0);
        assert_eq!(pending_commit.inflight_bytes, total);
        assert_eq!(pending_commit.staged_bytes, 0);
        assert_eq!(
            pending_commit.slices,
            UploadSliceCounts {
                writable: 0,
                readonly: 0,
                uploaded: 0,
                failed: 0,
                committed: 1,
            }
        );
        assert_eq!(pending_commit.chunks, 1);
        assert!(pending_commit.metadata_committed);
        assert!(!pending_commit.active_handles);
        assert_eq!(pending_commit.state, UploadState::Uploading);
        assert_eq!(pending_commit.last_error, None);
        assert!(pending_commit.started_at_ms > 0);
        assert!(pending_commit.started_at_ms <= pending_commit.updated_at_ms);

        store.unblock();
        let done = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.state == UploadState::Done
        })
        .await;
        assert!(!done.active_handles);
        assert!(done.metadata_committed);
        assert_eq!(done.committed_pending_bytes, 0);
        assert_eq!(done.uncommitted_uploaded_bytes, 0);
        assert_eq!(done.uncommitted_written_bytes, 0);
        assert_eq!(done.pending_upload_bytes, 0);
        assert_eq!(done.inflight_bytes, 0);
        assert_eq!(
            done.uploaded_bytes, done.written_bytes,
            "committed slices must report uploaded == written once the upload lands"
        );
        assert_eq!(done.committed_size, total);
        assert_eq!(done.last_error, None);
    }

    struct FailingStore;

    #[async_trait]
    impl BlockStore for FailingStore {
        async fn write_fresh_range(
            &self,
            _key: BlockKey,
            _offset: u64,
            _data: &[u8],
        ) -> anyhow::Result<u64> {
            anyhow::bail!("injected upload failure")
        }

        async fn read_range(
            &self,
            _key: BlockKey,
            _offset: u64,
            _buf: &mut [u8],
        ) -> anyhow::Result<()> {
            anyhow::bail!("injected read failure")
        }

        async fn delete_range(&self, _key: BlockKey, _block_count: u64) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_upload_reports_failed_with_error() {
        let layout = ChunkLayout {
            chunk_size: 8 * 1024,
            block_size: 4 * 1024,
        };
        let store = Arc::new(FailingStore);
        let fixture = fixture(store, layout, 4 * 1024, Duration::from_secs(60)).await;
        fixture.file_writer.write_at(0, &[9u8; 2048]).await.unwrap();

        let result = timeout(Duration::from_secs(5), fixture.file_writer.flush())
            .await
            .expect("flush should return the upload error promptly");
        assert!(result.is_err(), "injected upload failure must fail flush");

        let snapshot = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.state == UploadState::Failed
        })
        .await;
        assert_eq!(snapshot.state, UploadState::Failed);
        assert_eq!(snapshot.ino, fixture.ino);
        assert_eq!(snapshot.logical_size, 2048);
        let last_error = snapshot.last_error.as_deref().unwrap_or_default();
        assert!(!last_error.is_empty(), "failed upload must expose an error");
        assert_eq!(
            snapshot.last_error,
            fixture.file_writer.shared.writeback_error(),
            "snapshot error must mirror the writer's first writeback error"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_file_is_writing_while_open_and_done_after_release() {
        let layout = ChunkLayout {
            chunk_size: 16 * 1024,
            block_size: 4 * 1024,
        };
        let store = Arc::new(InMemoryBlockStore::new());
        let fixture = fixture(store, layout, 4 * 1024, Duration::from_secs(60)).await;

        let open = fixture.file_writer.upload_snapshot().await;
        let now_ms = unix_now_ms();
        assert_eq!(open.ino, fixture.ino);
        assert_eq!(open.logical_size, 0);
        assert_eq!(open.committed_size, 0);
        assert_eq!(open.written_bytes, 0);
        assert_eq!(open.uploaded_bytes, 0);
        assert_eq!(open.inflight_bytes, 0);
        assert_eq!(open.pending_upload_bytes, 0);
        assert_eq!(open.committed_pending_bytes, 0);
        assert_eq!(open.uncommitted_uploaded_bytes, 0);
        assert_eq!(open.uncommitted_written_bytes, 0);
        assert_eq!(open.staged_bytes, 0);
        assert_eq!(open.slices, UploadSliceCounts::default());
        assert_eq!(open.chunks, 0);
        assert!(open.metadata_committed);
        assert!(open.active_handles);
        assert_eq!(
            open.state,
            UploadState::Writing,
            "an empty file with an open write handle is not Done yet"
        );
        assert_eq!(open.last_error, None);
        assert_eq!(open.started_at_ms, 0);
        assert!(open.updated_at_ms > 0);
        assert!(open.updated_at_ms <= now_ms + 2);

        fixture.release().await;
        let done = wait_for_snapshot(&fixture.writer, fixture.ino, |snapshot| {
            snapshot.state == UploadState::Done
        })
        .await;
        assert!(!done.active_handles);
        assert!(done.metadata_committed);
        assert_eq!(done.committed_pending_bytes, 0);
        assert_eq!(done.uncommitted_uploaded_bytes, 0);
        assert_eq!(done.uncommitted_written_bytes, 0);
        assert_eq!(done.started_at_ms, 0);
        assert!(done.updated_at_ms > 0);
        assert_eq!(done.last_error, None);
    }
}
