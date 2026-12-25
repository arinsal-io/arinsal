//! Signal and message nodes: one allocation per queued signal, which for a message also holds
//! the heap fragment of its data.
//!
//! Port of erts/emulator/beam/erl_message.h/.c (`ErtsMessage` with `ErlHeapFragment hfrag`
//! inline, `erts_alloc_message`, `ERTS_MSG_COMBINED_HFRAG`, `erts_free_message`,
//! `erts_save_message_in_proc`, `erts_cleanup_messages`), OTP-29.1.1. The queue links (`next`)
//! are used by the scheduler's signal queues; this module owns the allocation and release of
//! nodes and of their inline fragments. Raw access to their storage lives in `raw`.

use std::alloc::Layout;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::atomic::AtomicU32;

mod message_words;
pub use message_words::{MessageWords, SignalNode};
mod heap_block;
pub use heap_block::{InlineHeapAlloc, InlineHeapOwners, MessageHeapBlock};
mod msg_ptr;
use msg_ptr::{erts_cleanup_message, used_frag_size};
pub(crate) use msg_ptr::{
    erts_cleanup_messages, erts_foreach_sig_privqs, erts_heap_altact_from_mut, erts_msg_mut,
    erts_msg_next, saved_message_fragments,
};
pub use msg_ptr::{erts_heap_frag_size, erts_init_message, erts_msg_hfrag};
mod message_data;
pub use message_data::MessageData;
mod node_fragment;
use node_fragment::visit_fragment_words;
pub use node_fragment::{FragmentMut, NodeFragment};
mod message_heap;
pub use message_heap::{MessageHeap, copy_message_literals, words_have_heap_reference};
pub(crate) mod heap_factory;
#[allow(unsafe_code)]
mod raw;

pub use raw::{
    DebugSigRef, DistSpawnReplySigData, ErtsMessageRef, ExitSignalData, HFRAG_MEM_OFFSET,
    HeapFragmentTerm, InqField, PendingSignal, SignalHost, cleanup_inline_message_fragment,
    clear_altact_seq_token, from_message_buffer, init_inline_message_fragment, into_message_buffer,
};

use crate::Term;
use crate::erl_proc_sig_queue::ErtsRecvMarkerBlock;
pub use crate::raw::heap_frag::ErlHeapFragment as HeapFragment;
use arinsal_alloc::typed::ErtsAlcType;

/// Off-heap list of a process or heap fragment (`p->off_heap`).
///
/// Port of erts/emulator/beam/erl_message.h (`ErlOffHeap`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ErlOffHeap {
    /// `off_heap.first`: head of the refc binary / fun / ref chain.
    pub first: usize,
    /// `off_heap.overhead`: administrative overhead used to force GC.
    pub overhead: u64,
}

/// Private signal queues of a process (`p->sig_qs`).
///
/// The links are erts' `ErtsMessage *` / `ErtsMessage **`: the inner queue runs from `first`
/// with `last` naming the `next` word of its last node (or `&first`), the middle queue the
/// same from `cont`/`cont_last`. The fields are reached under MAIN by the owner, which
/// anchors `last`/`save`/`cont_last` in place once the process struct stops moving
/// (erl_create_process), so the struct is neither `Copy` nor `Clone`.
///
/// Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`), OTP-29.1.1.
#[repr(C)]
pub struct ErtsSignalPrivQueues {
    /// Inner queue (`sig_qs.first`).
    pub first: Option<NonNull<ErtsMessageRef>>,
    /// Inner queue (`sig_qs.last`): points at the last `next` field.
    pub last: InqField,
    /// Inner queue (`sig_qs.save`): the `next` field a receive looks at.
    pub save: InqField,
    /// Inner queue (`sig_qs.mq_len`).
    pub mq_len: isize,
    /// Middle queue (`sig_qs.cont`).
    pub cont: Option<NonNull<ErtsMessageRef>>,
    /// Middle queue (`sig_qs.cont_last`).
    pub cont_last: InqField,
    /// `sig_qs.nmsigs.next`.
    pub nmsigs_next: InqField,
    /// `sig_qs.nmsigs.last`.
    pub nmsigs_last: InqField,
    /// `sig_qs.mlenoffs`.
    pub mlenoffs: isize,
    /// `sig_qs.recv_mrk_blk`.
    pub recv_mrk_blk: *mut ErtsRecvMarkerBlock,
    /// `sig_qs.flags`.
    pub flags: u32,
    /// Beyond erts, in the padding of `sig_qs`: the messages at the end of the inner queue
    /// that a sender put there and no receive or fetch has reached. In erts they would still be
    /// in the outer queue (arinsal_vm `erl_proc_sig_queue/direct.rs`). Written with MAIN held,
    /// except that anyone may set 0: a smaller count still names the last messages.
    pub unfetched: AtomicU32,
}

impl Default for ErtsSignalPrivQueues {
    fn default() -> Self {
        Self {
            first: None,
            last: InqField::NULL,
            save: InqField::NULL,
            mq_len: 0,
            cont: None,
            cont_last: InqField::NULL,
            nmsigs_next: InqField::NULL,
            nmsigs_last: InqField::NULL,
            mlenoffs: 0,
            recv_mrk_blk: std::ptr::null_mut(),
            flags: 0,
            unfetched: AtomicU32::new(0),
        }
    }
}

impl ErtsSignalPrivQueues {
    /// `FS_OFF_HEAP_MSGQ`: the requested queue mode is off-heap.
    pub const FS_OFF_HEAP_MSGQ: u32 = 1 << 0;
    /// `FS_ON_HEAP_MSGQ`: the requested queue mode is on-heap.
    pub const FS_ON_HEAP_MSGQ: u32 = 1 << 1;
    /// `FS_OFF_HEAP_MSGQ_CHNG`: a thread-progress operation or its signal is pending.
    pub const FS_OFF_HEAP_MSGQ_CHNG: u32 = 1 << 2;

