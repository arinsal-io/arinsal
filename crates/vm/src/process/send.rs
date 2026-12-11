//! Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.

use super::*;
use crate::ProcRef;

/// The message copy of `enif_send` without a `msg_env`: size the term once, allocate the
/// message and `copy_struct_litopt` into it. With `try_heap` (`c_p` outside an `erl_tracer`
/// NIF) the allocation is `erts_alloc_message_heap` on the receiver, which may take its MAIN
/// (`*rp_locks`, kept by the returned heap until the caller has queued the message); otherwise
/// the node is a combined fragment for an off-heap queue and a message buffer for an on-heap
/// one. The token is `am_undefined`. Returns the message, the copied term, the heap that holds
/// it and the words copied (`copy_sz`).
// Port of erts/emulator/beam/erl_nif.c:965-990 (enif_send, the `else` of `if (menv)`) and
// erl_message.h (erts_alloc_message_heap), OTP-29.1.1.
pub(crate) fn erts_enif_send_copy<'p>(
    rp: &'p ProcRef,
    rp_locks: &mut crate::ErtsProcLocks,
    msg: Term,
    try_heap: bool,
) -> (MessageNode, Term, MessageHp<'p>, usize) {
    let (sz, literals) = if msg.is_pointer() {
        let literals = arinsal_term::copy_literal_areas();
        (arinsal_term::size_object_litopt(msg, &literals), literals)
    } else {
        (0, arinsal_term::LiteralAreas::empty())
    };
    let (mut mp, mut hp) = if try_heap {
        crate::erl_message::erts_alloc_message_heap(rp, rp_locks, sz)
    } else {
        let state = rp.proc_state().read_nob();
        (
            crate::erl_message::in_message_fragment(
                sz,
                state.intersects(crate::psflg::OFF_HEAP_MSGQ),
            ),
            MessageHp::InMessage,
        )
    };
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    mp.message_words_mut().set_token(undefined);
    let (msg, _) = hp.copy_message(&mut mp, msg, sz, Term::NIL, 0, &literals);
    (mp, msg, hp, sz)
}
