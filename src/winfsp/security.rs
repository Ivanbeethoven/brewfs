//! Synthetic self-relative SECURITY_DESCRIPTOR for a mount without persistent
//! Windows ACLs. The role and VFS still authorize every operation.
use super::permission;
use std::ffi::c_void;

fn descriptor(permissions: u32, directory: bool) -> [u8; 76] {
    let mut mask = 0x0012_0080u32; // synchronize, read control and attributes
    if permissions & permission::READ != 0 {
        mask |= 0x29; // read data / list directory, read EA, execute / traverse
    }
    if permissions & permission::WRITE != 0 {
        mask |= 0x110; // write EA and attributes
        // ReplaceFileW requests WRITE_DAC on the replacement before copying
        // the old DACL. The callback below only acknowledges an exact copy.
        if !directory {
            mask |= 0x0004_0000;
        }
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

// WinFsp passes a self-relative Windows descriptor. Owner and group can
// be absent on a DACL-only copy, so compare the ACL, not the whole buffer.
fn preserves_dacl(permissions: u32, information: u32, sd: &[u8]) -> bool {
    const DACL: u32 = 4;
    const UNPROTECTED_DACL: u32 = 0x2000_0000;
    if permissions & permission::WRITE == 0
        || information & !UNPROTECTED_DACL != DACL
        || sd.len() < 20
        || sd[0] != 1
        // SE_SELF_RELATIVE | SE_DACL_PRESENT, no protection or inheritance.
        || u16::from_le_bytes([sd[2], sd[3]]) & 0x950c != 0x8004
    {
        return false;
    }
    let offset = u32::from_le_bytes(sd[16..20].try_into().unwrap()) as usize;
    let expected = descriptor(permissions, false);
    let acl = &expected[48..];
    offset >= 20 && sd.get(offset..).is_some_and(|bytes| bytes.starts_with(acl))
}

#[cfg(windows)]
pub(super) fn copy_is_unchanged(
    permissions: u32,
    information: u32,
    modification: winfsp::filesystem::ModificationDescriptor,
) -> bool {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn IsValidSecurityDescriptor(sd: *mut c_void) -> i32;
        fn GetSecurityDescriptorLength(sd: *mut c_void) -> u32;
    }

    let sd = modification.as_mut_ptr();
    // SAFETY: WinFsp owns the descriptor for this callback. Validate it and
    // require relative offsets before borrowing the contiguous byte buffer.
    let bytes = unsafe {
        if sd.is_null() || IsValidSecurityDescriptor(sd) == 0 || *sd.cast::<u8>().add(3) & 0x80 == 0
        {
            return false;
        }
        let len = GetSecurityDescriptorLength(sd) as usize;
        std::slice::from_raw_parts(sd.cast::<u8>(), len)
    };
    preserves_dacl(permissions, information, bytes)
}

pub(super) fn copy_descriptor(
    permissions: u32,
    directory: bool,
    buffer: Option<&mut [c_void]>,
) -> Option<u64> {
    let bytes = descriptor(permissions, directory);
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
    fn only_allow_identical_file_dacl_copies_on_writable_mounts() {
        let role = permission::ALL;
        let full = descriptor(role, false);
        assert_eq!(full[62] & 4, 4);
        assert_eq!(descriptor(permission::READ, false)[62] & 4, 0);
        assert_eq!(descriptor(role, true)[62] & 4, 0);
        assert!(preserves_dacl(role, 4, &full));
        let mut copy = full[..20].to_vec();
        copy[4..16].fill(0);
        copy[16] = 20;
        copy.extend_from_slice(&full[48..]);
        assert!(preserves_dacl(role, 4, &copy));
        assert!(preserves_dacl(role, 0x2000_0004, &copy));
        for info in [0, 1, 2, 5, 8, 0x8000_0004] {
            assert!(!preserves_dacl(role, info, &copy));
        }
        assert!(!preserves_dacl(
            permission::READ,
            4,
            &descriptor(permission::READ, false)
        ));
        assert!(!preserves_dacl(role, 4, &copy[..47]));
        for byte in [2, 3, 16, 22, 29, 32, 44] {
            let mut changed = copy.clone();
            changed[byte] ^= match byte {
                2 => 4,
                3 => 0x10,
                _ => 1,
            };
            assert!(!preserves_dacl(role, 4, &changed));
        }
    }

    #[test]
    fn security_descriptor_size_probe_and_copy() {
        assert_eq!(copy_descriptor(permission::READ, false, None), Some(76));
        let mut dst = [0u8; 80];
        // SAFETY: this writable byte array backs the WinFsp-style output buffer.
        let buf =
            unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<c_void>(), dst.len()) };
        assert_eq!(
            copy_descriptor(permission::READ, false, Some(&mut buf[..75])),
            None
        );
        assert_eq!(
            copy_descriptor(permission::READ, false, Some(buf)),
            Some(76)
        );
        assert_eq!(&dst[..76], &descriptor(permission::READ, false));
        assert_eq!(&dst[76..], &[0; 4]);
        assert_eq!(dst[60] & 6, 0);
        assert_eq!(descriptor(permission::CREATE, true)[60] & 6, 6);
        assert_eq!(descriptor(permission::CREATE, false)[60] & 6, 0);
    }
}
