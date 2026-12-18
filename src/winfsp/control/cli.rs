//! `brewfs-winfsp status` / `cancel` command implementation.
//!
//! Kept in the library so the binary stays a thin argument dispatcher and the
//! formatting helpers can be unit tested.

use std::io::{IsTerminal, Write};
use std::time::Duration;

use anyhow::Result;
use chrono::{Local, TimeZone};

use crate::winfsp::control::client::{DEFAULT_CLIENT_TIMEOUT, send_request_with_timeout};
use crate::winfsp::control::protocol::{
    CancelResult, InstanceStatus, MonitorRequest, MonitorResponse, UploadPhase, UploadView,
    UploadsPayload, UploadsSummary,
};
use crate::winfsp::control::registry::{self, InstanceRecord};

#[derive(clap::Args, Debug, Clone)]
pub struct StatusArgs {
    /// Print the status as JSON.
    #[arg(long)]
    pub json: bool,
    /// Keep refreshing until interrupted.
    #[arg(long)]
    pub watch: bool,
    /// Refresh interval for --watch.
    #[arg(long, default_value_t = 250)]
    pub interval_ms: u64,
    /// Select the instance by process id.
    #[arg(long)]
    pub pid: Option<u32>,
    /// Select the instance by mount point.
    #[arg(long)]
    pub mount: Option<String>,
    /// Include the full finished-file history in the listing.
    #[arg(long)]
    pub all: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct CancelArgs {
    /// Inode of the upload to cancel.
    #[arg(long)]
    pub ino: Option<i64>,
    /// VFS path of the upload to cancel.
    #[arg(long)]
    pub path: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
    /// Select the instance by process id.
    #[arg(long)]
    pub pid: Option<u32>,
    /// Select the instance by mount point.
    #[arg(long)]
    pub mount: Option<String>,
}

#[derive(clap::Args, Debug)]
pub struct TrashArgs {
    #[arg(long, global = true)]
    pub pid: Option<u32>,
    #[arg(long, global = true)]
    pub mount: Option<String>,
    #[command(subcommand)]
    action: TrashAction,
}

#[derive(clap::Subcommand, Debug)]
enum TrashAction {
    /// Print recoverable entries as JSON.
    List,
    /// Restore an entry to its original path, without replacing a live file.
    Restore {
        #[arg(long)]
        ino: i64,
    },
}

pub async fn run_trash(args: TrashArgs) -> Result<()> {
    let record = registry::select_instance(args.pid, args.mount.as_deref())?;
    let request = match args.action {
        TrashAction::List => MonitorRequest::ListTrash,
        TrashAction::Restore { ino } => MonitorRequest::RestoreTrash { ino },
    };
    match send_request_with_timeout(&record.pipe_name, &request, DEFAULT_CLIENT_TIMEOUT).await? {
        MonitorResponse::Trash { entries } => {
            println!("{}", serde_json::to_string_pretty(&entries)?)
        }
        MonitorResponse::TrashRestored { entry_id } => println!("restored inode {entry_id}"),
        MonitorResponse::Error { code, message } => {
            anyhow::bail!("control error [{code}]: {message}")
        }
        other => anyhow::bail!("unexpected control response: {other:?}"),
    }
    Ok(())
}
fn require_target(ino: Option<i64>, path: Option<&str>) -> Result<()> {
    if ino.is_none() && path.is_none() {
        anyhow::bail!("pass --ino or --path");
    }
    Ok(())
}

#[derive(clap::Args, Debug)]
pub struct LocksArgs {
    /// Select the mount process.
    #[arg(long)]
    pub pid: Option<u32>,
    #[arg(long, conflicts_with = "pid")]
    pub mount: Option<String>,
    #[arg(long)]
    pub json: bool,
    /// Emit one JSON snapshot every two seconds for the desktop tray.
    #[arg(long, requires = "json")]
    pub watch: bool,
}

pub async fn run_locks(args: LocksArgs) -> Result<()> {
    let record = registry::select_instance(args.pid, args.mount.as_deref())?;
    loop {
        let reply = send_request_with_timeout(
            &record.pipe_name,
            &MonitorRequest::ListLocks,
            Duration::from_secs(4),
        )
        .await?;
        let MonitorResponse::Locks { status } = reply else {
            anyhow::bail!("lock status unavailable, check the mount version");
        };
        if status.pid != record.pid || status.started_at_ms != record.started_at_ms {
            anyhow::bail!("mount changed, reselect the instance");
        }
        if args.json {
            if writeln!(std::io::stdout(), "{}", encode_json(&status, args.watch)?).is_err() {
                break;
            }
        } else {
            println!(
                "{}  single writer: {}  partial: {}",
                status.mount_point, status.enabled, status.partial
            );
            for entry in status.entries {
                let elapsed = chrono::Utc::now()
                    .timestamp_millis()
                    .saturating_sub(entry.since_ms)
                    .max(0);
                println!(
                    "{:?}\t{}\t{}\t{}",
                    entry.state,
                    format_duration(elapsed as u64),
                    entry.owner,
                    entry.path
                );
            }
        }
        if !args.watch {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Ok(())
}

pub async fn run_status(args: StatusArgs) -> Result<()> {
    let record = registry::select_instance(args.pid, args.mount.as_deref())?;
    let interval = Duration::from_millis(args.interval_ms.max(20));
    let json = args.json;
    let all = args.all;
    let watch = args.watch;
    let stdin_is_terminal = std::io::stdout().is_terminal();

    loop {
        // `--watch --json` emits one compact JSON document per line (NDJSON);
        // a single non-watch `--json` run stays pretty-printed.
        let output = render_once(&record, json, all, watch && json).await;
        if watch {
            match output {
                Ok(output) => {
                    if json {
                        println!("{output}");
                    } else {
                        if stdin_is_terminal {
                            print!("\x1b[2J\x1b[H");
                        }
                        print!("{output}");
                        let _ = std::io::stdout().flush();
                        println!(
                            "\n(refreshing every {} ms; Ctrl-C to exit)",
                            interval.as_millis()
                        );
                    }
                }
                Err(error) => {
                    // Keep polling: a transient pipe error must not end --watch.
                    eprintln!("[status] refresh failed: {error}");
                }
            }
            tokio::time::sleep(interval).await;
        } else {
            println!("{}", output?);
            return Ok(());
        }
    }
}

fn encode_json<T: serde::Serialize>(value: &T, compact: bool) -> Result<String> {
    if compact {
        Ok(serde_json::to_string(value)?)
    } else {
        Ok(serde_json::to_string_pretty(value)?)
    }
}

async fn render_once(
    record: &InstanceRecord,
    json: bool,
    all: bool,
    compact: bool,
) -> Result<String> {
    if all {
        let response = send_request_with_timeout(
            &record.pipe_name,
            &MonitorRequest::ListUploads {
                include_completed: true,
            },
            DEFAULT_CLIENT_TIMEOUT,
        )
        .await?;
        match response {
            MonitorResponse::Uploads { payload } => {
                if json {
                    encode_json(payload.as_ref(), compact)
                } else {
                    render_human(&narrow_status(record, &payload))
                }
            }
            MonitorResponse::Error { code, message } => {
                anyhow::bail!("control error [{code}]: {message}")
            }
            other => anyhow::bail!("unexpected control response: {other:?}"),
        }
    } else {
        let response = send_request_with_timeout(
            &record.pipe_name,
            &MonitorRequest::GetStatus,
            DEFAULT_CLIENT_TIMEOUT,
        )
        .await?;
        match response {
            MonitorResponse::Status { status } => {
                if json {
                    encode_json(status.as_ref(), compact)
                } else {
                    render_human(&status)
                }
            }
            MonitorResponse::Error { code, message } => {
                anyhow::bail!("control error [{code}]: {message}")
            }
            other => anyhow::bail!("unexpected control response: {other:?}"),
        }
    }
}

/// `--all` uses the full upload payload; present it with the same header
/// renderer by narrowing it into an `InstanceStatus`.
fn narrow_status(record: &InstanceRecord, payload: &UploadsPayload) -> InstanceStatus {
    let mut active = Vec::new();
    let mut recent_finished = Vec::new();
    for file in &payload.files {
        if file.state.is_pending() {
            active.push(file.clone());
        } else {
            recent_finished.push(file.clone());
        }
    }
    InstanceStatus {
        pid: record.pid,
        version: record.version.clone(),
        mount_point: record.mount_point.clone(),
        pipe_name: record.pipe_name.clone(),
        started_at_ms: record.started_at_ms,
        uptime_ms: 0,
        cache_root: record.cache_root.clone(),
        cache_bytes: None,
        data_backend: record.data_backend.clone(),
        meta_backend: record.meta_backend.clone(),
        backend: Default::default(),
        uploads: payload.summary.clone(),
        active,
        recent_finished,
        generated_at_ms: payload.generated_at_ms,
    }
}

pub async fn run_cancel(args: CancelArgs) -> Result<()> {
    require_target(args.ino, args.path.as_deref())?;
    let record = registry::select_instance(args.pid, args.mount.as_deref())?;
    let response = send_request_with_timeout(
        &record.pipe_name,
        &MonitorRequest::CancelUpload {
            ino: args.ino,
            path: args.path.clone(),
        },
        DEFAULT_CLIENT_TIMEOUT,
    )
    .await?;
    match response {
        MonitorResponse::Cancel { result } => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("{}", format_cancel_result(&result));
            }
            if result.accepted || result.already_completed {
                Ok(())
            } else {
                anyhow::bail!("cancel was not accepted: {}", result.message)
            }
        }
        MonitorResponse::Error { code, message } => {
            anyhow::bail!("control error [{code}]: {message}")
        }
        other => anyhow::bail!("unexpected control response: {other:?}"),
    }
}

pub fn format_cancel_result(result: &CancelResult) -> String {
    let target = result
        .path
        .clone()
        .unwrap_or_else(|| format!("ino {}", result.ino));
    format!(
        "cancel {target}: accepted={} state={}{} ({})",
        result.accepted,
        phase_label(result.state),
        if result.already_completed {
            " already_completed"
        } else {
            ""
        },
        result.message
    )
}

fn phase_label(state: UploadPhase) -> &'static str {
    match state {
        UploadPhase::Writing => "writing",
        UploadPhase::Uploading => "uploading",
        UploadPhase::Committing => "committing",
        UploadPhase::Done => "done",
        UploadPhase::Failed => "failed",
        UploadPhase::Cancelling => "cancelling",
        UploadPhase::Cancelled => "cancelled",
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

pub fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let seconds = ms / 1_000;
    if seconds < 60 {
        return format!("{:.1}s", ms as f64 / 1_000.0);
    }
    let minutes = seconds / 60;
    let seconds = seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m{seconds:02}s");
    }
    let hours = minutes / 60;
    let minutes = minutes % 60;
    format!("{hours}h{minutes:02}m{seconds:02}s")
}

