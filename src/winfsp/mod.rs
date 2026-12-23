//! Windows native mount support through [WinFsp](https://winfsp.dev).
//!
//! This module is the Windows counterpart of `src/fuse`: it exposes the same
//! BrewFS `VFS` (through the path-based `crate::fs::FileSystem` layer) to the
//! WinFsp user-mode file system host instead of the Linux FUSE protocol.
//!
//! The feature is additive: enabling `winfsp` on Linux does not change the
//! default (FUSE) build, and the code below is only compiled for Windows.

pub mod control;
pub(crate) mod monitor;
mod peer_locks;
use crate::winfsp_security as security;
pub use crate::winfsp_security::permission;
pub mod service;
pub mod setup;
pub mod tray;
mod writers;

use crate::winfsp_data as data;
use crate::winfsp_versions::Document;
use std::ffi::{OsStr, c_void};
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use winfsp::filesystem::StreamInfo;

use tokio::runtime::Handle;
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};
use winfsp::{FspError, U16CStr};

use crate::chunk::store::BlockStore;
use crate::fs::{FileStat, FileSystem, OpenFlags};
use crate::meta::MetaStore;
use crate::meta::layer::MetaLayer;
use crate::meta::store::{FileAttr, FileType, SetAttrFlags, SetAttrRequest};
use crate::winfsp::control::protocol::default_pipe_name;
use crate::winfsp::control::server::ControlHandler;
use crate::winfsp::monitor::{FsUploadSource, InstanceInfo, PathRegistry, UploadMonitor};

// Windows file attribute flags (winnt.h).
const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;

// Windows create options / access rights used by WinFsp.
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;
const DELETE_ACCESS: u32 = 0x0001_0000;
const FILE_READ_DATA: u32 = 0x0000_0001;
const FILE_WRITE_DATA: u32 = 0x0000_0002;
const FILE_APPEND_DATA: u32 = 0x0000_0004;
const FILE_READ_EA: u32 = 0x0000_0008;
const FILE_WRITE_EA: u32 = 0x0000_0010;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_READ: u32 = 0x8000_0000;

// Cleanup flags (FspCleanupFlags).
const FSP_CLEANUP_DELETE: u32 = 0x0000_0001;

// NTSTATUS values.
const STATUS_OBJECT_NAME_INVALID: u32 = 0xC000_0033;
const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
const STATUS_OBJECT_NAME_COLLISION: u32 = 0xC000_0035;
const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
const STATUS_SHARING_VIOLATION: u32 = 0xC000_0043;
const STATUS_REVISION_MISMATCH: u32 = 0xC000_0059;
const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
const STATUS_NOT_A_DIRECTORY: u32 = 0xC000_0103;
const STATUS_DIRECTORY_NOT_EMPTY: u32 = 0xC000_0101;
const STATUS_CANCELLED: u32 = 0xC000_0120;
const STATUS_DISK_FULL: u32 = 0xC000_007F;
const STATUS_END_OF_FILE: u32 = 0xC000_0011;
const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;

/// 100ns intervals between 1601-01-01 (Windows FILETIME epoch) and the Unix
/// epoch.
const FILETIME_UNIX_EPOCH_OFFSET: i64 = 116_444_736_000_000_000;

fn env_u32(name: &str, default_value: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(default_value)
}

fn meta_ttl_ms() -> u32 {
    match env_u32("BREWFS_META_CACHE_TTL_MS", 5000) {
        0 => 5000,
        ttl => ttl,
    }
}

fn fsp_from_io(error: io::Error) -> FspError {
    match error.kind() {
        ErrorKind::NotFound => FspError::NTSTATUS(STATUS_OBJECT_NAME_NOT_FOUND as i32),
        ErrorKind::PermissionDenied => FspError::NTSTATUS(STATUS_ACCESS_DENIED as i32),
        ErrorKind::AlreadyExists => FspError::NTSTATUS(STATUS_OBJECT_NAME_COLLISION as i32),
        ErrorKind::InvalidInput => FspError::NTSTATUS(STATUS_INVALID_PARAMETER as i32),
        ErrorKind::InvalidFilename => FspError::NTSTATUS(STATUS_OBJECT_NAME_INVALID as i32),
        ErrorKind::IsADirectory => FspError::NTSTATUS(STATUS_FILE_IS_A_DIRECTORY as i32),
        ErrorKind::NotADirectory => FspError::NTSTATUS(STATUS_NOT_A_DIRECTORY as i32),
        ErrorKind::DirectoryNotEmpty => FspError::NTSTATUS(STATUS_DIRECTORY_NOT_EMPTY as i32),
        ErrorKind::FileTooLarge => FspError::NTSTATUS(0xC0000904u32 as i32),
        ErrorKind::Unsupported => FspError::NTSTATUS(0xC00000BBu32 as i32),
        ErrorKind::StorageFull => FspError::NTSTATUS(STATUS_DISK_FULL as i32),
        ErrorKind::UnexpectedEof => FspError::NTSTATUS(STATUS_END_OF_FILE as i32),
        other => FspError::IO(other),
    }
}

fn unix_nanos_to_filetime(nanos: i64) -> u64 {
    let intervals = nanos.div_euclid(100);
    (intervals + FILETIME_UNIX_EPOCH_OFFSET).max(0) as u64
}

fn filetime_to_unix_nanos(filetime: u64) -> i64 {
    if filetime == 0 {
        return 0;
    }
    (filetime as i64 - FILETIME_UNIX_EPOCH_OFFSET) * 100
}

fn now_filetime() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    unix_nanos_to_filetime(nanos)
}

fn attributes_for(stat: &FileStat) -> u32 {
    let mut attributes = if stat.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_ARCHIVE
    };
    if !stat.is_dir() && stat.mode() & 0o222 == 0 {
        attributes |= FILE_ATTRIBUTE_READONLY;
    }
    if stat.attr().kind == FileType::File && stat.attr().blocks < stat.size().div_ceil(512) {
        attributes |= 0x200; // FILE_ATTRIBUTE_SPARSE_FILE
    }
    attributes
}

fn file_info_from_stat(stat: &FileStat) -> FileInfo {
    FileInfo {
        file_attributes: attributes_for(stat),
        reparse_tag: 0,
        allocation_size: stat
            .attr()
            .blocks
            .saturating_mul(512)
            .min(stat.size())
            .div_ceil(4096)
            * 4096,
        file_size: stat.size(),
        creation_time: unix_nanos_to_filetime(stat.attr().ctime),
        last_access_time: unix_nanos_to_filetime(stat.attr().atime),
        last_write_time: unix_nanos_to_filetime(stat.attr().mtime),
        change_time: unix_nanos_to_filetime(stat.attr().ctime),
        index_number: stat.inode().max(0) as u64,
        hard_links: stat.nlink(),
        ea_size: 0,
    }
}

fn apply_attributes(info: &mut FileInfo, attrs: u32) {
    info.file_attributes |= attrs;
    if attrs & data::REPARSE != 0 {
        info.reparse_tag = data::LINK_TAG;
    }
}

fn streams_enabled<S: BlockStore + Send + Sync + 'static>(
    fs: &FileSystem<S, dyn MetaStore>,
) -> bool {
    env_u32("BREWFS_WINFSP_NAMED_STREAMS", 0) == 1 && fs.meta_layer().store().supports_xattr_cas()
}

