//! Discovery records for running WinFsp mounts.
//!
//! Each mount process writes `%LOCALAPPDATA%\brewfs\winfsp\<pid>.json` with
//! the mount point and named-pipe name. The `brewfs-winfsp status`/`cancel`
//! CLI reads these records to find the live control pipe. Stale records from
//! dead processes are pruned on read.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::winfsp::control::protocol::default_pipe_name;

/// One running WinFsp mount instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRecord {
    pub pid: u32,
    pub version: String,
    pub mount_point: String,
    pub pipe_name: String,
    pub started_at_ms: i64,
    pub cache_root: Option<String>,
    pub data_backend: String,
    pub meta_backend: String,
}

impl InstanceRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pid: u32,
        version: impl Into<String>,
        mount_point: impl Into<String>,
        pipe_name: impl Into<String>,
        started_at_ms: i64,
        cache_root: Option<String>,
        data_backend: impl Into<String>,
        meta_backend: impl Into<String>,
    ) -> Self {
        let pipe_name = pipe_name.into();
        let pipe_name = if pipe_name.is_empty() {
            default_pipe_name(pid)
        } else {
            pipe_name
        };
        Self {
            pid,
            version: version.into(),
            mount_point: mount_point.into(),
            pipe_name,
            started_at_ms,
            cache_root,
            data_backend: data_backend.into(),
            meta_backend: meta_backend.into(),
        }
    }

    /// Persist the record atomically (write to a temporary file, then rename).
    pub fn write(&self) -> Result<()> {
        let dir = runtime_dir();
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let path = record_path(self.pid);
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, data).with_context(|| format!("write {}", tmp.display()))?;
        if let Err(error) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(error).with_context(|| format!("rename {}", path.display()));
        }
        Ok(())
    }

    /// Remove this process's record (best effort; used during unmount).
    pub fn remove(&self) {
        remove_record(self.pid);
    }
}

/// Root directory for WinFsp mount discovery records.
pub fn runtime_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("brewfs")
        .join("winfsp")
}

pub fn record_path(pid: u32) -> PathBuf {
    runtime_dir().join(format!("{pid}.json"))
}

pub fn remove_record(pid: u32) {
    let path = record_path(pid);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "remove WinFsp instance record failed");
        }
    }
}

/// Whether `pid` names a live Windows process.
pub fn pid_is_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        windows_pid::matches(pid, 0)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        true
    }
}

#[cfg(windows)]
mod windows_pid {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::FILETIME;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut FILETIME,
            exit: *mut FILETIME,
            kernel: *mut FILETIME,
            user: *mut FILETIME,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_ACCESS_DENIED: u32 = 5;

    pub(super) fn matches(pid: u32, started_at_ms: i64) -> bool {
        if pid == 0 {
            return false;
        }
        // SAFETY: OpenProcess is a plain Win32 API; the handle is closed before
        // returning. A null handle with ERROR_ACCESS_DENIED still means the
        // process exists but belongs to a more privileged context.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let known = started_at_ms > 0
                && GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0;
            CloseHandle(handle);
            // A crash may leave a record behind. Windows can reuse the PID
            // even for an unrelated process before the next discovery pass.
            let ticks =
                (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
            let created_ms = (ticks / 10_000) as i64 - 11_644_473_600_000;
            !known || created_ms <= started_at_ms
        }
    }
}

fn read_record(path: &Path) -> Result<InstanceRecord> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let record: InstanceRecord = serde_json::from_slice(&raw)?;
    Ok(record)
}

/// List live instances, pruning records whose process is gone.
pub fn list_instances() -> Vec<InstanceRecord> {
    let dir = runtime_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let record = match read_record(&path) {
            Ok(record) => record,
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "ignoring unreadable WinFsp instance record");
                continue;
            }
        };
        #[cfg(windows)]
        if !windows_pid::matches(record.pid, record.started_at_ms) {
            // Do not remove a record that the new process may be replacing.
            if !pid_is_alive(record.pid) {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        records.push(record);
    }
    records.sort_by_key(|record| record.pid);
    records
}

/// Normalize a Windows mount point for comparison (case-insensitive, no
/// trailing separator; drive letters keep their colon).
fn normalize_mount_point(mount_point: &str) -> String {
    mount_point
        .trim()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

/// Pick the instance addressed by `--pid` / `--mount` (or the only running
/// instance when neither is given).
pub fn select_instance(pid: Option<u32>, mount_point: Option<&str>) -> Result<InstanceRecord> {
    let mut records = list_instances();
    if let Some(pid) = pid {
        return records
            .drain(..)
            .find(|record| record.pid == pid)
            .ok_or_else(|| anyhow!("no running brewfs-winfsp instance with pid {pid}"));
    }
    if let Some(mount_point) = mount_point {
        let wanted = normalize_mount_point(mount_point);
        let matches: Vec<InstanceRecord> = records
            .into_iter()
            .filter(|record| normalize_mount_point(&record.mount_point) == wanted)
            .collect();
        return match matches.len() {
            0 => Err(anyhow!(
                "no running brewfs-winfsp instance mounted at {mount_point}"
            )),
            1 => Ok(matches.into_iter().next().expect("single match")),
            _ => Err(anyhow!(
                "multiple brewfs-winfsp instances mounted at {mount_point}"
            )),
        };
    }
    match records.len() {
        0 => Err(anyhow!(
            "no running brewfs-winfsp instance found (records: {})",
            runtime_dir().display()
        )),
        1 => Ok(records.remove(0)),
        _ => {
            let list = records
                .iter()
                .map(|record| format!("pid={} mount={}", record.pid, record.mount_point))
                .collect::<Vec<_>>()
                .join(", ");
            Err(anyhow!(
                "multiple brewfs-winfsp instances are running; pass --pid or --mount ({list})"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mount_point_is_case_insensitive_and_strips_separators() {
        assert_eq!(
            normalize_mount_point(r"C:\Users\Lenovo\Desktop\BrewFS-Test\"),
            normalize_mount_point(r"c:\users\lenovo\desktop\brewfs-test")
        );
        assert_eq!(normalize_mount_point("Z:"), "z:");
        assert_eq!(normalize_mount_point("Z:\\"), "z:");
    }

    #[test]
    fn instance_record_json_roundtrip() {
        let record = InstanceRecord::new(
            42,
            "0.1.2",
            r"C:\mnt",
            default_pipe_name(42),
            1_700_000_000_000,
            Some(r"D:\cache".to_string()),
            "s3:bucket@endpoint",
            "redis:host:6379/8",
        );
        let json = serde_json::to_string(&record).unwrap();
        let decoded: InstanceRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(record, decoded);
        assert_eq!(decoded.pipe_name, r"\\.\pipe\brewfs-winfsp-42");
    }

    #[test]
    fn empty_pipe_name_falls_back_to_pid_pipe() {
        let record = InstanceRecord::new(7, "v", r"C:\m", "", 0, None, "d", "m");
        assert_eq!(record.pipe_name, r"\\.\pipe\brewfs-winfsp-7");
    }
}
