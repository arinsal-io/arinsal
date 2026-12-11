//! The `re` BIFs of erl_bif_re.c.
//!
//! Port of erts/emulator/beam/erl_bif_re.c (re_version_0, re_compile_1, re_compile_2,
//! re_inspect_2, re_import_1, re_run, re_run_2, re_run_3, re_internal_run_4,
//! re_match_trap), OTP-29.1.1. Each BIF is `bif_table[].f` with `(c_p, reg, I)`.
//! The PCRE2 restart state lives in a magic binary; `re:run` traps through the
//! ordinary `erlang:re_run_trap/3` bif_table export.

use crate::bif_table::bif_args;
use crate::natives::bif::{bif_badarg, bif_badarg_with_cause, bif_system_limit, bif_trap_export};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, Term, TermError, atoms};

const CONTEXT_REDS: i32 = 4_000;

static RE_RUN_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static RE_GRUN_EXPORT: crate::export::ExportPtr = crate::export::ExportPtr::new();
static RE_URUN_EXPORT: crate::export::ExportPtr = crate::export::ExportPtr::new();
static RE_UCOMPILE_EXPORT: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// Initialize the regex module's continuation and export entries.
// Port of erts/emulator/beam/erl_bif_re.c:220-224 (`erts_init_bif_re`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &RE_RUN_TRAP_EXPORT,
        "erlang",
        "re_run_trap",
        3,
        crate::bif_table::bif!(re_run_trap_3),
    );
    crate::export::export_put_into(&RE_GRUN_EXPORT, "re", "grun", 3);
    crate::export::export_put_into(&RE_URUN_EXPORT, "re", "urun", 3);
    crate::export::export_put_into(&RE_UCOMPILE_EXPORT, "re", "ucompile", 2);
}

fn re_run_trap_export() -> &'static arinsal_term::ExportEntry {
    RE_RUN_TRAP_EXPORT.get()
}

fn re_grun_export() -> &'static arinsal_term::ExportEntry {
    RE_GRUN_EXPORT.get()
}

fn re_urun_export() -> &'static arinsal_term::ExportEntry {
    RE_URUN_EXPORT.get()
}

fn re_ucompile_export() -> &'static arinsal_term::ExportEntry {
    RE_UCOMPILE_EXPORT.get()
}

/// `re:run/2`.
// Port of erts/emulator/beam/erl_bif_re.c (re_run_2), OTP-29.1.1.
pub(crate) extern "C" fn re_run_2(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr) -> Term {
    let [subject, pattern] = bif_args::<2>(reg);
    crate::native_hooks::from_raw(run(c_p, i, "run", &[subject, pattern], None))
}

/// `re:run/3`.
// Port of erts/emulator/beam/erl_bif_re.c (re_run_3), OTP-29.1.1.
pub(crate) extern "C" fn re_run_3(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr) -> Term {
    let [subject, pattern, options] = bif_args::<3>(reg);
    crate::native_hooks::from_raw(run(c_p, i, "run", &[subject, pattern, options], None))
}

/// `re:internal_run/4`.
// Port of erts/emulator/beam/erl_bif_re.c (re_internal_run_4), OTP-29.1.1.
pub(crate) extern "C" fn re_internal_run_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [subject, pattern, options, first] = bif_args::<4>(reg);
    crate::native_hooks::from_raw(run(
        c_p,
        i,
        "internal_run",
        &[subject, pattern, options, first],
        None,
    ))
}

/// `erlang:re_run_trap/3`.
// Port of erts/emulator/beam/erl_bif_re.c (re_match_trap), OTP-29.1.1.
pub(crate) extern "C" fn re_run_trap_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [subject, pattern, restart] = bif_args::<3>(reg);
    crate::native_hooks::from_raw(run(
        c_p,
        i,
        "run",
        &[subject, pattern, restart],
        Some(restart),
    ))
}