    /// Count private signals, returning a negative count if a supplied limit is exceeded.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2031 (erts_proc_sig_privqs_len), OTP-29.1.1.
    pub fn erts_proc_sig_privqs_len(&self, max_sigs: isize, max_nmsigs: isize) -> isize {
        let max_sigs = if max_sigs < 0 { isize::MAX } else { max_sigs };
        let max_nmsigs = if max_nmsigs < 0 {
            isize::MAX
        } else {
            max_nmsigs
        };
        let mut len = self.mq_len;
        if len > max_sigs {
            return -len;
        }
        len += self.mlenoffs;
        let mut nmsigs = 0;
        let mut next = self.nmsigs_next;
        while !next.is_null() {
            let sig = ErtsMessageRef::load_next(next).expect("nmsigs.next names a signal");
            len += ErtsMessageRef::mlenoffs(sig) + 1;
            nmsigs += 1;
            if len > max_sigs || nmsigs > max_nmsigs {
                return -len;
            }
            next = ErtsMessageRef::specific(sig);
        }
        len
    }
}

/// The tag word of a signal node (`ErtsSignalCommon.tag`) and its parts.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.h (`ERTS_SIG_Q_OP_*`, `ERTS_SIG_Q_TYPE_*`,
/// `ERTS_PROC_SIG_MAKE_TAG`, `ERTS_PROC_SIG_OP`, `ERTS_PROC_SIG_TYPE`, `ERTS_PROC_SIG_XTRA`),
/// OTP-29.1.1. A signal's tag is a header word (`_TAG_HEADER_EXTERNAL_PID` with the op, type and
/// extra bits in its arity). An external message may carry `THE_NON_VALUE`, which is
/// a header word but has a different subtag.
pub mod sigtag;

/// The layout of a message node (`ErtsMessageRef`, 40 bytes) or, when `words` is not 0, of a
/// message with its inline fragment of `words` (`ErtsMessage`, `erts_alloc_message(sz, &hp)`).
// Port of erts/emulator/beam/erl_message.h (erts_alloc_message), OTP-29.1.1.
fn message_node_layout(words: usize) -> Layout {
    let bytes = if words == 0 {
        ErtsMessageRef::HFRAG_OFFSET
    } else {
        ErtsMessageRef::HFRAG_OFFSET
            + std::mem::size_of::<HeapFragment>()
            + words * std::mem::size_of::<u64>()
    };
    Layout::from_size_align(bytes, std::mem::align_of::<u64>()).expect("message size fits")
}

/// The layout of a signal node of `T` with an inline fragment of `words`: the message layout
/// with the value after it (erl_proc_sig_queue.c send_gen_exit_signal keeps the signal data
/// after the fragment's heap words).
fn signal_node_layout<T>(words: usize) -> Layout {
    const {
        assert!(std::mem::align_of::<T>() <= std::mem::align_of::<u64>());
    }
    let value = std::mem::size_of::<T>().next_multiple_of(std::mem::size_of::<u64>());
    Layout::from_size_align(
        message_node_layout(words).size() + value,
        std::mem::align_of::<u64>(),
    )
    .expect("signal size fits")
}

/// Size of the header of a host-overlaid node, which its host structure has to leave free in
/// transit.
pub const NODE_HEADER_BYTES: usize = crate::raw::NODE_HEADER_BYTES;

/// The words of a fragment start right after its header.
fn fragment_words_ptr(header: NonNull<HeapFragment>) -> *mut u64 {
    header
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(std::mem::size_of::<HeapFragment>())
        .cast()
}

/// A signal node owned outside any queue: the sender before it enqueues, or the receiver after
/// it took the node out of a queue.
pub struct OwnedSignal<T: SignalHost> {
    /// A host-overlaid node is replaced by an allocated one when a reader needs the value in
    /// place.
    node: NonNull<SignalNode<T>>,
    _value: PhantomData<T>,
}

impl<T: SignalHost> OwnedSignal<T> {
    /// Bytes of a message node without an inline fragment (`sizeof(ErtsMessageRef)`).
    pub const MESSAGE_REF_BYTES: usize = ErtsMessageRef::HFRAG_OFFSET;

    /// `sizeof(ErtsMessage)`: the prefix and an `ErlHeapFragment` with its one-word `mem`,
    /// which erts_process_memory counts for every queued message.
    pub const ERTS_MESSAGE_BYTES: usize = ErtsMessageRef::HFRAG_OFFSET
        + std::mem::size_of::<HeapFragment>()
        + std::mem::size_of::<u64>();

    /// A node for `value` without a heap fragment (`erts_alloc_message(0, NULL)`), with the tag
    /// word `tag` ([`sigtag`]).
    pub fn new(tag: usize, value: T) -> Self {
        Self::with_heap_fragment(tag, value, 0)
    }

    /// A signal node for `value` with an inline heap fragment of `words`
    /// (`erts_alloc_message(sz, &hp)` of a signal), empty until [`OwnedSignal::heap_fragment`]
    /// allocates in it. The tag gets the inline-fragment bit when `words` is not 0. A message
    /// has no value: [`OwnedSignal::new_message`].
    pub fn with_heap_fragment(tag: usize, value: T, words: usize) -> Self {
        assert!(sigtag::has_value(tag), "a value-carrying signal tag");
        let tag = if words == 0 {
            tag
        } else {
            sigtag::with_hfrag(tag)
        };
        let node = Self::alloc_node(signal_node_layout::<T>(words), false);
        crate::raw::node_write_prefix(node, tag, words);
        crate::raw::node_write_value(node, value);
        Self {
            node,
            _value: PhantomData,
        }
    }