fn format_local_ms(ms: i64) -> String {
    if ms <= 0 {
        return "-".to_string();
    }
    match Local.timestamp_millis_opt(ms).single() {
        Some(time) => time.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        None => format!("{ms}ms"),
    }
}

fn format_local_clock(ms: i64) -> String {
    if ms <= 0 {
        return "-".to_string();
    }
    match Local.timestamp_millis_opt(ms).single() {
        Some(time) => time.format("%H:%M:%S%.3f").to_string(),
        None => format!("{ms}ms"),
    }
}

fn progress_bar(progress: f64, width: usize) -> String {
    let clamped = progress.clamp(0.0, 1.0);
    let filled = (clamped * width as f64).round() as usize;
    let filled = filled.min(width);
    format!("[{}{}]", "#".repeat(filled), "-".repeat(width - filled))
}

fn truncate_path(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars {
        return path.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let tail: String = path.chars().skip(count - keep).collect();
    format!("…{tail}")
}

fn render_upload_rows(files: &[UploadView], max_rows: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let shown = files.len().min(max_rows);
    for file in files.iter().take(shown) {
        let bar = progress_bar(file.progress, 12);
        let percent = file.progress * 100.0;
        let rate = if file.rate_bytes_per_sec > 0.0 {
            format!("{}/s", format_bytes(file.rate_bytes_per_sec as u64))
        } else {
            "-".to_string()
        };
        let eta = file
            .eta_ms
            .map(format_duration)
            .unwrap_or_else(|| "-".to_string());
        let path = file
            .path
            .clone()
            .or_else(|| file.name.clone())
            .unwrap_or_else(|| format!("ino:{}", file.ino));
        rows.push(format!(
            "{:>8}  {:<10}  {} {:>5.1}%  {:>10} / {:<10}  {:>10}  {:>11}  {:>7}  {}",
            file.ino,
            phase_label(file.state),
            bar,
            percent,
            format_bytes(file.confirmed_bytes),
            format_bytes(file.total_bytes),
            format_bytes(file.pending_upload_bytes),
            rate,
            eta,
            truncate_path(&path, 64),
        ));
    }
    if files.len() > shown {
        rows.push(format!(
            "  ... {} more (use --all to list all; or --json)",
            files.len() - shown
        ));
    }
    rows
}

fn uploads_header(summary: &UploadsSummary) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "  uploads  : active={} pending={} (writing={} uploading={} committing={}) failed={} cancelled={}",
        summary.active,
        summary.pending,
        summary.writing,
        summary.uploading,
        summary.committing,
        summary.failed,
        summary.cancelled,
    ));
    lines.push(format!(
        "             confirmed={} / total={} ({:.1}%)  pending={}  inflight={}  staged={}",
        format_bytes(summary.confirmed_bytes),
        format_bytes(summary.total_bytes),
        summary.progress * 100.0,
        format_bytes(summary.pending_upload_bytes),
        format_bytes(summary.inflight_bytes),
        format_bytes(summary.staged_bytes),
    ));
    lines.push(format!(
        "             completed_total={} finished_recent={} last_upload_done={} last_completed={} all_done={}",
        summary.completed_total,
        summary.finished_recent,
        format_local_clock(summary.last_upload_done_at_ms.unwrap_or(0)),
        format_local_clock(summary.last_completed_at_ms.unwrap_or(0)),
        summary
            .all_done_at_ms
            .map(format_local_clock)
            .unwrap_or_else(|| "-".to_string()),
    ));
    if let Some(error) = &summary.last_error {
        lines.push(format!("             last_error: {error}"));
    }
    lines
}

