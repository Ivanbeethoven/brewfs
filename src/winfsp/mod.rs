//! Windows native mount support through [WinFsp](https://winfsp.dev).
//!
//! This module is the Windows counterpart of `src/fuse`: it exposes the same
//! BrewFS `VFS` (through the path-based `crate::fs::FileSystem` layer) to the
//! WinFsp user-mode file system host instead of the Linux FUSE protocol.
//!
//! The feature is additive: enabling `winfsp` on Linux does not change the
//! default (FUSE) build, and the code below is only compiled for Windows.

pub mod setup;

use std::ffi::{OsStr, c_void};
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
use crate::meta::store::{FileAttr, FileType, SetAttrFlags, SetAttrRequest};

// Windows file attribute flags (winnt.h).
const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;

// Windows create options / access rights used by WinFsp.
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_READ_DATA: u32 = 0x0000_0001;
const FILE_WRITE_DATA: u32 = 0x0000_0002;
const FILE_APPEND_DATA: u32 = 0x0000_0004;
const FILE_READ_EA: u32 = 0x0000_0008;
const FILE_WRITE_EA: u32 = 0x0000_0010;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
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
const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
const STATUS_NOT_A_DIRECTORY: u32 = 0xC000_0103;
const STATUS_DIRECTORY_NOT_EMPTY: u32 = 0xC000_0101;
const STATUS_DISK_FULL: u32 = 0xC000_007F;
const STATUS_END_OF_FILE: u32 = 0xC000_0011;
const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;

/// 100ns intervals between 1601-01-01 (Windows FILETIME epoch) and the Unix
/// epoch.
const FILETIME_UNIX_EPOCH_OFFSET: i64 = 116_444_736_000_000_000;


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
        FILE_ATTRIBUTE_NORMAL | FILE_ATTRIBUTE_ARCHIVE
    };
    if !stat.is_dir() && stat.mode() & 0o222 == 0 {
        attributes |= FILE_ATTRIBUTE_READONLY;
    }
    attributes
}

fn file_info_from_stat(stat: &FileStat) -> FileInfo {
    FileInfo {
        file_attributes: attributes_for(stat),
        reparse_tag: 0,
        allocation_size: stat.size().div_ceil(4096) * 4096,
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

fn fill_open_file_info(target: &mut OpenFileInfo, stat: &FileStat) {
    *target.as_mut() = file_info_from_stat(stat);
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
    handle: StdMutex<Option<crate::fs::File<S, dyn MetaStore>>>,
}

impl<S> WinFile<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    fn path(&self) -> String {
        self.path.lock().expect("path lock").clone()
    }

    fn set_path(&self, path: String) {
        *self.path.lock().expect("path lock") = path;
    }
}

/// WinFsp file system context backed by a BrewFS volume.
pub struct WinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    fs: Arc<FileSystem<S, dyn MetaStore>>,
    runtime: Handle,
}

impl<S> WinFs<S>
where
    S: BlockStore + Send + Sync + 'static,
{
    pub fn new(fs: FileSystem<S, dyn MetaStore>, runtime: Handle) -> Self {
        Self {
            fs: Arc::new(fs),
            runtime,
        }
    }

    fn block<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn stat(&self, path: &str) -> winfsp::Result<FileStat> {
        self.block(self.fs.stat(path)).map_err(fsp_from_io)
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
                Err(_) => out.push((entry.name.clone(), self.synthetic_entry(&entry.name, entry.ino, entry.kind))),
            }
        }
        Ok(out)
    }

    fn open_file_context(
        &self,
        path: String,
        stat: FileStat,
        read: bool,
        write: bool,
    ) -> winfsp::Result<WinFile<S>> {
        let mut file = None;
        if !stat.is_dir() {
            let flags = OpenFlags {
                read,
                write,
                append: false,
                create: false,
                truncate: false,
                exclusive: false,
                mode: 0,
            };
            file = Some(self.block(self.fs.open(&path, flags)).map_err(fsp_from_io)?);
        }
        Ok(WinFile {
            path: StdMutex::new(path),
            ino: stat.inode(),
            is_dir: stat.is_dir(),
            dir_buffer: DirBuffer::new(),
            delete_on_close: AtomicBool::new(false),
            handle: StdMutex::new(file),
        })
    }

    fn create_file_context(
        &self,
        path: String,
        stat: FileStat,
        read: bool,
        write: bool,
        truncate: bool,
    ) -> winfsp::Result<WinFile<S>> {
        if stat.is_dir() {
            return Ok(WinFile {
                path: StdMutex::new(path),
                ino: stat.inode(),
                is_dir: true,
                dir_buffer: DirBuffer::new(),
                delete_on_close: AtomicBool::new(false),
                handle: StdMutex::new(None),
            });
        }
        let flags = OpenFlags {
            read,
            write: true,
            append: false,
            create: true,
            truncate,
            exclusive: false,
            mode: 0o644,
        };
        let file = self.block(self.fs.open(&path, flags)).map_err(fsp_from_io)?;
        Ok(WinFile {
            path: StdMutex::new(path),
            ino: stat.inode(),
            is_dir: false,
            dir_buffer: DirBuffer::new(),
            delete_on_close: AtomicBool::new(false),
            handle: StdMutex::new(Some(file)),
        })
    }
}

