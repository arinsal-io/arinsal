//! Permanent typed table-block allocation for `erl_ptab.c`, OTP-29.1.1.
// Port of erts/emulator/beam/erl_ptab.c:393-463 (erts_ptab_init_table), OTP-29.1.1.

use super::{ErtsPTabAlive, ErtsPTabData, ErtsPTabElementCommon, PtabCacheLine};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_permanent_cache_aligned};
use std::sync::atomic::AtomicU64;

/// Allocate the cache-line-aligned permanent `tab` and `free_id_data` block through
/// `erts_alloc_permanent_cache_aligned`, zero all slots, and populate `free_id_data` when
/// `!legacy`.
// Port of erts/emulator/beam/erl_ptab.c:393-463 (erts_ptab_init_table), OTP-29.1.1.
pub(super) fn alloc_table_words(
    allocation_type: ErtsAlcType,
    total_lines: usize,
    slot_lines: usize,
    tab_cache_lines: usize,
    legacy: bool,
) -> &'static [PtabCacheLine] {
    let alloc_sz = total_lines * std::mem::size_of::<PtabCacheLine>();
    let base = erts_alloc_permanent_cache_aligned(allocation_type, alloc_sz);
    debug_assert_eq!(
        base.as_ptr() as usize % std::mem::align_of::<PtabCacheLine>(),
        0
    );
    // SAFETY: `erts_alloc_permanent_cache_aligned` returns a permanent, 64-byte-aligned block of
    // at least `alloc_sz` bytes (`total_lines` `PtabCacheLine`s). Zeroing initializes every
    // `AtomicPtr<()>` to a null pointer, after which the exclusive `&'static mut` slice is
    // initialized in place and frozen into a permanent `&'static` slice.
    unsafe {
        std::ptr::write_bytes(base.as_ptr(), 0, alloc_sz);
        let words =
            std::slice::from_raw_parts_mut(base.as_ptr().cast::<PtabCacheLine>(), total_lines);
        if !legacy {
            for (cl, line) in words[slot_lines..].iter_mut().enumerate() {
                for (cli, slot) in line.0.iter_mut().enumerate() {
                    *slot.get_mut() = (cli * tab_cache_lines + cl) as *mut ();
                }
            }
        }
        &*words
    }
}

impl ErtsPTabElementCommon {
    /// `common.u.alive.started_interval`, the first word of `u`. At exit the same word becomes
    /// `u.release.later`; table readers may race with that and read either value, as in
    /// erts_db.c (set_heir).
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.u), OTP-29.1.1.
    #[inline(always)]
    pub fn started_interval_word(&self) -> &AtomicU64 {
        // SAFETY: both members of `u` begin with an atomic u64, so the word is a valid
        // `AtomicU64` in either state.
        unsafe { &*self.u.get().cast::<AtomicU64>() }
    }

    /// `&common.u.alive`, valid while the element is in the table (before its release
    /// operation is written).
    #[inline(always)]
    pub fn alive_ptr(&self) -> *mut ErtsPTabAlive {
        // SAFETY: only the address of the union member is formed; callers dereference it under
        // the lock that protects the field they read.
        unsafe { (&raw mut (*self.u.get()).alive).cast() }
    }

    /// `&common.u` as the release operation storage (`erts_schedule_thr_progress_later_op`).
    #[inline(always)]
    pub fn release_ptr(&self) -> *mut ErtsPTabData {
        self.u.get()
    }
}
