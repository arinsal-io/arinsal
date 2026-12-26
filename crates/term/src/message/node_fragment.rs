//! Heap fragments attached to a node: the owned `NodeFragment`, its area walk and the mutable `FragmentMut` allocator.
//!
//! Port of erts/emulator/beam/erl_message.c (`ErlHeapFragment` of a signal node), OTP-29.1.1.

use super::raw;
use super::{ErlOffHeap, fragment_words_ptr};
use crate::erl_vm_h::hrelease_bump;
use crate::heap::{link_magic_thing, link_node_thing};
use crate::raw::heap_frag::ErlHeapFragment as HeapFragment;
use crate::raw::heap_frag::{HeapFrag, MbufList};
use crate::{HeapAlloc, Node, Term};
use std::marker::PhantomData;
use std::ptr::NonNull;

/// The inline heap fragment of a message node whose signal is gone: kept with its node memory
/// while the data is in use (a received message on the process's fragment list).
pub struct NodeFragment {
    pub(super) memory: NonNull<u8>,
    pub(super) header: NonNull<HeapFragment>,
}

impl NodeFragment {
    /// Transfer the phony process's message buffers and off-heap list to a message.
    // Port of erts/emulator/beam/erl_nif.c (erts_create_message_from_nif_env), OTP-29.1.1.
    pub fn from_nif_process(process: &mut crate::ProcessHeap) -> Option<Self> {
        let head = NonNull::new(process.abi.mbuf.as_ptr())?;
        let buffers = process.abi.mbuf.take();
        process.abi.mbuf_sz = 0;
        std::mem::forget(buffers);
        let mut fragment = Self {
            memory: head.cast(),
            header: head,
        };
        let mut data = fragment.fragment_mut();
        debug_assert_eq!(data.owners_mut().first, 0);
        *data.owners_mut() = std::mem::take(&mut process.abi.off_heap);
        Some(fragment)
    }

    /// A standalone message heap fragment with room for `words` (`new_message_buffer`): the
    /// header and the words in one `ERTS_ALC_T_HEAP_FRAG` block, which is its own memory. A
    /// message refers to it as `data.heap_frag`.
    // Port of erts/emulator/beam/erl_message.c (new_message_buffer), OTP-29.1.1.
    pub fn new_message_buffer(words: usize) -> Self {
        Self::new_message_buffer_with_used(words, 0)
    }

    fn new_message_buffer_with_used(words: usize, used: usize) -> Self {
        debug_assert!(used <= words);
        let header = NonNull::new(HeapFrag::new_message_buffer(words, used).as_ptr())
            .expect("new heap fragment");
        Self {
            memory: header.cast(),
            header,
        }
    }

    /// `hfrag->off_heap.first`.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_sequence), OTP-29.1.1.
    pub fn off_heap_first(&self) -> usize {
        crate::raw::message_fragment_off_heap_first(self.header.as_ptr())
    }

