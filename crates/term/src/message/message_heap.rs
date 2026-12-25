//! Where the data of a message lives (`MessageHeap`) and the literal copy that lets a message outlive a code purge.
//!
//! Port of erts/emulator/beam/erl_message.c, OTP-29.1.1.

use super::heap_block::MessageHeapBlock;
use super::node_fragment::FragmentMut;
use super::node_fragment::NodeFragment;
use super::raw;
use crate::Term;

/// The data of a message kept apart from its node: a standalone heap (a separately allocated
/// `ErlHeapFragment`, `data.heap_frag`) or the inline fragment of the node it came in.
pub enum MessageHeap {
    Heap(MessageHeapBlock),
    Node(NodeFragment),
}

/// Whether the heap objects in `words` hold a direct pointer that `is_area_pointer` accepts
/// (`any_heap_refs` over a message's inline fragment).
pub fn words_have_heap_reference(words: &[u64], is_area_pointer: impl FnMut(Term) -> bool) -> bool {
    crate::ProcessHeap::words_have_heap_reference(words, is_area_pointer)
}

impl MessageHeap {
    /// Give up the heap-fragment chain.
    pub fn into_fragment(self) -> NodeFragment {
        match self {
            Self::Heap(fragment) => fragment.into_fragment(),
            Self::Node(fragment) => fragment,
        }
    }

    /// The first fragment of the message's data.
    pub fn fragment_mut(&mut self) -> FragmentMut<'_> {
        match self {
            Self::Heap(heap) => heap.fragment.fragment_mut(),
            Self::Node(fragment) => fragment.fragment_mut(),
        }
    }

    /// `bp->off_heap.first` of the first fragment.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_sys_msg), OTP-29.1.1.
    pub fn off_heap_first(&self) -> usize {
        match self {
            Self::Heap(heap) => heap.fragment.off_heap_first(),
            Self::Node(fragment) => fragment.off_heap_first(),
        }
    }

    /// Words of the message data (`erts_msg_attached_data_size`).
    pub fn message_data_size(&self) -> usize {
        match self {
            Self::Heap(heap) => heap.len(),
            Self::Node(fragment) => fragment.len(),
        }
    }

    /// Words a literal-area check inspects.
    pub fn literal_scan_words(&self) -> usize {
        match self {
            Self::Heap(heap) => heap.len(),
            Self::Node(fragment) => fragment.len(),
        }
    }

    /// Whether the data holds a direct pointer that `is_area_pointer` accepts.
    pub fn has_heap_reference(&self, mut is_area_pointer: impl FnMut(Term) -> bool) -> bool {
        match self {
            Self::Heap(heap) => {
                crate::ProcessHeap::words_have_heap_reference(heap.words(), is_area_pointer)
            }
            Self::Node(fragment) => {
                let mut found = false;
                fragment.for_each_fragment(|words| {
                    found |=
                        crate::ProcessHeap::words_have_heap_reference(words, &mut is_area_pointer);
                });
                found
            }
        }
    }
}

/// Copy references to one retiring literal area, keeping the existing fragment addresses.
/// With no fragment already attached, the caller installs the returned buffer in the message.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_cla), OTP-29.1.1.
pub fn copy_message_literals(
    term: &mut Term,
    first: Option<FragmentMut<'_>>,
    in_area: impl Fn(Term) -> bool,
) -> (usize, usize, Option<NodeFragment>) {
    let first = first.map_or(std::ptr::null_mut(), |fragment| fragment.header.as_ptr());
    let mut scanned = 0;
    let mut size = if in_area(*term) {
        crate::size_object(*term)
    } else {
        0
    };
    let mut last = std::ptr::null_mut();
    let mut current = first;
    while !current.is_null() {
        scanned += crate::raw::message_fragment_used_size(current);
        size += raw::area_literal_size(current, &in_area);
        last = current;
        current = crate::raw::message_fragment_next(current);
    }
    if size == 0 {
        return (scanned, 0, None);
    }
    let mut buffer = NodeFragment::new_message_buffer(size);
    let mut dest = buffer.fragment_mut();
    if in_area(*term) {
        *term = crate::copy_term(*term, &mut dest);
    }
    current = first;
    while !current.is_null() {
        raw::area_literal_copy(current, &in_area, &mut dest);
        current = crate::raw::message_fragment_next(current);
    }
    debug_assert_eq!(dest.used(), size);
    if last.is_null() {
        (scanned, size, Some(buffer))
    } else {
        crate::raw::message_fragment_set_next(last, buffer.header.as_ptr());
        std::mem::forget(buffer);
        (scanned, size, None)
    }
}
