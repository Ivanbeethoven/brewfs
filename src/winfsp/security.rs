//! Windows DACLs live with the inode. The mount role and POSIX authorization
//! apply independently. Windows owner and group remain SYSTEM and Administrators.
use crate::fs::meta_error_to_io;
use crate::meta::{MetaStore, client::MetaClient, layer::MetaLayer};
use std::ffi::c_void;
use std::io::{self, ErrorKind};

/// Mount capabilities in the Windows users file.
pub mod permission {
    pub const READ: u32 = 1 << 0;
    pub const WRITE: u32 = 1 << 1;
    pub const CREATE: u32 = 1 << 2;
    pub const DELETE: u32 = 1 << 3;
    pub const RENAME: u32 = 1 << 4;
    pub const TRASH: u32 = 1 << 5;
    pub const ALL: u32 = READ | WRITE | CREATE | DELETE | RENAME | TRASH;
}

const XATTR: &str = "system.brewfs.windacl.v1";
const OWNER: u32 = 1;
const GROUP: u32 = 2;
const DACL: u32 = 4;
const PROTECTED: u32 = 0x8000_0000;
const UNPROTECTED: u32 = 0x2000_0000;
const DACL_OFFSET: usize = 48;
const MAX_DESCRIPTOR: usize = 8192;
const PRESENT_RELATIVE: u16 = 0x8004;
const DACL_FLAGS: u16 = 0x1508; // defaulted, auto-inherit request, auto-inherited, protected

fn descriptor(permissions: u32, directory: bool) -> [u8; 76] {
    let mut mask = 0x0012_0080u32; // synchronize, read control and attributes
    if permissions & permission::READ != 0 {
        mask |= 0x29; // read data / list directory, read EA, execute / traverse
    }
    if permissions & permission::WRITE != 0 {
        mask |= 0x110; // write EA and attributes
        mask |= 0x0004_0000; // WRITE_DAC, still subject to the mount role and POSIX ownership
    }
    let modify = if directory {
        permission::CREATE
    } else {
        permission::WRITE
    };
    if permissions & modify != 0 {
        mask |= 0x06; // write / append data, or add file / subdirectory
    }
    if permissions & (permission::DELETE | permission::RENAME) != 0 {
        mask |= 0x0001_0000;
    }
    if directory && permissions & permission::DELETE != 0 {
        mask |= 0x40; // delete child
    }
    let mut bytes = [
        1, 0, 4, 128, // revision 1, SE_SELF_RELATIVE | SE_DACL_PRESENT
        20, 0, 0, 0, 32, 0, 0, 0, 0, 0, 0, 0, 48, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0,
        0, // owner SYSTEM
        1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0, // group BUILTIN Administrators
        2, 0, 28, 0, 1, 0, 0, 0, // ACL revision 2, one ACE
        0, 0, 20, 0, 0, 0, 0, 0, // ACCESS_ALLOWED_ACE
        1, 1, 0, 0, 0, 0, 0, 5, 11, 0, 0, 0, // Authenticated Users
    ];
    bytes[60..64].copy_from_slice(&mask.to_le_bytes());
    bytes
}

