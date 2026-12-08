//! `ErlDrvBinary` and `driver_alloc` memory.
//!
//! Port of erts/emulator/beam/io.c (driver_alloc_binary, driver_realloc_binary,
//! driver_free_binary, driver_binary_get_refc, driver_binary_inc_refc,
//! driver_binary_dec_refc) and erl_binary.h (ErtsBinary, Binary2ErlDrvBinary,
//! ErlDrvBinary2Binary), OTP-29.1.1.
//!
//! A driver binary is an ordinary erts `Binary` (`erts_bin_drv_alloc_fnf`, `BIN_FLAG_DRV`):
//! the driver sees the interior `ErlDrvBinary` that overlaps `Binary.orig_size`, and every
//! reference operation steps back to the header to use the one atomic count.

use std::ffi::{c_char, c_void};
use std::sync::atomic::Ordering;

use arinsal_alloc::raw::{BinaryView, DRIVER_BINARY_OFFSET, header_of_driver_binary};
use arinsal_alloc::typed::BinaryBlock;

use crate::drv::layout;

/// Public `ErlDrvBinary` header; `orig_bytes` follows `orig_size`.
#[repr(C)]
pub struct ErlDrvBinary {
    /// Total length of the binary.
    pub orig_size: isize,
    orig_bytes: [c_char; 1],
}

const _: () =
    assert!(std::mem::offset_of!(ErlDrvBinary, orig_size) == layout::OFF_ErlDrvBinary_orig_size);
const _: () =
    assert!(std::mem::offset_of!(ErlDrvBinary, orig_bytes) == layout::OFF_ErlDrvBinary_orig_bytes);
// `offsetof(ErtsBinary, driver.binary)`: `ErlDrvBinary.orig_size` is `Binary.orig_size`.
const _: () = assert!(DRIVER_BINARY_OFFSET == 3 * size_of::<u64>());

const DATA_OFFSET: usize = layout::OFF_ErlDrvBinary_orig_bytes;
const HEADER_WORDS: usize = 4;

/// `Binary2ErlDrvBinary`.
pub(crate) fn driver_binary(header: *const u64) -> *mut ErlDrvBinary {
    header
        .cast::<u8>()
        .wrapping_add(DRIVER_BINARY_OFFSET)
        .cast_mut()
        .cast()
}

/// `Binary2ErlDrvBinary` of a driver binary the runtime holds as a `RefcBinary`: the
/// `ErlDrvBinary` whose `orig_bytes` is the payload.
pub(crate) fn of_refc(bin: &arinsal_term::RefcBinary) -> *mut ErlDrvBinary {
    bin.as_ptr().wrapping_sub(DATA_OFFSET).cast_mut().cast()
}

/// `ErlDrvBinary2Binary`: the header and its allocation, bounded by `orig_size`.
pub(crate) fn view<'a>(bin: *mut ErlDrvBinary) -> BinaryView<'a> {
    let header = header_of_driver_binary(bin.cast::<u8>());
    // SAFETY: every ErlDrvBinary the ABI hands out lies DRIVER_BINARY_OFFSET bytes into a live
    // Binary allocation; orig_size bounds its payload.
    unsafe {
        let size = usize::try_from((*bin).orig_size).unwrap_or(0);
        BinaryView::from_header(header, HEADER_WORDS + size.div_ceil(size_of::<u64>()))
    }
}