/// Convert a WinFsp (UTF-16, backslash separated) path into the POSIX-style
/// absolute path used by [`FileSystem`].
fn vfs_path(name: &U16CStr) -> String {
    let raw = name.to_string_lossy();
    let mut parts: Vec<&str> = Vec::new();
    for component in raw.split(['\\', '/']) {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn join_vfs_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

fn directory_capacity(entries: &[(String, FileStat)]) -> u32 {
    let base = std::mem::size_of::<DirInfo<0>>() as u64;
    let mut total = 4096u64;
    for name in [".", ".."] {
        total = total.saturating_add(base + name.encode_utf16().count() as u64 * 2 + 8);
    }
    for (name, _) in entries {
        total = total.saturating_add(base + name.encode_utf16().count() as u64 * 2 + 8);
    }
    total.min(u32::MAX as u64) as u32
}

fn is_wildcard(pattern: &str) -> bool {
    pattern.is_empty() || pattern == "*" || pattern == "*.*"
}

/// Case-insensitive wildcard match for the `pattern` argument of
/// `ReadDirectory` (`*` and `?`).
fn matches_wildcard(pattern: &str, name: &str) -> bool {
    if is_wildcard(pattern) {
        return true;
    }
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let (mut p, mut n) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((star_p, star_n)) = star {
            p = star_p + 1;
            n = star_n + 1;
            star = Some((star_p, star_n + 1));
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Open handle state for a file or directory.
pub struct WinFile<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    path: StdMutex<String>,
    ino: i64,
    is_dir: bool,
    dir_buffer: DirBuffer,
    delete_on_close: AtomicBool,
    stream: Option<data::Stream>,
    writable: bool,
    writer: StdMutex<Option<writers::Permit>>,
    editor: u32,
    opened: std::time::Instant,
    observed: AtomicBool,
    modified: AtomicBool,
    stream_error: StdMutex<Option<ErrorKind>>,
    pending_cleanup: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    attributes: AtomicU32,
    handle: StdMutex<Option<crate::fs::File<S, dyn MetaStore>>>,
}

impl<S> WinFile<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    // A provider can split one logical stream write into multiple calls.
    // Report a rejected fragment again on flush, scoped to this handle only.
    fn stream_result<T>(&self, result: io::Result<T>) -> winfsp::Result<T> {
        result.map_err(|error| {
            *self.stream_error.lock().expect("stream error lock") = Some(error.kind());
            fsp_from_io(error)
        })
    }

    fn path(&self) -> String {
        self.path.lock().expect("path lock").clone()
    }

    fn set_path(&self, path: String) {
        *self.path.lock().expect("path lock") = path;
    }
}

// Each Windows user mounts under one role. Windows DACLs supplement
// the mount capabilities and POSIX checks.

/// WinFsp file system context backed by a BrewFS volume.
pub struct WinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    fs: Arc<FileSystem<S, dyn MetaStore>>,
    runtime: Handle,
    permissions: u32,
    streams: bool,
    writers: Option<Arc<writers::Writers>>,
    /// Best-effort inode -> VFS path map for the upload monitor.
    paths: Arc<PathRegistry>,
}

impl<S> WinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    pub(crate) fn new(
        fs: Arc<FileSystem<S, dyn MetaStore>>,
        runtime: Handle,
        permissions: u32,
        paths: Arc<PathRegistry>,
    ) -> Self {
        let store = fs.meta_layer().store();
        let writers = (store.name() == "redis-meta-store"
            && env_u32("BREWFS_WINFSP_SINGLE_WRITER", 1) != 0)
            .then(|| Arc::new(writers::Writers::new(store)));
        Self {
            writers,
            streams: streams_enabled(&fs),
            fs,
            runtime,
            permissions,
            paths,
        }
    }

    fn reserve_writer(&self, ino: i64, path: &str) -> winfsp::Result<Option<writers::Permit>> {
        let Some(writers) = &self.writers else {
            return Ok(None);
        };
        self.block(writers.acquire(ino))
            .map_err(|error| match error {
                crate::meta::store::MetaError::LockConflict { .. } => {
                    writers.conflicts.record(ino, path);
                    FspError::NTSTATUS(STATUS_SHARING_VIOLATION as i32)
                }
                other => fsp_from_io(crate::fs::meta_error_to_io("writer lock", other)),
            })?;
        Ok(Some(writers::Permit::new(
            writers.clone(),
            self.runtime.clone(),
            ino,
        )))
    }

    // WinFsp's Close and Cleanup callbacks cannot return an error. Preserve
    // the diagnostic even when the application did not request Flush.
    fn close_handle(&self, context: &WinFile<S>) {
        if let Some(mut file) = context.handle.lock().expect("handle lock").take() {
            if let Some(upload) = context.pending_cleanup.lock().expect("cleanup lock").take() {
                let ino = context.ino;
                // The handle is still registered while publication is pending.
                // Running a second synchronous flush here defeats the Cleanup
                // deadline and can tie up all WinFsp dispatcher threads.
                let writer = context.writer.lock().expect("writer lock").take();
                self.runtime.spawn(async move {
                    let _writer = writer;
                    if let Err(error) = upload.await {
                        tracing::warn!(ino, %error, "WinFsp cleanup task failed");
                    }
                    if let Err(error) = file.close().await {
                        tracing::warn!(ino, %error, "WinFsp deferred close failed");
                    }
                });
                return;
            }
            // A reader must not wait for another handle's upload.
            if context.writable
                && context.stream.is_none()
                && !self.fs.upload_cancelled(context.ino)
                && let Err(error) = self.block(file.flush())
            {
                tracing::warn!(ino=context.ino,%error,"WinFsp final flush failed");
            }
            if let Err(error) = self.block(file.close()) {
                tracing::warn!(ino=context.ino,%error,"WinFsp close failed");
            }
        }
    }

    fn document(&self, pid: u32, path: &str) -> Document {
        Document::new(pid, path, self.fs.meta_layer().options().case_insensitive)
    }

    // Only called from synchronous WinFsp create/open and rename callbacks.
    // Capture the origin here: later cached I/O can run in a system process.
    fn editor(&self) -> u32 {
        if self.writers.is_none() {
            return 0;
        }
        // SAFETY: the dispatcher owns a live create or rename request.
        unsafe { winfsp_sys::FspFileSystemOperationProcessIdF() }
    }

    fn check_version(&self, pid: u32, path: &str, ino: i64) -> winfsp::Result<()> {
        if let Some(writers) = &self.writers
            && pid != 0
            && !self
                .block(writers.versions.matches(
                    self.fs.meta_layer().store().as_ref(),
                    &self.document(pid, path),
                    ino,
                ))
                .map_err(|e| fsp_from_io(crate::fs::meta_error_to_io(path, e)))?
        {
            writers.conflicts.stale(ino, path);
            return Err(FspError::NTSTATUS(STATUS_REVISION_MISMATCH as i32));
        }
        Ok(())
    }

    fn remember_path(&self, ino: i64, path: &str) {
        self.paths.insert(ino, path);
    }

    fn require(&self, permission: u32) -> winfsp::Result<()> {
        if self.permissions & permission == permission {
            Ok(())
        } else {
            Err(FspError::NTSTATUS(STATUS_ACCESS_DENIED as i32))
        }
    }

    fn block<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn resolve_name(&self, name: &U16CStr) -> winfsp::Result<(String, Option<String>)> {
        let raw = vfs_path(name);
        let (base, stream) = data::split(&raw).map_err(fsp_from_io)?;
        if stream.is_some() && !self.streams {
            return Err(fsp_from_io(ErrorKind::Unsupported.into()));
        }
        let path = self
            .block(self.fs.winfsp_path(base.to_owned()))
            .map_err(fsp_from_io)?;
        Ok((path, stream.map(str::to_owned)))
    }

    fn security(
        &self,
        ino: i64,
        directory: bool,
        buffer: Option<&mut [c_void]>,
    ) -> winfsp::Result<u64> {
        let sd = self
            .block(security::read(
                self.fs.meta_layer(),
                ino,
                self.permissions,
                directory,
            ))
            .map_err(fsp_from_io)?;
        security::copy_descriptor(&sd, buffer)
            .ok_or(FspError::NTSTATUS(STATUS_BUFFER_OVERFLOW as i32))
    }
    fn handle_stat(&self, context: &WinFile<S>) -> winfsp::Result<FileStat> {
        self.block(self.fs.winfsp_handle_stat(context.ino))
            .map_err(fsp_from_io)
    }

    fn lstat(&self, path: &str) -> winfsp::Result<FileStat> {
        self.block(self.fs.lstat(path)).map_err(fsp_from_io)
    }

    fn synthetic_entry(&self, name: &str, ino: i64, kind: FileType) -> FileStat {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let mode = match kind {
            FileType::Dir => 0o040755,
            FileType::Symlink => 0o120777,
            _ => 0o100644,
        };
        FileStat::new(
            name.to_string(),
            ino,
            FileAttr {
                ino,
                size: 0,
                blocks: 0,
                kind,
                mode,
                rdev: 0,
                uid: 0,
                gid: 0,
                atime: now,
                mtime: now,
                ctime: now,
                nlink: 1,
            },
        )
    }

    /// Enumerate one directory, resolving attributes for every child.
    fn list_dir(&self, path: &str) -> winfsp::Result<Vec<(String, FileStat)>> {
        let entries = self.block(self.fs.readdir(path)).map_err(fsp_from_io)?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let child = join_vfs_path(path, &entry.name);
            match self.block(self.fs.lstat(&child)) {
                Ok(stat) => out.push((entry.name, stat)),
                Err(_) => out.push((
                    entry.name.clone(),
                    self.synthetic_entry(&entry.name, entry.ino, entry.kind),
                )),
            }
        }
        Ok(out)
    }

    fn attributes(&self, ino: i64) -> winfsp::Result<u32> {
        let flags = self
            .block(data::attributes(self.fs.meta_layer(), &[ino]))
            .map_err(fsp_from_io)?;
        Ok(flags[0])
    }

    fn copy_link(&self, ino: i64, buffer: &mut [u8]) -> winfsp::Result<u64> {
        let link = self
            .block(data::link(self.fs.meta_layer(), ino))
            .map_err(fsp_from_io)?
            .ok_or(FspError::NTSTATUS(0xc0000275u32 as i32))?;
        let out = buffer
            .get_mut(..link.len())
            .ok_or(FspError::NTSTATUS(STATUS_BUFFER_OVERFLOW as i32))?;
        out.copy_from_slice(&link);
        Ok(link.len() as u64)
    }

    fn change_attributes(
        &self,
        context: &WinFile<S>,
        bits: u32,
        replace: bool,
    ) -> winfsp::Result<()> {
        let old = self.attributes(context.ino)?;
        let attrs = (if replace { 0 } else { old }) | (bits & data::MASK) | (old & data::REPARSE);
        if attrs != old {
            self.block(data::set_attributes(
                self.fs.meta_layer(),
                context.ino,
                attrs,
            ))
            .map_err(fsp_from_io)?;
        }
        context.attributes.store(attrs, Ordering::Release);
        Ok(())
    }

    fn open_context(
        &self,
        path: String,
        name: Option<&str>,
        granted_access: u32,
        create_options: u32,
        creating: Option<u32>,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<WinFile<S>> {
        // Named streams use an existing ordinary handle for VFS permission
        // checks. Never pass create/truncate flags through to the base file.
        let (read, write) = requested_access(granted_access);
        let writable = if creating.is_some() {
            create_options & FILE_DIRECTORY_FILE == 0
        } else {
            write
        };
        let create = creating.is_some() && writable && name.is_none();
        let flags = OpenFlags {
            read,
            write: writable,
            create,
            exclusive: create,
            ..OpenFlags::read_only()
        };
        let delete_on_close = create_options & FILE_DELETE_ON_CLOSE != 0;
        let opened = std::time::Instant::now();
        let (stat, file) = match self.block(self.fs.open(&path, flags)) {
            Ok(file) => (file.info().clone(), Some(file)),
            Err(e)
                if !flags.create
                    && name.is_none()
                    && matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::IsADirectory) =>
            {
                let stat = self.lstat(&path)?;
                if !stat.is_dir() {
                    return Err(fsp_from_io(e));
                }
                (stat, None)
            }
            Err(e) => return Err(fsp_from_io(e)),
        };
        let ino = stat.inode();
        // Open itself does not truncate. Acquire before any overwrite,
        // stream creation or attribute mutation is allowed.
        let writer = if file.is_some() && (writable || delete_on_close) {
            self.reserve_writer(ino, &path)?
        } else {
            None
        };
        let editor = if file.is_some() && name.is_none() {
            self.editor()
        } else {
            0
        };
        // ReplaceFileW can open the old document with READ | DELETE, then
        // rename it away or mark it for deletion before moving the draft.
        // Reject a stale open before internal reads can look like a reload.
        // Delete-only handles take their writer permit at the mutation.
        if editor != 0 && !flags.create && (writer.is_some() || granted_access & DELETE_ACCESS != 0)
        {
            self.check_version(editor, &path, ino)?;
        }
        let attrs = match creating {
            Some(bits) if name.is_none() => {
                let attrs = if bits == u32::MAX {
                    0
                } else {
                    bits & data::MASK
                };
                if attrs != 0 {
                    self.block(data::set_attributes(self.fs.meta_layer(), ino, attrs))
                        .map_err(fsp_from_io)?;
                }
                attrs
            }
            _ => self.attributes(ino)?,
        };
        let mut info = file_info_from_stat(&stat);
        apply_attributes(&mut info, attrs);
        let stream = if let Some(name) = name {
            if stat.is_dir() {
                return Err(fsp_from_io(ErrorKind::IsADirectory.into()));
            }
            let (stream, size) = self
                .block(data::Stream::open(
                    self.fs.meta_layer(),
                    ino,
                    name,
                    creating.is_some(),
                ))
                .map_err(fsp_from_io)?;
            info.file_size = size;
            info.allocation_size = size.div_ceil(4096) * 4096;
            Some(stream)
        } else {
            None
        };
        *file_info.as_mut() = info;
        if file.is_some() && stream.is_none() {
            self.remember_path(ino, &path);
        }
        Ok(WinFile {
            path: StdMutex::new(path),
            ino,
            is_dir: stat.is_dir(),
            stream,
            writable,
            writer: StdMutex::new(writer),
            editor,
            opened,
            observed: AtomicBool::new(false),
            modified: AtomicBool::new(false),
            stream_error: StdMutex::new(None),
            pending_cleanup: StdMutex::new(None),
            attributes: AtomicU32::new(attrs),
            dir_buffer: DirBuffer::new(),
            delete_on_close: AtomicBool::new(false),
            handle: StdMutex::new(file),
        })
    }
}

