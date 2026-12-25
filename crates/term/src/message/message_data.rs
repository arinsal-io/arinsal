//! `ErtsMessage` data of a message with its heap fragment: the term and the fragment that holds it.
//!
//! Port of erts/emulator/beam/erl_message.c (`erts_alloc_message`, `ERTS_MSG_COMBINED_HFRAG`), OTP-29.1.1.

use super::msg_ptr::erts_heap_frag_size;
use super::msg_ptr::used_frag_size;
use super::node_fragment::{FragmentMut, NodeFragment, visit_fragment_words};
use crate::Term;
use crate::raw::heap_frag::ErlHeapFragment as HeapFragment;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::ptr::NonNull;

/// erts `ErtsMessage.data` (erl_message.h, the `ErtsMessageData` union) of an internal
/// message: `ERTS_MSG_COMBINED_HFRAG`, or `data.heap_frag`, its standalone heap fragment (a
/// [`NodeFragment::new_message_buffer`] block) or the inline fragment of its own node
/// (`&mp->hfrag`). A message without data has `None`. The word owns nothing by itself: the
/// node holding it frees its data ([`erts_cleanup_message`]), as erts compares
/// `data.heap_frag` with `&mp->hfrag` only with the message in hand.
pub struct MessageData {
    word: NonNull<HeapFragment>,
}

/// `ERTS_MSG_COMBINED_HFRAG` (erl_message.h, OTP-29.1.1).
pub(super) const ERTS_MSG_COMBINED_HFRAG: usize = 1;

impl MessageData {
    /// A standalone heap fragment (`data.heap_frag`).
    pub fn heap_frag(fragment: NodeFragment) -> Self {
        assert!(
            fragment.is_message_buffer(),
            "data.heap_frag is a message buffer"
        );
        let header = fragment.header;
        std::mem::forget(fragment);
        Self { word: header }
    }

    /// `data.heap_frag = &mp->hfrag`: the inline fragment at `header` of the message's own
    /// node, which owns it; an undecoded distribution message keeps its token and its
    /// `ErtsDistExternal` there.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub(super) fn own_hfrag(header: NonNull<HeapFragment>) -> Self {
        Self { word: header }
    }

    /// `data.attached = ERTS_MSG_COMBINED_HFRAG`: the data is the heap fragment inline in the
    /// message's own node, which owns it.
    pub fn combined() -> Self {
        Self {
            word: NonNull::without_provenance(
                NonZeroUsize::new(ERTS_MSG_COMBINED_HFRAG).expect("non-zero sentinel"),
            ),
        }
    }

    /// `data.attached == ERTS_MSG_COMBINED_HFRAG`.
    pub fn is_combined(&self) -> bool {
        self.word.as_ptr() as usize == ERTS_MSG_COMBINED_HFRAG
    }

    /// `data.heap_frag` (`ErtsMessage.data` in erl_message.h); `None` when combined.
    pub fn header(&self) -> Option<NonNull<HeapFragment>> {
        (!self.is_combined()).then_some(self.word)
    }

    /// The sum of `ERTS_HEAP_FRAG_SIZE(hf->alloc_size)` over the `data.heap_frag` chain, 0
    /// when combined.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_signal_size,
    // ERTS_SIG_Q_TYPE_HEAP_FRAG), OTP-29.1.1.
    pub fn heap_frag_alloc_bytes(&self) -> usize {
        let mut header = self.header().map_or(std::ptr::null_mut(), NonNull::as_ptr);
        let mut bytes = 0;
        while !header.is_null() {
            bytes += erts_heap_frag_size(crate::raw::message_fragment_alloc_size(header));
            header = crate::raw::message_fragment_next(header);
        }
        bytes
    }

    /// Total initialized words in the heap-fragment chain.
    pub fn heap_frag_size(&self) -> Option<usize> {
        self.header().map(|header| used_frag_size(header.as_ptr()))
    }

    /// Whether any fragment in the chain points into `area`.
    pub fn heap_frag_has_heap_reference(
        &self,
        mut is_area_pointer: impl FnMut(Term) -> bool,
    ) -> bool {
        let Some(mut header) = self.header().map(NonNull::as_ptr) else {
            return false;
        };
        while !header.is_null() {
            if crate::ProcessHeap::words_have_heap_reference(
                crate::raw::message_fragment_words(header),
                &mut is_area_pointer,
            ) {
                return true;
            }
            header = crate::raw::message_fragment_next(header);
        }
        false
    }

    /// The heap fragment, to move its data out.
    pub fn heap_frag_mut(&mut self) -> Option<FragmentMut<'_>> {
        self.header().map(|header| FragmentMut {
            header,
            _node: PhantomData,
        })
    }

    /// Visit each used word range in `data.heap_frag`, stopping when `visit` returns true.
    pub fn for_each_heap_fragment(&self, visit: impl FnMut(&[u64]) -> bool) -> bool {
        self.header()
            .is_some_and(|header| visit_fragment_words(header.as_ptr(), visit))
    }

    /// The standalone heap fragment (`data.heap_frag` other than `&mp->hfrag`) as an owned
    /// buffer, or `ERTS_MSG_COMBINED_HFRAG` back.
    pub fn into_heap_frag(self) -> Result<NodeFragment, Self> {
        match self.header() {
            Some(header) => Ok(NodeFragment {
                memory: header.cast(),
                header,
            }),
            None => Err(self),
        }
    }

    /// `free_message_buffer(data.heap_frag)` of a standalone heap fragment chain; nothing for
    /// `ERTS_MSG_COMBINED_HFRAG`, which goes with its node.
    // Port of erts/emulator/beam/erl_message.c (erts_cleanup_message, free_message_buffer),
    // OTP-29.1.1.
    pub fn free_message_buffer(self) {
        drop(self.into_heap_frag());
    }
}
