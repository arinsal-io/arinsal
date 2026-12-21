//! Port of erts/emulator/beam/erl_gc.c, OTP-29.1.1.

use super::{MoveRange, classify_stack_word, offset_word, rebase_address};
use crate::raw::{OffHeapHeader, boxed_object_words, boxed_term_range};
use crate::{ErtsFrameLayout, Header, ProcessHeap, StackWord, Term, erts_frame_layout};
use arinsal_alloc::{
    raw::{BinaryView, OwnedBinaryRef},
    typed::{BinaryBlock, ErtsAlcType, erts_alloc, erts_free},
};
use std::marker::PhantomData;
use std::mem::{MaybeUninit, size_of};
use std::ptr::NonNull;

/// An `Eterm *` used by the collector to walk and relocate heap words.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(super) struct HeapAddr(*mut u64);

impl HeapAddr {
    #[inline(always)]
    pub(super) fn from_ptr(ptr: *mut u64) -> Self {
        Self(ptr)
    }

    #[inline(always)]
    pub(super) fn from_addr(address: usize) -> Self {
        Self(address as *mut u64)
    }

    #[inline(always)]
    pub(super) fn addr(self) -> usize {
        self.0 as usize
    }

    #[inline(always)]
    pub(super) fn as_ptr(self) -> *mut u64 {
        self.0
    }

    #[inline(always)]
    pub(super) fn add(self, words: usize) -> Self {
        Self(self.0.wrapping_add(words))
    }

    /// Read the initialized Eterm at the collector's cursor.
    #[inline(always)]
    pub(super) fn read(self) -> u64 {
        // SAFETY: the trace cursor addresses a live, initialized word in the collected area.
        unsafe { self.0.read() }
    }

    /// Write to the collector's destination or an original reference slot.
    #[inline(always)]
    pub(super) fn write(self, word: u64) {
        // SAFETY: the collector has exclusive access to this destination or reference slot.
        unsafe { self.0.write(word) }
    }
}

/// The collector's `n_htop` or `old_htop` and the end of that destination range.
#[derive(Clone, Copy)]
pub(super) struct HeapTop {
    pub(super) at: HeapAddr,
    pub(super) end: HeapAddr,
}

// Port of erts/emulator/beam/erl_gc.c:106-119 (Roots and Rootset), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
struct Roots {
    v: *mut Term,
    sz: usize,
}

#[repr(C)]
pub(super) struct Rootset {
    def: [MaybeUninit<Roots>; 32],
    roots: Option<NonNull<Roots>>,
    size: usize,
    num_roots: i32,
}

impl Rootset {
    pub(super) fn new() -> Self {
        Self {
            def: [MaybeUninit::uninit(); 32],
            roots: None,
            size: 32,
            num_roots: 0,
        }
    }

    fn start(&mut self) -> *mut Roots {
        self.roots
            .map_or(self.def.as_mut_ptr().cast(), NonNull::as_ptr)
    }

    // Port of erts/emulator/beam/erl_gc.c:2739-2745 (setup_rootset), OTP-29.1.1.
    pub(super) fn reserve_for_signals(&mut self, signals: usize) {
        let size = self.num_roots as usize + signals;
        if size > self.size {
            debug_assert!(self.roots.is_none());
            let roots = erts_alloc(ErtsAlcType::ROOTSET, size * size_of::<Roots>()).cast::<Roots>();
            // SAFETY: DEF has num_roots initialized entries. ROOTSET owns a disjoint allocation.
            unsafe {
                std::ptr::copy_nonoverlapping(self.start(), roots.as_ptr(), self.num_roots as usize)
            };
            self.roots = Some(roots);
            self.size = size;
        }
    }

    pub(super) fn push(&mut self, terms: &mut [Term]) {
        let index = self.num_roots as usize;
        debug_assert!(index < self.size);
        let slot = self.start().wrapping_add(index);
        // SAFETY: setup_rootset reserves space for this descriptor before pushing it.
        unsafe {
            slot.write(Roots {
                v: terms.as_mut_ptr(),
                sz: terms.len(),
            })
        };
        self.num_roots += 1;
    }