fn requested_access(granted_access: u32) -> (bool, bool) {
    // Only data/EA rights require POSIX read/write access on the VFS handle.
    // Attribute-only opens (SetFileAttributes / SetFileInformation on a
    // read-only file) must still get a handle so the adapter can call
    // FileSystem::set_attr, which enforces ownership itself. Requiring data
    // write access here made robocopy fail to clear the read-only attribute.
    let read = granted_access & (FILE_READ_DATA | FILE_READ_EA | GENERIC_READ | GENERIC_ALL) != 0;
    let write = granted_access
        & (FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_EA | GENERIC_WRITE | GENERIC_ALL)
        != 0;
    // Preserve the historical "write-only handles are also readable" behavior
    // for callers that open with GENERIC_WRITE and then read through the handle.
    (read || !write, write)
}

impl<S> FileSystemContext for WinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    type FileContext = WinFile<S>;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        // PowerShell first requests SACL access. As on NTFS, report the
        // missing privilege separately from a rejected file access check.
        // SAFETY: WinFsp owns the request during this synchronous callback.
        // Only access Create after checking the active union discriminator.
        if unsafe {
            self.with_operation_request(|request| {
                request.Kind == winfsp_sys::FspFsctlTransactCreateKind as u32
                    && request.Req.Create.DesiredAccess & 0x0100_0000 != 0
            })
        }
        .unwrap_or(false)
        {
            return Err(FspError::NTSTATUS(0xc0000061u32 as i32));
        }
        let (path, stream) = self.resolve_name(file_name)?;
        let stat = match self.lstat(&path) {
            Ok(stat) => stat,
            Err(e) => return reparse_point_resolver(file_name).ok_or(e),
        };
        if let Some(name) = stream {
            self.block(data::Stream::open(
                self.fs.meta_layer(),
                stat.inode(),
                &name,
                false,
            ))
            .map_err(fsp_from_io)?;
        }
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: self.security(
                stat.inode(),
                stat.is_dir(),
                security_descriptor,
            )?,
            attributes: attributes_for(&stat) | self.attributes(stat.inode())?,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        self.require(permission::READ)?;
        let (path, stream) = self.resolve_name(file_name)?;
        self.open_context(
            path,
            stream.as_deref(),
            granted_access,
            create_options,
            None,
            file_info,
        )
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        self.require(permission::CREATE)?;
        let (path, stream) = self.resolve_name(file_name)?;
        let directory = create_options & FILE_DIRECTORY_FILE != 0;
        if directory && stream.is_some() {
            return Err(fsp_from_io(ErrorKind::InvalidFilename.into()));
        }
        if stream.is_some() {
            self.require(permission::WRITE)?;
        }
        if directory {
            self.block(self.fs.mkdir_with_policy(&path, true))
                .map_err(fsp_from_io)?;
        }
        self.open_context(
            path,
            stream.as_deref(),
            granted_access,
            create_options,
            Some(file_attributes),
            file_info,
        )
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        let requested_delete =
            flags & FSP_CLEANUP_DELETE != 0 || context.delete_on_close.load(Ordering::Acquire);
        // A successful cancel already removed this name. Another file may
        // have been created at the same path before cleanup runs.
        if requested_delete && self.fs.upload_cancelled(context.ino) {
            return;
        }
        let should_delete = requested_delete && self.require(permission::DELETE).is_ok();
        if requested_delete && !should_delete {
            tracing::warn!(
                path = %context.path(),
                "winfsp cleanup delete denied by role"
            );
        }
        // Cleanup is the last user handle closing. WinFsp may defer Close
        // until after a peer has already opened the newly created name.
        if !requested_delete
            && context.writable
            && context.stream.is_none()
            && !self.fs.upload_cancelled(context.ino)
            && let Some(file) = context.handle.lock().expect("handle lock").as_ref()
        {
            let mut pending = context.pending_cleanup.lock().expect("cleanup lock");
            if pending.is_none() {
                *pending = self.block(file.flush_winfsp_cleanup());
            }
        }
        if should_delete {
            self.close_handle(context);
            let path = context.path();
            let result = if let Some(stream) = context.stream {
                self.block(stream.delete(self.fs.meta_layer()))
            } else if !matches!(self.lstat(&path), Ok(stat) if stat.inode() == context.ino) {
                // The old path may already refer to a different file.
                Err(ErrorKind::NotFound.into())
            } else if context.is_dir {
                self.block(self.fs.rmdir(&path))
            } else {
                self.block(self.fs.unlink(&path))
            };
            if let Err(error) = result {
                tracing::warn!(path, %error, "winfsp cleanup delete failed");
            }
        }
        if !requested_delete
            && context.editor != 0
            && context.modified.load(Ordering::Acquire)
            && !self.fs.upload_cancelled(context.ino)
            && let Some(permit) = context.writer.lock().expect("writer lock").as_mut()
        {
            permit.saved(self.document(context.editor, &context.path()));
        }
        // Last user handle, not eventual kernel Close, ends the reservation.
        // A deferred upload transfers its reservation to close_handle.
        if context
            .pending_cleanup
            .lock()
            .expect("cleanup lock")
            .is_none()
        {
            context.writer.lock().expect("writer lock").take();
        }
    }

    fn close(&self, context: Self::FileContext) {
        self.close_handle(&context);
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let Some(context) = context else {
            return Ok(());
        };
        // A cancelled upload has no dirty data left to flush; succeed so the
        // copy tool's close path finishes promptly.
        if self.fs.upload_cancelled(context.ino) {
            return Ok(());
        }
        if context.stream.is_some()
            && let Some(error) = context
                .stream_error
                .lock()
                .expect("stream error lock")
                .take()
        {
            return Err(fsp_from_io(error.into()));
        }
        if context.stream.is_none()
            && let Some(file) = context.handle.lock().expect("handle lock").as_ref()
        {
            self.block(file.flush()).map_err(fsp_from_io)?;
            // A second local handle can open before Cleanup. Rebase a
            // tracked draft only while we still own its writer permit.
            if context.editor != 0
                && context.modified.load(Ordering::Acquire)
                && let Some(permit) = context.writer.lock().expect("writer lock").as_ref()
            {
                self.block(permit.flushed(&self.document(context.editor, &context.path())));
            }
        }
        self.get_file_info(context, file_info)
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let stat = self.handle_stat(context)?;
        *file_info = file_info_from_stat(&stat);
        let attrs = self.attributes(context.ino)?;
        context.attributes.store(attrs, Ordering::Release);
        apply_attributes(file_info, attrs);
        if let Some(stream) = context.stream {
            let size = self
                .block(stream.bytes(self.fs.meta_layer()))
                .map_err(fsp_from_io)?
                .len() as u64;
            file_info.file_size = size;
            file_info.allocation_size = size.div_ceil(4096) * 4096;
        }
        Ok(())
    }

    fn get_reparse_point_by_name(
        &self,
        file_name: &U16CStr,
        _is_directory: bool,
        buffer: &mut [u8],
    ) -> winfsp::Result<u64> {
        let (path, _) = self.resolve_name(file_name)?;
        self.copy_link(self.lstat(&path)?.inode(), buffer)
    }

    fn get_reparse_point(
        &self,
        context: &Self::FileContext,
        _name: &U16CStr,
        buffer: &mut [u8],
    ) -> winfsp::Result<u64> {
        self.copy_link(context.ino, buffer)
    }

    fn set_reparse_point(
        &self,
        context: &Self::FileContext,
        _name: &U16CStr,
        buffer: &[u8],
    ) -> winfsp::Result<()> {
        self.require(permission::WRITE)?;
        if context.stream.is_some()
            || context.ino == self.fs.meta_layer().root_ino()
            || self.handle_stat(context)?.size() != 0 && !context.is_dir
        {
            return Err(fsp_from_io(ErrorKind::InvalidInput.into()));
        }
        self.block(data::set_link(
            self.fs.meta_layer(),
            context.ino,
            Some(buffer),
        ))
        .map_err(fsp_from_io)?;
        context.attributes.fetch_or(data::REPARSE, Ordering::AcqRel);
        Ok(())
    }

    fn delete_reparse_point(
        &self,
        context: &Self::FileContext,
        _name: &U16CStr,
        buffer: &[u8],
    ) -> winfsp::Result<()> {
        self.require(permission::WRITE)?;
        if context.stream.is_some()
            || buffer.get(..4) != Some(data::LINK_TAG.to_le_bytes().as_slice())
        {
            return Err(fsp_from_io(ErrorKind::Unsupported.into()));
        }
        self.block(data::set_link(self.fs.meta_layer(), context.ino, None))
            .map_err(fsp_from_io)?;
        context
            .attributes
            .fetch_and(!data::REPARSE, Ordering::AcqRel);
        Ok(())
    }

    fn get_security(
        &self,
        context: &Self::FileContext,
        security_descriptor: Option<&mut [c_void]>,
    ) -> winfsp::Result<u64> {
        self.security(context.ino, context.is_dir, security_descriptor)
    }

    fn set_security(
        &self,
        context: &Self::FileContext,
        security_information: u32,
        modification_descriptor: winfsp::filesystem::ModificationDescriptor,
    ) -> winfsp::Result<()> {
        self.require(permission::WRITE)?;
        if context.stream.is_some() {
            return Err(fsp_from_io(ErrorKind::Unsupported.into()));
        }
        let record = security::modification(security_information, modification_descriptor)
            .map_err(fsp_from_io)?;
        self.block(
            self.fs
                .set_winfsp_dacl(context.ino, self.permissions, &record),
        )
        .map_err(fsp_from_io)
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.require(permission::WRITE)?;
        if self.fs.upload_cancelled(context.ino) {
            return Err(FspError::NTSTATUS(STATUS_CANCELLED as i32));
        }
        let mut guard = context.handle.lock().expect("handle lock");
        let file = guard
            .as_mut()
            .ok_or(FspError::NTSTATUS(STATUS_INVALID_PARAMETER as i32))?;
        if let Some(stream) = context.stream {
            if !context.writable {
                return Err(fsp_from_io(ErrorKind::PermissionDenied.into()));
            }
            context.stream_result(self.block(stream.resize(self.fs.meta_layer(), 0, false)))?;
            *file_info = file_info_from_stat(file.info());
            file_info.file_size = 0;
            file_info.allocation_size = 0;
        } else {
            self.block(file.truncate(0)).map_err(fsp_from_io)?;
            context.modified.store(true, Ordering::Release);
            if file_attributes != u32::MAX
                && (replace_file_attributes || file_attributes & data::MASK != 0)
            {
                self.change_attributes(context, file_attributes, replace_file_attributes)?;
            }
            *file_info = file_info_from_stat(file.info());
        }
        apply_attributes(file_info, context.attributes.load(Ordering::Acquire));
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        self.require(permission::READ)?;
        if !context.is_dir {
            return Err(FspError::NTSTATUS(STATUS_NOT_A_DIRECTORY as i32));
        }
        if marker.is_none() {
            let mut path = context.path();
            if !matches!(self.lstat(&path), Ok(stat) if stat.inode() == context.ino) {
                // A directory can move via another handle. Never enumerate
                // the directory that happened to take its old name.
                let current = self
                    .block(self.fs.meta_layer().get_paths(context.ino))
                    .map_err(|e| fsp_from_io(crate::fs::meta_error_to_io(&path, e)))?;
                path = current
                    .into_iter()
                    .find(
                        |name| matches!(self.lstat(name), Ok(stat) if stat.inode() == context.ino),
                    )
                    .ok_or_else(|| fsp_from_io(ErrorKind::NotFound.into()))?;
                context.set_path(path.clone());
            }
            let entries = self.list_dir(&path)?;
            let inodes = entries
                .iter()
                .map(|(_, stat)| stat.inode())
                .collect::<Vec<_>>();
            let attributes = self
                .block(data::attributes(self.fs.meta_layer(), &inodes))
                .map_err(fsp_from_io)?;
            let pattern = pattern.map(|p| p.to_string_lossy().to_string());
            // The WinFsp directory buffer is pre-sized from this hint. A
            // directory listing is returned once from this buffer and then
            // paginated by WinFsp using markers, so the buffer must hold the
            // whole directory. Compute the exact-ish size of all entries and
            // double on overflow (in case the driver's per-entry overhead is
            // larger than our estimate).
            let mut capacity = directory_capacity(&entries);
            loop {
                let lock = context.dir_buffer.acquire(true, Some(capacity))?;
                let mut overflow = false;
                // Windows directory listings include the dot entries.
                for name in [".", ".."] {
                    let mut info = DirInfo::<255>::new();
                    info.set_name(OsStr::new(name))?;
                    *info.file_info_mut() = FileInfo {
                        file_attributes: FILE_ATTRIBUTE_DIRECTORY,
                        ..FileInfo::default()
                    };
                    if lock.write(&mut info).is_err() {
                        overflow = true;
                        break;
                    }
                }
                if !overflow {
                    for ((name, stat), attrs) in entries.iter().zip(&attributes) {
                        if let Some(ref pattern) = pattern
                            && !matches_wildcard(pattern, name)
                        {
                            continue;
                        }
                        let mut info = DirInfo::<255>::new();
                        if info.set_name(OsStr::new(name)).is_err() {
                            continue;
                        }
                        *info.file_info_mut() = file_info_from_stat(stat);
                        apply_attributes(info.file_info_mut(), *attrs);
                        if lock.write(&mut info).is_err() {
                            overflow = true;
                            break;
                        }
                    }
                }
                drop(lock);
                if !overflow {
                    break;
                }
                if capacity >= 512 * 1024 * 1024 {
                    return Err(FspError::NTSTATUS(STATUS_BUFFER_OVERFLOW as i32));
                }
                capacity = capacity.saturating_mul(2).max(64 * 1024);
            }
        }
        let read = context.dir_buffer.read(marker, buffer);
        Ok(read)
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        self.require(permission::RENAME)?;
        // WinFsp supplies the current name, including changes through a
        // different handle or an ancestor renamed since this handle opened.
        let (old_path, _) = self.resolve_name(file_name)?;
        if self.lstat(&old_path)?.inode() != context.ino {
            return Err(fsp_from_io(ErrorKind::NotFound.into()));
        }
        let (mut new_path, destination) = self.resolve_name(new_file_name)?;
        let requested = vfs_path(new_file_name);
        if context.stream.is_some() || destination.is_some() || requested.contains(':') {
            return Err(fsp_from_io(ErrorKind::Unsupported.into()));
        }
        let case_only = self.fs.meta_layer().options().case_insensitive
            && old_path == new_path
            && old_path.eq_ignore_ascii_case(&requested)
            && old_path.rsplit('/').next() != requested.rsplit('/').next();
        if case_only {
            let (parent, _) = old_path.rsplit_once('/').unwrap();
            new_path = format!("{parent}/{}", requested.rsplit('/').next().unwrap());
        }
        // Editors often replace a file via a temporary sibling. Hold the
        // source and the current target through the namespace operation.
        let mut source = if !context.is_dir {
            self.reserve_writer(context.ino, &old_path)?
        } else {
            None
        };
        let pid = self.editor();
        let editor = if pid != 0 { pid } else { context.editor };
        if source.is_some() && !context.modified.load(Ordering::Acquire) {
            self.check_version(editor, &old_path, context.ino)?;
        }
        let mut no_replace = case_only || !replace_if_exists;
        let _destination = if self.writers.is_some() && !no_replace {
            let (parent, name) = new_path.rsplit_once('/').expect("absolute path");
            let meta = self.fs.meta_layer();
            let target = self
                .block(async {
                    let dir = meta
                        .resolve_path_follow(if parent.is_empty() { "/" } else { parent })
                        .await?;
                    meta.store().lookup(dir, name).await
                })
                .map_err(|error| fsp_from_io(crate::fs::meta_error_to_io(&new_path, error)))?;
            // If a peer creates a destination after lookup, we have no
            // reservation for it. Ask the metadata store to fail atomically.
            no_replace = target.is_none();
            match target {
                Some(ino) if ino != context.ino => {
                    let permit = self.reserve_writer(ino, &new_path)?;
                    self.check_version(editor, &new_path, ino)?;
                    Some(permit)
                }
                _ => None,
            }
        } else {
            None
        };
        self.block(self.fs.rename_with_policy(&old_path, &new_path, no_replace))
            .map_err(fsp_from_io)?;
        // ReplaceFileW can move the old document away first. Even if
        // the destination was absent at lookup, this successful rename
        // published a new inode for the saving editor's tracked path.
        if editor != 0
            && !case_only
            && let Some(permit) = source.as_mut()
        {
            permit.saved(self.document(editor, &new_path));
        }
        self.paths.rename_prefix(&old_path, &new_path);
        context.set_path(new_path);
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.require(permission::WRITE)?;
        if context.stream.is_some() {
            return Err(fsp_from_io(ErrorKind::Unsupported.into()));
        }
        let path = context.path();
        let current = self.handle_stat(context)?;
        let mut request = SetAttrRequest::default();
        if last_access_time != 0 {
            request.atime = Some(filetime_to_unix_nanos(last_access_time));
        }
        if last_write_time != 0 {
            request.mtime = Some(filetime_to_unix_nanos(last_write_time));
        }
        if creation_time != 0 {
            request.ctime = Some(filetime_to_unix_nanos(creation_time));
        }
        // INVALID_FILE_ATTRIBUTES means a timestamp-only update.
        if file_attributes != u32::MAX {
            let mode = if file_attributes & FILE_ATTRIBUTE_READONLY != 0 {
                current.mode() & !0o222
            } else {
                current.mode() | 0o200
            };
            if mode != current.mode() {
                request.mode = Some(mode);
            }
        }
        let attr = self
            .block(
                self.fs
                    .set_attr_for_stat(&current, &path, &request, SetAttrFlags::empty()),
            )
            .map_err(fsp_from_io)?;
        let stat = FileStat::new(current.name().to_string(), attr.ino, attr);
        if file_attributes != u32::MAX {
            self.change_attributes(context, file_attributes, true)?;
        }
        *file_info = file_info_from_stat(&stat);
        apply_attributes(file_info, context.attributes.load(Ordering::Acquire));
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        if delete_file {
            self.require(permission::DELETE)?;
            if !context.is_dir {
                let mut writer = context.writer.lock().expect("writer lock");
                if writer.is_none() {
                    let path = context.path();
                    let permit = self.reserve_writer(context.ino, &path)?;
                    if permit.is_some() && context.stream.is_none() {
                        self.check_version(context.editor, &path, context.ino)?;
                    }
                    *writer = permit;
                }
            }
        } else if !context.writable {
            context.writer.lock().expect("writer lock").take();
        }
        context
            .delete_on_close
            .store(delete_file, Ordering::Release);
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.require(permission::WRITE)?;
        if self.fs.upload_cancelled(context.ino) {
            return Err(FspError::NTSTATUS(STATUS_CANCELLED as i32));
        }
        let mut guard = context.handle.lock().expect("handle lock");
        let file = guard
            .as_mut()
            .ok_or(FspError::NTSTATUS(STATUS_INVALID_PARAMETER as i32))?;
        let eof = if let Some(stream) = context.stream {
            if !context.writable {
                return Err(fsp_from_io(ErrorKind::PermissionDenied.into()));
            }
            context.stream_result(self.block(stream.resize(
                self.fs.meta_layer(),
                new_size,
                set_allocation_size,
            )))?
        } else {
            let size = self
                .block(file.set_size_winfsp(new_size, set_allocation_size))
                .map_err(fsp_from_io)?;
            context.modified.store(true, Ordering::Release);
            size
        };
        *file_info = file_info_from_stat(file.info());
        apply_attributes(file_info, context.attributes.load(Ordering::Acquire));
        file_info.file_size = eof;
        file_info.allocation_size = eof.div_ceil(4096) * 4096;
        Ok(())
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        self.require(permission::READ)?;
        let guard = context.handle.lock().expect("handle lock");
        let Some(file) = guard.as_ref() else {
            return Ok(0);
        };
        if let Some(stream) = context.stream {
            let bytes = self
                .block(stream.bytes(self.fs.meta_layer()))
                .map_err(fsp_from_io)?;
            let start = offset.min(bytes.len() as u64) as usize;
            let n = buffer.len().min(bytes.len() - start);
            buffer[..n].copy_from_slice(&bytes[start..start + n]);
            return Ok(n as u32);
        }
        let read = self
            .block(file.read_at(buffer, offset))
            .map_err(fsp_from_io)?;
        if context.editor != 0
            && (read != 0 || (offset == 0 && !buffer.is_empty() && file.info().size() == 0))
            && !context.observed.load(Ordering::Relaxed)
            && !context.modified.load(Ordering::Acquire)
            && let Some(writers) = &self.writers
        {
            writers.versions.read(
                self.document(context.editor, &context.path()),
                context.opened,
                file.info().attr(),
            );
            context.observed.store(true, Ordering::Relaxed);
        }
        Ok(read as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        self.require(permission::WRITE)?;
        if self.fs.upload_cancelled(context.ino) {
            return Err(FspError::NTSTATUS(STATUS_CANCELLED as i32));
        }
        let guard = context.handle.lock().expect("handle lock");
        let Some(file) = guard.as_ref() else {
            return Err(FspError::NTSTATUS(STATUS_INVALID_PARAMETER as i32));
        };
        let (written, eof) = if let Some(stream) = context.stream {
            if !context.writable {
                return Err(fsp_from_io(ErrorKind::PermissionDenied.into()));
            }
            context.stream_result(self.block(stream.write(
                self.fs.meta_layer(),
                buffer,
                offset,
                write_to_eof,
                constrained_io,
            )))?
        } else {
            self.block(file.write_winfsp(buffer, offset, write_to_eof, constrained_io))
                .map_err(fsp_from_io)?
        };
        let mut info = file_info_from_stat(file.info());
        apply_attributes(&mut info, context.attributes.load(Ordering::Acquire));
        info.file_size = eof;
        info.allocation_size = eof.div_ceil(4096) * 4096;
        if written != 0 {
            context.modified.store(true, Ordering::Release);
            info.last_write_time = now_filetime();
            info.change_time = info.last_write_time;
        }
        *file_info = info;
        Ok(written as u32)
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        let stat_fs = self.block(self.fs.stat_fs()).map_err(fsp_from_io)?;
        out_volume_info.total_size = stat_fs.total_space;
        out_volume_info.free_size = stat_fs.avail_space;
        out_volume_info.set_volume_label("BrewFS");
        Ok(())
    }

    fn get_stream_info(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        self.require(permission::READ)?;
        if context.is_dir || !self.streams {
            return Ok(0);
        }
        let stat = self.handle_stat(context)?;
        let named = self
            .block(data::list(self.fs.meta_layer(), context.ino))
            .map_err(fsp_from_io)?;
        let mut cursor = 0;
        for (name, size) in std::iter::once((String::new(), stat.size())).chain(named) {
            let mut info = StreamInfo::<255>::new();
            info.set_name(OsStr::new(&name))?;
            info.stream_size = size;
            info.stream_alloc_size = size.div_ceil(4096) * 4096;
            if !info.append_to_buffer(buffer, &mut cursor) {
                return Ok(cursor);
            }
        }
        StreamInfo::<255>::finalize_buffer(buffer, &mut cursor);
        Ok(cursor)
    }
}

