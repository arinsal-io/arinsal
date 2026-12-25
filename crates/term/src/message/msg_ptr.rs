//! Operations on a raw message pointer: next link, message words, signal-queue iteration, cleanup of saved messages.
//!
//! Port of erts/emulator/beam/erl_message.c (`erts_cleanup_messages`, `erts_cleanup_message`,
//! `init_message`) and erl_message.h, OTP-29.1.1.

use super::message_data::MessageData;
use super::message_node_layout;
use super::message_words::MessageWords;
use super::message_words::SignalNode;
use super::node_fragment::{NodeFragment, visit_fragment_words};
use super::raw::ErtsMessageRef;
use super::raw::SignalHost;
use super::sigtag;
use crate::Term;
use crate::raw::heap_frag::ErlHeapFragment as HeapFragment;
use std::ptr::NonNull;

/// `ErtsMessage *` of the private signal queues or of `p->msg_frag` as erl_gc.c and
/// erl_message.c walk them. erts has one node type; these walks read only the words every node
/// shares (`next`, the tag or `data` and `m[]`, `ERL_MESSAGE_FROM`) and free only messages,
/// which never carry a value, so the value type of the queue does not take part.
// Port of erts/emulator/beam/erl_message.h (ErtsMessage), OTP-29.1.1.
type ErtsMessagePtr = NonNull<SignalNode<()>>;

/// `mp->next`.
#[inline(always)]
pub(crate) fn erts_msg_next(mp: ErtsMessagePtr) -> Option<ErtsMessagePtr> {
    ErtsMessageRef::load_next(ErtsMessageRef::next_field(mp.cast())).map(NonNull::cast)
}

/// `ERTS_SIG_IS_MSG(mp)`: `ERL_MESSAGE_FROM` and `data`/`m[0]`/`m[1]` of a message.
#[inline(always)]
pub(crate) fn erts_msg_mut<'a>(mp: ErtsMessagePtr) -> Option<(&'a mut Term, &'a mut MessageWords)> {
    (!sigtag::is_signal(crate::raw::node_tag(mp.cast()))).then(|| {
        (
            crate::raw::node_from_mut(mp),
            crate::raw::node_message_words_mut(mp),
        )
    })
}

/// `ERTS_SIG_IS_HEAP_ALTACT_MSG(mp)`: its `ERL_MESSAGE_FROM`, the info tuple on the heap.
#[inline(always)]
pub(crate) fn erts_heap_altact_from_mut<'a>(mp: ErtsMessagePtr) -> Option<&'a mut Term> {
    sigtag::is_heap_altact(crate::raw::node_tag(mp.cast())).then(|| crate::raw::node_from_mut(mp))
}

/// `ERTS_FOREACH_SIG_PRIVQS(p, mp, code)`: each node of the inner queue from `sig_qs.first`,
/// then of the middle queue from `sig_qs.cont`. The macro reads both heads before it walks;
/// `heads` is `[sig_qs.first, sig_qs.cont]`, so `code` may change the rest of the process.
// Port of erts/emulator/beam/erl_message.h:669-680 (ERTS_FOREACH_SIG_PRIVQS), OTP-29.1.1.
#[inline]
pub(crate) fn erts_foreach_sig_privqs(
    heads: [Option<NonNull<ErtsMessageRef>>; 2],
    mut code: impl FnMut(ErtsMessagePtr),
) {
    for first in heads {
        let mut mp = first.map(NonNull::cast::<SignalNode<()>>);
        while let Some(node) = mp {
            code(node);
            mp = erts_msg_next(node);
        }
    }
}

/// `erts_cleanup_messages(p->msg_frag)`: free the saved messages and their data
/// (`erts_cleanup_offheap` of the fragments, then `erts_free_message`).
// Port of erts/emulator/beam/erl_message.c:241 (erts_cleanup_messages) and erl_message.h
// (erts_free_message), OTP-29.1.1.
pub(crate) fn erts_cleanup_messages(msg_frag: &mut Option<NonNull<u8>>) {
    let mut next = msg_frag.take().map(NonNull::cast::<SignalNode<()>>);
    while let Some(mp) = next {
        next = erts_msg_next(mp);
        debug_assert!(!sigtag::is_signal(crate::raw::node_tag(mp.cast())));
        if erts_cleanup_message(mp) {
            drop(NodeFragment {
                memory: mp.cast(),
                header: erts_msg_hfrag(mp),
            });
        } else {
            // A message without its own fragment is an `ErtsMessageRef`.
            crate::raw::free_ref_node(mp.cast(), true);
        }
    }
}

