//! The queue header of a signal node overlaid on another structure, and the accessors of a node that has no value yet.
//!
//! Port of erts/emulator/beam/erl_message.h (`ERL_MESSAGE_REF_FIELDS__`, `ErtsMessageRef`) and erl_proc_sig_queue.h
//! (`ErtsNonMsgSignal`), OTP-29.1.1.

use super::msg_fragment::message_fragment_alloc_size;
use super::{load, store};
use crate::Term;
use crate::message::SignalNode;
use std::ptr::NonNull;

// ---------------------------------------------------------------------------------------
// Signal node headers (`message::OwnedSignal::host_node`): the queue header of a signal node
// overlaid on another structure, and the reads of a signal node that has no value yet.

/// The queue header of a node (`ErtsNonMsgSignal`): `next`, `specific.next`,
/// the tag word (`ERTS_PROC_SIG_MAKE_TAG`) and `mlenoffs`. A node that is the header of its host structure
/// carries nothing else; the host structure leaves these words free while queued.
#[repr(C)]
struct NodeHeader<T> {
    common: SignalNode<T>,
    mlenoffs: isize,
}

/// An allocated node: the `ErtsMessageRef` prefix (`next`, `data`/`specific`, `m[0]`/`tag`,
/// `m[1]`/`mlenoffs`, `m[2]` = `ERL_MESSAGE_FROM`), then the node's value.
// Port of erts/emulator/beam/erl_message.h (ERL_MESSAGE_REF_FIELDS__), OTP-29.1.1.
#[repr(C)]
pub(crate) struct AllocatedSignal<T> {
    header: NodeHeader<T>,
    from: Term,
    pub(crate) value: T,
}

/// Bytes of a node header, which a host structure has to leave free in transit.
pub(crate) const NODE_HEADER_BYTES: usize = std::mem::size_of::<NodeHeader<()>>();

const _: () = {
    assert!(std::mem::size_of::<SignalNode<()>>() == 24);
    assert!(std::mem::offset_of!(SignalNode<()>, next) == 0);
    assert!(std::mem::offset_of!(SignalNode<()>, specific) == 8);
    assert!(std::mem::offset_of!(SignalNode<()>, tag) == 16);
    assert!(std::mem::offset_of!(NodeHeader<()>, mlenoffs) == 24);
    assert!(std::mem::offset_of!(AllocatedSignal<()>, from) == 32);
    assert!(std::mem::offset_of!(AllocatedSignal<()>, value) == 40);
};

impl<T> NodeHeader<T> {
    fn new(tag: usize) -> Self {
        Self {
            common: SignalNode {
                next: None,
                specific: std::ptr::null_mut(),
                tag: Term(tag as u64),
                value_type: std::marker::PhantomData,
            },
            mlenoffs: 0,
        }
    }
}

/// Writes the header of a host-overlaid node at `header`.
///
/// Contract: `header` is word aligned and addresses [`NODE_HEADER_BYTES`] bytes that nothing
/// else uses until the node is taken out of its queue.
#[inline(always)]
pub(crate) fn node_header_write<T>(header: NonNull<u8>, tag: usize) {
    // SAFETY: the contract above.
    unsafe {
        header
            .cast::<NodeHeader<T>>()
            .as_ptr()
            .write(NodeHeader::new(tag));
    }
}

/// Initialize the `ErtsMessageRef` prefix of a freshly allocated node (`next`, words 1-3 for
/// `tag`, an empty `ERL_MESSAGE_FROM`) and, when `words` is not 0, the header of its inline
/// fragment at `ErtsMessage.hfrag`.
///
/// Contract: `node` owns an allocation of a node layout with a fragment of `words`.
#[inline(always)]
pub(crate) fn node_write_prefix<T>(node: NonNull<SignalNode<T>>, tag: usize, words: usize) {
    let prefix = node.cast::<NodeHeader<T>>().as_ptr();
    // SAFETY: the fresh allocation starts with a writable NodeHeader.
    unsafe { prefix.write(NodeHeader::new(tag)) };
    let bytes = node.cast::<u8>().as_ptr();
    let from = bytes
        .wrapping_add(std::mem::offset_of!(AllocatedSignal<()>, from))
        .cast::<Term>();
    // SAFETY: the allocation includes a writable slot for the sender word.
    unsafe { from.write(Term::NIL) };
    if words != 0 {
        let fragment = bytes
            .wrapping_add(crate::message::ErtsMessageRef::HFRAG_OFFSET)
            .cast::<crate::message::HeapFragment>();
        // SAFETY: this layout reserves a writable fragment header and payload at HFRAG_OFFSET.
        unsafe {
            fragment.write(crate::message::HeapFragment {
                next: std::ptr::null_mut(),
                off_heap: crate::ErlOffHeap::default(),
                alloc_size: words,
                used_size: 0,
                mem: [],
            });
        }
    }
}

