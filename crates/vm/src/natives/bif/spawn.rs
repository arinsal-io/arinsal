//! `spawn/3`, `spawn_link/3`, `spawn_opt/4`, `erts_internal:spawn_request/4` and
//! `erts_internal:spawn_request_abandon/1`.
//!
//! Port of erts/emulator/beam/bif.c (spawn_3, spawn_link_3, spawn_opt_4, spawn_opt,
//! erts_internal_spawn_request_4, spawn_request, erts_internal_spawn_request_abandon_1),
//! OTP-29.1.1.

use super::bif_h::badarg_ext;
use super::bif_h::bif_badarg;
use super::bif_h::bif_error;
use super::bif_h::erts_bif_prep_error;
use super::bif_h::erts_bif_prep_trap_ret;
use crate::natives::erl_process::CreateError;
use crate::natives::erl_process::ErlSpawnOpts;
use crate::natives::erl_process::ParseResult;
use crate::natives::erl_process::erl_create_process;
use crate::natives::erl_process::erts_parse_spawn_opts;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermBuilder;
use arinsal_term::atoms;

/// Trap a successful spawn-family result to the preloaded `erlang:delay_trap/2` export.
// Port of erts/emulator/beam/bif.c:101-104, 1018-1021, 1068-1074, 1140-1145 and
// erl_init.c:319, OTP-29.1.1.
fn modified_timing_result(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(delay) = crate::erl_init::modified_timing_delay() else {
        return value;
    };
    erts_bif_prep_trap_ret(
        p,
        crate::natives::bif::delay_trap_export(),
        &[
            value,
            Term::small(i64::try_from(delay).expect("timing delay fits a small integer"))
                .expect("timing delay fits a small integer"),
        ],
    )
}

/// `spawn/3`.
// Port of erts/emulator/beam/bif.c (spawn_3), OTP-29.1.1.
pub(crate) extern "C" fn spawn_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    let mut so = ErlSpawnOpts::new();
    match erl_create_process(p, module, function, args, &mut so) {
        Ok(pid) => modified_timing_result(p, pid),
        Err(error) => bif_error(c_p, error.into_freason()),
    }
}

/// `spawn_link/3`: `spawn/3` with `SPO_LINK` and `link` in `so.opts`.
// Port of erts/emulator/beam/bif.c (spawn_link_3), OTP-29.1.1.
pub(crate) extern "C" fn spawn_link_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    let mut so = ErlSpawnOpts::new();
    so.link = true;
    // `so.opts = CONS(&tmp_heap[0], am_link, so.opts)`: only seq_trace reads it.
    if crate::seq_trace::has_token(p.process()) {
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        so.opts = arinsal_term::TermBuilder::new(&mut heap).cons(Term::atom(atoms::LINK), so.opts);
    }
    match erl_create_process(p, module, function, args, &mut so) {
        Ok(pid) => modified_timing_result(p, pid),
        Err(error) => bif_error(c_p, error.into_freason()),
    }
}

/// `spawn_opt/4`. Fail order: bad types, then bad options; a bad option list is
/// `badarg` with `cause => badopt` whatever the MFA.
// Port of erts/emulator/beam/bif.c (spawn_opt_4), OTP-29.1.1.
pub(crate) extern "C" fn spawn_opt_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args, opts] = crate::bif_table::bif_args::<4>(reg);
    spawn_opt(p, module, function, args, opts)
}

fn spawn_opt(p: &mut crate::CP<'_>, module: Term, function: Term, args: Term, opts: Term) -> Term {
    let mut so = ErlSpawnOpts::new();
    if erts_parse_spawn_opts(&mut so, opts, None, false) != ParseResult::Ok {
        // The arity cannot exceed MAX_SMALL here, so every failure is BADARG with badopt.
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    }
    so.opts = opts;
    so.tag = Term::atom(atoms::SPAWN_REPLY);
    let pid = match erl_create_process(p, module, function, args, &mut so) {
        Ok(pid) => pid,
        Err(error) => {
            return erts_bif_prep_error(p, error.into_freason());
        }
    };
    if so.monitor.is_none() {
        return modified_timing_result(p, pid);
    }
    let result = TermBuilder::new(p.heap_mut()).tuple2(pid, so.mref);
    modified_timing_result(p, result)
}

