//! The float to and from list and binary BIFs.
//!
//! Port of erts/emulator/beam/bif.c (do_float_to_charbuf, float_to_list_1, float_to_list_2,
//! float_to_binary_1, float_to_binary_2, list_to_float_1, string_list_to_float_1,
//! binary_to_float_1), OTP-29.1.1.

use super::bif_h::bif_badarg;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermBuilder;
use arinsal_term::atoms;

// Port of erts/emulator/beam/bif.c (do_float_to_charbuf), OTP-29.1.1.
fn float_to_charbuf(
    value: Term,
    option_list: Term,
    buffer: &mut arinsal_float::FloatBuffer,
) -> Option<&[u8]> {
    const SYS_DEFAULT_FLOAT_DECIMALS: i32 = 20;
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum FmtType {
        Legacy,
        Short,
        Fixed,
        Scientific,
    }

    let value = arinsal_term::raw::float_value(value)?;
    let mut decimals = SYS_DEFAULT_FLOAT_DECIMALS;
    let mut compact = false;
    let mut fmt_type = FmtType::Legacy;
    let mut tail = option_list;
    while let Some(cons) = arinsal_term::raw::Cons::list_val(tail) {
        let option = cons.head();
        if option == Term::atom(atoms::COMPACT) {
            compact = true;
        } else if let Ok(tuple) = arinsal_term::raw::Tuple2::try_from(option) {
            let (name, digits) = tuple.pair();
            decimals = digits.as_small()? as i32;
            if name == Term::atom(atoms::DECIMALS) {
                fmt_type = FmtType::Fixed;
            } else if name == Term::atom(atoms::SCIENTIFIC) {
                fmt_type = FmtType::Scientific;
            } else {
                return None;
            }
        } else if option == Term::atom(atoms::SHORT) {
            fmt_type = FmtType::Short;
        } else {
            return None;
        }
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return None;
    }
    if fmt_type == FmtType::Fixed {
        arinsal_float::sys_double_to_chars_fast(value, buffer, decimals, compact)
    } else if fmt_type == FmtType::Short {
        arinsal_float::d2s_buffered(value, buffer)
    } else {
        arinsal_float::sys_double_to_chars_ext(value, buffer, decimals)
    }
}

/// `float_to_list/1` and `/2`.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf, do_float_to_list), OTP-29.1.1.
pub(crate) extern "C" fn float_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value] = bif_args::<1>(reg);
    float_to_list_output(c_p, value, Term::NIL)
}

/// `float_to_list/2`.
// Port of erts/emulator/beam/bif.c (float_to_list_2), OTP-29.1.1.
pub(crate) extern "C" fn float_to_list_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value, options] = bif_args::<2>(reg);
    float_to_list_output(c_p, value, options)
}

/// `float_to_binary/1` and `/2`.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf, do_float_to_binary), OTP-29.1.1.
pub(crate) extern "C" fn float_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value] = bif_args::<1>(reg);
    float_to_binary_output(c_p, value, Term::NIL)
}

/// `float_to_binary/2`.
// Port of erts/emulator/beam/bif.c (float_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn float_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value, options] = bif_args::<2>(reg);
    float_to_binary_output(c_p, value, options)
}

/// `do_float_to_list`.
// Port of erts/emulator/beam/bif.c (do_float_to_list), OTP-29.1.1.
fn float_to_list_output(c_p: *mut ProcessHeader, value: Term, options: Term) -> Term {
    let mut buffer = arinsal_float::FloatBuffer::uninit();
    let Some(bytes) = float_to_charbuf(value, options, &mut buffer) else {
        return bif_badarg(c_p);
    };
    let p = &mut crate::CP::bif_p(c_p);
    TermBuilder::new(p.heap_mut()).bytes_to_list(bytes)
}

/// `do_float_to_binary`.
// Port of erts/emulator/beam/bif.c (do_float_to_binary), OTP-29.1.1.
fn float_to_binary_output(c_p: *mut ProcessHeader, value: Term, options: Term) -> Term {
    let mut buffer = arinsal_float::FloatBuffer::uninit();
    let Some(bytes) = float_to_charbuf(value, options, &mut buffer) else {
        return bif_badarg(c_p);
    };
    let p = &mut crate::CP::bif_p(c_p);
    TermBuilder::new(p.heap_mut()).new_binary_from_data(bytes)
}

/// `list_to_float/1`.
// Port of erts/emulator/beam/bif.c (list_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_float(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    let mut bytes = Vec::new();
    let mut tail = list;
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(tail) {
        let Some(byte) = cons.head().as_small().and_then(|n| u8::try_from(n).ok()) else {
            return bif_badarg(c_p);
        };
        bytes.push(byte);
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return bif_badarg(c_p);
    }
    parse_float(c_p, p, &bytes)
}

/// `string:list_to_float/1`.
// Port of erts/emulator/beam/bif.c:3517 (string_list_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn string_list_to_float_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    crate::natives::misc::string_list_to_float(p, list)
}

/// `binary_to_float/1`.
// Port of erts/emulator/beam/bif.c (binary_to_float_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_float(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [binary] = bif_args::<1>(reg);
    let Some(bytes) = arinsal_term::raw::BinRef::try_from(binary)
        .ok()
        .and_then(|binary| binary.bytes())
    else {
        return binary_to_float_copied(c_p, p, binary);
    };
    parse_float(c_p, p, bytes)
}

/// The rest of `erts_get_aligned_binary_bytes` for `binary_to_float_1`: a binary that starts
/// inside a byte is parsed from an aligned copy; tail bits and other terms are badarg.
#[cold]
#[inline(never)]
fn binary_to_float_copied(c_p: *mut ProcessHeader, p: &mut crate::CP<'_>, binary: Term) -> Term {
    let Some(Ok(value)) =
        arinsal_term::erl_bits::with_aligned_bytes(binary, arinsal_float::list_to_float)
    else {
        return bif_badarg(c_p);
    };
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).float(value)
}

fn parse_float(c_p: *mut ProcessHeader, p: &mut crate::CP<'_>, bytes: &[u8]) -> Term {
    let Ok(value) = arinsal_float::list_to_float(bytes) else {
        return bif_badarg(c_p);
    };
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).float(value)
}
