//! Formatted printing of erl_printf.c.
//!
//! Port of erts/emulator/beam/erl_printf.c (erts_printf, erts_dsprintf, erts_print,
//! write_f_add_cr), OTP-29.1.1. `%T` is erl_printf_term.c's `erts_printf_term`, ported in
//! `arinsal_arith::printf_term`.

use arinsal_term::Term;
use std::io::Write;

/// `erts_dsprintf(dsbufp, "%.*T", precision, term)`: the term printed into a buffer.
// Port of erts/emulator/beam/erl_printf_term.c (erts_printf_term) through erl_printf.c
// (erts_dsprintf), OTP-29.1.1.
pub(crate) fn printf_t(term: Term, precision: i32) -> Vec<u8> {
    let mut out = Vec::new();
    arinsal_arith::printf_term::erts_printf_t(&mut out, term, precision);
    out
}

/// `erts_printf("%.*T\n", INT_MAX, term)`: `write_f_add_cr` ends the line with CR LF.
// Port of erts/emulator/beam/erl_printf.c (erts_printf, write_f_add_cr), OTP-29.1.1.
pub(crate) fn erts_printf_term_line(term: Term) {
    let mut rendered = printf_t(term, i32::MAX);
    rendered.extend_from_slice(b"\r\n");
    // `erts_printf` does not report a failed write.
    let _ = std::io::stdout().lock().write_all(&rendered);
}

/// `erts_print(ERTS_PRINT_STDOUT, NULL, ...)`: stdout through `write_f_add_cr`, which turns
/// each `\n` into CR LF.
// Port of erts/emulator/beam/erl_printf.c (erts_print, write_f_add_cr), OTP-29.1.1.
pub(crate) fn erts_print_stdout(text: &[u8]) {
    let mut out = Vec::with_capacity(text.len() + text.len() / 16);
    for &byte in text {
        if byte == b'\n' {
            out.push(b'\r');
        }
        out.push(byte);
    }
    // `erts_print` does not report a failed write.
    let _ = std::io::stdout().lock().write_all(&out);
}
