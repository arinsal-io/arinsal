//! The literal area a collection copies out of (`erts_copy_literal_area`), its publication and its owner.
//!
//! Port of erts/emulator/beam/erl_gc.c (the copy-literal area global) and erl_bif_persistent.c
//! (`delete_tuple`), OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

erts_cache_aligned! {
    static COPY_LITERAL_AREA: std::sync::atomic::AtomicPtr<crate::ErtsLiteralArea> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
}

/// Take ownership of a published literal allocation when it leaves its table.
///
/// # Safety
/// `area` must be the uniquely owned, initialized `ERTS_ALC_T_LITERAL` block.
// Port of erts/emulator/beam/erl_bif_persistent.c (delete_tuple), OTP-29.1.1.
pub unsafe fn take_literal_area(area: NonNull<crate::ErtsLiteralArea>) -> crate::LiteralAreaOwner {
    crate::LiteralAreaOwner::from_raw(std::num::NonZeroUsize::new(area.as_ptr() as usize).unwrap())
}

pub(crate) fn owned_literal_area(area: &crate::LiteralAreaOwner) -> &crate::ErtsLiteralArea {
    // SAFETY: the owner keeps the initialized header live for the borrow.
    unsafe { &*area.as_ptr() }
}

/// `ERTS_SET_COPY_LITERAL_AREA`: the collector publishes an owned area or null.
///
/// # Safety
/// Only the collector can replace the pointer. The previous area must stay live
/// until thread progress and the scheduler block counters allow its release.
pub unsafe fn publish_copy_literal_area(area: *mut crate::ErtsLiteralArea) {
    COPY_LITERAL_AREA.store(area, Ordering::Release);
}

/// `ERTS_COPY_LITERAL_AREA`: the header address published by the literal collector.
pub fn copy_literal_area_ptr() -> *mut crate::ErtsLiteralArea {
    COPY_LITERAL_AREA.load(Ordering::Acquire)
}

/// The area published by the literal collector for an outstanding copy task.
///
/// # Safety
/// The collector must be waiting for this process's copy reply for the duration
/// of the borrow, or the area must be protected by thread progress or a block counter.
pub unsafe fn current_copy_literal_area<'a>() -> Option<&'a crate::ErtsLiteralArea> {
    let area = copy_literal_area_ptr();
    // SAFETY: the caller keeps the published header live for the borrow.
    unsafe { area.as_ref() }
}

/// Read the published area's start and byte size, or two zero words when inactive.
pub(crate) fn copy_literal_area() -> (usize, usize) {
    // The collector retains the published area until its release handshake has passed
    // every process that can be copying from it.
    // SAFETY: this is called from within a scheduler's copy or collector pass.
    unsafe { current_copy_literal_area() }.map_or((0, 0), |area| {
        let (start, end) = area.range();
        (start, end - start)
    })
}
