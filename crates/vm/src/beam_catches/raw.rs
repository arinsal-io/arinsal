//! Raw catch-table storage published through the code indexes.
// Port of erts/emulator/beam/beam_catches.c:32-84, OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::mem::{align_of, size_of};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicUsize, Ordering::Relaxed};

/// `beam_catch_t`, a handler and the next index of its module or the free list.
#[repr(C)]
pub(super) struct BeamCatch {
    cp: AtomicUsize,
    cdr: AtomicU32,
}

/// `struct bc_pool`. Code modification permission serializes writers. Readers acquire the
/// active code index and can use its published fields until the next thread-progress point.
#[repr(C)]
pub(super) struct BcPool {
    pub(super) free_list: AtomicI32,
    pub(super) high_mark: AtomicU32,
    pub(super) tabsize: AtomicU32,
    pub(super) beam_catches: AtomicPtr<BeamCatch>,
    #[cfg(debug_assertions)]
    pub(super) is_staging: AtomicI32,
}

impl BcPool {
    /// Zero-initialized storage for a static `bccix` entry, before `beam_catches_init`.
    pub(super) const fn empty() -> Self {
        Self {
            free_list: AtomicI32::new(0),
            high_mark: AtomicU32::new(0),
            tabsize: AtomicU32::new(0),
            beam_catches: AtomicPtr::new(ptr::null_mut()),
            #[cfg(debug_assertions)]
            is_staging: AtomicI32::new(0),
        }
    }
}

/// Selects the pool published by the active code index.
// Port of erts/emulator/beam/beam_catches.c:148 (beam_catches_car), OTP-29.1.1.
#[inline]
pub(super) fn active_pool(pools: &[BcPool; arinsal_term::ERTS_NUM_CODE_IX]) -> &BcPool {
    let ix = crate::code_ix::erts_active_code_ix();
    // SAFETY: the initial and committed active indexes are always below ERTS_NUM_CODE_IX.
    unsafe { pools.get_unchecked(ix) }
}

/// Allocates the uninitialized `beam_catch_t` area of one or more pools.
// Port of erts/emulator/beam/beam_catches.c:64-71,129-130, OTP-29.1.1.
pub(super) fn alloc(size: u32) -> *mut BeamCatch {
    debug_assert!(align_of::<BeamCatch>() <= align_of::<u64>());
    let bytes = size as usize * size_of::<BeamCatch>();
    erts_alloc_fnf(ErtsAlcType::CATCHES, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::CATCHES, bytes))
        .cast::<BeamCatch>()
        .as_ptr()
}

/// Copies the whole old allocation, including slots above the high mark.
// Port of erts/emulator/beam/beam_catches.c:131-132, OTP-29.1.1.
pub(super) fn copy(src: *const BeamCatch, dst: *mut BeamCatch, size: u32) {
    // SAFETY: src is the old allocation of size entries and dst is a distinct, larger one.
    // Code modification permission excludes writers while copying; untouched slots stay raw.
    unsafe { ptr::copy_nonoverlapping(src, dst, size as usize) };
}

/// Releases an allocation after the last pool stopped referencing it (`gc_old_vec`).
// Port of erts/emulator/beam/beam_catches.c:76-87, OTP-29.1.1.
pub(super) fn free(table: *mut BeamCatch) {
    erts_free(ErtsAlcType::CATCHES, NonNull::new(table).unwrap().cast());
}

/// Reads the initialized handler entry selected by a catch tag.
// Port of erts/emulator/beam/beam_catches.c:146-154, OTP-29.1.1.
#[inline]
pub(super) fn cp(table: *const BeamCatch, i: u32) -> usize {
    // SAFETY: the bounds check covers i. The catch tag was patched only after initializing
    // this entry; published pools and live catch slots survive until readers quiesce.
    unsafe { (*table.add(i as usize)).cp.load(Relaxed) }
}

/// Reads the next catch of a module, or the next free slot.
// Port of erts/emulator/beam/beam_catches.c:121,195, OTP-29.1.1.
pub(super) fn cdr(table: *const BeamCatch, i: u32) -> u32 {
    // SAFETY: i came from a module's catch list or the free list, whose slots are initialized.
    unsafe { (*table.add(i as usize)).cdr.load(Relaxed) }
}

/// Installs a new entry at the high mark or overwrites a slot removed from the free list.
// Port of erts/emulator/beam/beam_catches.c:137-141, OTP-29.1.1.
pub(super) fn write(table: *mut BeamCatch, i: u32, cp: usize, cdr: u32, cdrpp: *mut *mut usize) {
    // SAFETY: the code loader owns i, either an unused slot or one already purged. No reader
    // can have its catch tag until code publication. i lies in the allocated table. A non-null
    // cdrpp is the code loader's out parameter for the new slot's handler address.
    unsafe {
        let slot = table.add(i as usize);
        slot.write(BeamCatch {
            cp: AtomicUsize::new(cp),
            cdr: AtomicU32::new(cdr),
        });
        if !cdrpp.is_null() {
            cdrpp.write((*slot).cp.as_ptr());
        }
    }
}

/// Clears a purged handler and links the slot to the free list.
// Port of erts/emulator/beam/beam_catches.c:194-197, OTP-29.1.1.
pub(super) fn release(table: *mut BeamCatch, i: u32, free_list: i32) -> u32 {
    // SAFETY: i names an initialized catch of the module being purged and is in bounds.
    // Purge holds code modification permission, and no live process can use this handler.
    let slot = unsafe { &*table.add(i as usize) };
    slot.cp.store(0, Relaxed);
    let next = slot.cdr.load(Relaxed);
    slot.cdr.store(free_list as u32, Relaxed);
    next
}