    // Port of erts/emulator/beam/erl_gc.c:1679-1720 (do_minor root loop), OTP-29.1.1.
    pub(super) fn walk(&mut self, mut visit: impl FnMut(&mut Term)) {
        let start = self.start();
        for index in 0..self.num_roots as usize {
            // SAFETY: the initialized prefix contains roots exclusively owned under MAIN.
            let root = unsafe { start.wrapping_add(index).read() };
            // SAFETY: the stack, caller vectors and process fields stay live for the walk.
            let terms = unsafe { std::slice::from_raw_parts_mut(root.v, root.sz) };
            for term in terms {
                visit(term);
            }
        }
    }
}

// Port of erts/emulator/beam/erl_gc.c:2785-2791 (cleanup_rootset), OTP-29.1.1.
impl Drop for Rootset {
    fn drop(&mut self) {
        if let Some(roots) = self.roots {
            erts_free(ErtsAlcType::ROOTSET, roots.cast());
        }
    }
}

// Port of erts/emulator/beam/erl_gc.h (move_cons), OTP-29.1.1.
#[inline(always)]
pub(super) fn move_cons(source: HeapAddr, car: u64, top: &mut HeapTop, orig: HeapAddr) {
    let destination = top.at;
    debug_assert!(
        destination.addr() <= top.end.addr() && top.end.addr() - destination.addr() >= 16
    );
    // Both cons words come from the disjoint `ERTS_RESTRICT` source in erl_gc.h.
    let cdr = source.add(1).read();
    destination.write(car);
    destination.add(1).write(cdr);
    let moved = destination.addr().wrapping_add(1) as u64;
    orig.write(moved);
    source.write(crate::THE_NON_VALUE);
    source.add(1).write(moved);
    top.at = destination.add(2);
}

// Port of erts/emulator/beam/erl_gc.h (move_boxed), OTP-29.1.1.
#[inline(always)]
pub(super) fn move_boxed(
    source: HeapAddr,
    header: Header,
    top: &mut HeapTop,
    orig: HeapAddr,
) -> HeapAddr {
    let destination = top.at;
    // SAFETY: the collector owns the initialized object described by header.
    let words = unsafe { boxed_object_words(header, source.0) };
    debug_assert!(
        destination.addr() <= top.end.addr() && (top.end.addr() - destination.addr()) / 8 >= words
    );
    let moved = destination.addr().wrapping_add(2) as u64;
    orig.write(moved);
    destination.write(header.bits());
    source.write(moved);
    // SAFETY: the initialized payload is in from-space, disjoint from the
    // reserved destination payload in to-space. Both ranges cover words - 1 words.
    unsafe {
        std::ptr::copy_nonoverlapping(source.add(1).0, destination.add(1).0, words - 1);
    }
    top.at = destination.add(words);
    source.add(words)
}

// Port of erts/emulator/beam/erl_gc.c (sweep_off_heap) and erl_binary.h (erts_bin_release),
// OTP-29.1.1.
pub(super) fn release_binary_ref(bin_ref: usize) {
    let header = OffHeapHeader::at(bin_ref).opaque() as *const u64;
    // SAFETY: the live BinRef retains the binary until its off-heap slot is released.
    let view = unsafe { BinaryView::from_header(header) };
    view.release_count();
}

/// Shrink the writable binary of the BinRef `br` to its apparent size plus
/// `leave_unused` percent; `br->val` names the reallocated binary.
// Port of erts/emulator/beam/erl_gc.c (shrink_writable_binary), OTP-29.1.1.
pub(super) fn shrink_writable_binary(br: usize, leave_unused: usize) {
    let bin_ref = OffHeapHeader::at(br);
    let binary = bin_ref.opaque() as *const u64;
    let orig_size = usize::try_from(bin_ref.bin_ref_capacity()).unwrap();
    // SAFETY: this live BinRef retains the Binary, whose second word is intern.apparent_size.
    let size_slot = unsafe { binary.add(1) };
    // SAFETY: GC owns the only writer of this Binary.
    let mut new_size = usize::try_from(unsafe { size_slot.read() }).unwrap();
    debug_assert!(orig_size >= new_size);
    new_size += (new_size * leave_unused) / 100;
    // Allocators are 8-byte aligned: shrinking by less than 8 bytes has no real effect.
    if new_size + 8 < orig_size {
        // SAFETY: the collecting process holds the only reference to its writable Binary.
        let view = unsafe { BinaryView::from_header(binary) };
        let mut allocation = BinaryBlock::borrow_from_view(view);
        allocation.realloc(new_size);
        bin_ref.set_opaque(allocation.header_ptr() as u64);
    }
}