/// Runs the PCRE2 slice and reports its BIF result through the ordinary native ABI.
// Port of erts/emulator/beam/erl_bif_re.c (re_run), OTP-29.1.1.
fn run(
    c_p: *mut ProcessHeader,
    _i: ErtsCodePtr,
    name: &str,
    args: &[Term],
    restart: Option<Term>,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let reds_initial = p.heap().abi.fcalls.clamp(1, CONTEXT_REDS);
    let loop_limit = arinsal_re::loop_limit_for_reductions(reds_initial);
    let result = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        let options = if restart.is_none() {
            match arinsal_re::parse_options_term(args.get(2).copied().unwrap_or(Term::NIL)) {
                Ok(options) => Some(options),
                Err(TermError::SystemLimit) => return bif_system_limit(c_p).tagged_word(),
                Err(_) => {
                    return bif_badarg_with_cause(c_p, Term::atom(atoms::BADOPT)).tagged_word();
                }
            }
        } else {
            None
        };
        arinsal_re::run_slice_or_global(&mut heap, name, args, restart, loop_limit, options)
    };
    let dispatch = match result {
        Ok(dispatch) => dispatch,
        Err(error) => {
            return term_error(c_p, error);
        }
    };

    match dispatch {
        arinsal_re::RunDispatch::Run { progress, loops } => {
            let reductions =
                (loops / arinsal_re::LOOP_FACTOR as u64).min(u64::from(u32::MAX)) as u32;
            crate::natives::bif::bump_reds(p, reductions.min(i32::MAX as u32) as i32);
            match progress {
                arinsal_re::Progress::Done(value) => crate::native_hooks::raw(value),
                arinsal_re::Progress::Yield(restart) => {
                    crate::bif_traps::vbump_all_reds(p);
                    bif_trap_export(p, re_run_trap_export(), &[args[0], args[1], restart])
                        .tagged_word()
                }
            }
        }
        arinsal_re::RunDispatch::Global(arinsal_re::GlobalRun::Return(value)) => {
            crate::native_hooks::raw(value)
        }
        arinsal_re::RunDispatch::Global(arinsal_re::GlobalRun::UnicodeTrap) => bif_trap_export(
            p,
            re_urun_export(),
            &[args[0], args[1], args.get(2).copied().unwrap_or(Term::NIL)],
        )
        .tagged_word(),
        arinsal_re::RunDispatch::Global(arinsal_re::GlobalRun::Trap { pattern, options }) => {
            bif_trap_export(p, re_grun_export(), &[args[0], pattern, options]).tagged_word()
        }
    }
}

#[cold]
#[inline(never)]
fn term_error(c_p: *mut ProcessHeader, error: TermError) -> u64 {
    match error {
        TermError::SystemLimit => bif_system_limit(c_p).tagged_word(),
        _ => bif_badarg(c_p).tagged_word(),
    }
}

/// `re:version/0`.
// Port of erts/emulator/beam/erl_bif_re.c (re_version_0), OTP-29.1.1.
pub(crate) extern "C" fn re_version_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    crate::native_hooks::from_raw(match arinsal_re::version(&mut heap) {
        Ok(value) => crate::native_hooks::raw(value),
        Err(error) => term_error(c_p, error),
    })
}

/// `re:compile/1`.
// Port of erts/emulator/beam/erl_bif_re.c (re_compile_1), OTP-29.1.1.
pub(crate) extern "C" fn re_compile_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [pattern] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(compile(c_p, i, pattern, Term::NIL))
}

/// `re:compile/2`.
// Port of erts/emulator/beam/erl_bif_re.c (re_compile_2), OTP-29.1.1.
pub(crate) extern "C" fn re_compile_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let [pattern, options] = bif_args::<2>(reg);
    crate::native_hooks::from_raw(compile(c_p, i, pattern, options))
}

/// `re:inspect/2`.
// Port of erts/emulator/beam/erl_bif_re.c (re_inspect_2), OTP-29.1.1.
pub(crate) extern "C" fn re_inspect_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = bif_args::<2>(reg);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    crate::native_hooks::from_raw(match arinsal_re::inspect(&mut heap, &args) {
        Ok(value) => crate::native_hooks::raw(value),
        Err(error) => term_error(c_p, error),
    })
}

/// `re:import/1`.
// Port of erts/emulator/beam/erl_bif_re.c (re_import_1), OTP-29.1.1.
pub(crate) extern "C" fn re_import_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = bif_args::<1>(reg);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    crate::native_hooks::from_raw(match arinsal_re::import(&mut heap, &args) {
        Ok(value) => crate::native_hooks::raw(value),
        Err(error) => term_error(c_p, error),
    })
}

fn compile(c_p: *mut ProcessHeader, _i: ErtsCodePtr, pattern: Term, options: Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let parsed_options = match arinsal_re::parse_options_term(options) {
        Ok(parsed_options) => parsed_options,
        Err(TermError::SystemLimit) => return bif_system_limit(c_p).tagged_word(),
        Err(_) => return bif_badarg_with_cause(c_p, Term::atom(atoms::BADOPT)).tagged_word(),
    };
    match arinsal_re::compile_traps_to_ucompile(pattern, &parsed_options) {
        Ok(true) => bif_trap_export(p, re_ucompile_export(), &[pattern, options]).tagged_word(),
        Ok(false) => {
            let mut heap = ProcessHeapHandle(p.heap_mut());
            match arinsal_re::compile(&mut heap, &[pattern, options], parsed_options) {
                Ok(value) => crate::native_hooks::raw(value),
                Err(error) => term_error(c_p, error),
            }
        }
        Err(_) => bif_badarg_with_cause(c_p, Term::atom(atoms::BADOPT)).tagged_word(),
    }
}
