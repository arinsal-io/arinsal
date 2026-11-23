//! Process-heap allocation through the erts `HAlloc` path.
//!
//! Port of `HAlloc` / `HAllocX` in `erts/emulator/beam/erl_vm.h`, OTP-29.1.1.

use std::sync::Arc;

use crate::{ExternalBinary, HeapAlloc, MagicBin, NativeAbi, Node, ProcessHeap, Term};

mod raw;

/// A [`HeapAlloc`] view that allocates with process `HAlloc` semantics.
///
/// Ordinary [`ProcessHeap::alloc`] returns `None` when the young heap is full. `HAlloc` instead
/// obtains a heap fragment, so term builders using this handle keep the native BIF allocation
/// path.
// Port of `HAlloc` / `HAllocX` in erts/emulator/beam/erl_vm.h:154-162, OTP-29.1.1.
pub struct ProcessHeapHandle<'a>(pub &'a mut ProcessHeap);

impl<'heap> ProcessHeapHandle<'heap> {
    /// Bound direct cons-cell writes by the young heap and caller's reduction budget.
    // Port of `lists_reverse_onheap` in erts/emulator/beam/erl_bif_lists.c:1190-1227, OTP-29.1.1.
    #[inline(always)]
    pub fn bounded_cursor(&mut self, max_cells: usize) -> Option<ProcessHeapCursor<'_>> {
        raw::ProcessHeapCursor::new(self.0, max_cells).map(ProcessHeapCursor)
    }
}

/// A bounded cursor for direct `CONS` writes to a process's young heap.
pub struct ProcessHeapCursor<'a>(raw::ProcessHeapCursor<'a>);

impl ProcessHeapCursor<'_> {
    /// Whether one cons cell fits before the heap or reduction boundary.
    #[inline(always)]
    pub fn has_room(&self) -> bool {
        self.0.has_room()
    }

    /// Write one `CONS` cell and return its list term.
    #[inline(always)]
    pub fn push_cons(&mut self, head: Term, tail: Term) -> Option<Term> {
        self.0.push_cons(head, tail)
    }

    /// Check room before loading the next source cell, then write its cons.
    #[inline(always)]
    pub fn push_cons_with<R>(
        &mut self,
        make: impl FnOnce() -> Option<(Term, Term, R)>,
    ) -> Option<(Term, R)> {
        self.0.push_cons_with(make)
    }

    /// Commit the final `HEAP_TOP` and return the number of cells written.
    #[inline(always)]
    pub fn finish(self) -> usize {
        self.0.finish()
    }
}

impl HeapAlloc for ProcessHeapHandle<'_> {
    #[inline(always)]
    fn native_abi(&self) -> Option<&NativeAbi> {
        Some(&self.0.abi)
    }
    #[inline(always)]
    fn native_abi_mut(&mut self) -> Option<&mut NativeAbi> {
        Some(&mut self.0.abi)
    }
    fn allocator_identity(&self) -> usize {
        self.0.allocator_identity()
    }
    #[inline(always)]
    fn words_left(&self) -> Option<usize> {
        self.0.halloc_words_left()
    }
    #[inline(always)]
    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.0.alloc_halloc(words)
    }
    #[inline(always)]
    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        self.0.alloc_halloc_with_extra(words, extra)
    }
    #[inline(always)]
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.0.alloc_halloc(words))
    }
    #[inline(always)]
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(self.0.alloc_halloc_with_extra(words, extra))
    }
    fn alloc_fragment_only(&mut self, words: usize) -> Option<*mut u64> {
        HeapAlloc::alloc_fragment_only(self.0, words)
    }
    fn release(&mut self, end: *mut u64, start: *mut u64) {
        HeapAlloc::release(self.0, end, start)
    }
    #[inline(always)]
    fn shrink_fragment_tail(&mut self, start: *mut u64, allocated: usize, used: usize) {
        HeapAlloc::shrink_fragment_tail(self.0, start, allocated, used)
    }
    fn release_needs_filler(&self, end: *mut u64, start: *mut u64) -> bool {
        HeapAlloc::release_needs_filler(self.0, end, start)
    }
    fn retain_binary(&mut self, binary: Arc<crate::RefcBinary>) {
        HeapAlloc::retain_binary(self.0, binary)
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<crate::OwnedBinaryRef>,
    ) {
        HeapAlloc::link_bin_ref(self.0, bin_ref, writable, overhead_words, owner)
    }
    fn add_bin_vheap(&mut self, words: u64) {
        HeapAlloc::add_bin_vheap(self.0, words)
    }
    fn retain_writable_binary(&mut self, binary: Arc<crate::WritableBinary>) {
        HeapAlloc::retain_writable_binary(self.0, binary)
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<crate::WritableBinary>,
        apparent_size_bits: usize,
    ) {
        HeapAlloc::retain_writable_binary_with_apparent_size(self.0, binary, apparent_size_bits)
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        HeapAlloc::update_writable_binary_overhead(self.0, source, old_size_bits, new_size_bits)
    }
    fn supports_writable_binary(&self) -> bool {
        HeapAlloc::supports_writable_binary(self.0)
    }
    fn link_external_binary(&mut self, bin_ref: *mut u64, binary: Arc<ExternalBinary>) {
        HeapAlloc::link_external_binary(self.0, bin_ref, binary)
    }
    fn supports_external_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        HeapAlloc::link_node(self.0, thing, node)
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: MagicBin) {
        HeapAlloc::link_magic_ref(self.0, thing, owner)
    }
    fn supports_magic(&self) -> bool {
        true
    }
}
