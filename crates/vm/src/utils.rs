//! Logger messaging and term building of the emulator.
//!
//! Port of erts/emulator/beam/utils.c (`do_allocate_logger_message`, `do_send_logger_message`,
//! `do_send_to_logger`, `do_send_term_to_logger`, `erts_send_*_to_logger*`, `erts_bld_uint`,
//! `erts_bld_sint64`, `erts_bld_tuplev`, `erts_bld_list`, `erts_bld_2tup_list`,
//! `buf_to_intlist`, `erts_bld_string`), OTP-29.1.1.
//! The sender of every event is `erts_get_current_pid()`: callers do not name one.

use crate::erl_trace::erts_queue_error_logger_message;
use arinsal_erts_process::sched_random::erts_sched_local_random;
use arinsal_term::message::{MessageHeap, MessageHeapBlock};
use arinsal_term::{HeapAlloc, HeapReservation, ProcessHeap, Term, TermBuilder, TermError, atoms};
use std::sync::atomic::{AtomicU8, Ordering};

mod raw;
pub(crate) use raw::erts_save_emu_args;

/// `erts_unicode_list_to_buf`: the characters of a list as text, at most `max_chars` of them.
/// `Err(())` for an improper list or an invalid codepoint (`-1`); a longer list is cut (`-2`).
// Port of erts/emulator/beam/utils.c:2862 (erts_unicode_list_to_buf), OTP-29.1.1.
pub(crate) fn erts_unicode_list_to_buf(mut list: Term, max_chars: usize) -> Result<String, ()> {
    let mut text = String::new();
    let mut remaining = max_chars;
    loop {
        if list == Term::NIL {
            return Ok(text);
        }
        let cell = arinsal_term::raw::Cons::list_val(list).ok_or(())?;
        if remaining == 0 {
            return Ok(text);
        }
        remaining -= 1;
        let codepoint = cell.head().as_small().ok_or(())?;
        let ch = u32::try_from(codepoint)
            .ok()
            .and_then(char::from_u32)
            .ok_or(())?;
        text.push(ch);
        list = cell.tail();
    }
}

/// `erts_get_emu_args`: build the saved emulator argv as a list of byte lists.
// Port of erts/emulator/beam/utils.c (erts_get_emu_args), OTP-29.1.1.
pub(crate) fn erts_get_emu_args(p: &mut crate::CP<'_>) -> Term {
    let args = raw::saved_emu_args();
    let words = 2 * (args.no_bytes() + args.args().len());
    let mut hp = HeapReservation::new(p.heap_mut(), words);
    let mut builder = TermBuilder::new(&mut hp);
    let mut result = Term::NIL;
    for arg in args.args().iter().rev() {
        let arg = bld_bytes_list(&mut builder, arg.as_bytes(), Term::NIL);
        result = builder.cons(arg, result);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    result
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

// `eq` (utils.c:1125), the exact equality BeamAsm calls, is `arinsal_term::raw::eq`.
const _: arinsal_beamasm::common::beam_jit_common_hpp::EqFn = arinsal_term::raw::eq;

/// Port of utils.c `erts_send_warning_to_logger_str`.
pub(crate) fn send_warning_to_logger_str(gleader: Term, text: &str) {
    do_send_to_logger(erts_error_logger_warnings(), gleader, text.as_bytes());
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
    do_send_to_logger(Term::atom(atoms::ERROR), gleader, text.as_bytes());
}

/// `erts_send_error_to_logger(gleader, dsbuf)`: the text with the caller's group leader.
// Port of erts/emulator/beam/utils.c (erts_send_error_to_logger), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_send_error_to_logger(gleader: Term, text: &str) {
    send_error_to_logger_str(gleader, text);
}
const _: arinsal_beamops::ErtsSendErrorToLoggerFn = erts_send_error_to_logger;

/// `erts_send_error_to_logger_nogl`: no group leader.
// Port of erts/emulator/beam/utils.c (erts_send_error_to_logger_nogl), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_send_error_to_logger_nogl(text: &str) {
    send_error_to_logger_bytes_nogl(text.as_bytes());
}
const _: arinsal_external::ErtsSendErrorToLoggerNoglFn = erts_send_error_to_logger_nogl;

/// Send the `erts_dsprintf` buffer bytes to the logger with no group leader.
// Port of erts/emulator/beam/utils.c (erts_send_error_to_logger_nogl), OTP-29.1.1.
pub(crate) fn send_error_to_logger_bytes_nogl(text: &[u8]) {
    do_send_to_logger(Term::atom(atoms::ERROR), Term::NIL, text);
}

