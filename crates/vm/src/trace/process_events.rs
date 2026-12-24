//! Events of a process: being scheduled in and out, the `procs` events and garbage collection.
//!
//! Port of erts/emulator/beam/erl_trace.c (trace_sched, trace_proc, trace_gc,
//! trace_sched_session) and erl_process.c (trace_schedule_in), OTP-29.1.1.

use super::flags::{GC, PROCS, RUNNING_PROCS, is_traced_word};
use super::raw;
use super::tracee_refs::{TracerRef, is_tracer_ref_enabled, may_remove_tracer_ref};
use super::tracer_nif::{ErtsTracerOpt, send_to_tracer_nif_raw};
use crate::Process;
use arinsal_term::{Atom, Term, atoms};
use std::ptr::NonNull;

/// `trace_sched`: a schedule event for the process whose MAIN lock the caller holds.
// Port of erts/emulator/beam/erl_trace.c (trace_sched), OTP-29.1.1.
pub(crate) fn trace_sched(tracee: crate::ProcPtr, flags: u64, what: Atom) {
    raw::for_each_tracer_ref(&tracee, |reference| {
        reference.flags() & flags != 0 && trace_sched_session(tracee, what, reference)
    });
}

/// Whether `c_p` is traced for being scheduled (`ERTS_IS_P_TRACED_FL(c_p, F_TRACE_SCHED_PROCS)`).
#[inline(always)]
pub(crate) fn is_virtual_sched_traced(c_p: &crate::CP<'_>) -> bool {
    is_traced_word(c_p.process().erts_trace_flags(), RUNNING_PROCS)
}

/// Virtual scheduling around a driver call made by the process itself: only `running_procs`
/// sees it, `running` does not.
// Port of erts/emulator/beam/io.c (try_imm_drv_call, finalize_imm_drv_call) and
// erl_bif_port.c (open_port): `if (ERTS_IS_P_TRACED_FL(p, F_TRACE_SCHED_PROCS))
// trace_sched(p, ERTS_PROC_LOCK_MAIN, what, F_TRACE_SCHED_PROCS)`, OTP-29.1.1.
#[inline(always)]
pub(crate) fn trace_virtual_sched(c_p: &crate::CP<'_>, what: Atom) {
    if is_virtual_sched_traced(c_p) {
        trace_sched(c_p.proc_ptr(), RUNNING_PROCS, what);
    }
}

/// Check a schedule-in ref's status before selecting its event, including call-only refs.
// Port of erts/emulator/beam/erl_process.c:10521 (trace_schedule_in:
// erts_is_tracer_ref_proc_enabled), OTP-29.1.1.
pub(crate) fn trace_sched_in(tracee: crate::ProcPtr, flags: u64, what: Atom) {
    let id = tracee.pid().into();
    raw::for_each_tracer_ref(&tracee, |reference| {
        match is_tracer_ref_enabled(
            (reference.session.is_alive(), reference.tracer.word()),
            id,
            None,
            ErtsTracerOpt::Enabled,
            atoms::TRACE_STATUS,
        ) {
            Some(true) => {
                reference.flags() & flags != 0 && trace_sched_session(tracee, what, reference)
            }
            Some(false) => false,
            None => may_remove_tracer_ref(),
        }
    });
}

/// Returns whether the reference is to be removed.
// Port of erts/emulator/beam/erl_trace.c (trace_sched_session), OTP-29.1.1.
fn trace_sched_session(tracee: crate::ProcPtr, what: Atom, reference: &TracerRef) -> bool {
    if reference.tracer.is_nil() {
        return false;
    }
    let id = tracee.pid().into();
    let tracer = reference.tracer.word();
    let mut tnif = None;
    match is_tracer_ref_enabled(
        (reference.session.is_alive(), tracer),
        id,
        Some(&mut tnif),
        ErtsTracerOpt::ESchedProc,
        what,
    ) {
        Some(true) => {}
        Some(false) => return false,
        None => return may_remove_tracer_ref(),
    }
    let current = tracee.as_non_null();
    let mfa = if !tracee
        .proc_state()
        .read_nob()
        .intersects(crate::psflg::EXITING)
    {
        raw::running_mfa(current)
    } else {
        None
    };
    send_to_tracer_nif_raw(
        Some(current),
        Some(tracee.process()),
        tracer,
        reference.flags(),
        id,
        tnif,
        ErtsTracerOpt::TSchedProc,
        Term::atom(what),
        mfa.unwrap_or_else(|| Term::small(0).expect("small zero")),
        None,
        Term::atom(atoms::TRUE),
    );
    false
}

/// Emit a process event to the live tracee refs under MAIN.
// Port of erts/emulator/beam/erl_trace.c (trace_proc), OTP-29.1.1.
pub(crate) fn trace_proc(tracee: &crate::Process, what: Atom, fields: &[Term]) {
    if !is_traced_word(tracee.erts_trace_flags(), PROCS) {
        return;
    }
    let id = tracee.pid().into();
    raw::for_each_tracer_ref(tracee, |reference| {
        let flags = reference.flags();
        if flags & PROCS == 0 {
            return false;
        }
        let tracer = reference.tracer.word();
        let mut tnif = None;
        if is_tracer_ref_enabled(
            (reference.session.is_alive(), tracer),
            id,
            Some(&mut tnif),
            ErtsTracerOpt::EProcs,
            what,
        ) == Some(true)
        {
            send_to_tracer_nif_raw(
                None,
                Some(tracee),
                tracer,
                flags,
                id,
                tnif,
                ErtsTracerOpt::TProcs,
                Term::atom(what),
                fields.first().copied().unwrap_or(Term::NIL),
                fields.get(1).copied(),
                Term::atom(atoms::TRUE),
            );
        }
        false
    });
}

/// Report `{what, msg}` of a collection of `c_p`.
// Port of erts/emulator/beam/erl_trace.c (trace_gc), OTP-29.1.1.
pub(crate) fn trace_gc(c_p: &Process, what: Atom, msg: Term) {
    let delay = crate::erts_thr_progress_unmanaged_delay();
    let id = c_p.pid().into();
    raw::for_each_tracer_ref(c_p, |reference| {
        if reference.flags() & GC == 0 {
            return false;
        }
        let tracer = reference.tracer.word();
        let mut tnif = None;
        match is_tracer_ref_enabled(
            (reference.session.is_alive(), tracer),
            id,
            Some(&mut tnif),
            ErtsTracerOpt::EGc,
            what,
        ) {
            Some(true) => {
                send_to_tracer_nif_raw(
                    Some(NonNull::from(c_p)),
                    Some(c_p),
                    tracer,
                    reference.flags(),
                    id,
                    tnif,
                    ErtsTracerOpt::TGc,
                    Term::atom(what),
                    msg,
                    None,
                    Term::atom(atoms::TRUE),
                );
                false
            }
            Some(false) => false,
            None => may_remove_tracer_ref(),
        }
    });
    delay.continue_();
}
