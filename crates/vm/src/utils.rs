//! Logger messaging of the emulator.
//!
//! Port of erts/emulator/beam/utils.c (`do_allocate_logger_message`, `do_send_logger_message`,
//! `do_send_to_logger`, `do_send_term_to_logger`, `erts_send_*_to_logger*`) and of
//! erl_trace.c (`erts_queue_error_logger_message`), OTP-29.1.1.

use crate::process::Runtime;
use arinsal_drv::utils::{do_send_logger_message, do_send_to_logger};
use arinsal_sched::Pid;
use arinsal_term::{Term, atoms};

/// Exact equality of two terms. Non-zero means equal.
// Port of erts/emulator/beam/utils.c:1125 (eq), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn eq(a: u64, b: u64) -> i32 {
    let left = crate::native_hooks::from_raw(a);
    let right = crate::native_hooks::from_raw(b);
    i32::from(arinsal_term::exact_eq(left, right))
}

/// Port of utils.c `erts_send_warning_to_logger_str`
/// (`do_send_to_logger` with `erts_error_logger_warnings`, `warning` by default).
pub(crate) fn send_warning_to_logger_str(
    _runtime: &'static Runtime,
    from: Pid,
    gleader: Term,
    text: &str,
) {
    do_send_to_logger(from.to_term(), gleader, Term::atom(atoms::WARNING), text);
}

/// Port of utils.c `erts_send_error_to_logger_str` with the caller's group leader.
pub(crate) fn send_error_to_logger_str(
    _runtime: &'static Runtime,
    from: Pid,
    gleader: Term,
    text: &str,
) {
    do_send_to_logger(from.to_term(), gleader, Term::atom(atoms::ERROR), text);
}

/// Port of utils.c `erts_send_error_to_logger_nogl`: no group leader; `from` is
/// `erts_get_current_pid()`, `None` when a port or the scheduler runs it.
pub(crate) fn send_error_to_logger_nogl(_runtime: &'static Runtime, from: Option<Pid>, text: &str) {
    arinsal_drv::utils::send_error_to_logger_nogl(from.and_then(Pid::to_term), text);
}

/// Port of utils.c `erts_send_error_term_to_logger` (`do_send_term_to_logger`): `format` is
/// the dsprintf buffer, `args` a list on the caller's live heap.
pub(crate) fn send_error_term_to_logger(
    _runtime: &'static Runtime,
    from: Pid,
    gleader: Term,
    format: &str,
    args: Term,
) {
    do_send_logger_message(
        from.to_term(),
        gleader,
        Term::atom(atoms::ERROR),
        format,
        |_| Ok(args),
    );
}

#[cfg(test)]
mod runtime_symbol_tests {
    #[test]
    fn eq_symbol_has_erts_signature() {
        let _: extern "C" fn(u64, u64) -> i32 = super::eq;
    }
}