/// Static mount metadata reported by `brewfs-winfsp status`.
#[derive(Debug, Clone, Default)]
pub struct MountRuntimeInfo {
    pub cache_root: Option<String>,
    pub data_backend: String,
    pub meta_backend: String,
    pub(crate) peer: Option<peer_locks::PeerQuery>,
}

/// A mounted WinFsp volume that can be stopped by the service wrapper.
pub(crate) trait MountedVolume: Send {
    fn stop(&mut self);
}

/// Owns everything created by [`start_mount`] so foreground and service modes
/// share the same mount/unmount lifecycle.
pub(crate) struct MountedWinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    mount_point: String,
    host: FileSystemHost<WinFs<S>, FineGuard>,
    monitor: Arc<UploadMonitor>,
    control: Option<crate::winfsp::control::server::ControlServerHandle>,
    tray: Option<tray::Tray>,
    record: crate::winfsp::control::registry::InstanceRecord,
    runtime: Handle,
    pid: u32,
}

impl<S> MountedWinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// Tear down the mount: stop the control channel, remove the instance
    /// record, stop the monitor, then unmount the WinFsp host.
    pub(crate) async fn shutdown(&mut self) {
        if let Some(tray) = self.tray.take() {
            tray.shutdown().await;
        }
        if let Some(control) = self.control.take() {
            drop(control);
        }
        self.record.remove();
        self.monitor.shutdown().await;
        self.host.stop();
        self.host.unmount();
        // eprintln is safe in service mode where stdout may not exist.
        eprintln!("[brewfs-winfsp] unmounted {}", self.mount_point);
    }

    fn stop_blocking(&mut self) {
        let runtime = self.runtime.clone();
        runtime.block_on(async {
            self.shutdown().await;
        });
    }
}