/// Port of erts/emulator/beam/io.c (driver_alloc_binary), OTP-29.1.1.
pub fn alloc_binary(size: usize) -> *mut ErlDrvBinary {
    match BinaryBlock::drv_alloc_fnf(size) {
        Ok(block) => driver_binary(block.into_raw()),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Port of io.c (driver_realloc_binary): `erts_bin_realloc_fnf` of the Binary behind `bin`.
pub fn realloc_binary(bin: *mut ErlDrvBinary, size: usize) -> *mut ErlDrvBinary {
    if bin.is_null() {
        return alloc_binary(size);
    }
    let Ok(mut block) = BinaryBlock::borrow_from_view(view(bin)) else {
        return std::ptr::null_mut();
    };
    if block.realloc_fnf(size).is_err() {
        return std::ptr::null_mut();
    }
    driver_binary(block.into_raw())
}

/// Port of io.c (driver_free_binary): `erts_bin_release`, freeing at zero.
pub fn free_binary(bin: *mut ErlDrvBinary) {
    if bin.is_null() {
        return;
    }
    BinaryBlock::release_view(view(bin)).expect("driver binary has allocator metadata");
}

/// `driver_binary_get_refc`: `erts_refc_read`.
pub(crate) fn get_refc(bin: *mut ErlDrvBinary) -> isize {
    view(bin).load(2, Ordering::Relaxed).unwrap_or(0) as isize
}

/// `driver_binary_inc_refc`: `erts_refc_inctest`, no release at any value.
pub(crate) fn inc_refc(bin: *mut ErlDrvBinary) -> isize {
    view(bin).fetch_add(2, 1, Ordering::Relaxed).unwrap_or(0) as isize + 1
}

/// `driver_binary_dec_refc`: `erts_refc_dectest`, which never frees.
pub(crate) fn dec_refc(bin: *mut ErlDrvBinary) -> isize {
    view(bin).fetch_sub(2, 1, Ordering::AcqRel).unwrap_or(0) as isize - 1
}

/// Data pointer of a binary from this module.
pub(crate) fn bytes_ptr(bin: *mut ErlDrvBinary) -> *mut u8 {
    bin.cast::<u8>().wrapping_add(DATA_OFFSET)
}

/// Transfer the driver callback's binary reference to the port control result.
// Port of erts/emulator/beam/io.c:4120 (write_port_control_result), OTP-29.1.1.
pub(crate) fn take_binary(bin: *mut ErlDrvBinary) -> arinsal_alloc::raw::OwnedBinaryRef {
    BinaryBlock::borrow_from_view(view(bin))
        .expect("driver binary has allocator metadata")
        .into_reference()
}

/// New driver binary holding `data`.
pub(crate) fn from_bytes(data: &[u8]) -> *mut ErlDrvBinary {
    let bin = alloc_binary(data.len());
    if !bin.is_null() {
        // SAFETY: the binary has room for data.len() bytes and does not overlap `data`.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), bytes_ptr(bin), data.len()) };
    }
    bin
}

/// `driver_alloc` (erts_alloc_fnf of ERTS_ALC_T_DRV).
pub fn alloc(size: usize) -> *mut c_void {
    arinsal_alloc::typed::driver_alloc(size).cast()
}

/// `driver_realloc`.
pub fn realloc(ptr: *mut c_void, size: usize) -> *mut c_void {
    arinsal_alloc::typed::driver_realloc(ptr.cast(), size).cast()
}

/// `driver_free`.
pub fn free(ptr: *mut c_void) {
    arinsal_alloc::typed::driver_free(ptr.cast());
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_alloc::typed::BIN_FLAG_DRV;
    use similar_asserts::assert_eq;

    /// `driver_alloc_binary` returns `Binary2ErlDrvBinary` of a `BIN_FLAG_DRV` Binary with a
    /// count of one; the driver reference operations use that header's count.
    #[test]
    fn driver_binary_is_an_erts_binary() {
        crate::nif_test_support::start_nif_test_scheduler();
        let bin = alloc_binary(5);
        assert!(!bin.is_null());
        let header = header_of_driver_binary(bin.cast::<u8>());
        assert_eq!(
            bin.cast::<u8>(),
            header.cast::<u8>().wrapping_add(24).cast_mut()
        );
        let v = view(bin);
        assert_eq!(v.flags(), Some(BIN_FLAG_DRV));
        assert_eq!(v.capacity(), Some(5));
        // SAFETY: `bin` is a live driver binary.
        assert_eq!(unsafe { (*bin).orig_size }, 5);
        assert_eq!(bytes_ptr(bin).cast_const(), v.bytes_ptr());
        assert_eq!(get_refc(bin), 1);
        assert_eq!(inc_refc(bin), 2);
        assert_eq!(v.load(2, Ordering::Relaxed), Some(2));
        assert_eq!(dec_refc(bin), 1);
        assert_eq!(inc_refc(bin), 2);
        free_binary(bin);
        assert_eq!(get_refc(bin), 1);
        free_binary(bin);
    }

    /// `driver_realloc_binary` keeps the bytes and updates `orig_size`; NULL allocates.
    #[test]
    fn realloc_keeps_bytes_and_size() {
        crate::nif_test_support::start_nif_test_scheduler();
        let bin = realloc_binary(std::ptr::null_mut(), 3);
        assert!(!bin.is_null());
        crate::drv::mem::slice_mut(bytes_ptr(bin), 3).copy_from_slice(b"abc");
        let bin = realloc_binary(bin, 4096);
        assert!(!bin.is_null());
        // SAFETY: `bin` is a live driver binary.
        assert_eq!(unsafe { (*bin).orig_size }, 4096);
        assert_eq!(view(bin).capacity(), Some(4096));
        assert_eq!(crate::drv::mem::slice(bytes_ptr(bin), 3), b"abc");
        assert_eq!(get_refc(bin), 1);
        free_binary(bin);
        free_binary(std::ptr::null_mut());
    }
}