/// The value of a signal node: right after the `ErtsMessageRef` prefix, or after the words
/// of its inline fragment, as erts keeps a signal's data after the heap words of its
/// combined message (erl_proc_sig_queue.c send_gen_exit_signal, `ErtsExitSignalData`).
///
/// Contract: `node` is a live value-carrying signal node whose prefix and fragment header are
/// written.
#[inline(always)]
fn node_value_ptr<T>(node: NonNull<SignalNode<T>>) -> *mut T {
    let tag = node_tag(node.cast());
    debug_assert!(
        crate::message::sigtag::has_value(tag),
        "only a non-host signal node other than a local ALTACT signal carries a value"
    );
    let base = node.as_ptr().cast::<u8>();
    if crate::message::sigtag::has_hfrag(tag) {
        let header = base
            .wrapping_add(crate::message::ErtsMessageRef::HFRAG_OFFSET)
            .cast::<crate::message::HeapFragment>();
        let alloc_size = message_fragment_alloc_size(header);
        base.wrapping_add(
            crate::message::ErtsMessageRef::HFRAG_OFFSET
                + std::mem::size_of::<crate::message::HeapFragment>()
                + alloc_size * std::mem::size_of::<u64>(),
        )
        .cast()
    } else {
        base.wrapping_add(std::mem::offset_of!(AllocatedSignal<()>, value))
            .cast()
    }
}

/// Write the value of a signal node whose prefix and fragment header are written.
///
/// Contract: as [`node_value_ptr`], the value slot not yet initialized.
#[inline(always)]
pub(crate) fn node_write_value<T>(node: NonNull<SignalNode<T>>, value: T) {
    // SAFETY: the contract above; the slot lies inside the node's allocation.
    unsafe { node_value_ptr(node).write(value) }
}

/// The tag word of a signal node (`ErtsSignalCommon.tag`).
///
/// Contract: `node` is a live signal node of an owned handle or a queue.
#[inline(always)]
pub(crate) fn node_tag(node: NonNull<u8>) -> usize {
    let tag = load(node.as_ptr() as usize + crate::message::ErtsMessageRef::TERM_OFFSET);
    usize::try_from(tag).unwrap()
}

/// Replaces the tag word of a node the caller owns.
///
/// Contract: as [`node_tag`], and the caller has exclusive use of the node.
#[inline(always)]
pub(crate) fn node_set_tag(node: NonNull<u8>, tag: usize) {
    // SAFETY: the contract above; the offset is that of `tag` in every node.
    unsafe {
        node.as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::TERM_OFFSET)
            .cast::<Term>()
            .write(Term(tag as u64));
    }
}

/// `specific.next` of a signal node.
///
/// Contract: as [`node_tag`].
#[inline(always)]
pub(crate) fn node_specific<T>(
    node: NonNull<SignalNode<T>>,
) -> *mut Option<NonNull<SignalNode<T>>> {
    let next = load(node.as_ptr() as usize + std::mem::offset_of!(SignalNode<()>, specific));
    next as *mut Option<NonNull<SignalNode<T>>>
}

/// Replaces `specific.next` of a node the caller's queue owns.
///
/// Contract: as [`node_tag`], and the caller has exclusive use of the node's header.
#[inline(always)]
pub(crate) fn node_set_specific<T>(
    node: NonNull<SignalNode<T>>,
    specific: *mut Option<NonNull<SignalNode<T>>>,
) {
    store(
        node.as_ptr() as usize + std::mem::offset_of!(SignalNode<()>, specific),
        specific as u64,
    );
}

/// `mlenoffs` of a signal node.
///
/// Contract: as [`node_tag`].
#[inline(always)]
pub(crate) fn node_mlenoffs<T>(node: NonNull<SignalNode<T>>) -> isize {
    let word = load(node.as_ptr() as usize + std::mem::offset_of!(NodeHeader<()>, mlenoffs));
    isize::from_ne_bytes(word.to_ne_bytes())
}

