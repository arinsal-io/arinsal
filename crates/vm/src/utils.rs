//! Logger messaging of the emulator.
//!
//! Port of erts/emulator/beam/utils.c (`do_allocate_logger_message`, `do_send_logger_message`,
//! `do_send_to_logger`, `do_send_term_to_logger`, `erts_send_*_to_logger*`), OTP-29.1.1.
//! The sender of every event is `erts_get_current_pid()`: callers do not name one.

use crate::erl_trace::erts_queue_error_logger_message;
use arinsal_erts_process::sched_random::erts_sched_local_random;
use arinsal_term::message::{MessageHeap, MessageHeapBlock};
use arinsal_term::{ProcessHeap, Term, TermBuilder, TermError, atoms};
use std::sync::atomic::{AtomicU8, Ordering};

/// `saved_emu_args`: the emulator's `argv` as `early_init` received it.
// Port of erts/emulator/beam/utils.c (saved_emu_args), OTP-29.1.1.
static SAVED_EMU_ARGS: std::sync::OnceLock<Box<[String]>> = std::sync::OnceLock::new();

/// `erts_save_emu_args(argc, argv)`.
// Port of erts/emulator/beam/utils.c (erts_save_emu_args), OTP-29.1.1.
pub(crate) fn erts_save_emu_args(argv: &[String]) {
    let saved = SAVED_EMU_ARGS.set(argv.into());
    debug_assert!(saved.is_ok(), "emulator arguments saved twice");
}

/// `erts_get_emu_args`: the saved arguments, empty before `early_init`.
// Port of erts/emulator/beam/utils.c (erts_get_emu_args), OTP-29.1.1.
pub(crate) fn erts_get_emu_args() -> &'static [String] {
    SAVED_EMU_ARGS.get().map_or(&[], |args| args)
}

/// `erts_error_logger_warnings` as the letter of `+W` that selects it.
// Port of erts/emulator/beam/erl_init.c:122 and :1352, OTP-29.1.1.
static ERTS_ERROR_LOGGER_WARNINGS: AtomicU8 = AtomicU8::new(b'w');

/// Store the `+W` flag at startup.
// Port of erts/emulator/beam/erl_init.c:2350-2366 (erl_start, case 'W'), OTP-29.1.1.
pub(crate) fn set_error_logger_warnings(letter: u8) {
    ERTS_ERROR_LOGGER_WARNINGS.store(letter, Ordering::Relaxed);
}

/// The level warnings are logged with.
// Port of erts/emulator/beam/erl_init.c:122 (erts_error_logger_warnings), OTP-29.1.1.
pub(crate) fn erts_error_logger_warnings() -> Term {
    match ERTS_ERROR_LOGGER_WARNINGS.load(Ordering::Relaxed) {
        b'i' => Term::atom(atoms::INFO),
        b'e' => Term::atom(atoms::ERROR),
        _ => Term::atom(atoms::WARNING),
    }
}

/// Exact equality of two terms. Non-zero means equal.
// Port of erts/emulator/beam/utils.c:1125 (eq), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn eq(a: u64, b: u64) -> i32 {
    let left = crate::native_hooks::from_raw(a);
    let right = crate::native_hooks::from_raw(b);
    i32::from(arinsal_term::exact_eq(left, right))
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::EqFn = eq;

/// Port of utils.c `erts_send_warning_to_logger_str`.
pub(crate) fn send_warning_to_logger_str(gleader: Term, text: &str) {
    do_send_to_logger(erts_error_logger_warnings(), gleader, text);
}

/// `erts_send_warning_to_logger_nogl`: no group leader.
// Port of erts/emulator/beam/utils.c (erts_send_warning_to_logger_nogl), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_send_warning_to_logger_nogl(text: &str) {
    send_warning_to_logger_str(Term::NIL, text);
}
const _: arinsal_external::ErtsSendWarningToLoggerNoglFn = erts_send_warning_to_logger_nogl;

/// Port of utils.c `erts_send_error_to_logger_str` with the caller's group leader.
pub(crate) fn send_error_to_logger_str(gleader: Term, text: &str) {
    do_send_to_logger(Term::atom(atoms::ERROR), gleader, text);
}

