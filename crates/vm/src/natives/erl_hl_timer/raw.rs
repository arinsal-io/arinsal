//! Port of erts/emulator/beam/erl_hl_timer.c, OTP-29.1.1.

use crate::process::Message;
use arinsal_term::{Term, atoms};

// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: TUPLE3(tmp_hp, ...)), OTP-29.1.1.
pub(super) fn with_timeout_tuple(reference: Term, message: Term, f: impl FnOnce(Term)) {
    let tmp_hp = [
        3 << 6, // make_arityval(3)
        Term::atom(atoms::TIMEOUT).word(),
        reference.word(),
        message.word(),
    ];
    f(arinsal_term::raw::term_at(&tmp_hp, 0, 2));
}

/// `send_sync_info`'s `{Rref, Result}` (`tag` is `None`) or `send_async_info`'s
/// `{Tag, Tref, Result}`, built off any process heap (`write_ref_thing` + the tuple), as the
/// answering scheduler has no `c_p`.
// Port of erts/emulator/beam/erl_hl_timer.c (send_sync_info, send_async_info), OTP-29.1.1.
pub(super) fn ref_tuple_message(
    tag: Option<Term>,
    refn: [u32; 3],
    result: Term,
) -> crate::process::MessageNode {
    let mut heap = arinsal_term::VecHeap::new();
    let reference = Term::local_ref(&mut heap, refn);
    let tuple = match tag {
        Some(tag) => arinsal_term::TermBuilder::new(&mut heap).tuple(&[tag, reference, result]),
        None => arinsal_term::TermBuilder::new(&mut heap).tuple(&[reference, result]),
    }
    .expect("a small tuple fits a growable heap");
    Message::copy_from_infallible(tuple)
}

/// Start `erts_start_timer_callback` on the runtime's shared timer service.
pub(crate) fn start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    erts_start_timer_callback(timeout_ms, callback, arg);
}

/// `erts_start_timer_callback` (`erl_hl_timer.c`): the scheduler timer service invokes the raw
/// callback on its timer wheel after the requested delay. Callable from any thread, as in
/// erts, where the timer service is global state; a scheduler that has stopped runs no more
/// timers, so a request after that is dropped with the wheel.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    if let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() {
        scheduler.erts_start_timer_callback(timeout_ms, callback, arg);
    }
}
const _: arinsal_term::raw::ErtsStartTimerCallbackFn = erts_start_timer_callback;
