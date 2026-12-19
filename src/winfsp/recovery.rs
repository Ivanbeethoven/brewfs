//! Offline salvage of v1 and v2 upload-before-commit recovery copies.
//! A backup covers failed ranges only. Never replay into a live inode.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Header {
    version: u32,
    inode: i64,
    writer_session: Option<uuid::Uuid>,
    payload_sha256: Option<String>,
    offset: u64,
    length: u64,
    written_ranges: Vec<(u64, u64)>,
}

struct Range {
    start: u64,
    end: u64,
    source: usize,
    position: u64,
}

/// Startup only probes this volume's directory. Never replay or delete these files.
pub fn has_copies(dir: &Path) -> io::Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    for entry in entries {
        let entry = entry?;
        if matches!(
            entry.path().extension().and_then(|e| e.to_str()),
            Some("ubc" | "partial")
        ) && entry.file_type()?.is_file()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_digest(reader: &mut impl Read, expected: &str, label: &str) -> Result<()> {
    let digest: [u8; 32] = hex::decode(expected)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected a 64-character SHA-256"))?;
    let mut hash = Sha256::new();
    io::copy(reader, &mut hash)?;
    ensure!(hash.finalize()[..] == digest, "{label} SHA-256 mismatch");
    Ok(())
}

fn read_header(path: &Path) -> Result<(BufReader<File>, Header, u64)> {
    ensure!(
        path.extension().is_some_and(|ext| ext == "ubc"),
        "expected a completed .ubc copy"
    );
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 1); // FILE_SHARE_READ
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    let mut input = BufReader::new(file);
    let mut json = Vec::new();
    let header_len = (&mut input)
        .take(1024 * 1024)
        .read_until(b'\n', &mut json)? as u64;
    ensure!(json.last() == Some(&b'\n'), "missing or oversized header");
    let h: Header = serde_json::from_slice(&json)?;
    match (h.version, h.writer_session, &h.payload_sha256) {
        (1, None, None) => {}
        (2, Some(session), Some(_)) if !session.is_nil() => {}
        _ => anyhow::bail!("unsupported or incomplete v{} recovery header", h.version),
    }
    ensure!(
        metadata.len().checked_sub(header_len) == Some(h.length),
        "payload length mismatch"
    );
    ensure!(!h.written_ranges.is_empty(), "no written ranges");
    ensure!(
        h.offset
            .checked_add(h.length)
            .is_some_and(|n| n <= i64::MAX as u64),
        "file offset overflow"
    );
    Ok((input, h, header_len))
}

fn open_copy(path: &Path) -> Result<(BufReader<File>, Header, u64)> {
    let (mut input, h, header_len) = read_header(path)?;
    if let Some(expected) = &h.payload_sha256 {
        check_digest(&mut input, expected, "payload")?;
    }
    Ok((input, h, header_len))
}

/// Opt-in local salvage. A contiguous prefix is not proof of a complete file.
/// Never assume these bytes still belong at the original path or in Redis.
pub fn salvage_ranges(dir: &Path) -> Result<usize> {
    let mut groups = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() || !path.extension().is_some_and(|ext| ext == "ubc") {
            continue;
        }
        // Only inspect the header here. Recovery checks the payload and the
        // session again before it publishes any output.
        let (_, h, _) = match read_header(&path) {
            Ok(info) => info,
            Err(error) => {
                eprintln!(
                    "Skipping unreadable recovery header {}: {error:#}",
                    path.display()
                );
                continue;
            }
        };
        if let Some(session) = h.writer_session {
            groups
                .entry((h.inode, session))
                .or_insert_with(Vec::new)
                .push(path);
        }
    }

    let mut count = 0;
    for ((inode, session), paths) in groups {
        let output = dir.join(format!("recovered-{inode}-{session}.ranges"));
        if output.try_exists()? {
            continue;
        }
        // Each input is held open for the whole reconstruction. Leave large
        // sets for offline review rather than exhausting the mount's handles.
        if paths.len() > 256 {
            eprintln!("Too many copies to auto-salvage inode {inode}, session {session}");
            continue;
        }
        match recover_verified_inner(&paths, &output, None, None, Some((inode, session))) {
            Ok(()) => {
                eprintln!(
                    "Local ranges saved in {}. Verify size and original SHA-256 before use.",
                    output.display()
                );
                count += 1;
            }
            Err(error) => eprintln!("Cannot salvage inode {inode}, session {session}: {error:#}"),
        }
    }
    Ok(count)
}

