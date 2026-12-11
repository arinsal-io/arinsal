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
        self.next_slot().get()
    }

    #[inline(always)]
    pub(crate) fn set_next(self, next: usize) {
        self.next_slot().set(next);
    }

    #[inline(always)]
    pub(crate) fn next_slot(self) -> OffHeapSlot {
        OffHeapSlot(self.0.wrapping_add(2).cast())
    }

    /// `etp->node = np` of a new external thing being linked: the thing takes over the
    /// reference on `np`.
    // Port of erts/emulator/beam/erl_term.h (ExternalThing.node), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn set_external_node(self, np: std::ptr::NonNull<crate::node_table::ErlNode>) {
        let field = self
            .0
            .wrapping_add(1)
            .cast::<std::ptr::NonNull<crate::node_table::ErlNode>>();
        // SAFETY: `self` is a new external thing the caller is building (`from_ptr`); the word
        // after its header is `node`, word-aligned and owned by the caller.
        unsafe { field.write(np) }
    }

    /// `((ExternalThing *) hdr)->node` of an external thing on an off-heap list.
    // Port of erts/emulator/beam/erl_term.h (ExternalThing.node), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn external_node<'a>(self) -> &'a crate::node_table::ErlNode {
        super::external_thing_node(crate::Term::from_ptr(self.0, 2))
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
        // SAFETY: this slot is an initialized list head or next field under the list owner.
        unsafe { self.0.read() }
    }

    #[inline(always)]
    pub(crate) fn set(self, next: usize) {
        // SAFETY: the list owner controls this initialized head or next field.
        unsafe { self.0.write(next) };
    }
}