/// `erts_cleanup_message(mp)` of a message node, in place: an undecoded distribution message
/// frees its `ErtsDistExternal` (`data.heap_frag == &mp->hfrag` becoming
/// `ERTS_MSG_COMBINED_HFRAG`), then a standalone `data.heap_frag` chain is freed. `true` when
/// the data is `ERTS_MSG_COMBINED_HFRAG`: the inline fragment, its off-heap list and
/// `hfrag.next` go with the node (`erts_free_message`).
// Port of erts/emulator/beam/erl_message.c (erts_cleanup_message), OTP-29.1.1.
pub(super) fn erts_cleanup_message<T>(mp: NonNull<SignalNode<T>>) -> bool {
    let own = erts_msg_hfrag(mp);
    let m = crate::raw::node_message_words_mut(mp);
    if m.is_external()
        && let Some(header) = m.data.as_ref().and_then(MessageData::header)
    {
        crate::raw::dist_ext::free_dist_ext_copy(header);
        if header == own {
            m.data = Some(MessageData::combined());
        }
    }
    match m.data.take() {
        Some(data) if data.is_combined() => true,
        Some(data) => {
            data.free_message_buffer();
            false
        }
        None => false,
    }
}

/// `&mp->hfrag`: the address of the inline fragment of a message allocation
/// (`ErtsMessage.hfrag` in erl_message.h).
#[inline(always)]
pub fn erts_msg_hfrag<T>(mp: NonNull<SignalNode<T>>) -> NonNull<HeapFragment> {
    mp.cast::<u8>()
        .map_addr(|address| address.saturating_add(ErtsMessageRef::HFRAG_OFFSET))
        .cast()
}

/// `ERTS_HEAP_FRAG_SIZE(sz)`: the bytes of a heap fragment of `sz` words.
// Port of erts/emulator/beam/erl_message.h (ERTS_HEAP_FRAG_SIZE), OTP-29.1.1.
pub const fn erts_heap_frag_size(sz: usize) -> usize {
    std::mem::size_of::<HeapFragment>() + sz * std::mem::size_of::<u64>()
}

// Port of erts/emulator/beam/erl_message.h (erts_used_frag_sz), OTP-29.1.1.
pub(super) fn used_frag_size(mut header: *mut HeapFragment) -> usize {
    let mut words = 0usize;
    while !header.is_null() {
        words = words.saturating_add(crate::raw::message_fragment_used_size(header));
        header = crate::raw::message_fragment_next(header);
    }
    words
}

/// Visit the used heap-fragment areas of each message in `p->msg_frag` until `visit` returns
/// `true`: the inline fragment of a combined message, else the `data.heap_frag` chain.
// Port of erts/emulator/beam/erl_message.h (erts_message_to_heap_frag) and beam_bif_load.c
// (erts_check_copy_literals_gc_need: the `p->msg_frag` walk), OTP-29.1.1.
pub(crate) fn saved_message_fragments(
    msg_frag: Option<NonNull<u8>>,
    mut visit: impl FnMut(&[u64]) -> bool,
) -> bool {
    let mut next = msg_frag.map(NonNull::cast::<SignalNode<()>>);
    while let Some(mp) = next {
        next = erts_msg_next(mp);
        let words = crate::raw::node_message_words(mp);
        let done = if words.combined() {
            visit_fragment_words(erts_msg_hfrag(mp).as_ptr(), &mut visit)
        } else {
            words
                .data
                .as_ref()
                .is_some_and(|data| data.for_each_heap_fragment(&mut visit))
        };
        if done {
            return true;
        }
    }
    false
}

/// Create the message reference pool for nodes of `T` on `schedulers` normal schedulers.
// Port of erts/emulator/beam/erl_message.c (init_message -> init_message_ref_alloc), OTP-29.1.1.
pub fn erts_init_message<T: SignalHost>(schedulers: usize) {
    debug_assert!(T::MESSAGE_REF);
    assert!(
        arinsal_alloc::typed::init_message_ref_alloc(message_node_layout(0).size(), schedulers),
        "init_message runs once, after erts_thr_progress_init"
    );
}
