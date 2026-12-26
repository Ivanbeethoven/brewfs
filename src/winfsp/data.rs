//! Windows-only metadata kept with the inode so rename, trash, restore and
//! final purge all have the same lifetime as the unnamed file.
use crate::fs::meta_error_to_io;
use crate::meta::{MetaStore, client::MetaClient, layer::MetaLayer};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::io::{self, ErrorKind};
use uuid::Uuid;

const FLAGS: &str = "system.brewfs.winattrs";
const STREAMS: &str = "system.brewfs.streams.v1";
pub const MASK: u32 = 0x02 | 0x04; // HIDDEN | SYSTEM
pub const REPARSE: u32 = 0x400;
pub const LINK_TAG: u32 = 0xa000_000c;
fn display_flags(record: &[u8]) -> u32 {
    let flags = u32::from(record.first().copied().unwrap_or_default()) & MASK;
    if record.len() > 1 {
        flags | REPARSE
    } else {
        flags
    }
}

// Persist only Windows relative symbolic links with an unambiguous target.
// Both strings are offsets from PathBuffer, not the beginning of the record.
pub fn validate_link(buf: &[u8]) -> io::Result<()> {
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    if buf.len() < 20 || buf.len() > 16 * 1024 || !buf.len().is_multiple_of(2) {
        return Err(invalid());
    }
    let word = |i: usize| usize::from(u16::from_le_bytes([buf[i], buf[i + 1]]));
    if buf[..4] != LINK_TAG.to_le_bytes() || buf[16..20] != 1u32.to_le_bytes() {
        return Err(ErrorKind::Unsupported.into());
    }
    if word(4) + 8 != buf.len() {
        return Err(invalid());
    }
    let name = |i: usize| -> io::Result<String> {
        let off = 20 + word(i);
        let len = word(i + 2);
        if !off.is_multiple_of(2) || !len.is_multiple_of(2) {
            return Err(invalid());
        }
        let raw = buf.get(off..off + len).ok_or_else(invalid)?;
        let units: Vec<_> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|w| u16::from_le_bytes([w[0], w[1]]))
            .collect();
        String::from_utf16(&units).map_err(|_| invalid())
    };
    let target = name(8)?;
    let print = name(12)?;
    if (!print.is_empty() && target != print)
        || target.contains([':', '/', '\0'])
        || target.split('\\').any(|part| {
            part.is_empty()
                || part.trim_end_matches(['.', ' ']).is_empty()
                || part.ends_with(['.', ' '])
        })
    {
        return Err(ErrorKind::Unsupported.into());
    }
    Ok(())
}

pub async fn link<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    ino: i64,
) -> io::Result<Option<Vec<u8>>> {
    let raw = meta
        .get_xattr(ino, FLAGS)
        .await
        .map_err(|e| meta_error_to_io(FLAGS, e))?;
    if let Some(mut record) = raw
        && record.len() > 1
    {
        validate_link(&record[1..])?;
        return Ok(Some(record.split_off(1)));
    }
    Ok(None)
}

pub async fn set_link<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    ino: i64,
    link: Option<&[u8]>,
) -> io::Result<()> {
    if !meta.store().supports_xattr_cas() {
        return Err(ErrorKind::Unsupported.into());
    }
    if let Some(buf) = link {
        validate_link(buf)?;
    }
    let old = meta
        .get_xattr(ino, FLAGS)
        .await
        .map_err(|e| meta_error_to_io(FLAGS, e))?;
    let prev = old.as_deref().unwrap_or_default();
    if prev.len() > 1 && link.is_some() {
        return Err(ErrorKind::AlreadyExists.into());
    }
    if prev.len() <= 1 && link.is_none() {
        return Err(ErrorKind::NotFound.into());
    }
    let mut record = vec![(display_flags(prev) & MASK) as u8];
    if let Some(buf) = link {
        record.extend_from_slice(buf);
    }
    if !meta
        .compare_exchange_xattr(ino, FLAGS, old.as_deref(), Some(&record))
        .await
        .map_err(|e| meta_error_to_io(FLAGS, e))?
    {
        return Err(ErrorKind::WouldBlock.into());
    }
    Ok(())
}
const MAX_BYTES: usize = 64 * 1024;
const MAX_STREAMS: usize = 16;

