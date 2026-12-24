//! The BIFs that look at exports: `make_fun/3`, `is_builtin/3` and `function_exported/3`.
//!
//! Port of erts/emulator/beam/bif.c (make_fun_3, is_builtin_3, function_exported_3), OTP-29.1.1.

use super::bif_h::bif_badarg;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `make_fun/3`: `BIF_RET(ep->lambda)` of the export, made a stub when it does not exist.
// Port of erts/emulator/beam/bif.c (make_fun_3), OTP-29.1.1.
pub(crate) extern "C" fn make_fun_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module, function, arity] = bif_args::<3>(reg);
    let (Some(module), Some(function), Some(arity)) =
        (module.as_atom(), function.as_atom(), arity.as_small())
    else {
        return bif_badarg(c_p);
    };
    // `arity < 0 || arity > MAX_ARG`.
    let Ok(arity) = u32::try_from(arity) else {
        return bif_badarg(c_p);
    };
    if arity > u32::from(u8::MAX) {
        return bif_badarg(c_p);
    }
    // erts_export_get_or_make_stub, then `BIF_RET(ep->lambda)`: the export's shared literal
    // fun, built at its first request.
    arinsal_term::export_lambda(module, function, arity)
}

/// `erlang:is_builtin/3`.
// Port of erts/emulator/beam/bif.c (is_builtin_3), OTP-29.1.1.
pub(crate) extern "C" fn is_builtin_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module, function, arity] = bif_args::<3>(reg);
    let Some(arity) = arity.as_small() else {
        return bif_badarg(c_p);
    };
    if !module.is_atom() || !function.is_atom() {
        return bif_badarg(c_p);
    }
    Term::atom(
        if crate::beam_common::erts_is_builtin(module, function, arity as i32) {
            atoms::TRUE
        } else {
            atoms::FALSE
        },
    )
}

/// `erlang:function_exported/3`: the export of the active code index, plus `apply/2,3` and
/// `yield/0`, which have none.
// Port of erts/emulator/beam/bif.c (function_exported_3), OTP-29.1.1.
pub(crate) extern "C" fn function_exported_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module, function, arity] = bif_args::<3>(reg);
    if !module.is_atom() || !function.is_atom() {
        return bif_badarg(c_p);
    }
    let Some(arity) = arity.as_small() else {
        return bif_badarg(c_p);
    };
    let arity = arity as i32;
    let mfa = arinsal_term::ErtsCodeMfa {
        module,
        function,
        arity: arity as u32 as usize,
    };
    let ix = arinsal_term::code_ix::erts_active_code_ix_nob();
    let exported = crate::export::find_function(&mfa, ix).is_some()
        || crate::beam_common::erts_is_builtin(module, function, arity);
    Term::atom(if exported { atoms::TRUE } else { atoms::FALSE })
}
