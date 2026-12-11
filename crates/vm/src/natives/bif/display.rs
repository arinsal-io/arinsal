//! The term display BIFs of bif.c.
//!
//! Port of erts/emulator/beam/bif.c (display_1, display_string_2,
//! erts_internal_term_to_string_2), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::Cons;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, global_atoms};
use std::io::Write;

/// `erlang:display/1`.
// Port of erts/emulator/beam/bif.c:4144 (display_1), OTP-29.1.1.
pub(crate) extern "C" fn display_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(display(term).word())
}

/// `erlang:display_string/2`: every failure is `BIF_ERROR(BIF_P, BADARG)`.
// Port of erts/emulator/beam/bif.c:4192 (display_string_2), OTP-29.1.1.
pub(crate) extern "C" fn display_string_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let args = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(match display_string(&args) {
        Ok(()) => crate::native_hooks::raw(Term::atom(arinsal_term::atoms::TRUE)),
        Err(()) => crate::natives::bif::bif_badarg(c_p),
    })
}

/// `erts_internal:term_to_string/2`.
// Port of erts/emulator/beam/bif.c:4156 (erts_internal_term_to_string_2), OTP-29.1.1.
pub(crate) extern "C" fn term_to_string_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term, precision] = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    let limit = if precision == Term::atom(arinsal_term::atoms::UNDEFINED) {
        i32::MAX
    } else if let Some(limit) = precision
        .as_small()
        .filter(|&n| n > 1 && n < i64::from(i32::MAX))
    {
        limit as i32
    } else {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let rendered = crate::erl_printf::printf_t(term, limit);
    crate::native_hooks::from_raw(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
            .bytes_to_list(&rendered)
            .word(),
    )
}

// Port of erts/emulator/beam/bif.c:4144 (display_1) and :4156
// (erts_internal_term_to_string_2), OTP-29.1.1.
// boot_loop2: init formats fatal boot errors before io_lib is available.
fn display(term: Term) -> Term {
    crate::erl_printf::erts_printf_term_line(term);
    Term::atom(arinsal_term::atoms::TRUE)
}

// Port of erts/emulator/beam/bif.c:4192 (display_string_2) and
// erts/emulator/beam/utils.c:2945 (erts_unicode_list_to_buf_len, erts_unicode_list_to_buf),
// OTP-29.1.1.
// boot_loop1: logger_simple_h writes directly to stdout after a boot failure.
fn display_string(args: &[Term]) -> Result<(), ()> {
    fn write_bytes(destination: &str, bytes: &[u8]) -> Result<(), ()> {
        match destination {
            "stdout" => std::io::stdout().lock().write_all(bytes),
            "stderr" => std::io::stderr().lock().write_all(bytes),
            _ => return Err(()),
        }
        .map_err(|_| ())
    }

    let destination = args[0]
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        .filter(|dest| matches!(*dest, "stdout" | "stderr"))
        .ok_or(())?;

    let string = args[1];
    if string == Term::NIL || Cons::list_val(string).is_some() {
        let mut bytes = Vec::new();
        let mut current = string;
        while current != Term::NIL {
            let cell = Cons::list_val(current).ok_or(())?;
            let codepoint = cell.head().as_small().ok_or(())?;
            let ch = u32::try_from(codepoint)
                .ok()
                .and_then(char::from_u32)
                .ok_or(())?;
            let mut buf = [0_u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            current = cell.tail();
        }
        write_bytes(destination, &bytes)
    } else if let Some(result) =
        arinsal_term::erl_bits::with_aligned_bytes(string, |bytes| write_bytes(destination, bytes))
    {
        result
    } else {
        Err(())
    }
}
