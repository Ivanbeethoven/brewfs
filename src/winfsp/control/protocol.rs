//! Local control-plane protocol for the Windows WinFsp mount.
//!
//! The Unix control plane uses a Unix domain socket; on Windows the mount
//! exposes the same kind of local management channel over a named pipe
//! (`\\.\pipe\brewfs-winfsp-<pid>`). Every message is one JSON document
//! preceded by a 4-byte big-endian length. The request/response size limits
//! mirror the Unix control plane.

use std::io;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const WINFSP_CONTROL_MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const WINFSP_CONTROL_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const WINFSP_CONTROL_MAX_CONNECTIONS: usize = 64;
pub const WINFSP_CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Cancel waits for in-flight upload tasks (bounded), so allow more time than
/// the ordinary request timeout.
pub const WINFSP_CONTROL_LONG_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const WINFSP_PIPE_PREFIX: &str = r"\\.\pipe\brewfs-winfsp-";
pub const WINFSP_RUNTIME_SUBDIR: &str = "winfsp";

/// Pipe name for the WinFsp mount running in `pid`.
pub fn default_pipe_name(pid: u32) -> String {
    format!("{WINFSP_PIPE_PREFIX}{pid}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MonitorRequest {
    /// Liveness probe.
    Ping,
    /// Mount status, upload summary, active uploads and recent completions.
    GetStatus,
    ListLocks,
    /// Full upload list (active plus, optionally, recent completed/cancelled).
    ListUploads {
        #[serde(default)]
        include_completed: bool,
    },
    /// Snapshot for one inode.
    GetUpload {
        ino: i64,
    },
    ListTrash,
    RestoreTrash {
        ino: i64,
    },
    /// Asynchronously cancel the upload for one inode (or path).
    CancelUpload {
        #[serde(default)]
        ino: Option<i64>,
        #[serde(default)]
        path: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MonitorResponse {
    Locks {
        status: LockStatus,
    },
    Pong {
        pid: u32,
        version: String,
    },
    Status {
        status: Box<InstanceStatus>,
    },
    Uploads {
        payload: Box<UploadsPayload>,
    },
    Upload {
        file: Option<UploadView>,
        summary: UploadsSummary,
    },
    Trash {
        entries: Vec<crate::control::protocol::ControlTrashEntry>,
    },
    TrashRestored {
        entry_id: String,
    },
    Cancel {
        result: CancelResult,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockState {
    Mine,
    Blocked,
    Unknown,
    Released,
    VersionConflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockView {
    pub ino: i64,
    pub path: String,
    pub state: LockState,
    pub owner: String,
    pub since_ms: i64,
    pub event: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockStatus {
    pub pid: u32,
    pub mount_point: String,
    pub started_at_ms: i64,
    pub enabled: bool,
    pub partial: bool,
    pub entries: Vec<LockView>,
}

impl MonitorResponse {
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Error {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub pid: u32,
    pub version: String,
    pub mount_point: String,
    pub pipe_name: String,
    pub started_at_ms: i64,
    pub uptime_ms: u64,
    pub cache_root: Option<String>,
    pub cache_bytes: Option<u64>,
    pub data_backend: String,
    pub meta_backend: String,
    pub backend: BackendHealth,
    pub uploads: UploadsSummary,
    /// Files currently tracked by the writer (including finished files that
    /// have not been evicted yet).
    pub active: Vec<UploadView>,
    /// Most recent finished/cancelled files, newest first.
    pub recent_finished: Vec<UploadView>,
    pub generated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BackendHealth {
    pub meta_ok: bool,
    pub meta_latency_ms: Option<u64>,
    pub meta_error: Option<String>,
    pub checked_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadsPayload {
    pub generated_at_ms: i64,
    pub summary: UploadsSummary,
    /// Active files first (sorted by inode), then recent history (newest
    /// first) when `include_completed` was requested.
    pub files: Vec<UploadView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadsSummary {
    /// Time window used for the byte totals: active files plus files that
    /// finished within this many milliseconds.
    pub window_ms: u64,
    /// Files currently tracked by the writer.
    pub active: u32,
    /// Active files still needing work (`writing` + `uploading` + `committing`).
    pub pending: u32,
    pub writing: u32,
    pub uploading: u32,
    pub committing: u32,
    pub failed: u32,
    pub cancelled: u32,
    /// Number of files observed as `done` since the mount started.
    pub completed_total: u64,
    /// Files that finished (done/failed/cancelled) within the summary window.
    pub finished_recent: u32,
    pub total_bytes: u64,
    /// Confirmed bytes (metadata committed + uploaded data) over the window.
    pub confirmed_bytes: u64,
    pub pending_upload_bytes: u64,
    pub inflight_bytes: u64,
    pub staged_bytes: u64,
    /// 0.0..=1.0 over the summary window.
    pub progress: f64,
    /// Wall-clock time of the last confirmed upload completion.
    pub last_upload_done_at_ms: Option<i64>,
    /// Wall-clock time of the last file reaching `done`.
    pub last_completed_at_ms: Option<i64>,
    /// Set when no active work is pending/failed: the completion time of the
    /// last finished file. `None` while work is pending or nothing ran yet.
    pub all_done_at_ms: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadView {
    pub ino: i64,
    pub path: Option<String>,
    pub name: Option<String>,
    pub state: UploadPhase,
    pub logical_size: u64,
    pub committed_size: u64,
    /// Progress denominator: committed bytes plus tracked slice bytes.
    pub total_bytes: u64,
    /// Confirmed bytes: committed metadata bytes plus uploaded slice bytes.
    pub confirmed_bytes: u64,
    pub uploaded_bytes: u64,
    /// Bytes of tracked slices that have not been confirmed uploaded yet.
    pub pending_upload_bytes: u64,
    pub inflight_bytes: u64,
    pub staged_bytes: u64,
    pub written_bytes: u64,
    /// 0.0..=1.0.
    pub progress: f64,
    pub rate_bytes_per_sec: f64,
    pub eta_ms: Option<u64>,
    pub chunks: u32,
    pub slices: UploadSlicesView,
    pub metadata_committed: bool,
    pub active_handles: bool,
    pub last_error: Option<String>,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    /// Wall-clock time when the data upload was first confirmed complete.
    pub upload_done_at_ms: Option<i64>,
    /// Wall-clock time when the file was first observed as `done`.
    pub completed_at_ms: Option<i64>,
    /// Wall-clock time when the file reached any terminal state
    /// (`done`/`failed`/`cancelled`).
    pub finished_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSlicesView {
    pub writable: u32,
    pub readonly: u32,
    pub uploaded: u32,
    pub failed: u32,
    pub committed: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadPhase {
    Writing,
    Uploading,
    Committing,
    Done,
    Failed,
    Cancelling,
    Cancelled,
}

impl UploadPhase {
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Writing | Self::Uploading | Self::Committing)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelResult {
    pub ino: i64,
    pub path: Option<String>,
    pub accepted: bool,
    /// Current phase right after the request handled the cancel.
    pub state: UploadPhase,
    pub already_completed: bool,
    pub message: String,
}

impl Default for CancelResult {
    fn default() -> Self {
        Self {
            ino: 0,
            path: None,
            accepted: false,
            state: UploadPhase::Cancelled,
            already_completed: false,
            message: String::new(),
        }
    }
}

/// A length-prefixed JSON frame. Returns `ErrorKind::InvalidData` when the
/// payload exceeds `max`.
pub async fn write_frame<W>(writer: &mut W, payload: &[u8]) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await
}

pub async fn read_frame<R>(reader: &mut R, max: usize) -> io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds maximum {max}"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip_preserves_variants() {
        let requests = [
            MonitorRequest::Ping,
            MonitorRequest::ListTrash,
            MonitorRequest::RestoreTrash { ino: 42 },
            MonitorRequest::GetStatus,
            MonitorRequest::ListLocks,
            MonitorRequest::ListUploads {
                include_completed: true,
            },
            MonitorRequest::GetUpload { ino: 42 },
            MonitorRequest::CancelUpload {
                ino: Some(7),
                path: None,
            },
            MonitorRequest::CancelUpload {
                ino: None,
                path: Some("/dir/file.bin".to_string()),
            },
        ];
        for request in requests {
            let json = serde_json::to_string(&request).expect("serialize request");
            let decoded: MonitorRequest = serde_json::from_str(&json).expect("deserialize request");
            assert_eq!(request, decoded);
        }
    }

    #[test]
    fn request_json_shape_is_tagged() {
        let json = serde_json::to_value(MonitorRequest::GetUpload { ino: 9 }).unwrap();
        assert_eq!(json["type"], "get_upload");
        assert_eq!(json["ino"], 9);
        let json = serde_json::to_value(MonitorRequest::Ping).unwrap();
        assert_eq!(json["type"], "ping");
    }

    #[test]
    fn response_roundtrip_preserves_error_and_cancel() {
        let responses = [
            MonitorResponse::Pong {
                pid: 1,
                version: "0.1.2".to_string(),
            },
            MonitorResponse::Trash {
                entries: vec![crate::control::protocol::ControlTrashEntry {
                    id: "42".to_string(),
                    original_path: "/test".to_string(),
                    size: Some(12),
                    deleted_at: Some("2026-12-15T00:00:00Z".to_string()),
                }],
            },
            MonitorResponse::TrashRestored {
                entry_id: "42".to_string(),
            },
            MonitorResponse::error("not_found", "no such upload"),
            MonitorResponse::Cancel {
                result: CancelResult {
                    ino: 3,
                    path: Some("/a".to_string()),
                    accepted: true,
                    state: UploadPhase::Cancelling,
                    already_completed: false,
                    message: "cancel requested".to_string(),
                },
            },
        ];
        for response in responses {
            let json = serde_json::to_string(&response).expect("serialize response");
            let decoded: MonitorResponse =
                serde_json::from_str(&json).expect("deserialize response");
            assert_eq!(response, decoded);
        }
    }

    #[test]
    fn pipe_name_uses_pid() {
        assert_eq!(default_pipe_name(25576), r"\\.\pipe\brewfs-winfsp-25576");
    }

    #[tokio::test]
    async fn frame_roundtrip_uses_big_endian_length() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"{\"a\":1}").await.unwrap();
        assert_eq!(&buf[..4], &[0, 0, 0, 7]);
        let mut cursor = std::io::Cursor::new(buf);
        let frame = read_frame(&mut cursor, 1024).await.unwrap();
        assert_eq!(frame, b"{\"a\":1}");
    }

    #[tokio::test]
    async fn frame_rejects_oversized_payload() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &[0u8; 32]).await.unwrap();
        let mut cursor = std::io::Cursor::new(buf);
        let error = read_frame(&mut cursor, 16).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
