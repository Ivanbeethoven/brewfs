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
