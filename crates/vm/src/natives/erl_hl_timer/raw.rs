//! Port of erts/emulator/beam/erl_hl_timer.c, OTP-29.1.1.

use arinsal_term::{Term, atoms};

// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: TUPLE3(tmp_hp, ...)), OTP-29.1.1.
pub(crate) fn with_timeout_tuple<R>(
    reference: Term,
    message: Term,
    f: impl FnOnce(Term) -> R,
) -> R {
    let tmp_hp = [
        3 << 6, // make_arityval(3)
        Term::atom(atoms::TIMEOUT).word(),
        reference.word(),
        message.word(),
    ];
    f(arinsal_term::raw::term_at(&tmp_hp, 0, 2))
}

/// The symbol `arinsal_term` links for `erts_start_timer_callback` (`erts_schedule_delete_node`).
/// A node released before the schedulers exist has no wheel to wait on.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    if crate::erl_process::erts_scheduler_if_started().is_some() {
        crate::erl_process::timer::erts_start_timer_callback(timeout_ms, callback, arg);
    }
}
const _: arinsal_term::raw::ErtsStartTimerCallbackFn = erts_start_timer_callback;