    /// The fragment to allocate message data in.
    pub fn fragment_mut(&mut self) -> FragmentMut<'_> {
        FragmentMut {
            header: self.header,
            _node: PhantomData,
        }
    }

    /// Whether this is a standalone heap fragment (`data.heap_frag`), not the inline fragment
    /// of a combined message node.
    pub(super) fn is_message_buffer(&self) -> bool {
        self.memory == self.header.cast()
    }

    /// The `ErlHeapFragment` header.
    pub(crate) fn header_ptr(&self) -> NonNull<HeapFragment> {
        self.header
    }

    /// The first word (`mem`).
    pub fn as_ptr(&self) -> *const u64 {
        fragment_words_ptr(self.header)
    }

    /// Address of the `ErlHeapFragment` recorded by a heap-fragment ALTACT message.
    pub fn header_address(&self) -> usize {
        self.header.as_ptr() as usize
    }

    /// Words that hold objects (`used_size`).
    pub fn len(&self) -> usize {
        self.fragment_areas()
            .map(|(_, used)| used)
            .fold(0, usize::saturating_add)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The used words.
    pub fn words(&self) -> &[u64] {
        crate::raw::message_fragment_words(self.header.as_ptr())
    }

    /// Walk the fragments in `data.heap_frag`, newest first (the `ErlHeapFragment.next` chain
    /// of erl_message.h).
    pub fn for_each_fragment(&self, mut visit: impl FnMut(&[u64])) {
        let mut header = self.header.as_ptr();
        while !header.is_null() {
            visit(crate::raw::message_fragment_words(header));
            header = crate::raw::message_fragment_next(header);
        }
    }

    /// Walk and mutate the fragments in `data.heap_frag`, newest first.
    pub(crate) fn for_each_fragment_mut(&mut self, mut visit: impl FnMut(&mut FragmentMut<'_>)) {
        let mut header = self.header.as_ptr();
        while !header.is_null() {
            let next = crate::raw::message_fragment_next(header);
            let mut fragment = FragmentMut {
                header: NonNull::new(header).expect("message fragment chain has a head"),
                _node: PhantomData,
            };
            visit(&mut fragment);
            header = next;
        }
    }

    /// The used word ranges of the fragments, newest first.
    pub(crate) fn fragment_areas(&self) -> NodeFragmentAreas<'_> {
        NodeFragmentAreas {
            next: self.header.as_ptr(),
            _fragment: PhantomData,
        }
    }

    /// Whether the fragment is followed by another message fragment.
    pub fn has_next(&self) -> bool {
        !crate::raw::message_fragment_next(self.header.as_ptr()).is_null()
    }

    /// Put a newer standalone fragment in front of this chain.
    pub fn prepend(&mut self, fragment: NodeFragment) {
        debug_assert!(fragment.is_message_buffer());
        crate::raw::message_fragment_set_next(fragment.header.as_ptr(), self.header.as_ptr());
        self.header = fragment.header;
        self.memory = fragment.memory;
        std::mem::forget(fragment);
    }

    /// The word allocation bounds of the head fragment.
    pub fn head_bounds(&self) -> (*mut u64, usize) {
        let header = self.header.as_ptr();
        (
            crate::raw::message_fragment_mem(header),
            crate::raw::message_fragment_alloc_size(header),
        )
    }

    /// Set the head fragment's `used_size` to the environment's current heap pointer.
    pub fn set_head_used(&mut self, used: usize) {
        crate::raw::message_fragment_set_used_size(self.header.as_ptr(), used);
    }

    /// Trim a standalone message buffer and adjust the root if the buffer moves.
    // Port of erts/emulator/beam/erl_message.c (erts_resize_message_buffer), OTP-29.1.1.
    pub fn resize_to_used(&mut self, root: &mut Term) {
        raw::resize_message_buffer(self, root);
    }

    /// Transfer the standalone message buffers to a list owner.
    pub fn into_mbuf(self) -> MbufList {
        assert!(self.is_message_buffer());
        let head = self.header.as_ptr();
        std::mem::forget(self);
        MbufList::from_head(head)
    }
}

impl Drop for NodeFragment {
    fn drop(&mut self) {
        let head = self.header.as_ptr();
        let standalone = if self.is_message_buffer() {
            head
        } else {
            let next = crate::raw::message_fragment_next(head);
            crate::raw::free_message_fragment(self.header, self.memory);
            next
        };
        drop(MbufList::from_head(standalone));
    }
}

/// The fragment chain and off-heap owner of an `ErtsHeapFactory` in `FACTORY_MESSAGE` mode.
pub(super) fn visit_fragment_words(
    header: *mut HeapFragment,
    mut visit: impl FnMut(&[u64]) -> bool,
) -> bool {
    crate::raw::heap_frag::iter(header)
        .any(|fragment| visit(crate::raw::message_fragment_words(fragment.as_ptr())))
}

/// Iterator over the used word ranges of a message heap-fragment chain.
pub(crate) struct NodeFragmentAreas<'a> {
    next: *mut HeapFragment,
    _fragment: PhantomData<&'a NodeFragment>,
}

impl Iterator for NodeFragmentAreas<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let header = self.next;
        if header.is_null() {
            return None;
        }
        self.next = crate::raw::message_fragment_next(header);
        Some((
            crate::raw::message_fragment_mem(header) as usize,
            crate::raw::message_fragment_used_size(header),
        ))
    }
}

/// The inline heap fragment of a node held by its owner: message data is allocated in it.
pub struct FragmentMut<'a> {
    pub(super) header: NonNull<HeapFragment>,
    pub(super) _node: PhantomData<&'a mut ()>,
}