    /// One block for a node: a `MSG_REF` block from the message reference pool for a message
    /// without a fragment (`message_ref_alloc`), else an `ERTS_ALC_T_MSG` block. Exhaustion
    /// ends the node as `erts_alloc` does (`erts_alloc_n_enomem` of the block's type).
    // Port of erts/emulator/beam/erl_alloc.h (erts_alloc), OTP-29.1.1.
    #[inline(always)]
    fn alloc_node(layout: Layout, message_ref: bool) -> NonNull<SignalNode<T>> {
        let size = layout.size();
        let block = if message_ref && T::MESSAGE_REF {
            arinsal_alloc::typed::msg_ref_alloc(size).as_non_null()
        } else {
            arinsal_alloc::typed::msg_alloc(size)
        };
        block.cast::<SignalNode<T>>()
    }

    /// A message node (`erts_alloc_message(sz, &hp)`) with `data`, `m[0]` and `m[1]` in its
    /// words 1-3 and no value: an `ErtsMessageRef` when `frag_words` is 0, else an
    /// `ErtsMessage` with its inline fragment. `words.data` is `ERTS_MSG_COMBINED_HFRAG`
    /// exactly when `frag_words` is not 0.
    // Port of erts/emulator/beam/erl_message.h (erts_alloc_message), OTP-29.1.1.
    #[inline]
    pub fn new_message(words: MessageWords, frag_words: usize) -> Self {
        let tag = usize::try_from(words.term.word()).unwrap();
        debug_assert!(!sigtag::is_signal(tag));
        debug_assert_eq!(words.combined(), frag_words != 0);
        let node = Self::alloc_node(message_node_layout(frag_words), frag_words == 0);
        crate::raw::node_write_prefix(node, tag, frag_words);
        crate::raw::node_write_message_words(node, words);
        Self {
            node,
            _value: PhantomData,
        }
    }

    /// `send_gen_exit_signal`'s `erts_alloc_message(hsz, &hp)`: a GEN_EXIT signal node of
    /// `tag` with an inline fragment of `words`, which holds the copied terms and, after
    /// them, `ErtsExitSignalData` ([`FragmentMut::set_exit_signal_data`]); no value.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal), OTP-29.1.1.
    pub fn new_gen_exit(tag: usize, words: usize) -> Self {
        assert!(sigtag::is_gen_exit(tag) && words != 0);
        let node = Self::alloc_node(message_node_layout(words), false);
        crate::raw::node_write_prefix(node, tag, words);
        Self {
            node,
            _value: PhantomData,
        }
    }

    /// The inline fragment of a GEN_EXIT signal node a queue holds (`&sig->hfrag`), where
    /// `get_exit_signal_data` finds its data.
    ///
    /// Contract: `node` is a live GEN_EXIT node, not otherwise used while the fragment is.
    pub fn gen_exit_fragment_of<'a>(node: NonNull<SignalNode<T>>) -> FragmentMut<'a> {
        assert!(sigtag::is_gen_exit(Self::tag_word(node)));
        FragmentMut {
            header: NonNull::new(
                node.as_ptr()
                    .cast::<u8>()
                    .wrapping_add(ErtsMessageRef::HFRAG_OFFSET)
                    .cast(),
            )
            .expect("inline fragment"),
            _node: PhantomData,
        }
    }