// Store just DACL-related control bits and the ACL, never owner, group,
// SACL, or pointers. Check framing before passing persisted data to Windows.
fn checked_acl(bytes: &[u8]) -> io::Result<&[u8]> {
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    if bytes.len() < 8 || !matches!(bytes[0], 2 | 4) {
        return Err(invalid());
    }
    let size = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
    if size > MAX_DESCRIPTOR - DACL_OFFSET {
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

pub(crate) fn encode(information: u32, sd: &[u8]) -> io::Result<Vec<u8>> {
    if information & !(PROTECTED | UNPROTECTED | OWNER | GROUP) != DACL
        || information & (PROTECTED | UNPROTECTED) == (PROTECTED | UNPROTECTED)
    {
        return Err(ErrorKind::Unsupported.into());
    }
    if sd.len() < 20 || sd[0] != 1 {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut control = u16::from_le_bytes([sd[2], sd[3]]);
    let offset = u32::from_le_bytes(sd[16..20].try_into().unwrap()) as usize;
    if control & PRESENT_RELATIVE != PRESENT_RELATIVE || offset < 20 || !offset.is_multiple_of(4) {
        // A NULL DACL would implicitly grant everyone all access.
        return Err(ErrorKind::Unsupported.into());
    }
    // Some Windows providers resubmit the owner and group together with
    // the DACL. Never accept a change to either SID, even in a mixed request.
    if information & (OWNER | GROUP) != 0 {
        let fixed = descriptor(0, false);
        for (part, index, sid) in [(OWNER, 4, &fixed[20..32]), (GROUP, 8, &fixed[32..48])] {
            if information & part != 0 {
                let start = u32::from_le_bytes(sd[index..index + 4].try_into().unwrap()) as usize;
                if start < 20 || !sd.get(start..).is_some_and(|bytes| bytes.starts_with(sid)) {
                    return Err(ErrorKind::Unsupported.into());
                }
            }
        }
    }
    if information & PROTECTED != 0 {
        control |= 0x1000;
    } else if information & UNPROTECTED != 0 {
        control &= !0x1000;
    }
    let acl = checked_acl(sd.get(offset..).ok_or(ErrorKind::InvalidData)?)?;
    let mut record = (control & DACL_FLAGS).to_le_bytes().to_vec();
    record.extend_from_slice(acl);
    Ok(record)
}

fn decode(record: &[u8]) -> io::Result<Vec<u8>> {
    let acl = checked_acl(record.get(2..).ok_or(ErrorKind::InvalidData)?)?;
    let flags = u16::from_le_bytes([record[0], record[1]]);
    if flags & !DACL_FLAGS != 0 || record.len() != acl.len() + 2 {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut sd = descriptor(0, false)[..DACL_OFFSET].to_vec();
    sd[2..4].copy_from_slice(&(PRESENT_RELATIVE | flags).to_le_bytes());
    sd.extend_from_slice(acl);
    Ok(sd)
}

pub(crate) async fn read<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    ino: i64,
    permissions: u32,
    directory: bool,
) -> io::Result<Vec<u8>> {
    if meta.store().supports_xattr_cas()
        && let Some(record) = meta
            .get_xattr(ino, XATTR)
            .await
            .map_err(|e| meta_error_to_io(XATTR, e))?
    {
        return decode(&record);
    }
    let mut default = descriptor(permissions, directory);
    if meta.store().supports_xattr_cas() && permissions & permission::WRITE != 0 {
        // Set-Acl requests WRITE_OWNER to resubmit unchanged owner/group.
        // encode() accepts only the exact original SIDs alongside a DACL.
        default[62] |= 8;
    }
    Ok(default.to_vec())
}

pub(crate) async fn write<M: MetaStore + ?Sized + 'static>(
    meta: &MetaClient<M>,
    ino: i64,
    permissions: u32,
    directory: bool,
    record: &[u8],
) -> io::Result<()> {
    if permissions & permission::WRITE == 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let sd = decode(record)?;
    if !meta.store().supports_xattr_cas() {
        // Preserve editor compatibility on stores without an atomic update.
        return if !directory && sd == descriptor(permissions, false) {
            Ok(())
        } else {
            Err(ErrorKind::Unsupported.into())
        };
    }
    let previous = meta
        .get_xattr(ino, XATTR)
        .await
        .map_err(|e| meta_error_to_io(XATTR, e))?;
    if previous.as_deref() == Some(record) {
        return Ok(());
    }
    if !meta
        .compare_exchange_xattr(ino, XATTR, previous.as_deref(), Some(record))
        .await
        .map_err(|e| meta_error_to_io(XATTR, e))?
    {
        return Err(ErrorKind::WouldBlock.into());
    }
    Ok(())
}

#[cfg(all(windows, feature = "winfsp"))]
pub(crate) fn modification(
    information: u32,
    modification: winfsp::filesystem::ModificationDescriptor,
) -> io::Result<Vec<u8>> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn IsValidSecurityDescriptor(sd: *mut c_void) -> i32;
        fn GetSecurityDescriptorLength(sd: *mut c_void) -> u32;
    }
    let sd = modification.as_mut_ptr();
    // SAFETY: WinFsp owns the input for this callback. Only borrow the
    // contiguous bytes of a validated self-relative descriptor.
    let bytes = unsafe {
        if sd.is_null() || IsValidSecurityDescriptor(sd) == 0 || *sd.cast::<u8>().add(3) & 0x80 == 0
        {
            return Err(ErrorKind::InvalidData.into());
        }
        std::slice::from_raw_parts(sd.cast::<u8>(), GetSecurityDescriptorLength(sd) as usize)
    };
    encode(information, bytes)
}

pub(crate) fn copy_descriptor(bytes: &[u8], buffer: Option<&mut [c_void]>) -> Option<u64> {
    if let Some(dst) = buffer {
        if dst.len() < bytes.len() {
            return None;
        }
        // SAFETY: WinFsp supplies a writable byte buffer sized in bytes. Its
        // capacity was checked above and the source is a separate stack array.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                dst.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            )
        };
    }
    Some(bytes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dacl_roundtrip_and_protection_do_not_change_owner_or_group() {
        let mut file = descriptor(permission::ALL, false);
        file[60] &= !2;
        let mut incoming = file[..20].to_vec();
        incoming[4..16].fill(0);
        incoming[16] = 20;
        incoming.extend_from_slice(&file[DACL_OFFSET..]);
        assert_eq!(decode(&encode(DACL, &incoming).unwrap()).unwrap(), file);
        let protected = decode(&encode(DACL | PROTECTED, &incoming).unwrap()).unwrap();
        assert_eq!(protected[3], 0x90);
        assert_eq!(
            decode(&encode(DACL | UNPROTECTED, &protected).unwrap()).unwrap(),
            file
        );
        let all = OWNER | GROUP | DACL;
        assert_eq!(decode(&encode(all, &file).unwrap()).unwrap(), file);
        for i in [28, 44] {
            let mut changed = file;
            changed[i] ^= 1;
            assert!(encode(all, &changed).is_err());
        }
        for info in [0, 1, 2, 5, 8, 0xa000_0004] {
            assert!(encode(info, &incoming).is_err());
        }
        assert!(encode(DACL, &incoming[..47]).is_err());
        incoming[16] = 0;
        assert!(encode(DACL, &incoming).is_err());
        assert!(decode(&[0, 0, 2, 0, 8, 0, 1, 0, 0, 0]).is_err());
        assert_eq!(descriptor(permission::READ, false)[62] & 4, 0);
        assert_eq!(descriptor(permission::WRITE, true)[62] & 4, 4);
    }

    #[test]
    fn security_descriptor_size_probe_and_copy() {
        let sd = descriptor(permission::READ, false);
        assert_eq!(copy_descriptor(&sd, None), Some(76));
        let mut dst = [0u8; 80];
        // SAFETY: this writable byte array backs the WinFsp-style output buffer.
        let buf =
            unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<c_void>(), dst.len()) };
        assert_eq!(copy_descriptor(&sd, Some(&mut buf[..75])), None);
        assert_eq!(copy_descriptor(&sd, Some(buf)), Some(76));
        assert_eq!(&dst[..76], &sd);
        assert_eq!(&dst[76..], &[0; 4]);
    }
}
