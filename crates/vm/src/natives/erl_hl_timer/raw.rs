//! Port of erts/emulator/beam/erl_hl_timer.c, OTP-29.1.1.

use crate::VmError;
use crate::process::Message;
use arinsal_term::{Term, atoms};

// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: TUPLE3(tmp_hp, ...)), OTP-29.1.1.
pub(super) fn copy_timeout_tuple(reference: Term, message: Term) -> Result<Message, VmError> {
    let tmp_hp = [
        3 << 6, // make_arityval(3)
        Term::atom(atoms::TIMEOUT).word(),
        reference.word(),
        message.word(),
    ];
    Message::copy_from_timer(arinsal_term::raw::term_at(&tmp_hp, 0, 2))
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
    if let Some(scheduler) = crate::erl_init::erts_runtime().and_then(|rt| rt.scheduler().ok()) {
        scheduler.erts_start_timer_callback(timeout_ms, callback, arg);
    }
}
