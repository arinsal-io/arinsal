//! Permanent typed table-block allocation for `erl_ptab.c`, OTP-29.1.1.
// Port of erts/emulator/beam/erl_ptab.c:393-463 (erts_ptab_init_table), OTP-29.1.1.

use super::{ErtsPTabAlive, ErtsPTabData, ErtsPTabElementCommon, PtabCacheLine};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_permanent_cache_aligned};
use std::sync::atomic::{AtomicU64, AtomicUsize};

// SAFETY: the fields behind UnsafeCell are protected by the process locks or the port lock
// of the element that owns this erl_ptab.h header. The other mutable fields are atomic.
unsafe impl Send for ErtsPTabElementCommon {}
// SAFETY: the same lock and atomic field invariants protect all shared accesses.
unsafe impl Sync for ErtsPTabElementCommon {}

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

impl ErtsPTabElementCommon {
    /// `ptab_el->u.alive.started_interval = ...` of `erts_ptab_new_element`, before the
    /// element's `init_ptab_el` runs.
    ///
    /// # Safety
    /// `this` is the address of an element block (initialized or not) that no other thread
    /// reads before the table publishes it.
    // Port of erts/emulator/beam/erl_ptab.c:530 (erts_ptab_new_element), OTP-29.1.1.
    pub unsafe fn init_started_interval(this: *mut Self, interval: u64) {
        // SAFETY: the caller owns the unpublished element; `u` begins with the atomic word.
        unsafe {
            (*this)
                .u
                .get()
                .cast::<AtomicU64>()
                .write(AtomicU64::new(interval))
        };
    }

    /// `erts_atomic_init_nob(&ptab_el->refc.atmc, 1)` of `erts_ptab_new_element`: the table's
    /// reference.
    ///
    /// # Safety
    /// As [`Self::init_started_interval`].
    // Port of erts/emulator/beam/erl_ptab.c:544 (erts_ptab_new_element), OTP-29.1.1.
    pub unsafe fn init_refc(this: *mut Self) {
        // SAFETY: the caller owns the unpublished element.
        unsafe { (&raw mut (*this).refc).write(AtomicUsize::new(1)) };
    }

    /// Write the id the table's `init_ptab_el` assigns.
    ///
    /// # Safety
    /// As [`Self::init_started_interval`].
    // Port of erts/emulator/beam/erl_process.c (early_init_process_struct: `proc->common.id`),
    // OTP-29.1.1.
    pub unsafe fn init_id(this: *mut Self, id: u64) {
        // SAFETY: the caller owns the unpublished element.
        unsafe { (&raw mut (*this).id).write(AtomicU64::new(id)) };
    }

    /// The `common` fields `erl_create_process` sets after `alloc_process`: the receive timer,
    /// `u.alive.{reg, links, lt_monitors, monitors}` and the tracee. `id`, `refc` and
    /// `started_interval` stay as `erts_ptab_new_element` wrote them.
    ///
    /// # Safety
    /// `this` is a block whose `id`, `refc` and `started_interval` were written, held with
    /// every process lock by the creator.
    // Port of erts/emulator/beam/erl_process.c:12640-12667 (erl_create_process: ERTS_PTMR_INIT,
    // `p->common.u.alive.reg`, ERTS_P_LINKS, ERTS_P_MONITORS, ERTS_P_LT_MONITORS,
    // `p->common.tracee.first_ref`), OTP-29.1.1.
    pub unsafe fn init_late(this: *mut Self) {
        let ErtsPTabElementCommon {
            id: _,
            refc: _,
            timer,
            u,
            tracee,
        } = Self::new();
        // SAFETY: `u.alive` of the fresh value is the live member; the others are plain
        // values, and the caller owns the block.
        unsafe {
            let ErtsPTabAlive {
                started_interval: _,
                reg,
                links,
                lt_monitors,
                monitors,
            } = std::mem::ManuallyDrop::into_inner(u.into_inner().alive);
            (&raw mut (*this).timer).write(timer);
            (&raw mut (*this).tracee).write(tracee);
            let alive = (*this).u.get().cast::<ErtsPTabAlive>();
            (&raw mut (*alive).reg).write(reg);
            (&raw mut (*alive).links).write(links);
            (&raw mut (*alive).lt_monitors).write(lt_monitors);
            (&raw mut (*alive).monitors).write(monitors);
        }
    }
}
