//! `Binary*` references held by NIF binaries, I/O vectors and queues.
//!
//! erts hands the NIF the `Binary*` itself (`ErlNifBinary.ref_bin`, `ErlNifIOVec.ref_bins`,
//! `ErtsIOQBinary`) and counts references on it with `erts_refc_inc` / `erts_bin_release`.
//! The handles here are the same `Binary*`: an ordinary, driver or magic Binary header.
// Port of erts/emulator/beam/erl_binary.h (erts_bin_drv_alloc_fnf, erts_bin_nrml_alloc_fnf,
// erts_bin_realloc_fnf, erts_bin_release) as erl_nif.c and erl_io_queue.c use them, OTP-29.1.1.
use arinsal_alloc::raw::OwnedBinaryRef;
use arinsal_alloc::typed::BinaryBlock;
use std::ffi::c_void;

/// `orig_bytes` of a Binary: four header words in.
const ORIG_BYTES_OFFSET: usize = 4 * 8;

/// `bin->orig_bytes`.
pub(crate) fn orig_bytes(bin: *mut c_void) -> *mut u8 {
    bin.cast::<u8>().wrapping_add(ORIG_BYTES_OFFSET)
}

/// The handle of a retained reference: the reference moves to the handle.
pub(crate) fn handle_from_owner(owner: OwnedBinaryRef) -> *mut c_void {
    owner.into_raw().cast_mut().cast()
}

/// The reference a handle holds, taken back from it.
///
/// # Safety
/// `handle` is a live `Binary*` whose count the caller owns and gives up here.
pub(crate) unsafe fn owner_from_handle(handle: *mut c_void) -> OwnedBinaryRef {
    // SAFETY: forwarded from the caller.
    unsafe { OwnedBinaryRef::from_raw_held(handle.cast_const().cast()) }
}

/// `erts_refc_inc(&bin->intern.refc, 2)`: another count on the same Binary.
pub(crate) fn handle_clone(handle: *mut c_void) -> *mut c_void {
    // SAFETY: `handle` holds a count, so the header is live while it is borrowed here.
    let held = unsafe { owner_from_handle(handle) };
    let copy = held.try_clone().expect("retained Binary has a live count");
    let _ = held.into_raw();
    handle_from_owner(copy)
}

/// `erts_bin_release`: drop the handle's count, freeing the Binary at zero. Null is ignored.
pub(crate) fn handle_free(handle: *mut c_void) {
    if let Some(bp) = std::ptr::NonNull::new(handle.cast::<u64>()) {
        // SAFETY: the handle owns one count on this live Binary.
        unsafe { arinsal_alloc::raw::erts_bin_release(bp) }
    }
}

/// `erts_bin_drv_alloc_fnf(len)` (`enif_alloc_binary`): a fresh Binary with one count, and
/// the address of its bytes.
pub(crate) fn alloc_block(len: usize) -> Option<(*mut c_void, *mut u8)> {
    let header = BinaryBlock::drv_alloc_fnf(len).ok()?.into_raw();
    let bin = header.cast_mut().cast::<c_void>();
    Some((bin, orig_bytes(bin)))
}

/// `erts_bin_realloc_fnf`: the Binary `bin` resized to `len` bytes, its bytes kept; null when
/// the allocator cannot obtain the block (the old Binary is then unchanged).
pub(crate) fn realloc_block(bin: *mut c_void, len: usize) -> *mut c_void {
    // SAFETY: `bin` is the caller's live Binary with its single count.
    let held = unsafe { owner_from_handle(bin) };
    let Ok(mut block) = BinaryBlock::borrow_from_view(held.view()) else {
        let _ = held.into_raw();
        return std::ptr::null_mut();
    };
    let _ = held.into_raw();
    if block.realloc_fnf(len).is_err() {
        return std::ptr::null_mut();
    }
    block.into_raw().cast_mut().cast()
}

/// A copy of `len` bytes at `bytes` in a fresh Binary, with the address of the copy.
pub(crate) fn copy_to_block(bytes: *const u8, len: usize) -> Option<(*mut c_void, *mut u8)> {
    let (handle, block) = alloc_block(len)?;
    // SAFETY: the new Binary holds `len` bytes and `bytes` is readable for `len` bytes.
    unsafe { std::ptr::copy_nonoverlapping(bytes, block, len) };
    Some((handle, block))
}