pub fn render_human(status: &InstanceStatus) -> Result<String> {
    let mut out = String::new();
    let started = if status.started_at_ms > 0 {
        format_local_ms(status.started_at_ms)
    } else {
        "-".to_string()
    };
    out.push_str("BrewFS WinFsp upload monitor\n");
    out.push_str(&format!(
        "  instance : pid {}  mount {}  version {}\n",
        status.pid, status.mount_point, status.version
    ));
    out.push_str(&format!(
        "  uptime   : {}  started {}\n",
        format_duration(status.uptime_ms),
        started
    ));
    let backend_health = if status.backend.meta_ok {
        format!(
            "ok {}",
            status
                .backend
                .meta_latency_ms
                .map(format_duration)
                .unwrap_or_else(|| "-".to_string())
        )
    } else {
        format!(
            "unreachable ({})",
            status
                .backend
                .meta_error
                .clone()
                .unwrap_or_else(|| "probe failed".to_string())
        )
    };
    out.push_str(&format!(
        "  backends : data={}  meta={}  meta_health={}\n",
        status.data_backend, status.meta_backend, backend_health
    ));
    if let Some(cache_root) = &status.cache_root {
        let size = status
            .cache_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "?".to_string());
        out.push_str(&format!("  cache    : {cache_root} ({size})\n"));
    }
    for line in uploads_header(&status.uploads) {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str("  generated: ");
    out.push_str(&format_local_ms(status.generated_at_ms));
    out.push('\n');

    out.push_str("\nActive uploads:\n");
    if status.active.is_empty() {
        out.push_str("  (none)\n");
    } else {
        out.push_str(&format!(
            "  {:>8}  {:<10}  {} {:>6}  {:>10} / {:<10}  {:>10}  {:>11}  {:>7}  {}\n",
            "INO",
            "STATE",
            "PROGRESS             ",
            " ",
            "CONFIRMED",
            "TOTAL",
            "PENDING",
            "RATE",
            "ETA",
            "PATH"
        ));
        for row in render_upload_rows(&status.active, 200) {
            out.push_str("  ");
            out.push_str(&row);
            out.push('\n');
        }
    }
    if !status.recent_finished.is_empty() {
        out.push_str("\nRecent finished:\n");
        out.push_str(&format!(
            "  {:>8}  {:<10}  {} {:>6}  {:>10} / {:<10}  {:>10}  {:>11}  {:>7}  {}\n",
            "INO",
            "STATE",
            "PROGRESS             ",
            " ",
            "CONFIRMED",
            "TOTAL",
            "PENDING",
            "RATE",
            "ETA",
            "PATH"
        ));
        for row in render_upload_rows(&status.recent_finished, 20) {
            out.push_str("  ");
            out.push_str(&row);
            out.push('\n');
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winfsp::control::protocol::{BackendHealth, UploadSlicesView, UploadsSummary};

    fn sample_view(ino: i64, state: UploadPhase, progress: f64) -> UploadView {
        UploadView {
            ino,
            path: Some(format!("/batch/small-{ino:03}.bin")),
            name: Some(format!("small-{ino:03}.bin")),
            state,
            logical_size: 1000,
            committed_size: 500,
            total_bytes: 1000,
            confirmed_bytes: (progress * 1000.0) as u64,
            uploaded_bytes: (progress * 1000.0) as u64,
            pending_upload_bytes: 1000 - (progress * 1000.0) as u64,
            inflight_bytes: 0,
            staged_bytes: 0,
            written_bytes: 500,
            progress,
            rate_bytes_per_sec: 512_000.0,
            eta_ms: Some(1000),
            chunks: 1,
            slices: UploadSlicesView {
                writable: 0,
                readonly: 1,
                uploaded: 0,
                failed: 0,
                committed: 0,
            },
            metadata_committed: false,
            active_handles: true,
            last_error: None,
            started_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_500,
            upload_done_at_ms: None,
            completed_at_ms: None,
            finished_at_ms: None,
        }
    }

    #[test]
    fn trash_args_select_mount_and_entry() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(flatten)]
            trash: TrashArgs,
        }
        let list = Command::try_parse_from(["trash", "list", "--mount", "Z:"])
            .unwrap()
            .trash;
        assert_eq!(list.mount.as_deref(), Some("Z:"));
        assert!(matches!(list.action, TrashAction::List));
        let restore = Command::try_parse_from(["trash", "restore", "--pid", "50", "--ino", "42"])
            .unwrap()
            .trash;
        assert_eq!(restore.pid, Some(50));
        assert!(matches!(restore.action, TrashAction::Restore { ino: 42 }));
        assert!(Command::try_parse_from(["trash", "restore"]).is_err());
    }

    #[test]
    fn format_bytes_uses_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(75_544), "73.8 KB");
        assert_eq!(format_bytes(51_560_355), "49.2 MB");
        assert_eq!(format_bytes(1_073_741_824), "1.00 GB");
    }

    #[test]
    fn format_duration_is_compact() {
        assert_eq!(format_duration(500), "500ms");
        assert_eq!(format_duration(2_059), "2.1s");
        assert_eq!(format_duration(75_000), "1m15s");
        assert_eq!(format_duration(3_725_000), "1h02m05s");
    }

    #[test]
    fn progress_bar_clamps() {
        assert_eq!(progress_bar(0.0, 8), "[--------]");
        assert_eq!(progress_bar(0.5, 8), "[####----]");
        assert_eq!(progress_bar(1.5, 8), "[########]");
    }

    #[test]
    fn truncate_path_keeps_tail() {
        assert_eq!(truncate_path("/a/b.bin", 10), "/a/b.bin");
        let truncated = truncate_path("/very/long/directory/name/file.bin", 14);
        assert_eq!(truncated.chars().count(), 14);
        assert!(truncated.ends_with("file.bin"));
        assert!(truncated.starts_with('…'));
    }

    #[test]
    fn human_render_contains_progress_and_states() {
        let status = InstanceStatus {
            pid: 25576,
            version: "0.1.2".to_string(),
            mount_point: r"C:\Users\Lenovo\Desktop\BrewFS-Test".to_string(),
            pipe_name: r"\\.\pipe\brewfs-winfsp-25576".to_string(),
            started_at_ms: 1_700_000_000_000,
            uptime_ms: 5_000,
            cache_root: Some(r"D:\cache".to_string()),
            cache_bytes: Some(1024),
            data_backend: "s3:bucket@endpoint".to_string(),
            meta_backend: "redis://host:6379/8".to_string(),
            backend: BackendHealth {
                meta_ok: true,
                meta_latency_ms: Some(2),
                meta_error: None,
                checked_at_ms: 1_700_000_005_000,
            },
            uploads: UploadsSummary {
                window_ms: 60_000,
                active: 1,
                pending: 1,
                writing: 0,
                uploading: 1,
                committing: 0,
                failed: 0,
                cancelled: 0,
                completed_total: 3,
                finished_recent: 3,
                total_bytes: 1000,
                confirmed_bytes: 500,
                pending_upload_bytes: 500,
                inflight_bytes: 0,
                staged_bytes: 0,
                progress: 0.5,
                last_upload_done_at_ms: None,
                last_completed_at_ms: Some(1_700_000_004_000),
                all_done_at_ms: None,
                last_error: None,
            },
            active: vec![sample_view(1, UploadPhase::Uploading, 0.5)],
            recent_finished: vec![sample_view(2, UploadPhase::Done, 1.0)],
            generated_at_ms: 1_700_000_005_000,
        };
        let text = render_human(&status).expect("render");
        assert!(text.contains("pid 25576"));
        assert!(text.contains("uploading"));
        assert!(text.contains("Active uploads:"));
        assert!(text.contains("Recent finished:"));
        assert!(text.contains("50.0%"));
        assert!(text.contains("small-001.bin"));
    }

    #[test]
    fn narrow_status_splits_active_and_finished() {
        let record = InstanceRecord::new(
            1,
            "v",
            r"C:\m",
            r"\\.\pipe\brewfs-winfsp-1",
            0,
            None,
            "d",
            "m",
        );
        let payload = UploadsPayload {
            generated_at_ms: 0,
            summary: UploadsSummary {
                window_ms: 60_000,
                active: 1,
                pending: 1,
                writing: 0,
                uploading: 1,
                committing: 0,
                failed: 0,
                cancelled: 0,
                completed_total: 1,
                finished_recent: 1,
                total_bytes: 0,
                confirmed_bytes: 0,
                pending_upload_bytes: 0,
                inflight_bytes: 0,
                staged_bytes: 0,
                progress: 0.0,
                last_upload_done_at_ms: None,
                last_completed_at_ms: None,
                all_done_at_ms: None,
                last_error: None,
            },
            files: vec![
                sample_view(1, UploadPhase::Uploading, 0.5),
                sample_view(2, UploadPhase::Done, 1.0),
            ],
        };
        let status = narrow_status(&record, &payload);
        assert_eq!(status.active.len(), 1);
        assert_eq!(status.recent_finished.len(), 1);
    }
}
