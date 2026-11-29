//! Port of erts/emulator/beam/erl_proc_sig_queue.c (receive marker block), OTP-29.1.1.

use super::ReceiveMarkers;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_term::GcRootSet;
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};

pub(super) fn recv_marker_block(slot: &*mut c_void) -> Option<&ReceiveMarkers> {
    // SAFETY: the queue slot owns the initialized block whenever it is non-null.
    unsafe { slot.cast::<ReceiveMarkers>().as_ref() }
}

pub(super) fn recv_marker_block_mut(slot: &mut *mut c_void) -> Option<&mut ReceiveMarkers> {
    // SAFETY: the process owns the block under MAIN, and the slot is borrowed exclusively.
    unsafe { slot.cast::<ReceiveMarkers>().as_mut() }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (recv_marker_alloc_block), OTP-29.1.1.
pub(super) fn recv_marker_alloc_block(slot: &mut *mut c_void) {
    debug_assert!(slot.is_null());
    let ptr = erts_alloc_fnf(ErtsAlcType::RECV_MARK_BLK, size_of::<ReceiveMarkers>())
        .expect("allocate ErtsRecvMarkerBlock")
        .cast::<ReceiveMarkers>();
    // SAFETY: the typed allocation is sized and aligned for the block.
    unsafe { ptr.as_ptr().write(ReceiveMarkers::new_block()) };
    *slot = ptr.as_ptr().cast();
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (recv_marker_deallocate,
// erts_proc_sig_cleanup_queues), OTP-29.1.1.
pub(crate) fn recv_marker_free_block(slot: &mut *mut c_void) {
    if let Some(block) = NonNull::new(std::mem::replace(slot, null_mut())) {
        erts_free(ErtsAlcType::RECV_MARK_BLK, block.cast());
    }
}

// Port of erts/emulator/beam/erl_gc.c (setup_rootset), OTP-29.1.1.
pub(crate) fn put_recv_marker_refs(slot: *mut c_void, roots: &mut GcRootSet<'_>) {
    // SAFETY: the process owns the block throughout collection under MAIN. The collector
    // only borrows these reference words, in the allocation separate from the queue header.
    if let Some(block) = unsafe { slot.cast::<ReceiveMarkers>().as_mut() } {
        roots.push(&mut block.refs);
    }
}
