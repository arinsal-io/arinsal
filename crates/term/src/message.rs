//! Signal and message nodes: one allocation per queued signal, which for a message also holds
//! the heap fragment of its data.
//!
//! Port of erts/emulator/beam/erl_message.h/.c (`ErtsMessage` with `ErlHeapFragment hfrag`
//! inline, `erts_alloc_message`, `ERTS_MSG_COMBINED_HFRAG`, `erts_free_message`,
//! `erts_save_message_in_proc`, `erts_cleanup_messages`), OTP-29.1.1. The queue links (`next`)
//! are used by the scheduler's signal queues; this module owns the allocation and release of
//! nodes and of their inline fragments. All raw work on node memory is confined here.

use std::alloc::Layout;
use std::cell::Cell;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::Arc;

mod raw;

pub use raw::{
    ErtsMessageRef, ExitSignalData, HFRAG_MEM_OFFSET, HeapFragmentTerm, MessageHeapBuilder,
    cleanup_inline_message_fragment, clear_altact_seq_token, from_message_buffer,
    init_inline_message_fragment, into_message_buffer,
};

use crate::bits::{RefcBinary, WritableBinary};
use crate::heap::{ErlOffHeap, HeapAlloc, link_magic_thing, link_node_thing, store};
pub use crate::raw::heap_frag::ErlHeapFragment as HeapFragment;
use crate::raw::heap_frag::{HeapFrag, MbufList};
use crate::{Node, Term};
use arinsal_alloc::typed::ErtsAlcType;
use std::num::NonZeroUsize;

/// The tag word of a signal node (`ErtsSignalCommon.tag`) and its parts.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.h (`ERTS_SIG_Q_OP_*`, `ERTS_SIG_Q_TYPE_*`,
/// `ERTS_PROC_SIG_MAKE_TAG`, `ERTS_PROC_SIG_OP`, `ERTS_PROC_SIG_TYPE`, `ERTS_PROC_SIG_XTRA`),
/// OTP-29.1.1. A signal's tag is a header word (`_TAG_HEADER_EXTERNAL_PID` with the op, type and
/// extra bits in its arity). An external message may carry `THE_NON_VALUE`, which is
/// a header word but has a different subtag.
pub mod sigtag {
    pub const OP_EXIT: u32 = 0;
    pub const OP_EXIT_LINKED: u32 = 1;
    pub const OP_MONITOR_DOWN: u32 = 2;
    pub const OP_MONITOR: u32 = 3;
    pub const OP_DEMONITOR: u32 = 4;
    pub const OP_LINK: u32 = 5;
    pub const OP_UNLINK: u32 = 6;
    pub const OP_GROUP_LEADER: u32 = 7;
    pub const OP_TRACE_CHANGE_STATE: u32 = 8;
    pub const OP_PERSISTENT_MON_MSG: u32 = 9;
    pub const OP_IS_ALIVE: u32 = 10;
    pub const OP_PROCESS_INFO: u32 = 11;
    pub const OP_SYNC_SUSPEND: u32 = 12;
    pub const OP_RPC: u32 = 13;
    pub const OP_DIST_SPAWN_REPLY: u32 = 14;
    pub const OP_ALTACT_MSG: u32 = 15;
    pub const OP_RECV_MARK: u32 = 16;
    pub const OP_UNLINK_ACK: u32 = 17;
    pub const OP_ADJ_MSGQ: u32 = 18;
    pub const OP_FLUSH: u32 = 19;
    pub const OP_NIF_SELECT: u32 = 20;

    /// `ERTS_MON_TYPE_PROC`.
    pub const TYPE_MON_PROC: u32 = 0;
    /// `ERTS_LNK_TYPE_PROC`.
    pub const TYPE_LNK_PROC: u32 = 10;
    /// `ERTS_LNK_TYPE_PORT`.
    pub const TYPE_LNK_PORT: u32 = 11;
    /// `ERTS_LNK_TYPE_DIST_PROC`.
    pub const TYPE_LNK_DIST_PROC: u32 = 12;
    /// `ERTS_MON_TYPE_SUSPEND`.
    pub const TYPE_MON_SUSPEND: u32 = 8;
    /// `ERTS_MON_TYPE_ALIAS`.
    pub const TYPE_MON_ALIAS: u32 = 9;
    /// `ERTS_SIG_Q_TYPE_UNDEFINED` (`ERTS_MON_LNK_TYPE_MAX + 1`).
    pub const TYPE_UNDEFINED: u32 = 14;
    /// `ERTS_SIG_Q_TYPE_DIST_LINK`.
    pub const TYPE_DIST_LINK: u32 = 15;
    /// `ERTS_SIG_Q_TYPE_GEN_EXIT`.
    pub const TYPE_GEN_EXIT: u32 = 16;
    /// `ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR`.
    pub const TYPE_DIST_PROC_DEMONITOR: u32 = 17;
    /// `ERTS_SIG_Q_TYPE_ADJUST_TRACE_INFO`.
    pub const TYPE_ADJUST_TRACE_INFO: u32 = 18;
    /// `ERTS_SIG_Q_TYPE_DIST` (`ERTS_MON_LNK_TYPE_MAX + 6`).
    pub const TYPE_DIST: u32 = 19;
    /// `ERTS_SIG_Q_TYPE_DIST_FRAG` (`ERTS_MON_LNK_TYPE_MAX + 7`).
    pub const TYPE_DIST_FRAG: u32 = 20;
    /// `ERTS_SIG_Q_TYPE_HEAP` (`ERTS_MON_LNK_TYPE_MAX + 8`).
    pub const TYPE_HEAP: u32 = 21;
    /// `ERTS_SIG_Q_TYPE_OFF_HEAP` (`ERTS_MON_LNK_TYPE_MAX + 9`).
    pub const TYPE_OFF_HEAP: u32 = 22;
    /// `ERTS_SIG_Q_TYPE_HEAP_FRAG` (`ERTS_MON_LNK_TYPE_MAX + 10`).
    pub const TYPE_HEAP_FRAG: u32 = 23;
    /// `ERTS_SIG_Q_TYPE_CLA`.
    pub const TYPE_CLA: u32 = 24;

    /// `ERTS_SIG_ALTACT_SIG_X_PRIO`.
    pub const ALTACT_PRIO: u32 = 1 << 0;
    /// `ERTS_SIG_ALTACT_SIG_X_TOKEN`.
    pub const ALTACT_TOKEN: u32 = 1 << 1;
    /// `ERTS_SIG_ALTACT_SIG_X_ALIAS`.
    pub const ALTACT_ALIAS: u32 = 1 << 2;

    const OP_BITS: u32 = 8;
    const OP_MASK: u32 = (1 << OP_BITS) - 1;
    const TYPE_BITS: u32 = 8;
    const TYPE_SHIFT: u32 = OP_BITS;
    const TYPE_MASK: u32 = (1 << TYPE_BITS) - 1;
    const XTRA_SHIFT: u32 = OP_BITS + TYPE_BITS;
    /// `_HEADER_ARITY_OFFS`.
    const HEADER_ARITY_OFFS: u32 = 6;
    /// `_TAG_HEADER_EXTERNAL_PID`.
    const TAG_HEADER_EXTERNAL_PID: usize = crate::EXTERNAL_PID as usize;

    /// `ERTS_PROC_SIG_XTRA` bit: the node is the header of its host structure (a monitor half,
    /// a link, an unlink operation, a receive marker) and holds no value of its own.
    pub const XTRA_HOST: u32 = 1;
    /// `ERTS_PROC_SIG_XTRA` bit of a signal node whose heap fragment follows it in the same
    /// allocation (`ERTS_MSG_COMBINED_HFRAG`).
    pub const XTRA_HFRAG: u32 = 2;

    /// `ERTS_PROC_SIG_MAKE_TAG`.
    pub const fn make_tag(op: u32, ty: u32, xtra: u32) -> usize {
        (((((ty & TYPE_MASK) << TYPE_SHIFT) | (op & OP_MASK)) | (xtra << XTRA_SHIFT)) as usize)
            << HEADER_ARITY_OFFS
            | TAG_HEADER_EXTERNAL_PID
    }

    /// `ERTS_SIG_IS_NON_MSG_TAG` (erl_message.h, OTP-29.1.1).
    pub const fn is_signal(tag: usize) -> bool {
        tag & ((1 << HEADER_ARITY_OFFS) - 1) == TAG_HEADER_EXTERNAL_PID
    }

    /// `ERTS_PROC_SIG_OP`.
    pub const fn op(tag: usize) -> u32 {
        (tag >> HEADER_ARITY_OFFS) as u32 & OP_MASK
    }

    /// `ERTS_PROC_SIG_TYPE`.
    pub const fn ty(tag: usize) -> u32 {
        ((tag >> HEADER_ARITY_OFFS) as u32 >> TYPE_SHIFT) & TYPE_MASK
    }

    /// `ERTS_PROC_SIG_XTRA`.
    pub const fn xtra(tag: usize) -> u32 {
        (tag >> HEADER_ARITY_OFFS) as u32 >> XTRA_SHIFT
    }

