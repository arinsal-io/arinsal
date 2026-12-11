//! Port of erts/emulator/beam/erl_message.h (erl_off_heap_header), OTP-29.1.1.
use super::{load_at, store_at};

/// Access to the common header of a live off-heap thing.
#[derive(Clone, Copy)]
pub(crate) struct OffHeapHeader(*mut u64);

impl OffHeapHeader {
    /// The caller owns or is tracing a live off-heap list, or is linking a new thing.
    #[inline(always)]
    pub(crate) fn at(address: usize) -> Self {
        Self(address as *mut u64)
    }

    /// Header of a heap object being linked into its owner's list.
    #[inline(always)]
    pub(crate) fn from_ptr(ptr: *mut u64) -> Self {
        Self(ptr)
    }

    #[inline(always)]
    pub(crate) fn thing_word(self) -> u64 {
        load_at(self.0)
    }

    #[inline(always)]
    pub(crate) fn opaque(self) -> u64 {
        load_at(self.0.wrapping_add(1))
    }

    #[inline(always)]
    pub(crate) fn set_opaque(self, opaque: u64) {
        store_at(self.0.wrapping_add(1), opaque);
    }

    #[inline(always)]
    pub(crate) fn next(self) -> usize {
        load_at(self.0.wrapping_add(2)) as usize
    }

    #[inline(always)]
    pub(crate) fn set_next(self, next: usize) {
        self.next_slot().set(next);
    }

    #[inline(always)]
    pub(crate) fn next_slot(self) -> OffHeapSlot {
        OffHeapSlot(self.0.wrapping_add(2).cast())
    }

    /// The allocated byte length charged for a live BinRef.
    // Port of erts/emulator/beam/erl_gc.c (sweep_off_heap: br->val->orig_size).
    #[inline(always)]
    pub(crate) fn bin_ref_capacity(self) -> u64 {
        let binary = self.opaque() as *const u64;
        load_at(binary.wrapping_add(3))
    }
}

/// A list head or a header's `next` field, used by GC's pointer-to-pointer walk.
// Port of erts/emulator/beam/erl_gc.c (sweep_off_heap: prev and insert_old_here).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OffHeapSlot(*mut usize);

impl OffHeapSlot {
    /// The caller exclusively controls this list head while the slot is in use.
    #[inline(always)]
    pub(crate) fn head(head: &mut usize) -> Self {
        Self(std::ptr::from_mut(head))
    }

    #[inline(always)]
    pub(crate) fn get(self) -> usize {
        load_at(self.0.cast()) as usize
    }

    #[inline(always)]
    pub(crate) fn set(self, next: usize) {
        store_at(self.0.cast(), next as u64);
    }
}
