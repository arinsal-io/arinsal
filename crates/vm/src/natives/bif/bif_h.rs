//! The macros of bif.h as functions: `BIF_ERROR`, `BIF_TRAP`, `ERTS_BIF_YIELD`, `BUMP_REDS`.
//!
//! Port of erts/emulator/beam/bif.h (BIF_ERROR, ERTS_BIF_PREP_ERROR, ERTS_BIF_ERROR_TRAPPED0..3,
//! ERTS_BIF_PREP_TRAP0..4, BIF_TRAP0..4, ERTS_BIF_YIELD0..4, ERTS_BIF_PREP_YIELD_RETURN_X,
//! BUMP_REDS, BUMP_ALL_REDS), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `ERTS_BIF_PREP_TRAPn(Ret, Trap, Proc, A0..)` under BEAMASM: the arguments go to `reg[0..n]`,
/// `c_p->i = beam_bif_export_trap`, `c_p->arity = n`, `c_p->freason = TRAP` and
/// `c_p->current = &Trap->info.mfa`. `beam_bif_export_trap` calls that export on schedule-in;
/// nothing here looks at the BIF that trapped.
// Port of erts/emulator/beam/bif.h:316-388 (ERTS_BIF_PREP_TRAP, ERTS_BIF_PREP_TRAP0..4) and
// jit/x86/beam_asm_global.cpp:143-154 (emit_bif_export_trap), OTP-29.1.1.
pub(crate) fn erts_bif_prep_trap(
    c_p: &mut crate::CP<'_>,
    reg: &mut [Term],
    entry: &'static arinsal_term::ExportEntry,
    args: &[Term],
) {
    let arity = args.len();
    debug_assert!(arity <= 4, "BIF_TRAP passes at most four arguments");
    erts_bif_prep_trap_export(c_p, entry, arity as u8);
    reg[..arity].copy_from_slice(args);
}

/// Prepare the trap while retaining the arguments already in the X registers.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_TRAP), OTP-29.1.1.
#[inline]
pub(crate) fn erts_bif_prep_trap_export(
    c_p: &mut crate::CP<'_>,
    entry: &'static arinsal_term::ExportEntry,
    arity: u8,
) {
    let abi = &mut c_p.heap_mut().abi;
    abi.i = crate::beam_jit_main::beam_bif_export_trap();
    abi.arity = arity;
    abi.exc.freason = arinsal_term::exc::TRAP;
    abi.current = std::ptr::from_ref(&entry.info.mfa);
}

/// `ERTS_BIF_PREP_TRAP0..4(Ret, Trap, Proc, A0..)`: prepare the trap export and return
/// `Term::NON_VALUE` without allocating a trap wrapper.
// Port of erts/emulator/beam/bif.h:339-381 (ERTS_BIF_PREP_TRAP0..4), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_bif_prep_trap_ret(
    c_p: &mut crate::CP<'_>,
    entry: &'static arinsal_term::ExportEntry,
    args: &[Term],
) -> Term {
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(c_p.process());
    erts_bif_prep_trap(c_p, reg, entry, args);
    Term::NON_VALUE
}

/// `ERTS_BIF_YIELD0..4(BIF_TRAP_EXPORT(bif), p, args..)`: `ERTS_VBUMP_ALL_REDS`, then
/// `ERTS_BIF_PREP_TRAPn` to the BIF's own export, returning `Term::NON_VALUE`.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD0..4), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_bif_yield_ret(
    c_p: &mut crate::CP<'_>,
    bif_number: usize,
    args: &[Term],
) -> Term {
    crate::bif_traps::vbump_all_reds(c_p);
    erts_bif_prep_trap_ret(c_p, crate::bif_table::trap_export(bif_number), args)
}

/// `BIF_TRAP0..4(Trap, p, A0..)`: prepare the trap export and return `THE_NON_VALUE`.
// Port of erts/emulator/beam/bif.h:392-434 (BIF_TRAP0..4), OTP-29.1.1.
pub(crate) use erts_bif_prep_trap_ret as bif_trap_export;

/// `ERTS_BIF_YIELD0..4` returning `THE_NON_VALUE` directly for `bif_table[].f` bodies.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD0..4), OTP-29.1.1.
pub(crate) use erts_bif_yield_ret as bif_yield;