fn requested_access(granted_access: u32) -> (bool, bool) {
    let read = granted_access
        & (FILE_READ_DATA
            | FILE_READ_EA
            | FILE_READ_ATTRIBUTES
            | GENERIC_READ
            | GENERIC_ALL)
        != 0;
    let write = granted_access
        & (FILE_WRITE_DATA
            | FILE_APPEND_DATA
            | FILE_WRITE_EA
            | FILE_WRITE_ATTRIBUTES
            | GENERIC_WRITE
            | GENERIC_ALL)
        != 0;
    // Attribute-only opens still need a usable handle for reads in practice.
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
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let path = vfs_path(file_name);
        let stat = match self.lstat(&path) {
            Ok(stat) => stat,
            Err(error) => {
                return Err(error);
            }
        };
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: attributes_for(&stat),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path = vfs_path(file_name);
        let (read, write) = requested_access(granted_access);
        let flags = OpenFlags {
            read,
            write,
            append: false,
            create: false,
            truncate: false,
            exclusive: false,
            mode: 0,
        };
        match self.block(self.fs.open(&path, flags)) {
            Ok(file) => {
                let stat = file.info().clone();
                fill_open_file_info(file_info, &stat);
                Ok(WinFile {
                    path: StdMutex::new(path),
                    ino: stat.inode(),
                    is_dir: false,
                    dir_buffer: DirBuffer::new(),
                    delete_on_close: AtomicBool::new(false),
                    handle: StdMutex::new(Some(file)),
                })
            }
            Err(error)
                if error.kind() == ErrorKind::InvalidInput
                    || error.kind() == ErrorKind::IsADirectory =>
            {
                let stat = self.lstat(&path)?;
                fill_open_file_info(file_info, &stat);
                Ok(WinFile {
                    path: StdMutex::new(path),
                    ino: stat.inode(),
                    is_dir: true,
                    dir_buffer: DirBuffer::new(),
                    delete_on_close: AtomicBool::new(false),
                    handle: StdMutex::new(None),
                })
            }
            Err(error) => Err(fsp_from_io(error)),
        }
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        _file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let path = vfs_path(file_name);
        let wants_directory = create_options & FILE_DIRECTORY_FILE != 0;
        if wants_directory {
            match self.block(self.fs.mkdir(&path)) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(fsp_from_io(error)),
            }
            let stat = self.stat(&path)?;
            fill_open_file_info(file_info, &stat);
            return self.open_file_context(path, stat, true, false);
        }

        let (read, write) = requested_access(granted_access);
        match self.block(self.fs.lstat(&path)) {
            Ok(stat) if stat.is_dir() => {
                fill_open_file_info(file_info, &stat);
                return self.open_file_context(path, stat, true, false);
            }
            Ok(_) => {
                // FILE_OVERWRITE_IF / FILE_SUPERSEDE on an existing file.
                let flags = OpenFlags {
                    read,
                    write: true,
                    append: false,
                    create: false,
                    truncate: true,
                    exclusive: false,
                    mode: 0,
                };
                let file = self.block(self.fs.open(&path, flags)).map_err(fsp_from_io)?;
                let stat = file.info().clone();
                fill_open_file_info(file_info, &stat);
                return Ok(WinFile {
                    path: StdMutex::new(path),
                    ino: stat.inode(),
                    is_dir: false,
                    dir_buffer: DirBuffer::new(),
                    delete_on_close: AtomicBool::new(false),
                    handle: StdMutex::new(Some(file)),
                });
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(fsp_from_io(error)),
        }

        let flags = OpenFlags {
            read,
            write: true,
            append: false,
            create: true,
            truncate: false,
            exclusive: true,
            mode: 0,
        };
        let file = self.block(self.fs.open(&path, flags)).map_err(fsp_from_io)?;
        let stat = file.info().clone();
        fill_open_file_info(file_info, &stat);
        Ok(WinFile {
            path: StdMutex::new(path),
            ino: stat.inode(),
            is_dir: false,
            dir_buffer: DirBuffer::new(),
            delete_on_close: AtomicBool::new(false),
            handle: StdMutex::new(Some(file)),
        })
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        let should_delete = flags & FSP_CLEANUP_DELETE != 0
            || context.delete_on_close.load(Ordering::Acquire);
        if should_delete {
            if let Some(mut file) = context.handle.lock().expect("handle lock").take() {
                let _ = self.block(file.flush());
                let _ = self.block(file.close());
            }
            let path = context.path();
            let result = if context.is_dir {
                self.block(self.fs.rmdir(&path))
            } else {
                self.block(self.fs.unlink(&path))
            };
            if let Err(error) = result {
                tracing::warn!(path, %error, "winfsp cleanup delete failed");
            }
        }
    }

    fn close(&self, context: Self::FileContext) {
        if let Some(mut file) = context.handle.lock().expect("handle lock").take() {
            let _ = self.block(file.flush());
            let _ = self.block(file.close());
        }
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let Some(context) = context else {
            return Ok(());
        };
        if let Some(file) = context.handle.lock().expect("handle lock").as_ref() {
            self.block(file.flush()).map_err(fsp_from_io)?;
        }
        let stat = self.stat(&context.path())?;
        *file_info = file_info_from_stat(&stat);
        Ok(())
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let stat = self.stat(&context.path())?;
        *file_info = file_info_from_stat(&stat);
        Ok(())
    }

    fn get_security(
        &self,
        _context: &Self::FileContext,
        _security_descriptor: Option<&mut [c_void]>,
    ) -> winfsp::Result<u64> {
        Ok(0)
    }

    fn set_security(
        &self,
        _context: &Self::FileContext,
        _security_information: u32,
        _modification_descriptor: winfsp::filesystem::ModificationDescriptor,
    ) -> winfsp::Result<()> {
        Ok(())
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let path = context.path();
        self.block(self.fs.truncate(&path, 0)).map_err(fsp_from_io)?;
        let stat = self.stat(&path)?;
        *file_info = file_info_from_stat(&stat);
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        if !context.is_dir {
            return Err(FspError::NTSTATUS(STATUS_NOT_A_DIRECTORY as i32));
        }
        if marker.is_none() {
            let path = context.path();
            let entries = self.list_dir(&path)?;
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
                    for (name, stat) in &entries {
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
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        let old_path = context.path();
        let new_path = vfs_path(new_file_name);
        if !replace_if_exists && self.lstat(&new_path).is_ok() {
            return Err(FspError::NTSTATUS(STATUS_OBJECT_NAME_COLLISION as i32));
        }
        self.block(self.fs.rename(&old_path, &new_path))
            .map_err(fsp_from_io)?;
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
        let path = context.path();
        let current = self.stat(&path)?;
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
        let desired_mode = if file_attributes & FILE_ATTRIBUTE_READONLY != 0 {
            Some(current.mode() & !0o222)
        } else {
            Some(current.mode() | 0o200)
        };
        if desired_mode != Some(current.mode()) {
            request.mode = desired_mode;
        }
        let attr = self
            .block(self.fs.set_attr(&path, &request, SetAttrFlags::empty()))
            .map_err(fsp_from_io)?;
        let stat = FileStat::new(current.name().to_string(), attr.ino, attr);
        *file_info = file_info_from_stat(&stat);
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        context
            .delete_on_close
            .store(delete_file, Ordering::Release);
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        _set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let path = context.path();
        {
            let mut guard = context.handle.lock().expect("handle lock");
            if let Some(file) = guard.as_mut() {
                self.block(file.truncate(new_size)).map_err(fsp_from_io)?;
            } else {
                self.block(self.fs.truncate(&path, new_size))
                    .map_err(fsp_from_io)?;
            }
        }
        let stat = self.stat(&path)?;
        *file_info = file_info_from_stat(&stat);
        Ok(())
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let guard = context.handle.lock().expect("handle lock");
        let Some(file) = guard.as_ref() else {
            return Ok(0);
        };
        let read = self.block(file.read_at(buffer, offset)).map_err(fsp_from_io)?;
        Ok(read as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        _write_to_eof: bool,
        _constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let guard = context.handle.lock().expect("handle lock");
        let Some(file) = guard.as_ref() else {
            return Err(FspError::NTSTATUS(STATUS_INVALID_PARAMETER as i32));
        };
        let written = self
            .block(file.write_at(buffer, offset))
            .map_err(fsp_from_io)?;
        let mut info = file_info_from_stat(file.info());
        info.file_size = info.file_size.max(offset + written as u64);
        info.allocation_size = info.file_size.div_ceil(4096) * 4096;
        info.last_write_time = now_filetime();
        info.change_time = info.last_write_time;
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
        _context: &Self::FileContext,
        _buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        Ok(0)
    }
}

/// Mount a BrewFS volume as a Windows drive (or directory) and block until the
/// user presses Ctrl-C.
pub async fn mount<S>(
    filesystem: FileSystem<S, dyn MetaStore>,
    mount_point: &str,
    threads: u32,
) -> anyhow::Result<()>
where
    S: BlockStore + Send + Sync + 'static,
{
    let _init = winfsp::winfsp_init()
        .map_err(|error| anyhow::anyhow!("WinFsp initialization failed: {error}"))?;

    let mut volume = VolumeParams::new();
    volume
        .filesystem_name("BrewFS")
        .case_preserved_names(true)
        .case_sensitive_search(true)
        .unicode_on_disk(true)
        .persistent_acls(false)
        .reparse_points(false)
        .named_streams(false)
        .extended_attributes(false)
        .read_only_volume(false)
        .supports_posix_unlink_rename(false)
        .directory_marker_as_next_offset(false)
        .sectors_per_allocation_unit(1)
        .sector_size(4096)
        .max_component_length(255);

    let context = WinFs::new(filesystem, Handle::current());
    let mut host: FileSystemHost<WinFs<S>, FineGuard> = FileSystemHost::new(volume, context)
        .map_err(|error| anyhow::anyhow!("create WinFsp file system host: {error}"))?;

    host.mount(mount_point.to_string())
        .map_err(|error| anyhow::anyhow!("mount {mount_point}: {error}"))?;
    host.start_with_threads(threads)
        .map_err(|error| anyhow::anyhow!("start WinFsp dispatcher: {error}"))?;

    println!("BrewFS mounted at {mount_point} (WinFsp). Press Ctrl-C to unmount.");
    tokio::signal::ctrl_c().await?;
    println!("unmounting {mount_point} ...");
    host.stop();
    host.unmount();
    Ok(())
}

/// Whether the given mount point names a drive letter (`Z:`) rather than a
/// directory path.
pub fn is_drive_letter(mount_point: &str) -> bool {
    let bytes = mount_point.as_bytes();
    bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

/// Ensure a directory mount point exists. Drive-letter mount points are left
/// untouched.
pub fn ensure_mount_point(mount_point: &OsStr) -> anyhow::Result<()> {
    let text = mount_point.to_string_lossy();
    if is_drive_letter(&text) {
        return Ok(());
    }
    let path = std::path::Path::new(mount_point);
    if !path.exists() {
        std::fs::create_dir_all(path)?;
    }
    if !path.is_dir() {
        anyhow::bail!("mount point must be a directory");
    }
    Ok(())
}

/// Return the current time formatted for logs.
pub fn timestamp() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}
