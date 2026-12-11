//! Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use super::*;
use crate::ProcRef;

/// The message copy of `enif_send` without a `msg_env`: size the term once, then
/// `erts_alloc_message_heap` on the receiver and `copy_struct_litopt`. With `try_heap` (`c_p`
/// outside an `erl_tracer` NIF) the receiver's young heap is tried first and `queue` runs
/// while the receiver's MAIN lock keeps the copy valid; otherwise the node is a combined
/// fragment for an off-heap queue and a message buffer for an on-heap one. `current` is the
/// sender when it is the receiver. Returns the words copied (`copy_sz`).
// Port of erts/emulator/beam/erl_nif.c:975-997 (enif_send, the `else` of `if (menv)`) and
// erl_message.h (erts_alloc_message_heap), OTP-29.1.1.
pub(crate) fn erts_enif_send_copy(
    rp: &ProcRef,
    current: Option<*mut Process>,
    msg: Term,
    try_heap: bool,
    queue: impl FnOnce(MessageNode, bool),
) -> usize {
    let (words, literals) = if msg.is_pointer() {
        let literals = arinsal_term::copy_literal_areas();
        (arinsal_term::size_object_litopt(msg, &literals), literals)
    } else {
        (0, arinsal_term::LiteralAreas::empty())
    };
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let mut state = rp.proc_state().load(std::sync::atomic::Ordering::Relaxed);
    if try_heap
        && let Some((mut on_heap, mut node)) =
            super::message::erts_alloc_message_heap_state(rp, current, &mut state, words)
    {
        on_heap.copy_message(&mut node, msg, words, undefined, 0, &literals);
        queue(node, true);
        drop(on_heap);
        return words;
    }
    let mut node = if state & crate::psflg::OFF_HEAP_MSGQ != 0 {
        Message::node_counted(undefined, msg, words, &literals)
    } else {
        Message::node_heap_frag(undefined, msg, words, &literals)
    };
    node.message_words_mut().set_token(undefined);
    queue(node, false);
    words
}