/// Replaces `mlenoffs` of a node the caller's queue owns.
///
/// Contract: as [`node_set_specific`].
#[inline(always)]
pub(crate) fn node_set_mlenoffs<T>(node: NonNull<SignalNode<T>>, mlenoffs: isize) {
    store(
        node.as_ptr() as usize + std::mem::offset_of!(NodeHeader<()>, mlenoffs),
        mlenoffs as u64,
    );
}

/// `ERL_MESSAGE_FROM` (`m[2]`) of an allocated node.
///
/// Contract: `node` is a live, non-host node.
#[inline(always)]
pub(crate) fn node_from<T>(node: NonNull<SignalNode<T>>) -> Term {
    Term(load(
        node.as_ptr() as usize + std::mem::offset_of!(AllocatedSignal<()>, from),
    ))
}

/// Replaces `ERL_MESSAGE_FROM` of an allocated node the caller has exclusive use of.
#[inline(always)]
pub(crate) fn node_set_from<T>(node: NonNull<SignalNode<T>>, from: Term) {
    store(
        node.as_ptr() as usize + std::mem::offset_of!(AllocatedSignal<()>, from),
        from.word(),
    );
}

/// [`node_from`], as a root slot the caller has exclusive use of.
#[inline(always)]
pub(crate) fn node_from_mut<'a, T>(node: NonNull<SignalNode<T>>) -> &'a mut Term {
    // SAFETY: the caller has exclusive use of the live allocated node.
    unsafe { &mut (*node.cast::<AllocatedSignal<T>>().as_ptr()).from }
}

/// `data`, `m[0]` and `m[1]` of a message node (words 1-3 of `ErtsMessageRef`).
///
/// Contract: `node` is a live message node (its word 2 is not a signal tag), not written
/// while the reference is in use.
#[inline(always)]
pub(crate) fn node_message_words<'a, T>(
    node: NonNull<SignalNode<T>>,
) -> &'a crate::message::MessageWords {
    // SAFETY: the contract above; words 1-3 of a message node are a `MessageWords`.
    unsafe {
        &*node
            .cast::<u8>()
            .as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::DATA_OFFSET)
            .cast::<crate::message::MessageWords>()
    }
}

/// [`node_message_words`], mutably; the caller has exclusive use of the node.
#[inline(always)]
pub(crate) fn node_message_words_mut<'a, T>(
    node: NonNull<SignalNode<T>>,
) -> &'a mut crate::message::MessageWords {
    // SAFETY: as in `node_message_words`, with exclusive use.
    unsafe {
        &mut *node
            .cast::<u8>()
            .as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::DATA_OFFSET)
            .cast::<crate::message::MessageWords>()
    }
}

/// Write `data`, `m[0]` and `m[1]` over words 1-3 of a node the caller has exclusive use
/// of, without dropping what those words held (the queue words of a signal).
#[inline(always)]
pub(crate) fn node_write_message_words<T>(
    node: NonNull<SignalNode<T>>,
    words: crate::message::MessageWords,
) {
    // SAFETY: words 1-3 of every allocated node are writable by its exclusive owner.
    unsafe {
        node.cast::<u8>()
            .as_ptr()
            .wrapping_add(crate::message::ErtsMessageRef::DATA_OFFSET)
            .cast::<crate::message::MessageWords>()
            .write(words);
    }
}

/// The value of a node that has one.
///
/// Contract: `node` is a live, non-host node, not written while the reference is in use.
#[inline(always)]
pub(crate) fn node_value<'a, T>(node: NonNull<SignalNode<T>>) -> &'a T {
    // SAFETY: the contract above.
    unsafe { &*node_value_ptr(node) }
}

/// [`node_value`], mutably; the caller has exclusive use of the node.
#[inline(always)]
pub(crate) fn node_value_mut<'a, T>(node: NonNull<SignalNode<T>>) -> &'a mut T {
    // SAFETY: the contract above.
    unsafe { &mut *node_value_ptr(node) }
}

/// Take the value from an allocated node exactly once.
pub(crate) fn node_take_value<T>(node: NonNull<SignalNode<T>>) -> T {
    // SAFETY: the caller holds the allocated node and gives up its initialized value.
    unsafe { node_value_ptr(node).read() }
}

/// Drop the value of an exclusively owned allocated node in place.
pub(crate) fn node_drop_value<T>(node: NonNull<SignalNode<T>>) {
    // SAFETY: the caller owns the initialized value and does not use it after this call.
    unsafe { node_value_ptr(node).drop_in_place() }
}
