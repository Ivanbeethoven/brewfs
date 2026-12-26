//! Writer lifecycle events consumed by the WinFsp upload monitor.
//!
//! The writer emits an event immediately before a per-inode writer is evicted
//! or discarded. The monitor uses the event's snapshot to record files that
//! completed between two sampling ticks, so the UI never misses a file and the
//! recorded completion time stays within one sampling interval.

use super::writer::FileUploadSnapshot;

/// Why a writer left `DataWriter::files`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriterRemovalReason {
    /// The writer had no pending work and was reaped by the periodic cleanup.
    CleanupEvicted,
    /// The writer was explicitly discarded (unlink/truncate/cancel).
    Discarded,
}

/// Snapshot of a writer taken at removal time.
#[derive(Debug, Clone)]
pub(crate) struct WriterRemovedEvent {
    pub ino: i64,
    pub snapshot: FileUploadSnapshot,
    pub reason: WriterRemovalReason,
}

/// Synchronous, non-blocking observer installed by the WinFsp monitor.
///
/// Implementations must not block: the callback runs on writer/commit tasks.
pub(crate) trait UploadEventSink: Send + Sync + 'static {
    fn on_writer_removed(&self, event: WriterRemovedEvent);
}

/// State reported by an upload-cancel request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadCancelState {
    /// Cancellation was accepted and cleanup is still running.
    Cancelling,
    /// Cancellation finished; the file data and metadata are gone.
    Cancelled,
    /// The upload had already completed before the cancel arrived.
    Done,
}

/// Outcome of `FileSystem::cancel_upload`.
#[derive(Debug, Clone)]
pub(crate) struct UploadCancelOutcome {
    pub accepted: bool,
    pub already_completed: bool,
    pub state: UploadCancelState,
    pub message: String,
}