/// Reconstruct the specified independent slices into a new local file.
/// Supplying a sparse size explicitly accepts zero-filled missing ranges.
pub fn recover(inputs: &[PathBuf], output: &Path, sparse_size: Option<u64>) -> Result<()> {
    recover_verified(inputs, output, sparse_size, None)
}

/// Only publish the new file if it matches the supplied original digest.
pub fn recover_verified(
    inputs: &[PathBuf],
    output: &Path,
    sparse_size: Option<u64>,
    expected_sha256: Option<&str>,
) -> Result<()> {
    recover_verified_inner(inputs, output, sparse_size, expected_sha256, None)
}

fn recover_verified_inner(
    inputs: &[PathBuf],
    output: &Path,
    sparse_size: Option<u64>,
    expected_sha256: Option<&str>,
    expected_writer: Option<(i64, uuid::Uuid)>,
) -> Result<()> {
    ensure!(!inputs.is_empty(), "provide at least one .ubc file");
    let mut inode = None;
    let mut session = None;
    let mut sources = Vec::new();
    let mut ranges = Vec::new();
    for (source, path) in inputs.iter().enumerate() {
        let (file, h, header_len) =
            open_copy(path).with_context(|| format!("read {}", path.display()))?;
        if let Some((ino, writer)) = expected_writer {
            ensure!(
                h.inode == ino && h.writer_session == Some(writer),
                "recovery source changed"
            );
        }
        ensure!(
            *inode.get_or_insert(h.inode) == h.inode,
            "different inodes in the same recovery"
        );
        ensure!(
            *session.get_or_insert(h.writer_session) == h.writer_session,
            "different writer sessions or mixed backup versions"
        );
        for (start, end) in h.written_ranges {
            ensure!(start < end && end <= h.length, "invalid written range");
            ranges.push(Range {
                start: h.offset + start,
                end: h.offset + end,
                source,
                position: header_len + start,
            });
        }
        sources.push(file);
    }

    // Write order is local to a writer. Do not guess which of two overlapping
    // writes, possibly from different mounts or sessions, should win.
    ranges.sort_unstable_by_key(|r| r.start);
    let mut size = 0;
    let mut copied = 0;
    for range in &ranges {
        ensure!(range.start >= size, "overlapping recovery ranges");
        ensure!(
            range.start == size || sparse_size.is_some(),
            "missing data at offset {size}, verify the original file before allowing gaps"
        );
        copied += range.end - range.start;
        size = range.end;
    }
    if let Some(expected) = sparse_size {
        ensure!(
            size == expected,
            "last written byte ends at {size}, expected {expected}"
        );
    }

    let parent = output.parent().filter(|p| !p.as_os_str().is_empty());
    let mut staged = tempfile::NamedTempFile::new_in(parent.unwrap_or_else(|| Path::new(".")))?;
    for range in ranges {
        let input = &mut sources[range.source];
        input.seek(SeekFrom::Start(range.position))?;
        staged.seek(SeekFrom::Start(range.start))?;
        let len = range.end - range.start;
        ensure!(
            io::copy(&mut input.take(len), &mut staged)? == len,
            "short read during recovery"
        );
    }
    if let Some(expected) = expected_sha256 {
        staged.rewind()?;
        check_digest(&mut staged, expected, "recovered file")?;
    }
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(output)
        .map_err(|e| e.error)
        .with_context(|| format!("create new file {}", output.display()))?;
    eprintln!(
        "Recovered {copied} bytes, {} gap bytes. Verify against the original. Backups retained.",
        size - copied
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(root: &Path, name: &str, ino: i64, offset: u64, data: &str) -> PathBuf {
        let path = root.join(name);
        let h = serde_json::json!({
            "version": 1, "inode": ino, "offset": offset, "length": data.len(),
            "written_ranges": [[0, data.len()]]
        });
        fs::write(&path, format!("{h}\n{data}")).unwrap();
        path
    }

    #[test]
    fn check_sessions_integrity_and_startup_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!has_copies(&root.join("absent")).unwrap());
        fs::write(root.join("readme"), b"other").unwrap();
        assert!(!has_copies(root).unwrap());
        fs::write(root.join("interrupted.partial"), b"").unwrap();
        assert!(has_copies(root).unwrap());
        fs::remove_file(root.join("interrupted.partial")).unwrap();
        let write = |name: &str, session: uuid::Uuid, offset: u64| {
            let header = serde_json::json!({"version":2,"inode":42,"length":3,"offset":offset,
                "writer_session":session,"written_ranges":[[0,3]],
                "payload_sha256":hex::encode(Sha256::digest(b"abc"))});
            let path = root.join(name);
            fs::write(&path, format!("{header}\nabc")).unwrap();
            path
        };
        let id = uuid::Uuid::new_v4();
        let a = write("a.ubc", id, 0);
        assert!(has_copies(root).unwrap());
        let b = write("b.ubc", uuid::Uuid::new_v4(), 3);
        let legacy = fixture(root, "old.ubc", 42, 3, "abc");
        let out = root.join("out");
        for other in [b, legacy] {
            assert!(recover(&[a.clone(), other], &out, None).is_err());
        }
        let inputs = [a, write("c.ubc", id, 3)];
        let ranges = root.join(format!("recovered-42-{id}.ranges"));
        let corrupt = write("corrupt.ubc", uuid::Uuid::new_v4(), 0);
        let mut bad = fs::read(&corrupt).unwrap();
        *bad.last_mut().unwrap() ^= 1;
        fs::write(&corrupt, bad).unwrap();
        fs::write(root.join("bad-header.ubc"), b"invalid").unwrap();
        let overlap = uuid::Uuid::new_v4();
        write("first.ubc", overlap, 0);
        write("overlap.ubc", overlap, 1);
        assert_eq!(salvage_ranges(root).unwrap(), 1);
        assert_eq!(fs::read(&ranges).unwrap(), b"abcabc");
        fs::write(&ranges, b"existing").unwrap();
        assert_eq!(salvage_ranges(root).unwrap(), 0);
        assert_eq!(fs::read(&ranges).unwrap(), b"existing");
        let digest = hex::encode(Sha256::digest(b"abcabc"));
        assert!(recover_verified(&inputs, &out, None, Some(&"0".repeat(64))).is_err());
        assert!(!out.exists());
        recover_verified(&inputs, &out, None, Some(&digest)).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"abcabc");
        let mut bytes = fs::read(&inputs[1]).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&inputs[1], bytes).unwrap();
        let rejected = root.join("corrupt");
        assert!(
            format!("{:#}", recover(&inputs, &rejected, None).unwrap_err())
                .contains("payload SHA-256 mismatch")
        );
        assert!(!rejected.exists());
    }

    #[test]
    fn recover_out_of_order_without_replacing_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = fixture(root, "a.ubc", 1, 0, "abc");
        let b = fixture(root, "b.ubc", 1, 3, "def");
        let out = root.join("out");
        let inputs = [b, a];
        recover(&inputs, &out, None).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"abcdef");
        assert!(recover(&inputs[1..], &out, None).is_err());
        assert_eq!(fs::read(&out).unwrap(), b"abcdef");
        assert!(inputs.iter().all(|p| p.exists()));
    }

    #[test]
    fn refuse_ambiguous_and_incomplete_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = fixture(root, "a.ubc", 1, 0, "abc");
        let b = fixture(root, "b.ubc", 2, 3, "def");
        let c = fixture(root, "c.ubc", 1, 2, "ghi");
        let d = fixture(root, "d.partial", 1, 0, "xyz");
        let out = root.join("out");
        assert!(recover(&[a.clone(), b], &out, None).is_err());
        assert!(recover(&[a.clone(), c], &out, None).is_err());
        assert!(recover(&[d], &out, None).is_err());
        File::options()
            .write(true)
            .open(&a)
            .unwrap()
            .set_len(3)
            .unwrap();
        assert!(recover(&[a], &out, None).is_err());
        assert!(!out.exists());
    }

    #[test]
    fn only_copy_valid_ranges_and_require_an_explicit_gap_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.ubc");
        let out = dir.path().join("out");
        let h = serde_json::json!({
            "version": 1, "inode": 2, "offset": 2, "length": 5,
            "written_ranges": [[1, 2], [3, 5]]
        });
        fs::write(&path, format!("{h}\nXbXde")).unwrap();
        let inputs = [path];
        assert!(recover(&inputs, &out, None).is_err());
        assert!(recover(&inputs, &out, Some(6)).is_err());
        assert!(!out.exists());
        recover(&inputs, &out, Some(7)).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"\0\0\0b\0de");
    }
}