    /// A locally prepared alternative-action message carries the fragment kind in its type.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_*_ALTACT_MSG_TAG), OTP-29.1.1.
    pub const fn is_local_altact(tag: usize) -> bool {
        is_signal(tag)
            && op(tag) == OP_ALTACT_MSG
            && matches!(ty(tag), TYPE_HEAP | TYPE_OFF_HEAP | TYPE_HEAP_FRAG)
    }

    /// An `ERTS_SIG_Q_OP_ALTACT_MSG` signal: its extra bits are `ERTS_SIG_ALTACT_SIG_X_*`.
    pub const fn is_altact(tag: usize) -> bool {
        is_signal(tag) && op(tag) == OP_ALTACT_MSG
    }

    /// An alternative-action message from another node (`ERTS_SIG_Q_TYPE_DIST` or
    /// `ERTS_SIG_Q_TYPE_DIST_FRAG`): sender, alias and token words in its combined heap
    /// fragment (erl_proc_sig_queue.c erts_proc_sig_send_dist_altact_msg).
    pub const fn is_dist_altact(tag: usize) -> bool {
        is_altact(tag) && matches!(ty(tag), TYPE_DIST | TYPE_DIST_FRAG)
    }

    /// `ERTS_SIG_IS_HEAP_ALTACT_MSG_TAG`: a local alternative-action signal whose info tuple is
    /// on the receiver's heap.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_HEAP_ALTACT_MSG_TAG),
    // OTP-29.1.1.
    pub const fn is_heap_altact(tag: usize) -> bool {
        is_signal(tag) && op(tag) == OP_ALTACT_MSG && ty(tag) == TYPE_HEAP
    }

    /// `ERTS_SIG_IS_GEN_EXIT`: an exit or DOWN signal built by `send_gen_exit_signal`, always
    /// one combined block with its fragment; its extra bits are `ERTS_SIG_ALTACT_SIG_X_*`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_IS_GEN_EXIT), OTP-29.1.1.
    pub const fn is_gen_exit(tag: usize) -> bool {
        is_signal(tag) && ty(tag) == TYPE_GEN_EXIT
    }

    /// Whether the node of `tag` is the header of its host structure.
    pub const fn is_host(tag: usize) -> bool {
        is_signal(tag) && !is_altact(tag) && !is_gen_exit(tag) && xtra(tag) & XTRA_HOST != 0
    }

    /// Whether the signal node of `tag` is followed by an inline heap fragment. A message
    /// node says so in its `data` word instead (`ERTS_MSG_COMBINED_HFRAG`).
    pub const fn has_hfrag(tag: usize) -> bool {
        debug_assert!(is_signal(tag));
        if is_altact(tag) {
            matches!(ty(tag), TYPE_OFF_HEAP | TYPE_DIST | TYPE_DIST_FRAG)
        } else if is_gen_exit(tag) {
            true
        } else {
            xtra(tag) & XTRA_HFRAG != 0
        }
    }

    /// Whether a node of `tag` carries a signal value: a non-host signal other than an
    /// alternative-action message, which erts allocates as a message and keeps its data in its
    /// `ERL_MESSAGE_FROM` info tuple or its combined heap fragment (erl_proc_sig_queue.c
    /// erts_proc_sig_send_altact_msg, erts_proc_sig_send_dist_altact_msg), and other than a
    /// GEN_EXIT signal, whose `ErtsExitSignalData` follows its fragment's used words
    /// (send_gen_exit_signal). A
    /// message keeps `data`, `m[0]` and `m[1]` in its node words and has no value either.
    pub const fn has_value(tag: usize) -> bool {
        is_signal(tag) && !is_host(tag) && !is_altact(tag) && !is_gen_exit(tag)
    }

    /// `tag` of a signal with the host bit set or cleared.
    pub const fn with_host(tag: usize, host: bool) -> usize {
        let bit = (XTRA_HOST << XTRA_SHIFT << HEADER_ARITY_OFFS) as usize;
        if host { tag | bit } else { tag & !bit }
    }

    /// `tag` with the inline-fragment bit of its kind set.
    pub const fn with_hfrag(tag: usize) -> usize {
        debug_assert!(is_signal(tag));
        if is_altact(tag) || is_gen_exit(tag) {
            tag
        } else {
            tag | ((XTRA_HFRAG << XTRA_SHIFT << HEADER_ARITY_OFFS) as usize)
        }
    }
}

/// What a signal value type provides so that a queue can take a value out of a node that is the
/// header of a host structure. erts has no such step: it switches on `ERTS_PROC_SIG_OP(tag)`
/// and reads the host structure in place (`erts_proc_sig_handle_incoming`,
/// `erts_proc_sig_destroy`); the value layer of this port needs the value for that switch.
pub trait SignalHost: Sized {
    /// Offset in bytes from the `state` field of an in-queue of this host type to `p->state`
    /// when the process struct keeps that word in its task prefix (erts `offsetof(Process,
    /// state)`); `None` when the in-queue holds the word itself. An in-queue of a host type with
    /// an offset exists only inside the process struct the offset was computed for.
    const STATE_WORD_DELTA: Option<isize> = None;
    /// Whether a node of this type without a heap fragment is an `ErtsMessageRef`, allocated by
    /// `message_ref_alloc` from the pool [`erts_init_message`] created for its size. Nodes of any
    /// other type come from the `ERTS_ALC_T_MSG` allocator, as erts allocates every other
    /// signal structure with its own type.
    const MESSAGE_REF: bool = false;
    /// Make the value of a host-overlaid node of `tag` and give the host
    /// structure to it.
    ///
    /// # Safety
    ///
    /// `header` is a node written by [`OwnedSignal::host_node`] with this `tag`, not taken
    /// out before.
    unsafe fn take_host(tag: usize, header: NonNull<u8>) -> Self;
}

/// The prefix shared by all queued nodes (`ErtsSignalCommon`).
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ErtsSignalCommon), OTP-29.1.1.
#[repr(C)]
pub struct SignalNode<T> {
    /// The next node of the queue holding this one (`next`).
    pub next: Option<NonNull<SignalNode<T>>>,
    /// `ErtsSignalCommon.specific.next` of a queued non-message signal: the `next` field that
    /// points at the next non-message signal of its queue, null for the last one.
    pub(crate) specific: *mut Option<NonNull<SignalNode<T>>>,
    /// `ErtsSignalCommon.tag`, see [`sigtag`].
    pub(crate) tag: Term,
    pub(crate) value_type: PhantomData<T>,
}

/// `data`, `m[0]` (`ERL_MESSAGE_TERM`) and `m[1]` (`ERL_MESSAGE_TOKEN`) of an `ErtsMessage`:
/// words 1-3 of a message node, where a non-message signal keeps `specific`, its tag and
/// `mlenoffs`. A message-carrying signal keeps them as its signal data until the signal is
/// converted into a message (erl_proc_sig_queue.c, convert_prepared_sig_to_msg_attached).
// Port of erts/emulator/beam/erl_message.h (ERL_MESSAGE_REF_FIELDS__), OTP-29.1.1.
#[repr(C)]
pub struct MessageWords {
    /// `data` (`ErtsMessageData`): the attached data, the message's own heap fragment, or
    /// `ERTS_MSG_COMBINED_HFRAG`; `None` for a message with no data (`NULL`).
    pub data: Option<MessageData>,
    /// `ERL_MESSAGE_TERM`.
    pub term: Term,
    /// `ERL_MESSAGE_TOKEN`.
    pub token: Term,
}

const _: () = {
    assert!(std::mem::size_of::<MessageWords>() == 24);
    assert!(std::mem::offset_of!(MessageWords, term) == 8);
};

impl MessageWords {
    /// A message of the immediate or literal `term`, without data or token.
    pub const fn immediate(term: Term) -> Self {
        Self {
            data: None,
            term,
            token: Term::NIL,
        }
    }

    /// The words a prepared signal is converted to: `ERL_MESSAGE_TERM(sig) = msg` built in the
    /// signal's inline fragment, `data.attached = ERTS_MSG_COMBINED_HFRAG`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_prepared_sig_to_msg_attached),
    // OTP-29.1.1.
    pub fn prepared(msg: Term) -> Self {
        Self {
            data: Some(MessageData::combined()),
            term: msg,
            token: Term::atom(crate::atoms::UNDEFINED),
        }
    }

    /// `data.attached == ERTS_MSG_COMBINED_HFRAG`: the data is the heap fragment inline in the
    /// message's own node.
    pub fn combined(&self) -> bool {
        self.data.as_ref().is_some_and(MessageData::is_combined)
    }

    /// The used words of `data.heap_frag`.
    pub fn heap_frag_words(&self) -> Option<&[u64]> {
        self.data.as_ref().and_then(MessageData::heap_frag_words)
    }

    /// Total words owned by the message's heap-fragment chain.
    pub fn heap_frag_size(&self) -> usize {
        self.data
            .as_ref()
            .and_then(MessageData::heap_frag_size)
            .unwrap_or(0)
    }

