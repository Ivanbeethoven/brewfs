//! Windows inheritable access rules shared by flat-volume metadata writers.
use std::io::{self, ErrorKind};

pub(crate) const XATTR: &str = "system.brewfs.windacl.v1";
const OBJECT: u8 = 1;
const CONTAINER: u8 = 2;
const NO_PROPAGATE: u8 = 4;
const INHERIT_ONLY: u8 = 8;
const INHERITED: u8 = 16;

/// Build the inherited portion of a child DACL from the parent record.
/// Non-inheritable rules do not implicitly restrict an unrelated child.
pub(crate) fn inherit(record: &[u8], directory: bool) -> io::Result<Option<Vec<u8>>> {
    let acl = record.get(2..).ok_or(ErrorKind::InvalidData)?;
    if checked_acl(acl)?.len() != acl.len()
        || u16::from_le_bytes([record[0], record[1]]) & !0x1508 != 0
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut child = vec![0, 4, acl[0], 0, 0, 0, 0, 0, 0, 0];
    let mut entries = 0u16;
    let mut rest = &acl[8..];
    for _ in 0..u16::from_le_bytes([acl[4], acl[5]]) {
        let len = u16::from_le_bytes([rest[2], rest[3]]) as usize;
        let (ace, next) = rest.split_at(len);
        rest = next;
        let flags = ace[1];
        let effective = flags & if directory { CONTAINER } else { OBJECT } != 0;
        let propagate = directory && flags & NO_PROPAGATE == 0 && flags & (OBJECT | CONTAINER) != 0;
        if !effective && !propagate {
            continue;
        }
        let mut inherited = (flags | INHERITED) & !(INHERIT_ONLY | NO_PROPAGATE);
        if !effective {
            inherited |= INHERIT_ONLY;
        }
        if !propagate {
            inherited &= !(CONTAINER | OBJECT);
        }
        let start = child.len();
        child.extend_from_slice(ace);
        child[start + 1] = inherited;
        entries += 1;
    }
    if entries == 0 {
        return Ok(None);
    }
    let size = (child.len() - 2) as u16;
    child[4..6].copy_from_slice(&size.to_le_bytes());
    child[6..8].copy_from_slice(&entries.to_le_bytes());
    Ok(Some(child))
}

pub(crate) fn checked_acl(bytes: &[u8]) -> io::Result<&[u8]> {
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    if bytes.len() < 8 || !matches!(bytes[0], 2 | 4) {
        return Err(invalid());
    }
    let size = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
    if size > 8192 - 48 {
        return Err(ErrorKind::FileTooLarge.into());
    }
    if size < 8 || !size.is_multiple_of(4) || bytes.len() < size {
        return Err(invalid());
    }
    let acl = &bytes[..size];
    let mut rest = &acl[8..];
    for _ in 0..u16::from_le_bytes([acl[4], acl[5]]) {
        // Support standard allow and deny ACEs with a complete SID. Object,
        // conditional and audit ACEs require semantics outside this adapter.
        if rest.len() < 16 || !matches!(rest[0], 0 | 1) || rest[8] != 1 || rest[9] > 15 {
            return Err(invalid());
        }
        let len = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
        if len != 16 + 4 * usize::from(rest[9]) || len > rest.len() {
            return Err(invalid());
        }
        rest = &rest[len..];
    }
    Ok(acl)
}