/// Binary intern fields of a live refc Binary exclusively swept by the process.
// Port of erts/emulator/beam/erl_gc.c (sweep_off_heap: br->val and intern fields).
#[derive(Clone, Copy)]
pub(super) struct SweptBinary(*mut u64);

impl SweptBinary {
    #[inline(always)]
    pub(super) fn from_ref(bin_ref: OffHeapHeader) -> Self {
        Self(bin_ref.opaque() as *mut u64)
    }

    #[inline(always)]
    pub(super) fn flags(self) -> u64 {
        // SAFETY: the swept BinRef retains this Binary, including its flags.
        unsafe { self.0.read() }
    }

    #[inline(always)]
    pub(super) fn clear_active_writer(self, flags: u64) {
        // SAFETY: GC owns the only writer of these intern flags.
        unsafe {
            self.0
                .write(flags & !crate::bits::BINARY_FLAG_ACTIVE_WRITER)
        }
    }

    #[inline(always)]
    pub(super) fn can_shrink(self) -> bool {
        // SAFETY: the swept BinRef retains a Binary with an orig_size word.
        let orig_size_slot = unsafe { self.0.add(3) };
        // SAFETY: the swept BinRef retains its initialized Binary and GC owns the writer.
        let orig_size = usize::try_from(unsafe { orig_size_slot.read() }).unwrap();
        // SAFETY: the swept BinRef retains a Binary with an intern.apparent_size word.
        let used_size_slot = unsafe { self.0.add(1) };
        // SAFETY: the swept BinRef retains its initialized Binary and GC owns the writer.
        let used_size = usize::try_from(unsafe { used_size_slot.read() }).unwrap();
        orig_size - used_size >= 8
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
    let base = HeapAddr::from_ptr(base);
    for index in 0..count {
        let slot = base.add(index);
        let value = slot.read();
        let value = if rebase_fp {
            match classify_stack_word(value, stack_move) {
                StackWord::Term(term) => offset_word(term.0, heap_move).unwrap_or(term.0),
                StackWord::FramePtr(address) => rebase_address(address, stack_move) as u64,
            }
        } else {
            offset_word(value, heap_move).unwrap_or(value)
        };
        slot.write(value);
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
            // SAFETY: the cursor is within the initialized old heap.
            let first = unsafe { *ptr };
            let (children, words) = if first & 3 != 0 {
                (0..1, 1)
            } else {
                let header = Header::from_bits(first);
                // SAFETY: the header describes a live boxed object at ptr.
                let children = unsafe { boxed_term_range(header, ptr) };
                // SAFETY: ptr stays live and initialized throughout this heap scan.
                let words = unsafe { boxed_object_words(header, ptr) };
                (children, words)
            };
            for offset in children {
                // SAFETY: the child range is within the initialized object.
                let slot = unsafe { ptr.add(offset) };
                // SAFETY: each slot in the child range holds an initialized term.
                let word = unsafe { *slot };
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
        true
    }
}

// Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect_literals, BIN_REF_SUBTAG), OTP-29.1.1.
pub(super) fn retain_literal_bin_ref(node: usize) {
    let header = OffHeapHeader::at(node).opaque() as *const u64;
    debug_assert_eq!(
        // SAFETY: the published literal still retains this initialized Binary.
        unsafe { header.read() }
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
    blk: *mut crate::erl_proc_sig_queue::ErtsRecvMarkerBlock,
) -> Option<&'a mut [Term; crate::erl_proc_sig_queue::ERTS_RECV_MARKER_BLOCK_SIZE]> {
    // SAFETY: `recv_mrk_blk` is null or the process's own `ErtsRecvMarkerBlock`, which it owns
    // under MAIN throughout the collection; the borrow covers only its `ref` array.
    unsafe { blk.as_mut() }.map(|blk| &mut blk.refs)
}
