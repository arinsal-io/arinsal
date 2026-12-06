//! Port of erts/emulator/beam/erl_gc.c (Roots and setup_rootset), OTP-29.1.1.

use crate::Term;
use std::marker::PhantomData;
use std::ptr::NonNull;

// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals, BIN_REF_SUBTAG), OTP-29.1.1.
pub(super) fn retain_literal_bin_ref(node: usize) {
    // SAFETY: literal GC has just copied this BinRef. The published literal area
    // still holds its Binary reference and the copy has the same owner pointer.
    let (_, _, _, owner) = unsafe { crate::bits::clone_binary_owner(Term(node as u64 | 2)) }
        .expect("literal BinRef has a live Binary");
    debug_assert!(!owner.is_writable());
    owner.transfer_to_bin_ref(node as *mut u64);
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
