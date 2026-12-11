//! Port of erts/emulator/beam/erl_gc.c, OTP-29.1.1.

use super::{MoveRange, classify_stack_word, offset_word, rebase_address};
use crate::raw::{boxed_object_words, boxed_term_range};
use crate::{ErtsFrameLayout, Header, ProcessHeap, StackWord, Term, erts_frame_layout};
use arinsal_alloc::{
    raw::{BinaryView, OwnedBinaryRef},
    typed::BinaryBlock,
};
use std::marker::PhantomData;
use std::ptr::NonNull;

// Port of erts/emulator/beam/erl_gc.c (sweep_off_heap) and erl_binary.h (erts_bin_release),
// OTP-29.1.1.
pub(super) fn release_binary_ref(bin_ref: usize) {
    let ptr = bin_ref as *const u64;
    let header = crate::heap::load(ptr.wrapping_add(1)) as *const u64;
    // SAFETY: the live BinRef retains the binary until its off-heap slot is released.
    let view = unsafe { BinaryView::from_header(header) };
    view.release_count();
}

/// Shrink the writable binary of the BinRef `br` to its apparent size plus
/// `leave_unused` percent; `br->val` names the reallocated binary.
// Port of erts/emulator/beam/erl_gc.c (shrink_writable_binary), OTP-29.1.1.
pub(super) fn shrink_writable_binary(br: usize, leave_unused: usize) {
    let val = (br as *mut u64).wrapping_add(1);
    let binary = crate::heap::load(val) as *const u64;
    let orig_size = usize::try_from(crate::heap::load(binary.wrapping_add(3))).unwrap();
    let mut new_size = usize::try_from(crate::heap::load(binary.wrapping_add(1))).unwrap();
    debug_assert!(orig_size >= new_size);
    new_size += (new_size * leave_unused) / 100;
    // Allocators are 8-byte aligned: shrinking by less than 8 bytes has no real effect.
    if new_size + 8 < orig_size {
        // SAFETY: the collecting process holds the only reference to its writable Binary.
        let view = unsafe { BinaryView::from_header(binary) };
        let mut allocation = BinaryBlock::borrow_from_view(view)
            .expect("live writable Binary has allocator metadata");
        allocation.realloc(new_size);
        crate::heap::store(val, allocation.header_ptr() as u64);
    }
}

// Port of erts/emulator/beam/erl_gc.c (offset_stack), OTP-29.1.1.
pub(super) fn offset_stack_slots(
    base: *mut u64,
    count: usize,
    heap_move: MoveRange,
    stack_move: MoveRange,
) {
    let rebase_fp = erts_frame_layout() == ErtsFrameLayout::FpRa
        && stack_move.new_start != stack_move.old_start;
    for index in 0..count {
        // SAFETY: the collector owns all count initialized slots in the copied stack or roots.
        unsafe {
            let slot = base.add(index);
            let value = *slot;
            *slot = if rebase_fp {
                match classify_stack_word(value, stack_move) {
                    StackWord::Term(term) => offset_word(term.0, heap_move).unwrap_or(term.0),
                    StackWord::FramePtr(address) => rebase_address(address, stack_move) as u64,
                }
            } else {
                offset_word(value, heap_move).unwrap_or(value)
            };
        }
    }
}

impl ProcessHeap {
    /// Check that every old-generation term field avoids the young heap and fragments.
    // Port of the tagged field traversal in erts/emulator/beam/erl_gc.c (do_minor),
    // OTP-29.1.1. The closure check is an Arinsal diagnostic.
    pub fn old_generation_is_closed(&self) -> bool {
        let young_start = self.abi.heap as usize;
        let young_end = self.abi.htop as usize;
        let mut index = 0;
        while index < self.old_used_words() {
            let ptr = self.abi.old_heap.wrapping_add(index).cast_const();
            // SAFETY: the old heap is live and initialized. The tag and header determine the
            // object size and which words may be read as terms.
            unsafe {
                let first = *ptr;
                let (children, words) = if first & 3 != 0 {
                    (0..1, 1)
                } else {
                    let header = Header::from_bits(first);
                    (
                        boxed_term_range(header, ptr),
                        boxed_object_words(header, ptr),
                    )
                };
                for offset in children {
                    let word = *ptr.add(offset);
                    if word & 3 == 1 || word & 3 == 2 {
                        let address = usize::try_from(word & !7).unwrap();
                        if address >= young_start && address < young_end
                            || self.in_heap_frag_area(address)
                        {
                            return false;
                        }
                    }
                }
                index += words;
            }
        }
        true
    }
}

// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals, BIN_REF_SUBTAG), OTP-29.1.1.
pub(super) fn retain_literal_bin_ref(node: usize) {
    let header = crate::heap::load((node as *const u64).wrapping_add(1)) as *const u64;
    debug_assert_eq!(
        crate::heap::load(header)
            & (crate::bits::BINARY_FLAG_WRITABLE | crate::bits::BINARY_FLAG_ACTIVE_WRITER),
        0
    );
    // SAFETY: literal GC has just copied this BinRef. The published literal area
    // still holds its Binary reference and the copy has the same owner pointer.
    let owner = unsafe { OwnedBinaryRef::inc_from_header(header) };
    std::mem::forget(owner);
}

/// One root descriptor: the address and number of words that the collector rewrites.
pub struct GcRootRange<'a> {
    range: NonNull<[Term]>,
    borrow: PhantomData<&'a mut [Term]>,
}

impl<'a> GcRootRange<'a> {
    /// Keep a caller-owned root array live from rootset construction through relocation.
    pub fn from_slice(terms: &'a mut [Term]) -> Self {
        Self {
            range: NonNull::from(terms),
            borrow: PhantomData,
        }
    }

    /// Record the saved process argument vector without borrowing its inline storage.
    ///
    /// # Safety
    ///
    /// The range is exclusively owned by the collecting process under MAIN and
    /// remains initialized and live for this descriptor. If it names inline
    /// registers, visits must use that process's inline array.
    pub unsafe fn from_arg_reg(start: NonNull<Term>, len: usize) -> Self {
        Self {
            range: NonNull::slice_from_raw_parts(start, len),
            borrow: PhantomData,
        }
    }

    /// Read the root range. Inline registers are reborrowed from their current owner.
    #[inline]
    pub fn terms<'b>(&'b self, def_arg_reg: &'b [Term; 6]) -> &'b [Term] {
        if std::ptr::eq(self.range.cast::<Term>().as_ptr(), def_arg_reg.as_ptr()) {
            &def_arg_reg[..self.range.len()]
        } else {
            // SAFETY: from_slice or from_arg_reg guarantees this distinct array
            // remains initialized and live for the descriptor.
            unsafe { self.range.as_ref() }
        }
    }

    #[inline]
    pub(super) fn terms_mut<'b>(&'b mut self, def_arg_reg: &'b mut [Term; 6]) -> &'b mut [Term] {
        if std::ptr::eq(self.range.cast::<Term>().as_ptr(), def_arg_reg.as_ptr()) {
            &mut def_arg_reg[..self.range.len()]
        } else {
            // SAFETY: the descriptor owns access to the distinct root array.
            unsafe { self.range.as_mut() }
        }
    }
}

/// `p->sig_qs.recv_mrk_blk->ref`: the references of the receive markers, roots of
/// `setup_rootset`.
// Port of erts/emulator/beam/erl_gc.c:2693-2697 (setup_rootset), OTP-29.1.1.
pub(super) fn recv_marker_refs<'a>(
    blk: *mut core::ffi::c_void,
) -> Option<&'a mut [Term; crate::erl_proc_sig_queue::ERTS_RECV_MARKER_BLOCK_SIZE]> {
    // SAFETY: `recv_mrk_blk` is null or the process's own `ErtsRecvMarkerBlock`, which it owns
    // under MAIN throughout the collection; the borrow covers only its `ref` array.
    unsafe {
        blk.cast::<crate::erl_proc_sig_queue::ReceiveMarkers>()
            .as_mut()
    }
    .map(|blk| &mut blk.refs)
}
