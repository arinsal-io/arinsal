//! Heap allocators over message storage: a message-owned block, and the inline fragment of a node with its off-heap owners.
//!
//! Port of erts/emulator/beam/erl_message.c (`erts_alloc_message_heap`, `ERTS_MSG_COMBINED_HFRAG`), OTP-29.1.1.

use super::ErlOffHeap;
use super::node_fragment::NodeFragment;
use super::raw;
use crate::erl_vm_h::hrelease_bump;
use crate::heap::{link_magic_thing, link_node_thing};
use crate::{HeapAlloc, Node, Term};

/// A standalone message heap fragment with its terms and linked off-heap owners.
/// Port of `ErlHeapFragment` in erts/emulator/beam/erl_message.h, OTP-29.1.1.
pub struct MessageHeapBlock {
    pub(super) fragment: NodeFragment,
}

impl MessageHeapBlock {
    /// Allocate one message fragment with room for `words` terms.
    pub fn with_words(words: usize) -> Self {
        Self {
            fragment: NodeFragment::new_message_buffer(words),
        }
    }

    /// Number of initialized message words.
    pub fn len(&self) -> usize {
        self.fragment.len()
    }

    /// Whether the fragment contains no message words.
    pub fn is_empty(&self) -> bool {
        self.fragment.is_empty()
    }

    /// The initialized message words.
    pub fn words(&self) -> &[u64] {
        self.fragment.words()
    }

    /// Shrink a completed message buffer, updating pointers if the fragment moves.
    // Port of erts/emulator/beam/erl_message.c (erts_resize_message_buffer), OTP-29.1.1.
    pub fn resize_to_used(&mut self, root: &mut Term) {
        raw::resize_message_buffer(&mut self.fragment, root);
    }

    /// Give up the standalone heap fragment.
    pub fn into_fragment(self) -> NodeFragment {
        self.fragment
    }
}

impl HeapAlloc for MessageHeapBlock {
    fn allocator_identity(&self) -> usize {
        self.fragment.as_ptr() as usize
    }
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        self.fragment.fragment_mut().alloc(words)
    }
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        let (_, allocated) = self.fragment.head_bounds();
        if self.len().checked_add(words)?.checked_add(extra)? > allocated {
            return None;
        }
        self.alloc(words)
    }
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        self.fragment.fragment_mut().hrelease(endp, ptr);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        self.fragment
            .fragment_mut()
            .link_bin_ref(bin_ref, writable, overhead_words, owner);
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.fragment.fragment_mut().add_bin_vheap(words);
    }
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        self.fragment.fragment_mut().link_node(thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        self.fragment.fragment_mut().link_magic_ref(thing, owner);
    }
    fn supports_magic(&self) -> bool {
        true
    }
}

/// Off-heap references owned by a copied term whose words live in caller-provided storage.
///
/// This is used when the owner stores its header and heap words in one allocation.
// Port of erts/emulator/beam/erl_message.h (`ErlOffHeap`), OTP-29.1.1.
#[repr(transparent)]
pub struct InlineHeapOwners(pub(super) crate::heap::OffHeapLists);

const _: () = assert!(std::mem::size_of::<InlineHeapOwners>() == std::mem::size_of::<ErlOffHeap>());

impl InlineHeapOwners {
    /// Create an empty off-heap owner list.
    pub fn new() -> Self {
        Self(crate::heap::OffHeapLists::default())
    }

    /// Transfer the copied identity terms' off-heap chain to a monitor's `uptr.ohhp`.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create), OTP-29.1.1.
    pub fn take_monitor_off_heap_head(&mut self) -> usize {
        std::mem::take(&mut self.0.0.first)
    }
}

impl InlineHeapOwners {
    /// `oh.first` of the list.
    pub fn first(&self) -> usize {
        self.0.0.first
    }
}

impl Default for InlineHeapOwners {
    fn default() -> Self {
        Self::new()
    }
}

/// A bounded heap allocator over caller-provided, uninitialized words.
pub struct InlineHeapAlloc<'a> {
    words: &'a mut [std::mem::MaybeUninit<u64>],
    owners: &'a mut InlineHeapOwners,
    used: usize,
}

impl<'a> InlineHeapAlloc<'a> {
    /// Borrow a word region and its owner header for a term copy.
    pub fn new(
        words: &'a mut [std::mem::MaybeUninit<u64>],
        owners: &'a mut InlineHeapOwners,
    ) -> Self {
        Self {
            words,
            owners,
            used: 0,
        }
    }
}

impl HeapAlloc for InlineHeapAlloc<'_> {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        let base = self.words.as_ptr().cast();
        hrelease_bump(base, &mut self.used, endp, ptr);
    }
    fn allocator_identity(&self) -> usize {
        self.words.as_ptr() as usize
    }
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let end = self.used.checked_add(words)?;
        if end > self.words.len() {
            return None;
        }
        let pointer = self.words[self.used..].as_mut_ptr().cast::<u64>();
        self.used = end;
        Some(pointer)
    }
    fn add_bin_vheap(&mut self, _words: u64) {}
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        debug_assert!(!writable, "inline heap storage has only ErlOffHeap");
        crate::raw::OffHeapHeader::from_ptr(bin_ref).set_next(self.owners.0.0.first);
        self.owners.0.0.first = bin_ref as usize;
        if let Some(owner) = owner {
            std::mem::forget(owner);
        }
        self.owners.0.0.overhead = self.owners.0.0.overhead.saturating_add(overhead_words);
    }
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.owners.0.0.first, thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.owners.0.0.first,
            &mut self.owners.0.0.overhead,
            thing,
            owner,
        );
    }
    fn supports_magic(&self) -> bool {
        true
    }
}