pub async fn attributes<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    inodes: &[i64],
) -> io::Result<Vec<u32>> {
    let store = meta.store();
    if !store.capabilities().xattr {
        return Ok(vec![0; inodes.len()]);
    }
    let values = store
        .get_xattr_batch(inodes, FLAGS)
        .await
        .map_err(|e| meta_error_to_io(FLAGS, e))?;
    Ok(values
        .iter()
        .map(|v| display_flags(v.as_deref().unwrap_or_default()))
        .collect())
}

pub async fn set_attributes<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    ino: i64,
    attrs: u32,
) -> io::Result<()> {
    let bits = (attrs & MASK) as u8;
    if !meta.store().supports_xattr_cas() {
        return meta
            .set_xattr(ino, FLAGS, &[bits], 0)
            .await
            .map_err(|e| meta_error_to_io(FLAGS, e));
    }
    for _ in 0..8 {
        let old = meta
            .get_xattr(ino, FLAGS)
            .await
            .map_err(|e| meta_error_to_io(FLAGS, e))?;
        let mut next = old.clone().unwrap_or_default();
        if next.is_empty() {
            next.push(bits)
        } else {
            next[0] = bits
        }
        if meta
            .compare_exchange_xattr(ino, FLAGS, old.as_deref(), Some(&next))
            .await
            .map_err(|e| meta_error_to_io(FLAGS, e))?
        {
            return Ok(());
        }
    }
    Err(ErrorKind::WouldBlock.into())
}

/// Parse only the final component. Never map an unsupported stream to
/// the unnamed file, especially for delete-on-close or overwrite.
pub fn split(path: &str) -> io::Result<(&str, Option<&str>)> {
    let Some((base, tail)) = path.split_once(':') else {
        return Ok((path, None));
    };
    let (name, kind) = tail.split_once(':').unwrap_or((tail, "$DATA"));
    if base.ends_with('/')
        || !kind.eq_ignore_ascii_case("$DATA")
        || name.contains(['/', '\\', '\0'])
        || name.encode_utf16().count() > 255
        || (name.is_empty() && !tail.starts_with(':'))
    {
        return Err(ErrorKind::InvalidFilename.into());
    }
    Ok((base, (!name.is_empty()).then_some(name)))
}

// The serialized list has one bounded CAS unit. The identity, independent
// of the name, prevents a stale handle changing a deleted/recreated stream.
#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    name: String,
    id: Uuid,
    data: String,
}
impl Record {
    fn bytes(&self) -> io::Result<Vec<u8>> {
        STANDARD
            .decode(&self.data)
            .map_err(|_| ErrorKind::InvalidData.into())
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Stream {
    ino: i64,
    id: Uuid,
}

async fn load<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    ino: i64,
) -> io::Result<(Option<Vec<u8>>, Vec<Record>)> {
    let raw = meta
        .get_xattr(ino, STREAMS)
        .await
        .map_err(|e| meta_error_to_io(STREAMS, e))?;
    let entries = match raw.as_deref() {
        None => vec![],
        Some(bytes) if bytes.len() <= 128 * 1024 => {
            serde_json::from_slice(bytes).map_err(|_| ErrorKind::InvalidData)?
        }
        Some(_) => return Err(ErrorKind::InvalidData.into()),
    };
    Ok((raw, entries))
}

async fn update<M: MetaStore + ?Sized + 'static, R>(
    meta: &MetaClient<M>,
    ino: i64,
    edit: impl Fn(&mut Vec<Record>) -> io::Result<R>,
) -> io::Result<R> {
    for _ in 0..32 {
        let (old, mut entries) = load(meta, ino).await?;
        let result = edit(&mut entries)?;
        let mut total = 0;
        for record in &entries {
            total += record.bytes()?.len();
        }
        if entries.len() > MAX_STREAMS || total > MAX_BYTES {
            return Err(ErrorKind::StorageFull.into());
        }
        let bytes = serde_json::to_vec(&entries)?;
        if bytes.len() > 128 * 1024 {
            return Err(ErrorKind::StorageFull.into());
        }
        let new = (!entries.is_empty()).then_some(bytes.as_slice());
        if meta
            .compare_exchange_xattr(ino, STREAMS, old.as_deref(), new)
            .await
            .map_err(|e| meta_error_to_io(STREAMS, e))?
        {
            return Ok(result);
        }
        tokio::task::yield_now().await;
    }
    Err(ErrorKind::WouldBlock.into())
}

pub async fn list<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    ino: i64,
) -> io::Result<Vec<(String, u64)>> {
    let (_, entries) = load(meta, ino).await?;
    entries
        .into_iter()
        .map(|entry| {
            let len = entry.bytes()?.len();
            Ok((entry.name, len as u64))
        })
        .collect()
}