impl<S> MountedVolume for MountedWinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    fn stop(&mut self) {
        self.stop_blocking();
    }
}

// The crate's "system" feature requires an SDK on the build machine. Keep
// using its bundled headers and locate the installed runtime at mount time.
fn init_winfsp() -> anyhow::Result<winfsp::FspInit> {
    use std::path::PathBuf;
    use windows_registry::LOCAL_MACHINE;

    const DLL: &str = env!("BREWFS_WINFSP_DLL");
    let installed = [r"SOFTWARE\WOW6432Node\WinFsp", r"SOFTWARE\WinFsp"]
        .into_iter()
        .filter_map(|key| LOCAL_MACHINE.open(key).ok()?.get_string("InstallDir").ok())
        .map(|root| PathBuf::from(root).join("bin").join(DLL))
        .find(|path| path.is_absolute() && path.is_file());

    // Preserve the application-local layout for packaged clients.
    let bundled = std::env::current_exe().is_ok_and(|exe| exe.with_file_name(DLL).is_file());
    let _runtime = if let Some(path) = installed.filter(|_| !bundled) {
        // SAFETY: Load only the architecture-specific WinFsp runtime from its
        // machine-wide installation. winfsp_init takes its own LoadLibrary
        // reference before this temporary handle is dropped.
        Some(
            unsafe { libloading::Library::new(&path) }
                .map_err(|error| anyhow::anyhow!("Failed to load {}: {error}", path.display()))?,
        )
    } else {
        None
    };
    winfsp::winfsp_init().map_err(|error| {
        anyhow::anyhow!(
            "WinFsp initialization failed ({DLL}): {error}. Install the WinFsp runtime."
        )
    })
}