    /// `erts_queue_dist_message` of an unfragmented message from `node`: an `ErtsMessage`
    /// whose inline fragment holds a copy of `token` as its used words and the
    /// `ErtsDistExternal` copy `edep` after them (`erts_get_dist_ext(&mp->hfrag)`), with
    /// `data.heap_frag = &mp->hfrag` and `ERL_MESSAGE_TERM = THE_NON_VALUE`.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn new_dist_message(
        node: Term,
        token: Term,
        edep: crate::dist_ext::DistExtCopy<'_>,
    ) -> Self {
        let token_sz = crate::size_object(token);
        let dist_ext_sz = edep.words().expect("descriptor size");
        let alloc = token_sz + dist_ext_sz;
        let block = Self::alloc_node(message_node_layout(alloc), false);
        crate::raw::node_write_prefix(block, usize::try_from(Term::NIL.word()).unwrap(), alloc);
        crate::raw::node_set_from(block, node);
        let header = NonNull::new(Self::dist_altact_header(block)).expect("inline fragment");
        let mut fragment = FragmentMut {
            header,
            _node: PhantomData,
        };
        let token = crate::copy_struct(token, &mut fragment, token_sz);
        crate::raw::message_fragment_set_used_size(header.as_ptr(), token_sz);
        crate::raw::dist_ext::place_dist_ext(header, edep);
        crate::raw::node_write_message_words(
            block,
            MessageWords {
                data: Some(MessageData::own_hfrag(header)),
                term: Term::NON_VALUE,
                token,
            },
        );
        Self {
            node: block,
            _value: PhantomData,
        }
    }

    /// Whether `node` is a message (`ERTS_SIG_IS_MSG`): its word 2 is a term, not a signal tag.
    #[inline(always)]
    pub fn is_message_of(node: NonNull<SignalNode<T>>) -> bool {
        !sigtag::is_signal(Self::tag_word(node))
    }

    /// [`OwnedSignal::is_message_of`] of this node.
    #[inline(always)]
    pub fn is_message(&self) -> bool {
        Self::is_message_of(self.node)
    }

    /// Whether `node` is followed by an inline heap fragment: `data ==
    /// ERTS_MSG_COMBINED_HFRAG` of a message, the tag's fragment bit of a signal.
    #[inline(always)]
    pub(crate) fn has_hfrag_of(node: NonNull<SignalNode<T>>) -> bool {
        let tag = Self::tag_word(node);
        if sigtag::is_signal(tag) {
            !sigtag::is_host(tag) && sigtag::has_hfrag(tag)
        } else {
            crate::raw::node_message_words(node).has_inline_hfrag_at(erts_msg_hfrag(node))
        }
    }

    /// `data`, `m[0]` and `m[1]` of a message node.
    ///
    /// Contract: the node is a message ([`OwnedSignal::is_message`]).
    #[inline(always)]
    pub fn message_words(&self) -> &MessageWords {
        debug_assert!(self.is_message());
        crate::raw::node_message_words(self.node)
    }

    /// [`OwnedSignal::message_words`], mutably.
    #[inline(always)]
    pub fn message_words_mut(&mut self) -> &mut MessageWords {
        debug_assert!(self.is_message());
        crate::raw::node_message_words_mut(self.node)
    }

    /// [`OwnedSignal::message_words`] of a message node a queue holds.
    ///
    /// Contract: `node` is a live message node, not written while the reference is in use.
    #[inline(always)]
    pub fn message_words_of<'a>(node: NonNull<SignalNode<T>>) -> &'a MessageWords {
        debug_assert!(Self::is_message_of(node));
        crate::raw::node_message_words(node)
    }

    /// [`OwnedSignal::message_words_of`], mutably.
    ///
    /// Contract: as [`OwnedSignal::message_words_of`], and not otherwise used while the
    /// reference is in use.
    #[inline(always)]
    pub fn message_words_mut_of<'a>(node: NonNull<SignalNode<T>>) -> &'a mut MessageWords {
        debug_assert!(Self::is_message_of(node));
        crate::raw::node_message_words_mut(node)
    }

    /// `data`, `m[0]` and `m[1]` of a node a queue holds when it is a message
    /// (`ERTS_SIG_IS_MSG`); `None` for a signal or a receive marker.
    ///
    /// Contract: as [`OwnedSignal::message_words_of`].
    #[inline(always)]
    pub fn message_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a MessageWords> {
        Self::is_message_of(node).then(|| crate::raw::node_message_words(node))
    }

    /// [`OwnedSignal::message_of`], mutably.
    ///
    /// Contract: as [`OwnedSignal::message_words_mut_of`].
    #[inline(always)]
    pub fn message_mut_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a mut MessageWords> {
        Self::is_message_of(node).then(|| crate::raw::node_message_words_mut(node))
    }

    /// `hfrag.alloc_size` of the node's inline heap fragment, 0 when it has none.
    ///
    /// Contract: `node` is a live node of this type, not written while the call runs.
    pub fn hfrag_alloc_size_of(node: NonNull<SignalNode<T>>) -> usize {
        if Self::has_hfrag_of(node) {
            crate::raw::message_fragment_alloc_size(erts_msg_hfrag(node).as_ptr())
        } else {
            0
        }
    }

    /// The sum of `ERTS_HEAP_FRAG_SIZE(hf->alloc_size)` over the fragments chained after the
    /// node's inline fragment (`hfrag.next`), 0 when it has none.
    ///
    /// Contract: as [`OwnedSignal::hfrag_alloc_size_of`].
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_signal_size: the
    // `hfrag.next` loop), OTP-29.1.1.
    pub fn hfrag_next_bytes_of(node: NonNull<SignalNode<T>>) -> usize {
        if !Self::has_hfrag_of(node) {
            return 0;
        }
        let mut header = crate::raw::message_fragment_next(erts_msg_hfrag(node).as_ptr());
        let mut bytes = 0;
        while !header.is_null() {
            bytes += erts_heap_frag_size(crate::raw::message_fragment_alloc_size(header));
            header = crate::raw::message_fragment_next(header);
        }
        bytes
    }

    /// [`MessageData::heap_frag_alloc_bytes`] of the `data` word of a node that keeps message
    /// words: a message or an alternative-action signal.
    ///
    /// Contract: as [`OwnedSignal::hfrag_alloc_size_of`].
    pub fn data_heap_frag_bytes_of(node: NonNull<SignalNode<T>>) -> usize {
        crate::raw::node_message_words(node)
            .data
            .as_ref()
            .map_or(0, MessageData::heap_frag_alloc_bytes)
    }

    /// The bytes of a value-carrying signal node: the node prefix, its inline fragment and
    /// the value, which hold what erts keeps in the signal's own structure.
    ///
    /// Contract: as [`OwnedSignal::hfrag_alloc_size_of`]; the node carries a value.
    pub fn signal_node_bytes_of(node: NonNull<SignalNode<T>>) -> usize {
        debug_assert!(sigtag::has_value(Self::tag_word(node)));
        signal_node_layout::<T>(Self::hfrag_alloc_size_of(node)).size()
    }

    /// Used words of an internal message's attached heap-fragment chain.
    ///
    /// Contract: as [`OwnedSignal::message_words_of`].
    // Port of erts/emulator/beam/erl_message.h (erts_msg_attached_data_size), OTP-29.1.1.
    pub fn attached_heap_frag_size_of(node: NonNull<SignalNode<T>>) -> usize {
        let message = Self::message_words_of(node);
        if message.combined() {
            used_frag_size(erts_msg_hfrag(node).as_ptr())
        } else {
            message.heap_frag_size()
        }
    }

    /// [`OwnedSignal::message_mut_of`] with the node's `ERL_MESSAGE_FROM` root (erl_gc.c
    /// setup_rootset).
    ///
    /// Contract: as [`OwnedSignal::message_words_mut_of`].
    #[inline(always)]
    pub fn from_message_mut_of<'a>(
        node: NonNull<SignalNode<T>>,
    ) -> Option<(&'a mut Term, &'a mut MessageWords)> {
        Self::is_message_of(node).then(|| {
            (
                crate::raw::node_from_mut(node),
                crate::raw::node_message_words_mut(node),
            )
        })
    }

    /// Convert a prepared signal node into a message in place: write `data`, `m[0]` and
    /// `m[1]` over its `specific`, tag and `mlenoffs` words. The queue has read `specific`
    /// already. `words.data` is `ERTS_MSG_COMBINED_HFRAG` exactly when the signal has an
    /// inline fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_prepared_sig_to_msg_attached),
    // OTP-29.1.1.
    #[inline]
    pub fn convert_to_message_of(node: NonNull<SignalNode<T>>, words: MessageWords) {
        let tag = Self::tag_word(node);
        debug_assert!(sigtag::is_signal(tag) && !sigtag::is_host(tag));
        debug_assert!(!sigtag::is_signal(
            usize::try_from(words.term.word()).unwrap()
        ));
        // erts frees a message by `data`: `ERTS_MSG_COMBINED_HFRAG` is an `ERTS_ALC_T_MSG`
        // block, anything else a `MSG_REF` (erl_message.h erts_free_message). A converted
        // signal is either a combined block or a local ALTACT signal allocated as a message.
        // erts checks this with ASSERT, in debug builds only.
        debug_assert!(
            if sigtag::has_hfrag(tag) {
                words.has_inline_hfrag_at(erts_msg_hfrag(node))
            } else {
                !words.combined() && sigtag::is_local_altact(tag)
            },
            "a signal converts into a message of its own allocation kind"
        );
        if sigtag::has_value(tag) {
            // The signal data dies with the signal; the message has none.
            crate::raw::node_drop_value(node);
        }
        crate::raw::node_write_message_words(node, words);
    }

    /// [`OwnedSignal::convert_to_message_of`] of this node.
    #[inline]
    pub fn convert_to_message(&mut self, words: MessageWords) {
        self.realise();
        Self::convert_to_message_of(self.node, words);
    }

    /// Make a message node the local alternative-action signal of `tag` whose info tuple
    /// `info` (`ERL_MESSAGE_FROM`) holds the sender, the message, the alias, the token and,
    /// for `ERTS_SIG_Q_TYPE_HEAP_FRAG`, the address of its heap fragment. The message's
    /// `data`, `m[0]` and `m[1]` are overwritten: the info tuple has taken them over.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg),
    // OTP-29.1.1.
    pub fn convert_to_altact(&mut self, tag: usize, info: Term) {
        debug_assert!(self.is_message() && sigtag::is_local_altact(tag));
        let node = self.node;
        let hfrag = Self::has_hfrag_of(node);
        debug_assert_eq!(hfrag, sigtag::ty(tag) == sigtag::TYPE_OFF_HEAP);
        debug_assert_eq!(
            crate::raw::node_message_words(node).has_heap_frag(),
            sigtag::ty(tag) == sigtag::TYPE_HEAP_FRAG
        );
        crate::raw::node_set_specific(node, std::ptr::null_mut());
        crate::raw::node_set_tag(node.cast(), tag);
        crate::raw::node_set_mlenoffs(node, 0);
        crate::raw::node_set_from(node, info);
    }

    /// A node that is the header of another structure, queued as the signal itself, with the
    /// tag `tag` (which gets the host bit). [`SignalHost::take_host`]
    /// makes the signal value from the structure when the node is taken out of its queue, and
    /// gives up the structure to the value; until then no value exists.
    ///
    /// Contract: `header` points to [`NODE_HEADER_BYTES`] bytes, word aligned, that nothing else
    /// uses until the node is taken out; `take_host` is valid once, for that node.
    pub fn host_node(header: NonNull<u8>, tag: usize) -> Self {
        debug_assert!(sigtag::is_signal(tag));
        crate::raw::node_header_write::<T>(header, sigtag::with_host(tag, true));
        Self {
            node: header.cast(),
            _value: PhantomData,
        }
    }

    fn tag_word(node: NonNull<SignalNode<T>>) -> usize {
        crate::raw::node_tag(node.cast())
    }

    /// The tag word of the node (`ErtsSignalCommon.tag`).
    pub fn tag(&self) -> usize {
        Self::tag_word(self.node)
    }

    /// [`OwnedSignal::tag`] of a node a queue holds.
    ///
    /// Contract: `node` is a live node of this type.
    pub fn tag_of(node: NonNull<SignalNode<T>>) -> usize {
        Self::tag_word(node)
    }

    /// Read the node's header, including when it is the start of a host structure.
    pub fn raw_header(&self) -> NonNull<u8> {
        self.node.cast()
    }

    /// Terminate a detached node's link before reusing it as a one-node message.
    #[inline]
    pub fn clear_next(&mut self) {
        ErtsMessageRef::store_next(ErtsMessageRef::next_field(self.node.cast()), None);
    }

    /// Set the tag word of a node not yet queued, keeping its inline-fragment bit: the kind of
    /// a message is known only after its node is allocated (`erts_send_message` makes it an
    /// `ERTS_SIG_Q_OP_ALTACT_MSG` signal once the alias and priority are known).
    pub fn set_tag(&mut self, tag: usize) {
        Self::set_tag_of(self.node, tag);
    }

    /// Set the tag without changing the inline-fragment bit.
    ///
    /// Contract: the caller owns the live value-carrying node, which may still be linked.
    pub fn set_tag_of(node: NonNull<SignalNode<T>>, tag: usize) {
        let previous = Self::tag_word(node);
        debug_assert!(!sigtag::is_host(previous), "a host node keeps its tag");
        debug_assert!(sigtag::is_signal(previous) && sigtag::is_signal(tag));
        let tag = if sigtag::has_hfrag(previous) {
            sigtag::with_hfrag(tag)
        } else {
            tag
        };
        crate::raw::node_set_tag(node.cast(), tag);
    }

    /// `specific.next` of a node a queue holds (`ErtsSignalCommon.specific.next`).
    ///
    /// Contract: `node` is a live node of this type.
    #[inline(always)]
    pub fn specific_of(node: NonNull<SignalNode<T>>) -> *mut Option<NonNull<SignalNode<T>>> {
        crate::raw::node_specific(node)
    }

    /// Set `specific.next` of a node the caller's queue holds.
    ///
    /// Contract: `node` is a live node of this type that the caller's queue owns.
    #[inline(always)]
    pub fn set_specific_of(
        node: NonNull<SignalNode<T>>,
        specific: *mut Option<NonNull<SignalNode<T>>>,
    ) {
        crate::raw::node_set_specific(node, specific);
    }

    /// `mlenoffs` of a node a queue holds (`ErtsNonMsgSignal.mlenoffs`).
    ///
    /// Contract: as [`OwnedSignal::specific_of`].
    #[inline(always)]
    pub fn mlenoffs_of(node: NonNull<SignalNode<T>>) -> isize {
        crate::raw::node_mlenoffs(node)
    }

    /// Set `mlenoffs` of a node the caller's queue holds.
    ///
    /// Contract: as [`OwnedSignal::set_specific_of`].
    #[inline(always)]
    pub fn set_mlenoffs_of(node: NonNull<SignalNode<T>>, mlenoffs: isize) {
        crate::raw::node_set_mlenoffs(node, mlenoffs);
    }

    /// `ERL_MESSAGE_FROM` of the node (`m[2]`, word 4 of `ErtsMessageRef`).
    pub fn from(&mut self) -> Term {
        self.realise();
        crate::raw::node_from(self.node)
    }

    /// Set `ERL_MESSAGE_FROM` of the node.
    pub fn set_from(&mut self, from: Term) {
        self.realise();
        crate::raw::node_set_from(self.node, from);
    }

    /// [`OwnedSignal::from`] of a node a queue holds.
    ///
    /// Contract: `node` is a live, non-host node of this type.
    pub fn from_of(node: NonNull<SignalNode<T>>) -> Term {
        debug_assert!(!sigtag::is_host(Self::tag_word(node)));
        crate::raw::node_from(node)
    }

    /// [`OwnedSignal::from_of`], as a slot the caller writes (`ERL_MESSAGE_FROM(sig) = from`
    /// of a signal the queue holds, or its update by a collection).
    ///
    /// Contract: `node` is a live, non-host node of this type, not otherwise used while the
    /// reference is in use.
    pub fn from_mut_of<'a>(node: NonNull<SignalNode<T>>) -> &'a mut Term {
        debug_assert!(!sigtag::is_host(Self::tag_word(node)));
        crate::raw::node_from_mut(node)
    }

    /// The heap fragment of a local `ERTS_SIG_Q_TYPE_HEAP_FRAG` alternative-action signal,
    /// named by the last two elements of its info tuple (`ERL_MESSAGE_FROM`), which lives in
    /// that fragment; the signal is converted into a message that takes it as `data.heap_frag`.
    ///
    /// Contract: `node` is a live signal node owned by the caller or its queue, converted
    /// after this call.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (get_altact_msg_data), OTP-29.1.1.
    pub fn take_altact_heap_frag_of(node: NonNull<SignalNode<T>>) -> NodeFragment {
        let tag = Self::tag_word(node);
        assert!(
            sigtag::is_local_altact(tag) && sigtag::ty(tag) == sigtag::TYPE_HEAP_FRAG,
            "a heap-fragment alternative-action signal"
        );
        raw::altact_heap_frag(crate::raw::node_from(node))
    }

    /// The `ERTS_SIG_Q_TYPE_DIST_FRAG` alternative-action signal of `tag` from `node`
    /// (`ERL_MESSAGE_FROM`, the node name) of a fragmented message: `words` (sender, alias,
    /// token, whose terms live in the control of `hfrag`) in its fragment, and
    /// `mp->hfrag.next = hfrag`, the buffer with the `ErtsDistExternal`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_altact_msg,
    // fragmented), OTP-29.1.1.
    pub fn new_dist_altact_frag(
        tag: usize,
        node: Term,
        words: &[Term],
        hfrag: crate::dist_ext::DistExtFragment,
    ) -> Self {
        debug_assert!(sigtag::is_dist_altact(tag) && sigtag::ty(tag) == sigtag::TYPE_DIST_FRAG);
        // erts_alloc_message(extra_hsz) without words is a message reference, which has no
        // `hfrag` to hold `hfrag.next`; this node keeps the fragment header for it.
        let alloc = words.len().max(1);
        let block = Self::alloc_node(message_node_layout(alloc), false);
        crate::raw::node_write_prefix(block, tag, alloc);
        crate::raw::node_set_from(block, node);
        Self::write_dist_altact_words(block, words);
        let header = Self::dist_altact_header(block);
        crate::raw::message_fragment_set_used_size(header, words.len());
        let next = hfrag
            .into_message_data()
            .header()
            .expect("the dist ext buffer");
        crate::raw::message_fragment_set_next(header, next.as_ptr());
        Self {
            node: block,
            _value: PhantomData,
        }
    }

    /// The `ERTS_SIG_Q_TYPE_DIST` alternative-action signal of `tag` from `node` of an
    /// unfragmented message: one combined block whose fragment holds the `from`, `alias` and
    /// `token` words present in `tag` at `mem[0..extra_hsz]`, the copies of those terms after
    /// them as its used words, and the `ErtsDistExternal` copy `edep` at
    /// `erts_get_dist_ext(&mp->hfrag)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_altact_msg,
    // un-fragmented), OTP-29.1.1.
    pub fn new_dist_altact(
        tag: usize,
        node: Term,
        terms: &[Term],
        edep: crate::dist_ext::DistExtCopy<'_>,
    ) -> Self {
        debug_assert!(sigtag::is_dist_altact(tag) && sigtag::ty(tag) == sigtag::TYPE_DIST);
        let extra_hsz = terms.len();
        let sizes: Vec<usize> = terms.iter().map(|&term| crate::size_object(term)).collect();
        let usz = extra_hsz + sizes.iter().sum::<usize>();
        let alloc = usz + edep.words().expect("descriptor size");
        let block = Self::alloc_node(message_node_layout(alloc), false);
        crate::raw::node_write_prefix(block, tag, alloc);
        crate::raw::node_set_from(block, node);
        let header = NonNull::new(Self::dist_altact_header(block)).expect("inline fragment");
        crate::raw::message_fragment_set_used_size(header.as_ptr(), extra_hsz);
        let mut fragment = FragmentMut {
            header,
            _node: PhantomData,
        };
        let mut words = [Term::NIL; 3];
        for (ix, (&term, &size)) in terms.iter().zip(&sizes).enumerate() {
            words[ix] = crate::copy_struct(term, &mut fragment, size);
        }
        debug_assert_eq!(crate::raw::message_fragment_used_size(header.as_ptr()), usz);
        crate::raw::message_fragment_set_used_size(header.as_ptr(), usz);
        Self::write_dist_altact_words(block, &words[..extra_hsz]);
        crate::raw::dist_ext::place_dist_ext(header, edep);
        Self {
            node: block,
            _value: PhantomData,
        }
    }

    /// `ERTS_SIG_Q_TYPE_DIST_FRAG` in handle_altact_msg: `mp->data.heap_frag =
    /// sig->hfrag.next; sig->hfrag.next = NULL`, the buffer with the `ErtsDistExternal` the
    /// message takes over.
    ///
    /// Contract: `node` is a live fragmented distributed alternative-action signal node owned
    /// by the caller or its queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_altact_msg), OTP-29.1.1.
    pub fn take_dist_altact_frag_of(node: NonNull<SignalNode<T>>) -> MessageData {
        let tag = Self::tag_word(node);
        assert!(
            sigtag::is_dist_altact(tag) && sigtag::ty(tag) == sigtag::TYPE_DIST_FRAG,
            "a fragmented distributed alternative-action signal"
        );
        let header = Self::dist_altact_header(node);
        let next =
            NonNull::new(crate::raw::message_fragment_next(header)).expect("the dist ext buffer");
        crate::raw::message_fragment_set_next(header, std::ptr::null_mut());
        MessageData::heap_frag(NodeFragment {
            memory: next.cast(),
            header: next,
        })
    }

    /// `ERTS_SIG_Q_TYPE_DIST` in handle_altact_msg: everything is in the node already; the
    /// signal becomes the external message in place (`data.attached = &sig->hfrag`,
    /// `ERL_MESSAGE_TERM = THE_NON_VALUE`, `ERL_MESSAGE_TOKEN = token`).
    ///
    /// Contract: as [`OwnedSignal::convert_to_message_of`], and `node` is an unfragmented
    /// distributed alternative-action signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_prepared_sig_to_external_msg),
    // OTP-29.1.1.
    pub fn dist_altact_external_words_of(
        node: NonNull<SignalNode<T>>,
        token: Term,
    ) -> MessageWords {
        let tag = Self::tag_word(node);
        assert!(
            sigtag::is_dist_altact(tag) && sigtag::ty(tag) == sigtag::TYPE_DIST,
            "an unfragmented distributed alternative-action signal"
        );
        let header = NonNull::new(Self::dist_altact_header(node)).expect("inline fragment");
        MessageWords {
            data: Some(MessageData::own_hfrag(header)),
            term: Term::NON_VALUE,
            token,
        }
    }

    /// `erts_proc_sig_decode_dist` of the message node `msgp`: `msg` is its decoded payload,
    /// built in the message buffer `hfrag`. `erts_free_dist_ext_copy`, `ERL_MESSAGE_TERM(msgp)
    /// = msg`, `data.heap_frag == &msgp->hfrag` becoming `ERTS_MSG_COMBINED_HFRAG`, and `hfrag`
    /// chained into the data.
    ///
    /// Contract: `msgp` is a live undecoded distribution message node, not otherwise used
    /// during the call.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
    pub fn set_decoded_dist_of(msgp: NonNull<SignalNode<T>>, msg: Term, hfrag: NodeFragment) {
        let own = erts_msg_hfrag(msgp);
        let m = crate::raw::node_message_words_mut(msgp);
        assert!(m.is_external() && !msg.is_non_value());
        let header = m
            .data
            .as_ref()
            .and_then(MessageData::header)
            .expect("external data is a heap fragment");
        crate::raw::dist_ext::free_dist_ext_copy(header);
        m.term = msg;
        if header == own {
            m.data = Some(MessageData::combined());
            FragmentMut {
                header,
                _node: PhantomData,
            }
            .attach_message_buffer(hfrag);
        } else {
            let heap = m
                .take_heap_frag()
                .expect("external data is a heap fragment");
            let mut heap_frags = hfrag;
            heap_frags.append(heap);
            m.data = Some(MessageData::heap_frag(heap_frags));
        }
    }

    fn dist_altact_header(node: NonNull<SignalNode<T>>) -> *mut HeapFragment {
        node.as_ptr()
            .cast::<u8>()
            .wrapping_add(ErtsMessageRef::HFRAG_OFFSET)
            .cast::<HeapFragment>()
    }

    /// `hfrag.mem` of a distributed alternative-action signal: the sender (with
    /// `ERTS_SIG_ALTACT_SIG_X_PRIO`), the alias and the token words, in that order.
    fn dist_altact_mem(node: NonNull<SignalNode<T>>) -> usize {
        debug_assert!(sigtag::is_dist_altact(Self::tag_word(node)));
        crate::raw::message_fragment_mem(Self::dist_altact_header(node)) as usize
    }

    /// [`OwnedSignal::from_of`] with the value of the node, mutably: the `m[2]` root and the
    /// value of a message a queue holds (erl_gc.c setup_rootset).
    ///
    /// Contract: `node` is a live node of this type, not otherwise used while the references
    /// are in use.
    pub fn from_value_mut_of<'a>(
        node: NonNull<SignalNode<T>>,
    ) -> Option<(&'a mut Term, &'a mut T)> {
        sigtag::has_value(Self::tag_word(node)).then(|| {
            (
                crate::raw::node_from_mut(node),
                crate::raw::node_value_mut(node),
            )
        })
    }

    /// Whether the node is still the header of its structure, with no value yet: always a
    /// non-message signal.
    pub fn is_host(&self) -> bool {
        sigtag::is_host(self.tag())
    }

    /// The value of a signal node a queue holds; `None` for a message, a local
    /// alternative-action signal and a host-overlaid node, which have none.
    ///
    /// Contract: `node` is a live node of this type, not written while the reference is in use.
    pub fn value_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a T> {
        sigtag::has_value(Self::tag_word(node)).then(|| crate::raw::node_value(node))
    }

    /// [`OwnedSignal::value_of`], mutably.
    ///
    /// Contract: `node` is a live node of this type, not otherwise used while the reference is
    /// in use.
    pub fn value_mut_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a mut T> {
        sigtag::has_value(Self::tag_word(node)).then(|| crate::raw::node_value_mut(node))
    }

    /// `data.heap_frag` (`ErtsMessage.data` in erl_message.h); `None` when combined.
    pub fn header(&self) -> Option<NonNull<HeapFragment>> {
        if !Self::has_hfrag_of(self.node) {
            return None;
        }
        // `ErtsMessage.hfrag`, inside the handle's allocation.
        NonNull::new(
            self.node
                .as_ptr()
                .cast::<u8>()
                .wrapping_add(ErtsMessageRef::HFRAG_OFFSET)
                .cast(),
        )
    }

    /// The inline heap fragment, to allocate the message data in.
    pub fn heap_fragment(&mut self) -> Option<FragmentMut<'_>> {
        self.header().map(|header| FragmentMut {
            header,
            _node: PhantomData,
        })
    }

    /// Visit the used words of the inline fragment and the rest of its chain.
    pub fn for_each_inline_fragment(&self, visit: impl FnMut(&[u64]) -> bool) -> bool {
        self.header()
            .is_some_and(|header| visit_fragment_words(header.as_ptr(), visit))
    }

    /// Free the node, giving back the signal (`erts_free_message`). An inline fragment is
    /// released with it.
    pub fn into_value(self) -> T {
        let (value, fragment) = self.split_fragment();
        drop(fragment);
        value
    }

    /// Free a node whose value or words were moved out, keeping a used inline fragment as a
    /// fragment of its own; an empty one is freed with the node (`erts_shrink_message(...,
    /// 0, ...)`).
    fn release_node(self) -> Option<NodeFragment> {
        let header = self.header();
        let node = self.into_raw();
        match header {
            Some(header) => {
                if crate::raw::message_fragment_used_size(header.as_ptr()) == 0
                    && crate::raw::message_fragment_next(header.as_ptr()).is_null()
                {
                    crate::raw::free_message_fragment(header, node.cast());
                    None
                } else {
                    Some(NodeFragment {
                        memory: node.cast(),
                        header,
                    })
                }
            }
            None => {
                Self::free_node(node);
                None
            }
        }
    }

    /// Free a node without an inline fragment: a message (or a local alternative-action signal,
    /// which erts allocates as a message) goes back to the message reference pool
    /// (`erts_free_message_ref`), a value-carrying signal to `ERTS_ALC_T_MSG`.
    #[inline]
    fn free_node(node: NonNull<SignalNode<T>>) {
        let message_ref = !sigtag::has_value(Self::tag_word(node));
        crate::raw::free_ref_node(node.cast(), message_ref && T::MESSAGE_REF);
    }

    /// `erts_free_message` of a node whose value owns nothing any more (its data was adopted
    /// by the receiver, `erts_save_message_in_proc`): the node is freed and its value is not
    /// dropped. A value that still owned something would leak it.
    #[inline]
    pub fn free_message(self) {
        let node = self.into_raw();
        debug_assert!(
            !sigtag::is_host(Self::tag_word(node)),
            "a message node is not host-overlaid"
        );
        if Self::has_hfrag_of(node) {
            arinsal_alloc::typed::msg_free(node.cast());
        } else {
            Self::free_node(node);
        }
    }

    /// The node (`ErtsMessage *`), still owned by this handle.
    #[inline(always)]
    pub fn as_ptr(&self) -> NonNull<SignalNode<T>> {
        self.node
    }

    /// Give up ownership to a queue.
    #[inline]
    pub fn into_raw(self) -> NonNull<SignalNode<T>> {
        let node = self.node;
        std::mem::forget(self);
        node
    }
}

impl<T: SignalHost> std::ops::Deref for OwnedSignal<T> {
    type Target = T;

    fn deref(&self) -> &T {
        assert!(
            sigtag::has_value(self.tag()),
            "a value-carrying signal node"
        );
        crate::raw::node_value(self.node)
    }
}

impl<T: SignalHost> std::ops::DerefMut for OwnedSignal<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.realise();
        assert!(
            sigtag::has_value(self.tag()),
            "a value-carrying signal node"
        );
        crate::raw::node_value_mut(self.node)
    }
}