/// `erts_send_error_to_logger_nogl`: no group leader.
// Port of erts/emulator/beam/utils.c (erts_send_error_to_logger_nogl), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_send_error_to_logger_nogl(text: &str) {
    send_error_to_logger_str(Term::NIL, text);
}
const _: arinsal_external::ErtsSendErrorToLoggerNoglFn = erts_send_error_to_logger_nogl;

/// Port of utils.c `erts_send_error_term_to_logger` (`do_send_term_to_logger`): `format` is
/// the dsprintf buffer, `args` a list on the caller's live heap.
pub(crate) fn send_error_term_to_logger(gleader: Term, format: &str, args: Term) {
    do_send_logger_message(Term::atom(atoms::ERROR), gleader, format, |_| args);
}

/// `do_send_to_logger`: use format `~s~n` and the text as its single argument.
// Port of erts/emulator/beam/utils.c (do_send_to_logger), OTP-29.1.1.
fn do_send_to_logger(tag: Term, gleader: Term, text: &str) {
    do_send_logger_message(tag, gleader, "~s~n", |builder| {
        let text = builder.string_to_list(text);
        builder.list_from_iter([text])
    });
}

/// Build the logger event and append it with the destination read at enqueue time.
// Port of erts/emulator/beam/utils.c (do_allocate_logger_message, do_send_logger_message),
// OTP-29.1.1.
fn do_send_logger_message(
    tag: Term,
    gleader: Term,
    format: &str,
    args: impl FnOnce(&mut TermBuilder<ProcessHeap>) -> Term,
) {
    let from = crate::erl_process::erts_get_current_pid();
    // `ts = ERTS_MONOTONIC_TO_USEC(erts_os_system_time())` (utils.c:792).
    let ts: i64 = crate::erl_time_sup::erts_os_system_time() / 1_000;
    let mut heap = ProcessHeap::with_words(format.len() * 2 + 512);
    let event = (|| {
        let mut builder = TermBuilder::new(&mut heap);
        let format = builder.string_to_list(format);
        let args = args(&mut builder);
        let time = Term::small(ts).ok_or(TermError::SystemLimit)?;
        let el_tag = if tag == Term::atom(atoms::INFO) {
            Term::atom(atoms::INFO_MSG)
        } else if tag == Term::atom(atoms::WARNING) {
            Term::atom(atoms::WARNING_MSG)
        } else {
            Term::atom(atoms::ERROR)
        };
        let mut random = || erts_sched_local_random(0);
        let md = builder.flatmap_from_pairs_with_random(
            &[
                (Term::atom(atoms::EMULATOR), Term::atom(atoms::TRUE)),
                (Term::atom(atoms::TAG), el_tag),
            ],
            &mut random,
        )?;
        let mut pairs = vec![(Term::atom(atoms::ERROR_LOGGER), md)];
        if gleader != Term::NIL {
            // `ERTS_MAKE_AM("gl")`.
            let gl = arinsal_term::global_atoms()
                .intern("gl")
                .expect("logger atom");
            pairs.push((Term::atom(gl), gleader));
        }
        if let Some(pid) = from {
            pairs.push((Term::atom(atoms::PID), pid));
        }
        pairs.push((Term::atom(atoms::TIME), time));
        let md = builder.flatmap_from_pairs_with_random(&pairs, &mut random)?;
        builder.tuple(&[Term::atom(atoms::LOG), tag, format, args, md])
    })();
    let Ok(term) = event else {
        return;
    };
    let literals = arinsal_term::copy_literal_areas();
    let words = arinsal_term::size_object_litopt(term, &literals);
    let mut message_heap = MessageHeapBlock::with_words(words);
    let term = arinsal_term::copy_struct_litopt(term, &mut message_heap, words, &literals);
    erts_queue_error_logger_message(
        from.unwrap_or(Term::NIL),
        (term, Some(MessageHeap::Heap(message_heap))),
    );
}

#[cfg(test)]
mod runtime_symbol_tests {
    #[test]
    fn eq_symbol_has_erts_signature() {
        let _: extern "C" fn(u64, u64) -> i32 = super::eq;
    }
}
