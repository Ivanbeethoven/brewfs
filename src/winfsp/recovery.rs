//! Offline salvage of version 1 upload-before-commit recovery copies.
//! A backup covers failed ranges only. Never replay into a live inode.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Header {
    version: u32,
    inode: i64,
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

fn open_copy(path: &Path) -> Result<(BufReader<File>, Header, u64)> {
    ensure!(
        path.extension().is_some_and(|ext| ext == "ubc"),
        "expected a completed .ubc copy"
    );
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    let mut input = BufReader::new(file);
    let mut json = Vec::new();
    let header_len = (&mut input)
        .take(1024 * 1024)
        .read_until(b'\n', &mut json)? as u64;
    ensure!(json.last() == Some(&b'\n'), "missing or oversized header");
    let h: Header = serde_json::from_slice(&json)?;
    ensure!(h.version == 1, "unsupported backup version {}", h.version);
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

/// Reconstruct the specified independent slices into a new local file.
/// Supplying a sparse size explicitly accepts zero-filled missing ranges.
pub fn recover(inputs: &[PathBuf], output: &Path, sparse_size: Option<u64>) -> Result<()> {
    ensure!(!inputs.is_empty(), "provide at least one .ubc file");
    let mut inode = None;
    let mut sources = Vec::new();
    let mut ranges = Vec::new();
    for (source, path) in inputs.iter().enumerate() {
        let (file, h, header_len) =
            open_copy(path).with_context(|| format!("read {}", path.display()))?;
        ensure!(
            *inode.get_or_insert(h.inode) == h.inode,
            "different inodes in the same recovery"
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
