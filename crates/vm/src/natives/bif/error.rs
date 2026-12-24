//! The exception BIFs: `error/1,2,3`, `nif_error/1,2`, `exit/1`, `throw/1` and `raise/3`.
//!
//! Port of erts/emulator/beam/bif.c (error_1, error_2, error_3, nif_error_1, nif_error_2,
//! exit_1, throw_1, raise_3), OTP-29.1.1.

use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermBuilder;
use arinsal_term::atoms;

/// `BIF_P->fvalue = BIF_ARG_1; BIF_ERROR(BIF_P, freason)`.
// Port of erts/emulator/beam/bif.c:1436-1440,1536-1541,4132-4136
// (error_1, exit_1, throw_1), OTP-29.1.1.
#[inline(always)]
fn primary_exception(c_p: *mut ProcessHeader, reg: *mut Term, freason: u64) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason] = bif_args::<1>(reg);
    p.heap_mut().abi.exc.fvalue = reason;
    p.heap_mut().abi.exc.freason = freason;
    Term::NON_VALUE
}

/// `error/1`.
// Port of erts/emulator/beam/bif.c (error_1), OTP-29.1.1.
pub(crate) extern "C" fn error_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_ERROR)
}

/// `erlang:error/2`: retain the explicit arguments in the BIF error value.
// Port of erts/emulator/beam/bif.c (error_2), OTP-29.1.1.
pub(crate) extern "C" fn error_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason, arguments] = bif_args::<2>(reg);
    error_with_value(
        p,
        &[reason, arguments],
        arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
    )
}

/// `erlang:nif_error/1`: `error/1` for NIF stubs.
// Port of erts/emulator/beam/bif.c:1512-1516 (nif_error_1), OTP-29.1.1.
pub(crate) extern "C" fn nif_error_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_ERROR)
}

/// `erlang:nif_error/2`: `error/2` for NIF stubs.
// Port of erts/emulator/beam/bif.c:1525-1531 (nif_error_2: EXC_ERROR_2), OTP-29.1.1.
pub(crate) extern "C" fn nif_error_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason, arguments] = bif_args::<2>(reg);
    error_with_value(
        p,
        &[reason, arguments],
        arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
    )
}

/// `erlang:error/3`: use the first valid error-info map, or the error/2 form.
// Port of erts/emulator/beam/bif.c (error_3), OTP-29.1.1.
pub(crate) extern "C" fn error_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reason, arguments, options] = bif_args::<3>(reg);
    if let Some(info) = crate::exceptions::error_info_term(options) {
        error_with_value(
            p,
            &[reason, arguments, info],
            arinsal_term::exc::EXC_ERROR
                | arinsal_term::exc::EXF_ARGLIST
                | arinsal_term::exc::EXF_HAS_EXT_INFO,
        )
    } else {
        error_with_value(
            p,
            &[reason, arguments],
            arinsal_term::exc::EXC_ERROR | arinsal_term::exc::EXF_ARGLIST,
        )
    }
}

fn error_with_value(p: &mut crate::CP<'_>, values: &[Term], freason: u64) -> Term {
    let value = TermBuilder::new(p.heap_mut()).tuple(values);
    p.heap_mut().abi.exc.freason = freason;
    p.heap_mut().abi.exc.fvalue = value;
    p.heap_mut().abi.ftrace = Term::NIL;
    Term::NON_VALUE
}

/// `exit/1`.
// Port of erts/emulator/beam/bif.c (exit_1), OTP-29.1.1.
pub(crate) extern "C" fn exit_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_EXIT)
}

/// `throw/1`.
// Port of erts/emulator/beam/bif.c (throw_1), OTP-29.1.1.
pub(crate) extern "C" fn throw_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    primary_exception(c_p, reg, arinsal_term::exc::EXC_THROWN)
}

/// `erlang:raise/3` stores a sanitized `freason` and erts' internal ftrace tuple.
// Port of erts/emulator/beam/bif.c:1549-1696 (raise_3), OTP-29.1.1.
pub(crate) extern "C" fn raise_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    use arinsal_term::exc::{EXC_ERROR, EXC_EXIT, EXC_THROWN, EXF_SAVETRACE};
    let p = &mut crate::CP::bif_p(c_p);
    let [class, value, stacktrace] = bif_args::<3>(reg);
    let reason = if class == Term::atom(atoms::ERROR) {
        p.heap_mut().abi.exc.fvalue = value;
        EXC_ERROR
    } else if class == Term::atom(atoms::EXIT) {
        p.heap_mut().abi.exc.fvalue = value;
        EXC_EXIT
    } else if class == Term::atom(atoms::THROW) {
        p.heap_mut().abi.exc.fvalue = value;
        EXC_THROWN
    } else {
        return Term::atom(atoms::BADARG);
    };
    let reason = reason & !EXF_SAVETRACE;
    if crate::raw::stacktrace::raise_3_store(p.heap_mut(), reason, stacktrace).is_none() {
        return Term::atom(atoms::BADARG);
    }
    p.heap_mut().abi.exc.freason = reason;
    Term::NON_VALUE
}
