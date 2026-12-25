//! Link-time calls from the term layer into the runtime's timer and distribution-entry code.
//!
//! Port of erts/emulator/beam/dist.c (`erts_find_or_insert_dist_entry`, `erts_deref_dist_entry`, `erts_ref_dist_entry`)
//! and erl_hl_timer.c (`erts_start_timer_callback`), which the term code calls directly in erts, OTP-29.1.1.

use crate::Atom;
use std::ptr::NonNull;

// The signatures are compiler-checked (`const _` below and at each definition), so
// `erts_start_timer_callback` and `erts_find_or_insert_dist_entry` are `safe`. The dist entry
// reference calls stay unsafe: they act on a `DistEntry` reference the caller must hold.
unsafe extern "Rust" {
    #[link_name = "erts_start_timer_callback"]
    safe fn start_timer_callback_ffi(
        timeout_ms: u64,
        callback: fn(*mut core::ffi::c_void),
        arg: *mut core::ffi::c_void,
    );
    #[link_name = "erts_find_or_insert_dist_entry"]
    safe fn find_or_insert_dist_entry_ffi(sysname: u64) -> NonNull<crate::DistEntryHead>;
    #[link_name = "erts_deref_dist_entry"]
    fn deref_dist_entry_ffi(dep: NonNull<crate::DistEntryHead>);
    #[link_name = "erts_ref_dist_entry"]
    fn ref_dist_entry_ffi(dep: NonNull<crate::DistEntryHead>);
}

// Signatures of the declarations above, checked against the same alias at each definition so
// a mismatch fails the build instead of linking a wrong Rust ABI.
/// Signature of `erts_start_timer_callback`.
pub type ErtsStartTimerCallbackFn = fn(u64, fn(*mut core::ffi::c_void), *mut core::ffi::c_void);

/// Signature of `erts_find_or_insert_dist_entry`.
pub type ErtsFindOrInsertDistEntryFn = fn(u64) -> NonNull<crate::DistEntryHead>;

/// Signature of `erts_deref_dist_entry`.
pub type ErtsDerefDistEntryFn = unsafe fn(NonNull<crate::DistEntryHead>);

/// Signature of `erts_ref_dist_entry`.
pub type ErtsRefDistEntryFn = unsafe fn(NonNull<crate::DistEntryHead>);

const _: ErtsStartTimerCallbackFn = start_timer_callback_ffi;

const _: ErtsFindOrInsertDistEntryFn = find_or_insert_dist_entry_ffi;

const _: ErtsDerefDistEntryFn = deref_dist_entry_ffi;

const _: ErtsRefDistEntryFn = ref_dist_entry_ffi;

/// Start the erts timer callback for a node-table entry.
pub(crate) fn start_timer_callback(
    timeout_ms: u64,
    callback: fn(*mut core::ffi::c_void),
    arg: *mut core::ffi::c_void,
) {
    start_timer_callback_ffi(timeout_ms, callback, arg)
}

/// Find or create the distribution entry whose atom is stored in an `ErlNode`.
pub(crate) fn find_or_insert_dist_entry(sysname: Atom) -> NonNull<crate::DistEntryHead> {
    find_or_insert_dist_entry_ffi(crate::Term::atom(sysname).tagged_word())
}

/// Release a `DistEntry` reference held by an `ErlNode` or an external descriptor.
pub(crate) fn deref_dist_entry(dep: NonNull<crate::DistEntryHead>) {
    // SAFETY: the owner acquired one reference and calls this once when disposing of it.
    unsafe { deref_dist_entry_ffi(dep) }
}

/// Take a reference to a distribution entry the caller keeps live.
pub(crate) fn ref_dist_entry(dep: NonNull<crate::DistEntryHead>) {
    // SAFETY: `dep` is borrowed from a live ErlNode or distribution controller.
    unsafe { ref_dist_entry_ffi(dep) }
}