    /// Whether `data` is a heap fragment (`data.heap_frag`).
    pub fn has_heap_frag(&self) -> bool {
        self.heap_frag_words().is_some()
    }

    /// Take `data.heap_frag` out, leaving `data` empty.
    pub fn take_heap_frag(&mut self) -> Option<NodeFragment> {
        match self.data.take()?.into_heap_frag() {
            Ok(fragment) => Some(fragment),
            Err(data) => {
                self.data = Some(data);
                None
            }
        }
    }

    /// `ERTS_SIG_IS_EXTERNAL_MSG`: the term is `THE_NON_VALUE` until the payload is decoded.
    pub fn is_external(&self) -> bool {
        self.term.is_non_value()
    }

    /// Whether the node of these words, whose inline fragment is at `hfrag`, carries that
    /// fragment: `data == ERTS_MSG_COMBINED_HFRAG` or `data.heap_frag == &mp->hfrag`.
    #[inline(always)]
    pub(crate) fn has_inline_hfrag_at(&self, hfrag: NonNull<HeapFragment>) -> bool {
        self.data
            .as_ref()
            .is_some_and(|data| data.is_combined() || data.header() == Some(hfrag))
    }

    /// An undecoded distribution message of the sender-built `ErtsDistExternal` copy in the
    /// heap buffer of a fragmented message, whose control already holds `token`
    /// (`mp->data.heap_frag = hfrag`).
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn dist_external_fragmented(
        external: crate::dist_ext::DistExtFragment,
        token: Term,
    ) -> Self {
        Self {
            data: Some(external.into_message_data()),
            term: Term::NON_VALUE,
            token,
        }
    }

    /// `erts_proc_sig_get_external`: the `ErtsDistExternal` of an undecoded distribution
    /// message, `erts_get_dist_ext(data.heap_frag)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_get_external),
    // OTP-29.1.1.
    pub fn dist_ext_mut(&mut self) -> Option<&mut crate::dist_ext::ExternalHeader> {
        if !self.is_external() {
            return None;
        }
        let header = self.data.as_ref()?.header()?;
        Some(crate::raw::dist_ext::get_dist_ext(header))
    }

    /// `ERL_MESSAGE_TOKEN(msgp)`.
    #[inline]
    pub fn token(&self) -> Term {
        self.token
    }

    /// `ERL_MESSAGE_TOKEN(mp) = token` for a token already in the message's data, or `NIL` /
    /// `am_undefined`.
    #[inline(always)]
    pub fn set_token(&mut self, token: Term) {
        self.token = token;
    }

    /// The token an exit signal carries into its `{'EXIT', From, Reason}` message: the token
    /// tuple with `ERTS_SIG_ALTACT_SIG_X_TOKEN`, otherwise `NIL`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4742-4744 (handle_exit_signal), OTP-29.1.1.
    pub fn exit_signal_token(&self) -> Term {
        if self.token.is_pointer() {
            self.token
        } else {
            Term::NIL
        }
    }

    /// `ERL_MESSAGE_TOKEN(mp) = copy_struct(token, ...)` of a message whose heap data is
    /// already built: a token that does not yet live in the message's data gets a heap
    /// fragment of its own in the message's data chain; an immediate (`NIL`) is stored.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message, token copy into the
    // message's heap fragment), OTP-29.1.1.
    pub fn copy_token(&mut self, token: Term) {
        if token.is_immed() {
            self.token = token;
            return;
        }
        debug_assert!(!self.combined(), "a combined message sizes its token");
        let words = crate::size_object(token);
        let mut heap = MessageHeapBlock::with_words(words);
        self.token = crate::copy_struct(token, &mut heap, words).expect("sized token");
        let block = heap.into_fragment();
        if let Some(mut heap_frag) = self.take_heap_frag() {
            heap_frag.prepend(block);
            self.data = Some(MessageData::heap_frag(heap_frag));
        } else {
            self.data = Some(MessageData::heap_frag(block));
        }
    }
}

/// A standalone message heap fragment with its terms and linked off-heap owners.
/// Port of `ErlHeapFragment` in erts/emulator/beam/erl_message.h, OTP-29.1.1.
pub struct MessageHeapBlock {
    fragment: NodeFragment,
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

    /// Preserve the partial reply at the next allocation word while auxiliary work yields.
    // Port of erts/emulator/beam/erl_db.c (ets_all_reply), OTP-29.1.1.
    pub fn store_yielded_term(&mut self, term: Term) {
        let (mem, allocated) = self.fragment.head_bounds();
        let used = self.len();
        assert!(used < allocated);
        store(mem.wrapping_add(used), term.0);
    }

    /// Read the partial reply before the next allocation overwrites its saved word.
    pub fn yielded_term(&self) -> Term {
        let (mem, allocated) = self.fragment.head_bounds();
        let used = self.len();
        assert!(used < allocated);
        Term(crate::raw::load(mem.wrapping_add(used) as usize))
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
    fn release(&mut self, end: *mut u64, start: *mut u64) {
        let base = self.fragment.as_ptr() as usize;
        let used_end = base.saturating_add(self.len().saturating_mul(8));
        let start = start as usize;
        if start >= base
            && start <= used_end
            && end as usize == used_end
            && (start - base).is_multiple_of(8)
        {
            self.fragment.set_head_used((start - base) / 8);
        }
    }
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        self.fragment.fragment_mut().retain_binary(binary);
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
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        self.fragment.fragment_mut().retain_writable_binary(binary);
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<WritableBinary>,
        bits: usize,
    ) {
        self.fragment
            .fragment_mut()
            .retain_writable_binary_with_apparent_size(binary, bits);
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
pub struct InlineHeapOwners(crate::heap::OffHeapLists);

impl InlineHeapOwners {
    /// Create an empty off-heap owner list.
    pub fn new() -> Self {
        Self(crate::heap::OffHeapLists::default())
    }

    /// Transfer the copied identity terms' off-heap chain to a monitor's `uptr.ohhp`.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create), OTP-29.1.1.
    pub fn take_monitor_off_heap_head(&mut self) -> usize {
        debug_assert_eq!(self.0.wrt_bins, 0);
        std::mem::take(&mut self.0.off_heap_first)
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
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
    }
    fn add_bin_vheap(&mut self, _words: u64) {}
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        self.add_bin_vheap((binary.capacity() / 8) as u64);
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        _binary: Arc<WritableBinary>,
        bits: usize,
    ) {
        self.add_bin_vheap((bits.div_ceil(8) / 8) as u64);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let head = if writable {
            &mut self.owners.0.wrt_bins
        } else {
            &mut self.owners.0.off_heap_first
        };
        store(bin_ref.wrapping_add(2), *head as u64);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        self.owners.0.overhead = self.owners.0.overhead.saturating_add(overhead_words);
    }
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.owners.0.off_heap_first, thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.owners.0.off_heap_first,
            &mut self.owners.0.overhead,
            thing,
            owner,
        );
    }
    fn supports_magic(&self) -> bool {
        true
    }
}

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
    node: Cell<NonNull<SignalNode<T>>>,
    _value: PhantomData<T>,
}