/// Build and mount the WinFsp host, start the upload monitor and control
/// channel, and return a handle that tears everything down.
pub(crate) async fn start_mount<S>(
    filesystem: FileSystem<S, dyn MetaStore>,
    mount_point: &str,
    threads: u32,
    permissions: u32,
    runtime_info: MountRuntimeInfo,
) -> anyhow::Result<MountedWinFs<S>>
where
    S: BlockStore + Send + Sync + 'static,
{
    let _init = init_winfsp()?;

    let persistent_acls = filesystem.meta_layer().store().supports_xattr_cas();
    let mut volume = VolumeParams::new();
    volume
        .filesystem_name("BrewFS")
        .case_preserved_names(true)
        .case_sensitive_search(!filesystem.meta_layer().options().case_insensitive)
        .unicode_on_disk(true)
        .persistent_acls(persistent_acls)
        .reparse_points(persistent_acls)
        .named_streams(streams_enabled(&filesystem))
        .extended_attributes(false)
        .read_only_volume(false)
        .supports_posix_unlink_rename(false)
        .directory_marker_as_next_offset(false)
        .sectors_per_allocation_unit(1)
        .sector_size(4096)
        .max_component_length(255);

    // WinFsp kernel metadata cache. The Rust `VolumeParams` wrapper does not
    // expose the timeout-validity bits, and it leaves VolumeParams.Version at
    // 0 (the legacy layout where DirInfoTimeout is forced to FileInfoTimeout).
    // Set the current layout and control the timeouts explicitly. In
    // particular, keep DirInfoTimeout at 0 by default: with a non-zero value
    // the WinFsp kernel directory cache truncated large directory listings
    // with the current adapter. Cached file information is also unsafe for
    // shared volumes: while a reader is open, a peer can truncate and flush.
    // WinFsp can then report the previous EOF despite a fresh Open response.
    let file_info_ms = env_u32("BREWFS_WINFSP_FILE_INFO_TIMEOUT_MS", 0);
    let dir_info_ms = env_u32("BREWFS_WINFSP_DIR_INFO_TIMEOUT_MS", 0);
    let volume_info_ms = env_u32("BREWFS_WINFSP_VOLUME_INFO_TIMEOUT_MS", 10_000);
    let security_ms = env_u32(
        "BREWFS_WINFSP_SECURITY_TIMEOUT_MS",
        if persistent_acls {
            0
        } else {
            meta_ttl_ms().min(10_000)
        },
    );
    volume.file_info_timeout(file_info_ms);
    // WinFsp's Rust wrapper does not expose the timeout-validity bits and
    // leaves `VolumeParams.Version` at 0. With Version=0 the WinFsp kernel uses
    // the legacy layout and forces DirInfoTimeout to FileInfoTimeout. The
    // `BREWFS_WINFSP_VPARAMS` switch selects how much of the newer layout we
    // enable (used to isolate driver behaviour while bringing the cache up):
    //   off     - legacy layout (no kernel cache unless timeouts are 0)
    //   version - current VolumeParams.Version only
    //   full    - current Version + explicit timeout validity bits
    let vparams_mode =
        std::env::var("BREWFS_WINFSP_VPARAMS").unwrap_or_else(|_| "full".to_string());
    // SAFETY: `VolumeParams` is `#[repr(transparent)]` over
    // `FSP_FSCTL_VOLUME_PARAMS`; the wrapper only lacks accessors for these
    // raw fields. The pointer is valid for the duration of this function and
    // `volume` is not moved while the pointer is in use.
    unsafe {
        let raw =
            &mut *(&mut volume as *mut VolumeParams as *mut winfsp_sys::FSP_FSCTL_VOLUME_PARAMS);
        match vparams_mode.as_str() {
            "version" => {
                raw.Version = std::mem::size_of::<winfsp_sys::FSP_FSCTL_VOLUME_PARAMS>() as u16;
            }
            "full" => {
                raw.Version = std::mem::size_of::<winfsp_sys::FSP_FSCTL_VOLUME_PARAMS>() as u16;
                raw.set_DirInfoTimeoutValid(1);
                raw.DirInfoTimeout = dir_info_ms;
                raw.set_VolumeInfoTimeoutValid(1);
                raw.VolumeInfoTimeout = volume_info_ms;
                raw.set_SecurityTimeoutValid(1);
                raw.SecurityTimeout = security_ms;
            }
            _ => {}
        }
    }
    eprintln!(
        "[brewfs-winfsp] WinFsp kernel cache mode={vparams_mode}: FileInfoTimeout={file_info_ms}ms \
         DirInfoTimeout={dir_info_ms}ms VolumeInfoTimeout={volume_info_ms}ms \
         SecurityTimeout={security_ms}ms"
    );

    let filesystem = Arc::new(filesystem);
    let paths = PathRegistry::new();
    let pid = std::process::id();
    let pipe_name = default_pipe_name(pid);
    let info = InstanceInfo::new(
        pid,
        env!("CARGO_PKG_VERSION"),
        mount_point,
        pipe_name.clone(),
        runtime_info.cache_root,
        runtime_info.data_backend,
        runtime_info.meta_backend,
    );
    let source = Arc::new(FsUploadSource::new(Arc::clone(&filesystem), permissions));
    let context = WinFs::new(
        Arc::clone(&filesystem),
        Handle::current(),
        permissions,
        Arc::clone(&paths),
    );
    let monitor = UploadMonitor::new(
        source,
        Arc::clone(&paths),
        info.clone(),
        context.writers.clone(),
        runtime_info.peer,
    );
    filesystem.set_upload_event_sink(monitor.event_sink());
    monitor.start();
    let mut host: FileSystemHost<WinFs<S>, FineGuard> = match FileSystemHost::new(volume, context) {
        Ok(host) => host,
        Err(error) => {
            monitor.shutdown().await;
            return Err(anyhow::anyhow!("create WinFsp file system host: {error}"));
        }
    };

    if let Err(error) = host.mount(mount_point.to_string()) {
        monitor.shutdown().await;
        return Err(anyhow::anyhow!(
            "mount {mount_point}: {error} (WinFsp mounting may require an elevated/administrator session; \
             on 0xD0000022/STATUS_ACCESS_DENIED run the adapter from an elevated prompt)"
        ));
    }
    if let Err(error) = host.start_with_threads(threads) {
        let _ = host.unmount();
        monitor.shutdown().await;
        return Err(anyhow::anyhow!("start WinFsp dispatcher: {error}"));
    }

    let record = info.record();
    let handler: Arc<dyn ControlHandler> = monitor.clone();
    let control =
        match crate::winfsp::control::server::spawn_server(pipe_name.clone(), handler).await {
            Ok(server) => match record.write() {
                Ok(()) => Some(server),
                Err(error) => {
                    eprintln!("[brewfs-winfsp] failed to write instance record: {error}");
                    None
                }
            },
            Err(error) => {
                eprintln!("[brewfs-winfsp] upload control channel unavailable: {error}");
                None
            }
        };
    if control.is_some() {
        eprintln!(
            "[brewfs-winfsp] upload monitor ready: `brewfs-winfsp status --pid {pid}` (control pipe {pipe_name})"
        );
    }

    let tray = tray::Tray::start(monitor.clone());
    Ok(MountedWinFs {
        tray,
        mount_point: mount_point.to_string(),
        host,
        monitor,
        control,
        record,
        runtime: Handle::current(),
        pid,
    })
}