/// `erts_internal:spawn_request/4`: the reference, or `badarg`/`badopt` as a value. The child
/// runs `erts_internal:spawn_init({M, F, A})` with `{M, F, length(A)}` as its initial call.
// Port of erts/emulator/beam/bif.c (erts_internal_spawn_request_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_spawn_request_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module, function, args, opts] = crate::bif_table::bif_args::<4>(reg);
    spawn_request(p, module, function, args, opts)
}

fn spawn_request(
    p: &mut crate::CP<'_>,
    module: Term,
    function: Term,
    args: Term,
    opts: Term,
) -> Term {
    let badarg_atom = Term::atom(atoms::BADARG);
    let (Some(m), Some(f)) = (module.as_atom(), function.as_atom()) else {
        return badarg_atom;
    };
    let Some(arity) = crate::signals::list_length(args) else {
        return badarg_atom;
    };
    let mut so = ErlSpawnOpts::new();
    let mut tag = Term::NIL;
    let error = match erts_parse_spawn_opts(&mut so, opts, Some(&mut tag), true) {
        ParseResult::NotList => return Term::atom(atoms::BADOPT),
        ParseResult::BadOpt => atoms::BADOPT,
        ParseResult::Ok => {
            // Argument list for erts_internal:spawn_init/1: [{M, F, A}].
            let init_args = {
                let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
                let mut builder = arinsal_term::TermBuilder::new(&mut heap);
                let mfa = builder.tuple3(module, function, args);
                builder.cons(mfa, Term::NIL)
            };
            so.mfa = Some((m, f, arity));
            so.r#async = true;
            so.tag = tag;
            so.opts = opts;
            match erl_create_process(
                p,
                Term::atom(atoms::ERTS_INTERNAL),
                Term::atom(atoms::SPAWN_INIT),
                init_args,
                &mut so,
            ) {
                Ok(_) => return modified_timing_result(p, so.mref),
                Err(CreateError::SystemLimit) => atoms::SYSTEM_LIMIT,
                Err(CreateError::Badarg) => {
                    // bif.c (erts_internal_spawn_request_4): ERTS_INTERNAL_ERROR.
                    arinsal_term::erts_exit(
                        arinsal_term::ExitMode::Abort,
                        "bif.c:erts_internal_spawn_request_4(): Internal error: Unexpected error from erl_create_process()",
                    );
                }
            }
        }
    };
    // send_error: `{Tag, Ref, error, Error}` to the caller unless SPO_NO_EMSG.
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    if !so.no_emsg {
        crate::natives::erl_process::erts_send_local_spawn_reply(
            p,
            None,
            tag,
            reference,
            Term::atom(error),
            Term::NIL,
        );
    }
    reference
}

/// `spawn_request_abandon/1`.
// Port of erts/emulator/beam/bif.c (spawn_request_abandon_1), OTP-29.1.1.
pub(crate) extern "C" fn spawn_request_abandon_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [id] = crate::bif_table::bif_args::<1>(reg);
    if id.local_ref_numbers().is_none() {
        // is_not_internal_ref: `badarg` for a non-reference, otherwise not an outstanding
        // spawn_request of this process.
        if id.classify() != arinsal_term::TermKind::Ref {
            return bif_badarg(c_p);
        }
        return Term::atom(atoms::FALSE);
    }
    // A local request has completed when spawn_request returned; only a distributed one
    // has a spawn-pending monitor in the process monitor tree.
    Term::atom(if crate::dist::spawn_request_abandon(p, id) {
        atoms::TRUE
    } else {
        atoms::FALSE
    })
}