// SAFETY: the handle owns its node like a `Box` owns its value; the inline fragment holds only
// words and off-heap owners, which are `Send`.
unsafe impl<T: SignalHost + Send> Send for OwnedSignal<T> {}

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
            node: Cell::new(node),
            _value: PhantomData,
        }
    }

    /// One block for a node: a `MSG_REF` block from the message reference pool for a message
    /// without a fragment (`message_ref_alloc`), else an `ERTS_ALC_T_MSG` block.
    #[inline(always)]
    fn alloc_node(layout: Layout, message_ref: bool) -> NonNull<SignalNode<T>> {
        let block = if message_ref && T::MESSAGE_REF {
            arinsal_alloc::typed::msg_ref_alloc(layout.size()).map(|block| block.as_non_null())
        } else {
            arinsal_alloc::typed::msg_alloc(layout.size())
        };
        let Ok(block) = block else {
            std::alloc::handle_alloc_error(layout)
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
        debug_assert!(!sigtag::is_signal(words.term.0 as usize));
        debug_assert_eq!(words.combined(), frag_words != 0);
        let node = Self::alloc_node(message_node_layout(frag_words), frag_words == 0);
        crate::raw::node_write_prefix(node, words.term.word() as usize, frag_words);
        crate::raw::node_write_message_words(node, words);
        Self {
            node: Cell::new(node),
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
            node: Cell::new(node),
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
        edep: crate::dist_ext::ErtsDistExternal,
    ) -> Self {
        let token_sz = crate::size_object(token);
        let dist_ext_sz = crate::dist_ext::dist_ext_words(0).expect("descriptor size");
        let alloc = token_sz + dist_ext_sz;
        let block = Self::alloc_node(message_node_layout(alloc), false);
        crate::raw::node_write_prefix(block, Term::NIL.word() as usize, alloc);
        crate::raw::node_set_from(block, node);
        let header = NonNull::new(Self::dist_altact_header(block)).expect("inline fragment");
        let mut fragment = FragmentMut {
            header,
            _node: PhantomData,
        };
        let token = crate::copy_struct(token, &mut fragment, token_sz)
            .expect("fragment sized for the token");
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
            node: Cell::new(block),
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
        Self::is_message_of(self.node.get())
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
        crate::raw::node_message_words(self.node.get())
    }

    /// [`OwnedSignal::message_words`], mutably.
    #[inline(always)]
    pub fn message_words_mut(&mut self) -> &mut MessageWords {
        debug_assert!(self.is_message());
        crate::raw::node_message_words_mut(self.node.get())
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
        debug_assert!(!sigtag::is_signal(words.term.0 as usize));
        // erts frees a message by `data`: `ERTS_MSG_COMBINED_HFRAG` is an `ERTS_ALC_T_MSG`
        // block, anything else a `MSG_REF` (erl_message.h erts_free_message). A converted
        // signal is either a combined block or a local ALTACT signal allocated as a message.
        assert!(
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
        Self::convert_to_message_of(self.node.get(), words);
    }

    /// Make a message node the local alternative-action signal of `tag` whose info tuple
    /// `info` (`ERL_MESSAGE_FROM`) holds the sender, the message, the alias, the token and,
    /// for `ERTS_SIG_Q_TYPE_HEAP_FRAG`, the address of its heap fragment. The message's
    /// `data`, `m[0]` and `m[1]` are overwritten: the info tuple has taken them over.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg),
    // OTP-29.1.1.
    pub fn convert_to_altact(&mut self, tag: usize, info: Term) {
        debug_assert!(self.is_message() && sigtag::is_local_altact(tag));
        let node = self.node.get();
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
            node: Cell::new(header.cast()),
            _value: PhantomData,
        }
    }

    fn tag_word(node: NonNull<SignalNode<T>>) -> usize {
        crate::raw::node_tag(node.cast())
    }

    /// The tag word of the node (`ErtsSignalCommon.tag`).
    pub fn tag(&self) -> usize {
        Self::tag_word(self.node.get())
    }

    /// [`OwnedSignal::tag`] of a node a queue holds.
    ///
    /// Contract: `node` is a live node of this type.
    pub fn tag_of(node: NonNull<SignalNode<T>>) -> usize {
        Self::tag_word(node)
    }

    /// Read the node's header, including when it is the start of a host structure.
    pub fn raw_header(&self) -> NonNull<u8> {
        self.node.get().cast()
    }

    /// Terminate a detached node's link before reusing it as a one-node message.
    #[inline]
    pub fn clear_next(&mut self) {
        store(self.node.get().as_ptr().cast::<u64>(), 0);
    }

    /// Set the tag word of a node not yet queued, keeping its inline-fragment bit: the kind of
    /// a message is known only after its node is allocated (`erts_send_message` makes it an
    /// `ERTS_SIG_Q_OP_ALTACT_MSG` signal once the alias and priority are known).
    pub fn set_tag(&mut self, tag: usize) {
        Self::set_tag_of(self.node.get(), tag);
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
    pub fn from(&self) -> Term {
        self.realise();
        crate::raw::node_from(self.node.get())
    }

    /// Set `ERL_MESSAGE_FROM` of the node.
    pub fn set_from(&mut self, from: Term) {
        self.realise();
        crate::raw::node_set_from(self.node.get(), from);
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

    /// `clear_seq_token_altact_msg` of a local alternative-action signal: the token element
    /// of its info tuple (`ERL_MESSAGE_FROM`) becomes `NIL`. A signal of another kind is left
    /// alone.
    ///
    /// Contract: as [`OwnedSignal::from_mut_of`]; the info tuple is writable by the caller.
    pub fn clear_altact_seq_token_of(node: NonNull<SignalNode<T>>) {
        let tag = Self::tag_word(node);
        if sigtag::is_local_altact(tag) {
            clear_altact_seq_token(tag, crate::raw::node_from(node));
        } else if sigtag::is_altact(tag)
            && sigtag::ty(tag) == sigtag::TYPE_DIST
            && sigtag::xtra(tag) & sigtag::ALTACT_TOKEN != 0
        {
            // erts indexes the token word past the alias only, as written there.
            let ix = usize::from(sigtag::xtra(tag) & sigtag::ALTACT_ALIAS != 0);
            crate::raw::store(
                Self::dist_altact_mem(node) + ix * std::mem::size_of::<u64>(),
                Term::NIL.word(),
            );
        }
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

    /// The words of a distributed alternative-action signal at `hfrag.mem[0]`: the sender (with
    /// `ERTS_SIG_ALTACT_SIG_X_PRIO`), the alias and the token, as `tag` says.
    fn write_dist_altact_words(block: NonNull<SignalNode<T>>, words: &[Term]) {
        let mem = Self::dist_altact_mem(block);
        for (ix, word) in words.iter().enumerate() {
            crate::raw::store(mem + ix * std::mem::size_of::<u64>(), word.word());
        }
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
            node: Cell::new(block),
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
        edep: crate::dist_ext::ErtsDistExternal,
    ) -> Self {
        debug_assert!(sigtag::is_dist_altact(tag) && sigtag::ty(tag) == sigtag::TYPE_DIST);
        let extra_hsz = terms.len();
        let sizes: Vec<usize> = terms.iter().map(|&term| crate::size_object(term)).collect();
        let usz = extra_hsz + sizes.iter().sum::<usize>();
        let alloc = usz + crate::dist_ext::dist_ext_words(0).expect("descriptor size");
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
            words[ix] = crate::copy_struct(term, &mut fragment, size)
                .expect("fragment sized for the alternative-action data");
        }
        debug_assert_eq!(crate::raw::message_fragment_used_size(header.as_ptr()), usz);
        crate::raw::message_fragment_set_used_size(header.as_ptr(), usz);
        Self::write_dist_altact_words(block, &words[..extra_hsz]);
        crate::raw::dist_ext::place_dist_ext(header, edep);
        Self {
            node: Cell::new(block),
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
            let mut heap = m
                .take_heap_frag()
                .expect("external data is a heap fragment");
            heap.prepend(hfrag);
            m.data = Some(MessageData::heap_frag(heap));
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

    /// `get_altact_msg_data` of a distributed alternative-action signal: the sender (the
    /// sending pid with `ERTS_SIG_ALTACT_SIG_X_PRIO`, else the node name in
    /// `ERL_MESSAGE_FROM`), the alias (`NIL` without `ERTS_SIG_ALTACT_SIG_X_ALIAS`) and the
    /// token (`NIL` without `ERTS_SIG_ALTACT_SIG_X_TOKEN`), read from `hfrag.mem`.
    ///
    /// Contract: `node` is a live distributed alternative-action signal node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (get_altact_msg_data), OTP-29.1.1.
    pub fn dist_altact_data_of(node: NonNull<SignalNode<T>>) -> (Term, Term, Term) {
        let extra = sigtag::xtra(Self::tag_word(node));
        let mut hp = Self::dist_altact_mem(node);
        let mut next = |present: bool, absent: Term| {
            if !present {
                return absent;
            }
            let word = Term(crate::raw::load(hp));
            hp += std::mem::size_of::<u64>();
            word
        };
        let sender = next(
            extra & sigtag::ALTACT_PRIO != 0,
            crate::raw::node_from(node),
        );
        let alias = next(extra & sigtag::ALTACT_ALIAS != 0, Term::NIL);
        let token = next(extra & sigtag::ALTACT_TOKEN != 0, Term::NIL);
        (sender, alias, token)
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

    /// Take the value of a host-overlaid node out of its structure; the node is not used
    /// afterwards.
    fn take_host(node: NonNull<SignalNode<T>>) -> T {
        let tag = Self::tag_word(node);
        // SAFETY: the node was written by `host_node` with this tag and is taken once.
        unsafe { T::take_host(tag, node.cast()) }
    }

    /// Give a host-overlaid node the allocated storage of an ordinary one, for a reader that
    /// needs the value in place. The structure of the node now belongs to the value.
    fn realise(&self) {
        if !self.is_host() {
            return;
        }
        let tag = sigtag::with_host(self.tag(), false);
        let value = Self::take_host(self.node.get());
        let block = Self::new(tag, value);
        self.node.set(block.into_raw());
    }

    fn header(&self) -> Option<NonNull<HeapFragment>> {
        if !Self::has_hfrag_of(self.node.get()) {
            return None;
        }
        // `ErtsMessage.hfrag`, inside the handle's allocation.
        NonNull::new(
            self.node
                .get()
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

    /// The used words of the inline heap fragment.
    pub fn fragment_words(&self) -> Option<&[u64]> {
        let header = self.header()?;
        // SAFETY: the handle borrows the node; the first `used_size` words were written by
        // allocations of the fragment.
        unsafe {
            let used = (*header.as_ptr()).used_size;
            Some(std::slice::from_raw_parts(fragment_words_ptr(header), used))
        }
    }

    /// Visit the used words of the inline fragment and the rest of its chain.
    pub fn for_each_inline_fragment(&self, visit: impl FnMut(&[u64]) -> bool) -> bool {
        self.header()
            .is_some_and(|header| visit_fragment_words(header.as_ptr(), visit))
    }

    /// [`OwnedSignal::fragment_words`] of a node a queue holds.
    ///
    /// # Safety
    ///
    /// `node` is a live node of this type, not written while the returned words are in use.
    pub unsafe fn fragment_words_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a [u64]> {
        let handle = std::mem::ManuallyDrop::new(Self {
            node: Cell::new(node),
            _value: PhantomData,
        });
        let header = handle.header()?;
        // SAFETY: the caller keeps the node live; the first `used_size` words were written by
        // allocations of the fragment.
        unsafe {
            let used = (*header.as_ptr()).used_size;
            Some(std::slice::from_raw_parts(fragment_words_ptr(header), used))
        }
    }

    /// The off-heap overhead the inline fragment adds to a receiver (`off_heap.overhead`
    /// plus the virtual binary heap words).
    pub fn fragment_bin_vheap(&self) -> u64 {
        // SAFETY: the handle borrows the node, so the header is live.
        self.header()
            .map_or(0, |header| unsafe { (*header.as_ptr()).off_heap.overhead })
    }

    /// Free the node, giving back the signal (`erts_free_message`). An inline fragment is
    /// released with it.
    pub fn into_value(self) -> T {
        let (value, fragment) = self.split_fragment();
        drop(fragment);
        value
    }

    /// Move the signal out and keep the inline fragment, if any, as a fragment of its own
    /// (`erts_shrink_message` to a message reference, the data left behind).
    pub fn split_fragment(self) -> (T, Option<NodeFragment>) {
        if self.is_host() {
            let node = self.into_raw();
            return (Self::take_host(node), None);
        }
        assert!(
            sigtag::has_value(self.tag()),
            "a value-carrying signal node"
        );
        let value = crate::raw::node_take_value(self.node.get());
        (value, self.release_node())
    }

    /// Free a node whose value or words were moved out, keeping a used inline fragment as a
    /// fragment of its own; an empty one is freed with the node (`erts_shrink_message(...,
    /// 0, ...)`).
    fn release_node(self) -> Option<NodeFragment> {
        let header = self.header();
        let node = self.into_raw();
        match header {
            // SAFETY: the handle owned the node; its memory moves to the returned fragment or is
            // released here.
            Some(header) => unsafe {
                if (*header.as_ptr()).used_size == 0 && (*header.as_ptr()).next.is_null() {
                    crate::raw::free_message_fragment(header, node.cast());
                    None
                } else {
                    Some(NodeFragment {
                        memory: node.cast(),
                        header,
                    })
                }
            },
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
        self.node.get()
    }

    /// Give up ownership to a queue.
    pub fn into_raw(self) -> NonNull<SignalNode<T>> {
        let node = self.node.get();
        std::mem::forget(self);
        node
    }

    /// Take back ownership of a node a queue held.
    ///
    /// # Safety
    ///
    /// `node` came from [`OwnedSignal::into_raw`] of this type and no other owner is left.
    pub unsafe fn from_raw(node: NonNull<SignalNode<T>>) -> Self {
        Self {
            node: Cell::new(node),
            _value: PhantomData,
        }
    }
}

impl<T: SignalHost> std::ops::Deref for OwnedSignal<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.realise();
        assert!(
            sigtag::has_value(self.tag()),
            "a value-carrying signal node"
        );
        crate::raw::node_value(self.node.get())
    }
}

impl<T: SignalHost> std::ops::DerefMut for OwnedSignal<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.realise();
        assert!(
            sigtag::has_value(self.tag()),
            "a value-carrying signal node"
        );
        crate::raw::node_value_mut(self.node.get())
    }
}

impl<T: SignalHost> Drop for OwnedSignal<T> {
    /// `erts_cleanup_messages` of one node: drop the signal and its fragment, then free it.
    fn drop(&mut self) {
        let header = self.header();
        if sigtag::is_host(Self::tag_word(self.node.get())) {
            drop(Self::take_host(self.node.get()));
            return;
        }
        let node = self.node.get();
        let tag = Self::tag_word(node);
        if !sigtag::is_signal(tag) {
            erts_cleanup_message(node);
        } else if sigtag::has_value(tag) {
            crate::raw::node_drop_value(node);
        } else if sigtag::is_gen_exit(tag) {
            // erts_proc_sig_cleanup_non_msg_signal: the `ErtsDistExternal` of an exit signal
            // from another node whose reason was never decoded goes with the signal.
            let header = header.expect("GEN_EXIT has a fragment");
            if raw::gen_exit_is_external(header) {
                raw::free_exit_dist_ext(header, tag);
            }
        } else if sigtag::is_dist_altact(tag) {
            // erts_proc_sig_cleanup_non_msg_signal: the message data of a distributed ALTACT
            // signal (its `ErtsDistExternal`) goes with the signal.
            // `get_external_non_msg_signal`: `erts_get_dist_ext(&sig->hfrag)` or of
            // `sig->hfrag.next`; the fragment chain is freed with the node.
            let header = Self::dist_altact_header(node);
            let hfrag = if sigtag::ty(tag) == sigtag::TYPE_DIST {
                header
            } else {
                crate::raw::message_fragment_next(header)
            };
            crate::raw::dist_ext::free_dist_ext_copy(
                NonNull::new(hfrag).expect("the dist ext buffer"),
            );
        } else if sigtag::ty(tag) == sigtag::TYPE_HEAP_FRAG {
            // erts_proc_sig_cleanup_non_msg_signal: the heap fragment of a local ALTACT
            // signal is named by the last two elements of its info tuple.
            drop(raw::altact_heap_frag(crate::raw::node_from(node)));
        }
        if let Some(header) = header {
            drop(NodeFragment {
                memory: node.cast(),
                header,
            });
        } else {
            Self::free_node(node);
        }
    }
}

/// `ErtsMessage *` of the private signal queues or of `p->msg_frag` as erl_gc.c and
/// erl_message.c walk them. erts has one node type; these walks read only the words every node
/// shares (`next`, the tag or `data` and `m[]`, `ERL_MESSAGE_FROM`) and free only messages,
/// which never carry a value, so the value type of the queue does not take part.
// Port of erts/emulator/beam/erl_message.h (ErtsMessage), OTP-29.1.1.
pub(crate) type ErtsMessagePtr = NonNull<SignalNode<()>>;

/// `mp->next`.
#[inline(always)]
fn erts_msg_next(mp: ErtsMessagePtr) -> Option<ErtsMessagePtr> {
    NonNull::new(crate::raw::load(mp.as_ptr() as usize) as usize as *mut SignalNode<()>)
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
/// then of the middle queue from `sig_qs.cont`.
// Port of erts/emulator/beam/erl_message.h:669-680 (ERTS_FOREACH_SIG_PRIVQS), OTP-29.1.1.
#[inline]
pub(crate) fn erts_foreach_sig_privqs(
    qs: &crate::ErtsSignalPrivQueues,
    mut code: impl FnMut(ErtsMessagePtr),
) {
    for first in [qs.first, qs.cont] {
        let mut mp = NonNull::new(first as *mut SignalNode<()>);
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
fn erts_cleanup_message<T>(mp: NonNull<SignalNode<T>>) -> bool {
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

/// `&mp->hfrag`: the address of the inline fragment of a message allocation.
#[inline(always)]
fn erts_msg_hfrag<T>(mp: NonNull<SignalNode<T>>) -> NonNull<HeapFragment> {
    mp.cast::<u8>()
        .map_addr(|address| address.saturating_add(ErtsMessageRef::HFRAG_OFFSET))
        .cast()
}

// Port of erts/emulator/beam/erl_message.h (erts_used_frag_sz), OTP-29.1.1.
fn used_frag_size(mut header: *mut HeapFragment) -> usize {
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

/// erts `ErtsMessage.data` (erl_message.h, the `ErtsMessageData` union) of an internal
/// message: `ERTS_MSG_COMBINED_HFRAG`, or `data.heap_frag`, its standalone heap fragment (a
/// [`NodeFragment::new_message_buffer`] block) or the inline fragment of its own node
/// (`&mp->hfrag`). A message without data has `None`. The word owns nothing by itself: the
/// node holding it frees its data ([`erts_cleanup_message`]), as erts compares
/// `data.heap_frag` with `&mp->hfrag` only with the message in hand.
pub struct MessageData {
    word: NonNull<HeapFragment>,
}

// SAFETY: the word owns a message buffer or names the node's own fragment, both `Send`.
unsafe impl Send for MessageData {}

/// `ERTS_MSG_COMBINED_HFRAG` (erl_message.h, OTP-29.1.1).
const ERTS_MSG_COMBINED_HFRAG: usize = 1;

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
    fn own_hfrag(header: NonNull<HeapFragment>) -> Self {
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

    fn header(&self) -> Option<NonNull<HeapFragment>> {
        (!self.is_combined()).then_some(self.word)
    }

    /// The used words of the heap fragment.
    pub fn heap_frag_words(&self) -> Option<&[u64]> {
        let header = self.header()?;
        // SAFETY: the handle owns the buffer; its first `used_size` words were written.
        unsafe {
            let used = (*header.as_ptr()).used_size;
            Some(std::slice::from_raw_parts(fragment_words_ptr(header), used))
        }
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

/// The inline heap fragment of a message node whose signal is gone: kept with its node memory
/// while the data is in use (a received message on the process's fragment list).
pub struct NodeFragment {
    memory: NonNull<u8>,
    header: NonNull<HeapFragment>,
}

// SAFETY: the fragment owns its memory exclusively; its words and off-heap owners are `Send`.
unsafe impl Send for NodeFragment {}

impl NodeFragment {
    /// A standalone message heap fragment with room for `words` (`new_message_buffer`): the
    /// header and the words in one `ERTS_ALC_T_HEAP_FRAG` block, which is its own memory. A
    /// message refers to it as `data.heap_frag`.
    // Port of erts/emulator/beam/erl_message.c (new_message_buffer), OTP-29.1.1.
    pub fn new_message_buffer(words: usize) -> Self {
        Self::new_message_buffer_with_used(words, 0)
    }

    /// A new message fragment with `used` initialized words and `extra` free words.
    // Port of `new_heap_frag` used by `alloc_heap_heavy` in erts/emulator/beam/erl_nif.c,
    // OTP-29.1.1.
    pub fn new_message_buffer_with_extra(used: usize, extra: usize) -> Self {
        Self::new_message_buffer_with_used(
            used.checked_add(extra).expect("heap fragment size fits"),
            used,
        )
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

    /// The fragment to allocate message data in.
    pub fn fragment_mut(&mut self) -> FragmentMut<'_> {
        FragmentMut {
            header: self.header,
            _node: PhantomData,
        }
    }

    /// Whether this is a standalone heap fragment (`data.heap_frag`), not the inline fragment
    /// of a combined message node.
    fn is_message_buffer(&self) -> bool {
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

    /// Walk the fragments in `data.heap_frag`, newest first.
    pub(crate) fn for_each_fragment(&self, mut visit: impl FnMut(&[u64])) {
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
    pub(crate) fn has_next(&self) -> bool {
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

    /// Cover the unused part of the allocated control area with a heap filler.
    // Port of erts/emulator/beam/erl_term.h (erts_write_heap_filler), OTP-29.1.1.
    pub fn write_heap_filler(&mut self, end: usize) {
        let used = crate::raw::message_fragment_used_size(self.header.as_ptr());
        if end > used {
            let words = end - used;
            let filler = self.fragment_mut().alloc_halloc(words);
            crate::raw::store(
                filler as usize,
                (((words - 1) as u64) << 6) | crate::POS_BIG,
            );
            // Fragment readers borrow these words as a Rust slice.
            for index in 1..words {
                crate::raw::store(filler.wrapping_add(index) as usize, 0);
            }
        }
    }

    pub(crate) fn into_mbuf(self) -> MbufList {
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
// Port of erts/emulator/beam/erl_message.c (erts_factory_selfcontained_message_init,
// erts_reserve_heap__, erts_factory_trim_and_close), OTP-29.1.1.
pub(crate) struct MessageHeapFactory {
    fragments: NodeFragment,
    off_heap: usize,
    hp: usize,
    hp_end: usize,
}

impl MessageHeapFactory {
    pub(crate) fn new(reserve: usize) -> Self {
        let fragments = NodeFragment::new_message_buffer(reserve);
        let off_heap = fragments.header.as_ptr().expose_provenance();
        let hp = fragments.head_bounds().0.expose_provenance();
        let hp_end = hp + reserve * size_of::<u64>();
        Self {
            fragments,
            off_heap,
            hp,
            hp_end,
        }
    }

    pub(crate) fn produce(&mut self, words: usize, extra: usize) -> (*mut u64, FragmentMut<'_>) {
        let bytes = words * size_of::<u64>();
        if bytes > self.hp_end - self.hp {
            let used = self.commit_head();
            let old = self.fragments.header.as_ptr();
            let fragment = NodeFragment::new_message_buffer(words + extra);
            self.hp = fragment.head_bounds().0.expose_provenance();
            self.hp_end = self.hp + (words + extra) * size_of::<u64>();
            if used == 0 {
                let next = crate::raw::message_fragment_next(old);
                crate::raw::message_fragment_set_next(old, std::ptr::null_mut());
                crate::raw::message_fragment_set_next(fragment.header.as_ptr(), next);
                if self.off_heap == old.addr() {
                    debug_assert_eq!(self.fragments.fragment_mut().owners_mut().first, 0);
                    self.off_heap = fragment.header.as_ptr().expose_provenance();
                }
                self.fragments = fragment;
            } else {
                self.fragments.prepend(fragment);
            }
        }
        let start = std::ptr::with_exposed_provenance_mut(self.hp);
        self.hp += bytes;
        let off_heap = FragmentMut {
            header: NonNull::new(std::ptr::with_exposed_provenance_mut(self.off_heap))
                .expect("factory off-heap owner"),
            _node: PhantomData,
        };
        (start, off_heap)
    }

    fn commit_head(&mut self) -> usize {
        let used = (self.hp - self.fragments.head_bounds().0.addr()) / size_of::<u64>();
        self.fragments.set_head_used(used);
        used
    }

    pub(crate) fn trim_and_close(mut self, root: &mut Term) -> NodeFragment {
        self.commit_head();
        if !self.fragments.has_next() {
            raw::resize_message_buffer(&mut self.fragments, root);
        }
        self.fragments
    }
}

fn visit_fragment_words(header: *mut HeapFragment, mut visit: impl FnMut(&[u64]) -> bool) -> bool {
    crate::raw::heap_frag::iter(header)
        .any(|fragment| visit(crate::raw::message_fragment_words(fragment.as_ptr())))
}

/// The process-independent NIF environment heap: a phony process heap cursor followed by
/// a newest-first `ErlHeapFragment` chain.
///
/// Port of `setup_nif_env`, `alloc_heap_heavy`, and `enif_clear_env` in
/// erts/emulator/beam/erl_nif.c, OTP-29.1.1.
pub struct NifEnvHeap {
    phony_heap: [u64; 32],
    hp: *mut u64,
    hp_end: *mut u64,
    heap_frag: Option<NodeFragment>,
    off_heap: ErlOffHeap,
}

impl NifEnvHeap {
    /// Start at the empty phony-process heap; its first allocation creates an `ErlHeapFragment`.
    pub fn new() -> Box<Self> {
        let mut heap = Box::new(Self {
            phony_heap: [0; 32],
            hp: std::ptr::null_mut(),
            hp_end: std::ptr::null_mut(),
            heap_frag: None,
            off_heap: ErlOffHeap::default(),
        });
        let top = heap.phony_heap.as_mut_ptr();
        heap.hp = top;
        heap.hp_end = top;
        heap
    }

    /// Detach `env->heap_frag`, transfer the phony process' off-heap list to its head, and reset
    /// the cursor as `enif_clear_env` does after freeing message buffers.
    pub fn take_message_heap(&mut self) -> Option<NodeFragment> {
        self.flush_env();
        let mut heap_frag = self.heap_frag.take();
        if let Some(fragment) = heap_frag.as_mut() {
            let owners = fragment.fragment_mut().take_owners();
            debug_assert_eq!(owners.first, 0);
            debug_assert_eq!(owners.overhead, 0);
            *fragment.fragment_mut().owners_mut() = std::mem::take(&mut self.off_heap);
        }
        let top = self.phony_heap.as_mut_ptr();
        self.hp = top;
        self.hp_end = top;
        heap_frag
    }

    fn flush_env(&mut self) {
        if let Some(fragment) = self.heap_frag.as_mut() {
            let (mem, _) = fragment.head_bounds();
            let used = (self.hp as usize - mem as usize) / std::mem::size_of::<u64>();
            fragment.set_head_used(used);
        }
    }

    #[inline(always)]
    fn alloc_heap(&mut self, need: usize) -> *mut u64 {
        let hp = self.hp;
        let end = hp.wrapping_add(need);
        if (end as usize) <= self.hp_end as usize {
            self.hp = end;
            return hp;
        }
        self.alloc_heap_heavy(need, hp)
    }

    /// Commit the old fragment cursor, then put a newly allocated `ErlHeapFragment` in front.
    // Port of `alloc_heap_heavy` in erts/emulator/beam/erl_nif.c:217-237, OTP-29.1.1.
    #[cold]
    fn alloc_heap_heavy(&mut self, need: usize, hp: *mut u64) -> *mut u64 {
        self.hp = hp;
        if let Some(fragment) = self.heap_frag.as_mut() {
            let (mem, _) = fragment.head_bounds();
            let used = (hp as usize - mem as usize) / std::mem::size_of::<u64>();
            fragment.set_head_used(used);
        }

        let fragment = NodeFragment::new_message_buffer_with_extra(need, 200);
        let (mem, alloc_size) = fragment.head_bounds();
        if let Some(head) = self.heap_frag.as_mut() {
            head.prepend(fragment);
        } else {
            self.heap_frag = Some(fragment);
        }
        self.hp = mem.wrapping_add(need);
        self.hp_end = mem.wrapping_add(alloc_size);
        mem
    }
}

impl HeapAlloc for NifEnvHeap {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.alloc_heap(words))
    }

    fn retain_binary(&mut self, _binary: Arc<RefcBinary>) {}

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let head = &mut self.off_heap.first;
        store(bin_ref.wrapping_add(2), *head as u64);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        self.off_heap.overhead = self.off_heap.overhead.saturating_add(overhead_words);
    }

    fn add_bin_vheap(&mut self, _words: u64) {}

    fn update_writable_binary_overhead(
        &mut self,
        _source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        if new_size_bits > old_size_bits {
            let increase = (new_size_bits.div_ceil(8) / 8 - old_size_bits.div_ceil(8) / 8) as u64;
            self.off_heap.overhead = self.off_heap.overhead.wrapping_add(increase);
        }
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.off_heap.first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.off_heap.first,
            &mut self.off_heap.overhead,
            thing,
            owner,
        );
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

impl Drop for NifEnvHeap {
    // Port of erts/emulator/beam/erl_nif.c (enif_clear_env), OTP-29.1.1.
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap.first);
    }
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
    header: NonNull<HeapFragment>,
    _node: PhantomData<&'a mut ()>,
}

impl FragmentMut<'_> {
    fn fragment(&mut self) -> &mut HeapFragment {
        // SAFETY: the view borrows the node exclusively, so the header is live and unshared.
        unsafe { &mut *self.header.as_ptr() }
    }

    /// Words allocated so far (`used_size`).
    pub fn used(&mut self) -> usize {
        self.fragment().used_size
    }

    /// The first word of this fragment's term storage.
    pub(crate) fn as_ptr(&self) -> *mut u64 {
        fragment_words_ptr(self.header)
    }

    /// The used words.
    pub(crate) fn words(&self) -> &[u64] {
        // SAFETY: the view borrows the node; the first `used_size` words were written by
        // allocations of the fragment.
        unsafe {
            let used = (*self.header.as_ptr()).used_size;
            std::slice::from_raw_parts(fragment_words_ptr(self.header), used)
        }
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
    fn release_needs_filler(&self, end: *mut u64, _start: *mut u64) -> bool {
        let used = crate::raw::message_fragment_used_size(self.header.as_ptr());
        end != self.as_ptr().wrapping_add(used)
    }

    fn release(&mut self, end: *mut u64, start: *mut u64) {
        let base = self.as_ptr();
        let fragment = self.fragment();
        if end == base.wrapping_add(fragment.used_size) {
            fragment.used_size = (start.addr() - base.addr()) / size_of::<u64>();
        }
    }

    fn retain_binary(&mut self, _binary: Arc<RefcBinary>) {}

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let owners = &mut self.fragment().off_heap;
        let head = &mut owners.first;
        crate::heap::store(bin_ref.wrapping_add(2), *head as u64);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        owners.overhead = owners.overhead.saturating_add(overhead_words);
    }

    fn add_bin_vheap(&mut self, _words: u64) {}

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
        let owners = &mut self.fragment().off_heap;
        link_magic_thing(&mut owners.first, &mut owners.overhead, thing, owner);
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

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
        *term = crate::copy_term_infallible(*term, &mut dest);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TermBuilder, to_owned};
    use similar_asserts::assert_eq;

    #[test]
    fn signal_tag_distinguishes_external_messages_from_non_message_signals() {
        assert!(!sigtag::is_signal(Term::NON_VALUE.word() as usize));
        let term = Term::small(64).unwrap().word() as usize;
        assert_eq!(sigtag::op(term), sigtag::OP_RECV_MARK);
        assert!(!sigtag::is_signal(term));
        let marker = sigtag::make_tag(sigtag::OP_RECV_MARK, sigtag::TYPE_UNDEFINED, 0);
        assert!(sigtag::is_signal(marker));
    }

    /// A value type with a host structure of one word, for the tests.
    #[derive(Debug, PartialEq)]
    struct V(String);

    impl SignalHost for V {
        unsafe fn take_host(tag: usize, header: NonNull<u8>) -> Self {
            // SAFETY: the test passes the start of a live `Host`.
            let host = unsafe { header.cast::<Host>().as_ref() };
            V(format!(
                "host {} op {} from {}",
                host.payload,
                sigtag::op(tag),
                host.from.word()
            ))
        }
    }

    impl std::ops::Deref for V {
        type Target = String;
        fn deref(&self) -> &String {
            &self.0
        }
    }

    impl std::ops::DerefMut for V {
        fn deref_mut(&mut self) -> &mut String {
            &mut self.0
        }
    }

    /// A combined message (`m[0] = []`) with an inline fragment of `words`.
    fn combined_message(words: usize) -> OwnedSignal<V> {
        OwnedSignal::new_message(
            MessageWords {
                data: Some(MessageData::combined()),
                term: Term::NIL,
                token: Term::NIL,
            },
            words,
        )
    }

    /// A value-carrying signal tag for the tests.
    const SIG: usize = sigtag::make_tag(sigtag::OP_FLUSH, sigtag::TYPE_UNDEFINED, 0);

    #[test]
    fn a_dist_altact_signal_keeps_its_words_and_message_data_in_its_fragment() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let (alias, token) = (Term::small(7).unwrap(), Term::small(9).unwrap());
        let extra = sigtag::ALTACT_ALIAS | sigtag::ALTACT_TOKEN;
        let tag = sigtag::make_tag(sigtag::OP_ALTACT_MSG, sigtag::TYPE_DIST, extra);
        assert!(sigtag::is_dist_altact(tag) && sigtag::has_hfrag(tag));
        assert!(!sigtag::has_value(tag) && !sigtag::is_host(tag));
        let mut node = OwnedSignal::<V>::new_dist_altact(
            tag,
            Term::NIL,
            &[alias, token],
            dist_ext(&[131, 97, 1]),
        );
        let raw = node.raw_header().cast();
        assert_eq!(
            OwnedSignal::<V>::dist_altact_data_of(raw),
            (Term::NIL, alias, token)
        );
        // erl_proc_sig_queue.c (clear_seq_token_altact_msg): the token word after the alias.
        OwnedSignal::<V>::clear_altact_seq_token_of(raw);
        assert_eq!(
            OwnedSignal::<V>::dist_altact_data_of(raw),
            (Term::NIL, alias, Term::NIL)
        );
        // convert_prepared_sig_to_external_msg: the node becomes the external message.
        let words = OwnedSignal::<V>::dist_altact_external_words_of(raw, Term::NIL);
        node.convert_to_message(words);
        assert!(node.message_words().is_external());
        assert_eq!(
            node.message_words_mut().dist_ext_mut().unwrap().ext(),
            &[131, 97, 1]
        );
        drop(node);
        // A signal dropped before conversion releases its dist ext with it.
        let prio = sigtag::make_tag(
            sigtag::OP_ALTACT_MSG,
            sigtag::TYPE_DIST,
            sigtag::ALTACT_PRIO | sigtag::ALTACT_ALIAS,
        );
        let sender = Term::small(3).unwrap();
        let node = OwnedSignal::<V>::new_dist_altact(
            prio,
            Term::NIL,
            &[sender, alias],
            dist_ext(&[131, 97, 2]),
        );
        assert_eq!(
            OwnedSignal::<V>::dist_altact_data_of(node.raw_header().cast()),
            (sender, alias, Term::NIL)
        );
        drop(node);
    }

    /// An `ErtsDistExternal` of the encoded `bytes`, its decoded size not yet known.
    fn dist_ext(bytes: &[u8]) -> crate::dist_ext::ErtsDistExternal {
        crate::dist_ext::ErtsDistExternal {
            data: crate::dist_ext::ErtsDistExternalData::input(bytes.into()),
            flags: 0,
            connection_id: 0,
            heap_size: -1,
            dep: crate::Atom(0),
            attab: Box::default(),
            validation: None,
        }
    }

    #[test]
    fn an_unfragmented_dist_message_keeps_token_and_dist_ext_in_its_own_fragment() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut token_heap = MessageHeapBlock::with_words(3);
        let token = TermBuilder::new(&mut token_heap)
            .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
            .unwrap();
        // erl_message.c (erts_queue_dist_message): `data.heap_frag = &mp->hfrag`, the token as
        // the used words, the dist ext at `erts_get_dist_ext`.
        let mut node =
            OwnedSignal::<V>::new_dist_message(Term::NIL, token, dist_ext(&[131, 97, 7]));
        assert!(node.message_words().is_external());
        assert_eq!(
            node.message_words().data.as_ref().unwrap().header(),
            Some(erts_msg_hfrag(node.as_ptr()))
        );
        assert_eq!(node.fragment_words().map(<[u64]>::len), Some(3));
        assert_eq!(
            to_owned(node.message_words().token).unwrap(),
            to_owned(token).unwrap()
        );
        assert_eq!(
            node.message_words_mut().dist_ext_mut().unwrap().ext(),
            &[131, 97, 7]
        );
        // erts_proc_sig_decode_dist: the own fragment becomes `ERTS_MSG_COMBINED_HFRAG` and
        // the decoded buffer follows it.
        let hfrag = NodeFragment::new_message_buffer(0);
        OwnedSignal::<V>::set_decoded_dist_of(node.as_ptr(), Term::small(7).unwrap(), hfrag);
        assert!(node.message_words().combined());
        assert!(node.message_words_mut().dist_ext_mut().is_none());
        drop(node);
        // erts_cleanup_message of an undecoded message frees its dist ext.
        drop(OwnedSignal::<V>::new_dist_message(
            Term::NIL,
            Term::NIL,
            dist_ext(&[131, 97, 1]),
        ));
    }

    #[test]
    fn a_gen_exit_signal_keeps_its_data_and_token_after_the_used_words() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let reason = Term::small(9).unwrap();
        for with_token in [false, true] {
            let extra = if with_token { sigtag::ALTACT_TOKEN } else { 0 };
            let tag = sigtag::make_tag(sigtag::OP_EXIT, sigtag::TYPE_GEN_EXIT, extra);
            assert!(!sigtag::has_value(tag) && sigtag::has_hfrag(tag));
            // send_gen_exit_signal: the token tuple, then `ErtsExitSignalData` or
            // `ErtsSeqTokenExitSignalData`, then the dist ext of a reason from another node.
            let data_words = ExitSignalData::words(tag);
            assert_eq!(data_words, 4 + usize::from(with_token));
            let words = 3 + data_words + crate::dist_ext::dist_ext_words(0).unwrap();
            let mut node = OwnedSignal::<V>::new_gen_exit(tag, words);
            let mut heap = node.heap_fragment().unwrap();
            let token = TermBuilder::new(&mut heap)
                .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
                .unwrap();
            heap.set_exit_signal_data(
                ExitSignalData {
                    message: Term::NON_VALUE,
                    from: Term::NIL,
                    reason: Term::NON_VALUE,
                    reference: ExitSignalData::link(true, None),
                },
                with_token.then_some(token),
            );
            heap.place_exit_dist_ext(tag, dist_ext(&[131, 97, 9]));
            assert_eq!(heap.exit_dist_ext(tag).ext(), &[131, 97, 9]);
            let expected = if with_token { token } else { Term::NIL };
            assert_eq!(heap.exit_signal_token(tag), expected);
            // erts_proc_sig_decode_dist: the reason and message replace the non-values and the
            // dist ext copy is freed.
            heap.set_decoded_exit(tag, reason, reason, NodeFragment::new_message_buffer(0));
            // SAFETY: written by set_exit_signal_data and set_decoded_exit above.
            let data = unsafe { heap.exit_signal_data() };
            assert_eq!((data.message, data.reason), (reason, reason));
            assert!(data.normal_kills());
            // clear_seq_token_gen_exit.
            heap.clear_exit_signal_token(tag);
            assert_eq!(heap.exit_signal_token(tag), Term::NIL);
            assert_eq!(node.fragment_words().map(<[u64]>::len), Some(3));
            drop(node);
        }
        // erts_proc_sig_cleanup_non_msg_signal: an undecoded reason's dist ext goes with it.
        let tag = sigtag::make_tag(sigtag::OP_EXIT, sigtag::TYPE_GEN_EXIT, sigtag::ALTACT_TOKEN);
        let words = ExitSignalData::words(tag) + crate::dist_ext::dist_ext_words(0).unwrap();
        let mut node = OwnedSignal::<V>::new_gen_exit(tag, words);
        let mut heap = node.heap_fragment().unwrap();
        heap.set_exit_signal_data(
            ExitSignalData {
                message: Term::NON_VALUE,
                from: Term::NIL,
                reason: Term::NON_VALUE,
                reference: ExitSignalData::link(false, None),
            },
            Some(Term::NIL),
        );
        heap.place_exit_dist_ext(tag, dist_ext(&[131, 97, 4]));
        drop(node);
    }

    #[test]
    fn a_message_is_built_in_its_node() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut node = combined_message(8);
        let term = {
            let mut fragment = node.heap_fragment().expect("inline fragment");
            TermBuilder::new(&mut fragment)
                .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
                .unwrap()
        };
        assert_eq!(node.fragment_words().map(<[u64]>::len), Some(3));
        assert_eq!(OwnedSignal::attached_heap_frag_size_of(node.node.get()), 3);
        assert_eq!(node.message_words().term, Term::NIL);
        assert_eq!(
            to_owned(term).unwrap(),
            arinsal_etf::OwnedTerm::tuple(vec![
                arinsal_etf::OwnedTerm::Int(1),
                arinsal_etf::OwnedTerm::Int(2),
            ])
        );
        drop(node);
        let empty = OwnedSignal::new(SIG, V(String::from("abc")));
        assert_eq!(empty.0, "abc");
        assert!(empty.fragment_words().is_none());
        assert_eq!(empty.into_value(), V(String::from("abc")));
    }

    /// A host structure whose first words are a host node header, with a payload word after.
    #[repr(C)]
    struct Host {
        header: [u64; NODE_HEADER_BYTES / 8],
        from: Term,
        payload: u64,
    }

    #[test]
    fn a_host_node_makes_its_value_when_taken_out() {
        let mut host = Host {
            header: [0; NODE_HEADER_BYTES / 8],
            from: Term::small(5).unwrap(),
            payload: 7,
        };
        let header = NonNull::from(&mut host).cast::<u8>();
        let node = OwnedSignal::<V>::host_node(
            header,
            sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
        );
        assert!(node.is_host());
        assert_eq!(NODE_HEADER_BYTES, 4 * std::mem::size_of::<usize>());
        assert_eq!(sigtag::op(node.tag()), sigtag::OP_MONITOR);
        assert_eq!(
            node.into_value().0,
            format!("host 7 op 3 from {}", Term::small(5).unwrap().word())
        );
    }

    #[test]
    fn a_host_node_read_in_place_is_replaced_by_an_allocated_one() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut host = Host {
            header: [0; NODE_HEADER_BYTES / 8],
            from: Term::small(5).unwrap(),
            payload: 9,
        };
        let header = NonNull::from(&mut host).cast::<u8>();
        let mut node = OwnedSignal::<V>::host_node(
            header,
            sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
        );
        assert_eq!(
            node.as_str(),
            format!("host 9 op 3 from {}", Term::small(5).unwrap().word())
        );
        assert!(!node.is_host());
        node.push('!');
        assert_eq!(
            node.into_value().0,
            format!("host 9 op 3 from {}!", Term::small(5).unwrap().word())
        );
        let dropped = OwnedSignal::<V>::host_node(
            header,
            sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
        );
        drop(dropped);
    }

    #[test]
    fn a_fragment_that_is_full_refuses_more_words() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut node = OwnedSignal::with_heap_fragment(SIG, V(String::new()), 2);
        let mut fragment = node.heap_fragment().expect("inline fragment");
        assert!(fragment.alloc(2).is_some());
        assert!(fragment.alloc(1).is_none());
        assert_eq!(fragment.used(), 2);
    }

    #[test]
    fn an_unused_combined_fragment_releases_its_msg_block() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let node = OwnedSignal::with_heap_fragment(SIG, V(String::new()), 3);
        let (value, fragment) = node.split_fragment();
        assert_eq!(value, V(String::new()));
        assert!(fragment.is_none());
        let replacement = OwnedSignal::new(SIG, value);
        assert!(replacement.fragment_words().is_none());
    }

    #[test]
    fn dropping_an_undelivered_reply_releases_off_heap_refs_in_both_fragments() {
        use crate::{HeapFactory, ProcessHeap, RefcBinary};

        arinsal_alloc::typed::configure(1, 0).unwrap();
        let binary = RefcBinary::new_uninit(128);
        let witness = binary.share().unwrap();
        let mut heap = ProcessHeap::new();
        let mut factory = HeapFactory::selfcontained_message_init(8);
        let older = factory.produce(&mut heap, 8, 0, |builder| {
            builder.refc_bits(&binary, 0, 1024).unwrap()
        });
        let mut reply = factory.produce(&mut heap, 11, 262_144, |builder| {
            let newer = builder.refc_bits(&binary, 0, 1024).unwrap();
            builder.tuple2(older, newer)
        });
        let fragments = factory.trim_and_close(&mut reply);
        assert!(fragments.has_next());
        assert_eq!(witness.ref_count(), Some(4));
        let mut words = 0;
        fragments.for_each_fragment(|fragment| words += fragment.len());
        let message = OwnedSignal::<V>::new_message(
            MessageWords {
                data: Some(MessageData::heap_frag(fragments)),
                term: reply,
                token: Term::NIL,
            },
            0,
        );
        assert_eq!(
            OwnedSignal::attached_heap_frag_size_of(message.node.get()),
            words
        );
        drop(message);
        assert_eq!(witness.ref_count(), Some(2));
    }
}
