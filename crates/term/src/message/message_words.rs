//! The two structures every signal node starts with: the queue link `SignalNode` and the message payload `MessageWords`.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsMessage`, `ErtsMessageRef`), OTP-29.1.1.

use super::heap_block::MessageHeapBlock;
use super::message_data::MessageData;
use super::node_fragment::NodeFragment;
use crate::Term;
use crate::raw::heap_frag::ErlHeapFragment as HeapFragment;
use std::marker::PhantomData;
use std::ptr::NonNull;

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
        self.token = crate::copy_struct(token, &mut heap, words);
        let block = heap.into_fragment();
        if let Some(mut heap_frag) = self.take_heap_frag() {
            heap_frag.prepend(block);
            self.data = Some(MessageData::heap_frag(heap_frag));
        } else {
            self.data = Some(MessageData::heap_frag(block));
        }
    }
}