impl Stream {
    pub async fn open<M: MetaStore + ?Sized + 'static>(
        meta: &MetaClient<M>,
        ino: i64,
        name: &str,
        create: bool,
    ) -> io::Result<(Self, u64)> {
        let matches = |r: &Record| r.name.eq_ignore_ascii_case(name);
        if !create {
            let (_, entries) = load(meta, ino).await?;
            let entry = entries
                .iter()
                .find(|r| matches(r))
                .ok_or(ErrorKind::NotFound)?;
            return Ok((Self { ino, id: entry.id }, entry.bytes()?.len() as u64));
        }
        let id = Uuid::new_v4();
        update(meta, ino, |entries| {
            if entries.iter().any(matches) {
                return Err(ErrorKind::AlreadyExists.into());
            }
            entries.push(Record {
                name: name.to_owned(),
                id,
                data: String::new(),
            });
            Ok((Self { ino, id }, 0))
        })
        .await
    }

    pub async fn bytes<M: MetaStore + ?Sized + 'static>(
        &self,
        meta: &MetaClient<M>,
    ) -> io::Result<Vec<u8>> {
        let (_, entries) = load(meta, self.ino).await?;
        entries
            .iter()
            .find(|r| r.id == self.id)
            .ok_or(ErrorKind::NotFound)?
            .bytes()
    }

    pub async fn delete<M: MetaStore + ?Sized + 'static>(
        &self,
        meta: &MetaClient<M>,
    ) -> io::Result<()> {
        update(meta, self.ino, |entries| {
            let pos = entries
                .iter()
                .position(|r| r.id == self.id)
                .ok_or(ErrorKind::NotFound)?;
            entries.remove(pos);
            Ok(())
        })
        .await
    }

    async fn edit<M: MetaStore + ?Sized + 'static>(
        &self,
        meta: &MetaClient<M>,
        f: impl Fn(&mut Vec<u8>) -> io::Result<usize>,
    ) -> io::Result<(usize, u64)> {
        update(meta, self.ino, |entries| {
            let entry = entries
                .iter_mut()
                .find(|r| r.id == self.id)
                .ok_or(ErrorKind::NotFound)?;
            let mut bytes = entry.bytes()?;
            let n = f(&mut bytes)?;
            entry.data = STANDARD.encode(&bytes);
            Ok((n, bytes.len() as u64))
        })
        .await
    }

    pub async fn resize<M: MetaStore + ?Sized + 'static>(
        &self,
        meta: &MetaClient<M>,
        size: u64,
        allocation: bool,
    ) -> io::Result<u64> {
        self.edit(meta, |data| {
            let size = if allocation {
                size.min(data.len() as u64)
            } else {
                size
            };
            if size > MAX_BYTES as u64 {
                return Err(ErrorKind::FileTooLarge.into());
            }
            data.resize(size as usize, 0);
            Ok(0)
        })
        .await
        .map(|(_, len)| len)
    }

    pub async fn write<M: MetaStore + ?Sized + 'static>(
        &self,
        meta: &MetaClient<M>,
        input: &[u8],
        offset: u64,
        append: bool,
        constrained: bool,
    ) -> io::Result<(usize, u64)> {
        self.edit(meta, |data| {
            let offset = if append { data.len() as u64 } else { offset };
            let n = if constrained {
                (data.len() as u64)
                    .saturating_sub(offset)
                    .min(input.len() as u64) as usize
            } else {
                input.len()
            };
            if n == 0 {
                return Ok(0);
            }
            let end = offset.saturating_add(n as u64);
            if end > MAX_BYTES as u64 {
                return Err(ErrorKind::FileTooLarge.into());
            }
            data.resize(data.len().max(end as usize), 0);
            data[offset as usize..end as usize].copy_from_slice(&input[..n]);
            Ok(n)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn winfsp_stream_paths() {
        assert_eq!(split("/base").unwrap(), ("/base", None));
        assert_eq!(split("/base::$DATA").unwrap(), ("/base", None));
        for name in ["/dir/file:x", "/dir/file:x:$data"] {
            assert_eq!(split(name).unwrap(), ("/dir/file", Some("x")));
        }
        for bad in [
            "/file:",
            "/dir:file/n",
            "/a::",
            "/a:b:$INDEX_ALLOCATION",
            "/a:b:c:d",
            "/:x",
        ] {
            assert!(split(bad).is_err(), "{bad}");
        }
    }
}