/// Mount a BrewFS volume as a Windows drive (or directory) and block until the
/// user presses Ctrl-C.
pub async fn mount<S>(
    filesystem: FileSystem<S, dyn MetaStore>,
    mount_point: &str,
    threads: u32,
    permissions: u32,
    runtime_info: MountRuntimeInfo,
) -> anyhow::Result<()>
where
    S: BlockStore + Send + Sync + 'static,
{
    let mut mounted =
        start_mount(filesystem, mount_point, threads, permissions, runtime_info).await?;
    println!("BrewFS mounted at {mount_point} (WinFsp). Press Ctrl-C to unmount.");
    tokio::signal::ctrl_c().await?;
    println!("unmounting {mount_point} ...");
    mounted.shutdown().await;
    Ok(())
}

/// Remove a leftover directory mount point left by a crashed/stopped service
/// instance. Only empty directories and WinFsp reparse points are removed; a
/// non-empty plain directory is never deleted.
pub fn cleanup_stale_mount_point(mount_point: &OsStr) -> anyhow::Result<()> {
    let text = mount_point.to_string_lossy();
    if is_drive_letter(&text) {
        return Ok(());
    }
    let path = std::path::Path::new(mount_point);
    if !path.exists() {
        return Ok(());
    }
    match std::fs::remove_dir(path) {
        Ok(()) => {
            eprintln!(
                "[brewfs-winfsp] removed stale mount point {}",
                path.display()
            );
            Ok(())
        }
        Err(error) => anyhow::bail!(
            "stale mount point '{}' exists and could not be removed as an empty directory or WinFsp junction: {error}",
            path.display()
        ),
    }
}

/// Whether the given mount point names a drive letter (`Z:`) rather than a
/// directory path.
pub fn is_drive_letter(mount_point: &str) -> bool {
    let bytes = mount_point.as_bytes();
    bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

/// Validate a directory mount point. WinFsp creates directory mount points
/// itself (with FILE_CREATE), so the target directory must not exist yet; its
/// parent is created if needed. Drive-letter mount points are left untouched.
pub fn ensure_mount_point(mount_point: &OsStr) -> anyhow::Result<()> {
    let text = mount_point.to_string_lossy();
    if is_drive_letter(&text) {
        return Ok(());
    }
    let path = std::path::Path::new(mount_point);
    if path.exists() {
        anyhow::bail!(
            "WinFsp directory mount point '{}' already exists; WinFsp creates the mount directory itself, so pass a new/non-existent path",
            path.display()
        );
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Return the current time formatted for logs.
pub fn timestamp() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}