/// Port of utils.c `erts_send_error_term_to_logger` (`do_send_term_to_logger`): `format` is
/// the dsprintf buffer, `args` a list on the caller's live heap.
pub(crate) fn send_error_term_to_logger(gleader: Term, format: &str, args: Term) {
    do_send_logger_message(Term::atom(atoms::ERROR), gleader, format, |_| args);
}

/// `do_send_to_logger`: use format `~s~n` and the text as its single argument.
// Port of erts/emulator/beam/utils.c (do_send_to_logger), OTP-29.1.1.
fn do_send_to_logger(tag: Term, gleader: Term, text: &[u8]) {
    do_send_logger_message(tag, gleader, "~s~n", |builder| {
        let text = builder.bytes_to_list(text);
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
        Ok::<_, arinsal_term::TermError>(builder.tuple5(
            Term::atom(atoms::LOG),
            tag,
            format,
            args,
            md,
        ))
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

/// Heap words required by `erts_bld_uint` for an unsigned 64-bit value.
// Port of erts/emulator/beam/utils.c (erts_bld_uint), OTP-29.1.1.
#[inline]
pub(crate) fn uint_words(value: u64) -> usize {
    2 * usize::from(value > arinsal_term::MAX_SMALL as u64)
}

/// Heap words required by `erts_bld_sint64` for a signed 64-bit value.
// Port of erts/emulator/beam/utils.c (erts_bld_sint64), OTP-29.1.1.
#[inline]
pub(crate) fn sint_words(value: i64) -> usize {
    2 * usize::from(Term::small(value).is_none())
}

/// Build a Unicode codepoint list onto `Term::NIL` using `2 * text.chars().count()` words.
// Port of erts/emulator/beam/utils.c (buf_to_intlist / erts_bld_string), OTP-29.1.1.
pub(crate) fn bld_char_list<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    text: &str,
) -> Term {
    let mut list = Term::NIL;
    for ch in text.chars().rev() {
        list = builder.cons(Term::make_small(ch as i64), list);
    }
    list
}

/// Prepend byte-valued small integers onto `tail` using `2 * bytes.len()` words.
// Port of erts/emulator/beam/utils.c (buf_to_intlist), OTP-29.1.1.
pub(crate) fn bld_bytes_list<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    bytes: &[u8],
    mut tail: Term,
) -> Term {
    for &byte in bytes.iter().rev() {
        tail = builder.cons(Term::make_small(i64::from(byte)), tail);
    }
    tail
}

/// Prepend `{key, value}` onto `tail` using `5` words (`TUPLE2` + `CONS`).
// Port of erts/emulator/beam/utils.c (erts_bld_2tup_list), OTP-29.1.1.
#[inline]
pub(crate) fn bld_kv_cons<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    key: Term,
    value: Term,
    tail: Term,
) -> Term {
    let pair = builder.tuple2(key, value);
    builder.cons(pair, tail)
}

/// Build a tuple directly in reserved heap words without a `Result` error path.
// Port of erts/emulator/beam/utils.c (erts_bld_tuplev), OTP-29.1.1.
pub(crate) fn bld_tuple<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    elems: &[Term],
) -> Term {
    builder.tuple(elems)
}

/// `erts_bld_uint` on the process heap: a small, or a bignum when it does not fit.
// Port of erts/emulator/beam/utils.c (erts_bld_uint), OTP-29.1.1.
pub(crate) fn non_neg(p: &mut crate::CP<'_>, value: u64) -> Term {
    if let Ok(value) = i64::try_from(value)
        && let Some(term) = Term::small(value)
    {
        return term;
    }
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).int_from_u64(value)
}

/// `erts_bld_tuplev` on the process heap.
// Port of erts/emulator/beam/utils.c (erts_bld_tuplev), OTP-29.1.1.
pub(crate) fn tuple(p: &mut crate::CP<'_>, terms: &[Term]) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    bld_tuple(&mut TermBuilder::new(&mut heap), terms)
}

/// `erts_bld_list` on the process heap.
// Port of erts/emulator/beam/utils.c (erts_bld_list), OTP-29.1.1.
pub(crate) fn cons_list(p: &mut crate::CP<'_>, terms: &[Term]) -> Term {
    let mut list = Term::NIL;
    for term in terms.iter().rev() {
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        list = TermBuilder::new(&mut heap).cons(*term, list);
    }
    list
}

#[cfg(test)]
mod runtime_symbol_tests {
    use arinsal_term::Term;

    #[test]
    fn eq_symbol_has_erts_signature() {
        let _: extern "C" fn(Term, Term) -> i32 = arinsal_term::raw::eq;
    }
}
