//! Port of erts/emulator/sys/common/erl_mmap.c, OTP-29.1.1.

mod free_segments;
pub(crate) use free_segments::{Descriptor, FreeSegMap, Order};

use super::{MapError, Protection, RawRegion, page_size};

#[cfg(target_os = "freebsd")]
const NORESERVE: libc::c_int = 0;
#[cfg(not(target_os = "freebsd"))]
const NORESERVE: libc::c_int = libc::MAP_NORESERVE;

const MAP_FLAGS: libc::c_int = libc::MAP_PRIVATE | libc::MAP_ANON;
const READ_WRITE: libc::c_int = libc::PROT_READ | libc::PROT_WRITE;

// Port of erl_mmap.c (os_mmap_virtual), OTP-29.1.1.
pub(crate) fn map_virtual(len: usize) -> Result<RawRegion, MapError> {
    // SAFETY: the kernel selects a fresh address for this anonymous reservation.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_NONE,
            MAP_FLAGS | NORESERVE,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(MapError(std::io::Error::last_os_error()));
    }
    Ok(RawRegion {
        ptr: ptr as usize,
        len,
        protection: Protection {
            read: false,
            write: false,
            execute: false,
        },
    })
}

// Port of erl_mmap.c (os_reserve_physical, os_unreserve_physical), OTP-29.1.1.
pub(crate) fn set_physical(
    reservation: &RawRegion,
    start: usize,
    len: usize,
    reserve: bool,
) -> Result<(), MapError> {
    assert!(start >= reservation.ptr);
    assert!(start + len <= reservation.ptr + reservation.len);
    assert!(start.is_multiple_of(page_size()) && len.is_multiple_of(page_size()));
    let (protection, flags) = if reserve {
        (READ_WRITE, MAP_FLAGS | libc::MAP_FIXED)
    } else {
        (libc::PROT_NONE, MAP_FLAGS | NORESERVE | libc::MAP_FIXED)
    };
    // SAFETY: the mapper owns the checked reservation. Its lock serializes changes to portions
    // that have either yet to be published or already been returned by their last user.
    let ptr = unsafe { libc::mmap(start as *mut _, len, protection, flags, -1, 0) };
    if ptr == libc::MAP_FAILED {
        return Err(MapError(std::io::Error::last_os_error()));
    }
    Ok(())
}

// Port of erl_mmap.c (alloc_desc_insert_free_seg), OTP-29.1.1.
pub(crate) fn map_descriptor_page(hint: usize) -> Result<RawRegion, MapError> {
    let len = page_size();
    // SAFETY: this is a non-fixed address hint for a fresh anonymous mapping.
    let ptr = unsafe { libc::mmap(hint as *mut _, len, READ_WRITE, MAP_FLAGS, -1, 0) };
    if ptr == libc::MAP_FAILED {
        return Err(MapError(std::io::Error::last_os_error()));
    }
    Ok(RawRegion {
        ptr: ptr as usize,
        len,
        protection: Protection::READ_WRITE,
    })
}

/// Forms the carrier's owner view of a unique, committed segment handed out by the mapper.
pub(crate) fn carrier_region(address: usize, len: usize) -> RawRegion {
    RawRegion {
        ptr: address,
        len,
        protection: Protection::READ_WRITE,
    }
}