/// `BIF_ERROR(c_p, freason)`: only `freason` (a cause is already in `fvalue`); `handle_error`
/// names the BIF from `c_p->current` and its arguments from the register array the BIF was
/// called with.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_error(c_p: *mut ProcessHeader, freason: u64) -> Term {
    crate::raw::beam_common_ffi::exception_fields(c_p).freason = freason;
    Term::NON_VALUE
}

/// Store the reason while preparing a BIF helper's `THE_NON_VALUE` return.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_ERROR), OTP-29.1.1.
pub(crate) fn erts_bif_prep_error(c_p: &mut crate::CP<'_>, freason: u64) -> Term {
    c_p.heap_mut().abi.exc.freason = freason;
    Term::NON_VALUE
}

/// `ERTS_BIF_ERROR_TRAPPED0..3`: restore the original BIF's export and argument
/// registers before returning `THE_NON_VALUE` with its reason.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_ERROR_TRAPPED0..3), OTP-29.1.1.
pub(crate) fn bif_error_trapped(
    c_p: &mut crate::CP<'_>,
    reg: *mut Term,
    bif: &'static arinsal_term::ExportEntry,
    args: &[Term],
    freason: u64,
) -> Term {
    let abi = &mut c_p.heap_mut().abi;
    abi.exc.freason = freason;
    abi.current = std::ptr::from_ref(&bif.info.mfa);
    for (index, arg) in args.iter().copied().enumerate() {
        crate::bif_table::set_bif_arg(reg, index, arg);
    }
    Term::NON_VALUE
}

/// `BIF_ERROR(c_p, BADARG)`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_badarg(c_p: *mut ProcessHeader) -> Term {
    bif_error(c_p, arinsal_term::exc::EXC_BADARG)
}

/// `BIF_ERROR(c_p, BADARG | EXF_HAS_EXT_INFO)` with `c_p->fvalue = cause`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_badarg_with_cause(c_p: *mut ProcessHeader, cause: Term) -> Term {
    let exc = crate::raw::beam_common_ffi::exception_fields(c_p);
    exc.fvalue = cause;
    exc.freason = arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO;
    Term::NON_VALUE
}

/// `BIF_ERROR(c_p, SYSTEM_LIMIT)`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn bif_system_limit(c_p: *mut ProcessHeader) -> Term {
    bif_error(c_p, arinsal_term::exc::EXC_SYSTEM_LIMIT)
}

/// `BUMP_REDS(p, gc)`: consume `gc` reductions from `p->fcalls`, clamping at zero.
// Port of erts/emulator/beam/bif.h:71-78 (BUMP_REDS, BEAMASM branch), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bump_reds(c_p: &mut crate::CP<'_>, gc: i32) {
    let fcalls = &mut c_p.heap_mut().abi.fcalls;
    *fcalls = fcalls.wrapping_sub(gc).max(0);
}

/// `BUMP_ALL_REDS(p)`: consume the rest of the process's reduction budget.
// Port of erts/emulator/beam/bif.h:80-83 (BUMP_ALL_REDS, BEAMASM branch), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bump_all_reds(c_p: &mut crate::CP<'_>) {
    c_p.heap_mut().abi.fcalls = 0;
}

/// `BIF_ERROR(c_p, BADARG | EXF_HAS_EXT_INFO)` with `c_p->fvalue = cause`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
pub(crate) fn badarg_ext(p: &mut crate::CP<'_>, cause: Term) -> Term {
    p.heap_mut().abi.exc.fvalue = cause;
    p.heap_mut().abi.exc.freason =
        arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO;
    Term::NON_VALUE
}

/// `ERTS_BIF_PREP_YIELD_RETURN(retval, p, value)`: `ERTS_VBUMP_ALL_REDS`, then the value
/// through `bif_return_trap/2`.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_YIELD_RETURN_X), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn erts_bif_prep_yield_return(p: &mut crate::CP<'_>, value: Term) -> Term {
    crate::bif_traps::vbump_all_reds(p);
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    erts_bif_prep_trap(
        p,
        reg,
        crate::natives::bif::bif_return_trap_export(),
        &[value, Term::atom(atoms::UNDEFINED)],
    );
    Term::NON_VALUE
}