impl<'a> FragmentMut<'a> {
    /// The fragment at `header` that a message allocation returned as its `*hpp`
    /// (`erts_message_to_heap_frag(mp)` in erts_alloc_message_heap_state), kept by the caller
    /// until it has built the message there.
    ///
    /// Contract: `header` is the inline fragment or a `data.heap_frag` fragment of a live
    /// message the caller owns exclusively, not otherwise used while the handle is.
    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap,
    // in_message_fragment `*hpp`), OTP-29.1.1.
    #[inline(always)]
    pub fn of_message_hp(header: NonNull<HeapFragment>) -> Self {
        Self {
            header,
            _node: PhantomData,
        }
    }
}

impl FragmentMut<'_> {
    /// Words allocated so far (`used_size`).
    pub fn used(&mut self) -> usize {
        self.fragment().used_size
    }

    /// The first word of this fragment's term storage.
    pub(crate) fn as_ptr(&self) -> *mut u64 {
        fragment_words_ptr(self.header)
    }

    /// The off-heap owners, for rebasing their chain after the words moved.
    pub(crate) fn owners_mut(&mut self) -> &mut ErlOffHeap {
        &mut self.fragment().off_heap
    }

    pub(crate) fn take_owners(&mut self) -> ErlOffHeap {
        std::mem::take(self.owners_mut())
    }

    /// Transfer the chain's off-heap lists and account for its used words.
    // Port of erts/emulator/beam/erl_message.c:980-995 (erts_save_message_in_proc), OTP-29.1.1.
    pub fn save_in_process(&mut self, heap: &mut crate::ProcessHeap) {
        self.save_fragment_chain(heap);
    }

    pub(crate) fn save_fragment_chain(&mut self, heap: &mut crate::ProcessHeap) -> HeapFrag {
        let mut fragment = HeapFrag::from_ptr(self.header.as_ptr()).expect("live fragment");
        loop {
            let mut view = FragmentMut {
                header: NonNull::new(fragment.as_ptr()).expect("live fragment"),
                _node: PhantomData,
            };
            heap.absorb_message_off_heap(view.take_owners());
            heap.abi.mbuf_sz += fragment.used_size();
            let Some(next) = HeapFrag::from_ptr(fragment.next()) else {
                return fragment;
            };
            fragment = next;
        }
    }

    /// Give up the data after it was copied out: the off-heap owners and virtual binary heap
    /// words go to the receiver, and the fragment is left empty in its node.
    pub(crate) fn take_data(&mut self) -> ErlOffHeap {
        let fragment = self.fragment();
        fragment.used_size = 0;
        std::mem::take(&mut fragment.off_heap)
    }
}

impl HeapAlloc for FragmentMut<'_> {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let header = self.header;
        let fragment = self.fragment();
        if words > fragment.alloc_size - fragment.used_size {
            return None;
        }
        let at = fragment.used_size;
        fragment.used_size += words;
        Some(fragment_words_ptr(header).wrapping_add(at))
    }

    // Port of erts/emulator/beam/erl_message.c (factory hp before trim_and_close), OTP-29.1.1.
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        let base = self.as_ptr();
        hrelease_bump(base, &mut self.fragment().used_size, endp, ptr);
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let owners = &mut self.fragment().off_heap;
        let head = &mut owners.first;
        crate::raw::OffHeapHeader::from_ptr(bin_ref).set_next(*head);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            std::mem::forget(owner);
        }
        owners.overhead = owners.overhead.saturating_add(overhead_words);
    }

    fn add_bin_vheap(&mut self, words: u64) {
        let owners = &mut self.fragment().off_heap;
        owners.overhead = owners.overhead.saturating_add(words);
    }

    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        let bin_ref = crate::bits::writable_bin_ref_address(source).unwrap_or(0);
        self.update_writable_binary_overhead_at(source, bin_ref, old_size_bits, new_size_bits);
    }

    fn update_writable_binary_overhead_at(
        &mut self,
        _source: Term,
        _bin_ref: usize,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        // Port of erl_bits.c (`update_wb_overhead`): a fragment has no old generation.
        let increase = if new_size_bits > old_size_bits {
            (new_size_bits.div_ceil(8) / 8 - old_size_bits.div_ceil(8) / 8) as u64
        } else {
            0
        };
        let owners = &mut self.fragment().off_heap;
        owners.overhead = owners.overhead.wrapping_add(increase);
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.fragment().off_heap.first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(&mut self.fragment().off_heap.first, thing, owner);
    }

    fn supports_magic(&self) -> bool {
        true
    }
}
