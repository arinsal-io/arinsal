//! Changing the trace flags of a tracee in one session: `erlang:trace/3` on a process or a port,
//! and the `TRACE_CHANGE_STATE` signal.
//!
//! Port of erts/emulator/beam/erl_bif_trace.c (start_trace), erl_trace.c (new_tracer_ref,
//! delete_tracer_ref) and erl_proc_sig_queue.c (handle_trace_change_state), OTP-29.1.1.

use super::flags::{F_SENSITIVE, RECEIVE};
use super::raw::{self, ErtsTracer};
use super::session::ErtsTraceSession;
use super::tracee_refs::{
    TracerRefs, change_port_tracer_refs, same_trace_session, trace_ref_session,
};
use super::tracer_nif::erts_is_tracer_enabled;
use crate::{ErtsProcLocks, ErtsSchedulerData, Pid, ProcRef, Process};
use arinsal_term::Term;
use std::mem::ManuallyDrop;

/// `start_trace` on a process: the tracee is locked with `ERTS_PROC_LOCKS_ALL`, so the change is
/// not interleaved with the tracee's signal handling (which holds its main lock), and a tracee
/// that keeps a live tracer is left alone. Returns whether the change was applied.
// Port of erts/emulator/beam/erl_bif_trace.c:853-863 and 1103-1108 (erts_internal_trace_3,
// start_trace: `erts_pid2proc(p, ERTS_PROC_LOCK_MAIN, pid_spec, ERTS_PROC_LOCKS_ALL)`),
// OTP-29.1.1.
pub(crate) fn start_trace(
    process: crate::ProcPtr,
    session: &raw::SessionRef,
    pid: Pid,
    how_on: bool,
    flags: u64,
    tracer: &ErtsTracer,
) -> Option<bool> {
    crate::erts_proc_sched_data_ref(&process, |esdp| {
        process.erts_change_proc_tracee(pid, F_SENSITIVE, |tracee, locks, refs| {
            start_tracee(
                session,
                tracee.pid().into(),
                refs,
                how_on,
                flags,
                tracer,
                Some((esdp, tracee, locks)),
            )
        })
    })
    .expect("trace has scheduler data")
}

/// Change the flags of one already locked tracee. A live, distinct tracer keeps the tracee.
// Port of erts/emulator/beam/erl_bif_trace.c:824-888 (start_trace), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The process address and held locks accompany its tracee.
pub(crate) fn start_tracee(
    session: &raw::SessionRef,
    id: Term,
    refs: &mut TracerRefs,
    how_on: bool,
    flags: u64,
    tracer: &ErtsTracer,
    process: Option<(&ErtsSchedulerData, &ProcRef, ErtsProcLocks)>,
) -> bool {
    if how_on
        && let Some(reference) = refs
            .iter()
            .find(|reference| reference.session.key() == session.key() && reference.flags() != 0)
        && traced_by_other(id, &reference.tracer, tracer)
    {
        return false;
    }
    apply_session_change(refs, session.get(), how_on, flags, tracer);
    if how_on
        && flags & RECEIVE != 0
        && let Some((_, tracee, locks)) = process
    {
        // Beyond erts (docs/runtime/direct-signals.md).
        // The caller keeps both locks.
        let mut main = ManuallyDrop::new(crate::MainLock::from_held(tracee.native_abi()));
        let mut msgq = ManuallyDrop::new(crate::MsgqLock::from_held(tracee.native_abi()));
        crate::erl_proc_sig_queue::give_back_unfetched(
            &mut crate::CP::new(tracee, &mut main),
            &mut msgq,
        );
        if tracee
            .proc_state()
            .read_nob()
            .intersects(crate::psflg::MSG_SIG_IN_Q)
        {
            crate::erts_proc_notify_new_message(tracee, locks);
        }
    }
    true
}

/// `get_tracer_ref` / `new_tracer_ref` and the flag change of one session: returns the flags
/// before and whether the session still traces. A new reference goes first. A tracer that is
/// not nil replaces the reference's, also when turning flags off.
// Port of erts/emulator/beam/erl_trace.c:3680-3830, OTP-29.1.1.
pub(super) fn apply_session_change(
    refs: &mut TracerRefs,
    session: &ErtsTraceSession,
    how_on: bool,
    flags: u64,
    tracer: &ErtsTracer,
) -> (u64, bool) {
    if let Some(reference) = refs.find_mut(|reference| same_trace_session(reference, session)) {
        let before = reference.flags();
        if how_on {
            reference.set_flags(before | flags);
        } else {
            reference.set_flags(before & !flags);
        }
        if reference.flags() != 0 && !tracer.is_nil() && reference.tracer != *tracer {
            reference.tracer = tracer.clone();
        }
        return (before, reference.flags() != 0);
    }
    if how_on {
        refs.insert(trace_ref_session(session), flags, tracer.clone());
    }
    (0, how_on && flags != 0)
}

/// Configure flags on a port in one trace session.
// Port of erts/emulator/beam/erl_bif_trace.c:826-888 (start_trace port ref), OTP-29.1.1.
pub(crate) fn start_port_trace(
    session: &raw::SessionRef,
    port: &crate::port::Port,
    how_on: bool,
    flags: u64,
    tracer: &ErtsTracer,
) -> Option<bool> {
    port.is_alive().then(|| {
        change_port_tracer_refs(port, |refs| {
            start_tracee(session, port.id(), refs, how_on, flags, tracer, None)
        })
    })
}

/// Whether `pid` is already traced in `session` by a live tracer other than `tracer`.
// Port of erts/emulator/beam/erl_bif_trace.c:853-863 (start_trace), OTP-29.1.1.
fn traced_by_other(id: Term, current: &ErtsTracer, tracer: &ErtsTracer) -> bool {
    current != tracer && erts_is_tracer_enabled(current.word(), id)
}

/// Apply one ordered `TRACE_CHANGE_STATE` operation to the receiving process.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8524-8565 (handle_trace_change_state), OTP-29.1.1.
pub(crate) fn handle_trace_change_state(
    c_p: &Process,
    flags_on: u64,
    flags_off: u64,
    tracer: &ErtsTracer,
    session: &raw::SessionRef,
) {
    let session = session.get();
    c_p.change_own_tracee::<_>(F_SENSITIVE, |refs| {
        if let Some(reference) = refs.find_mut(|reference| same_trace_session(reference, session)) {
            reference.set_flags((reference.flags() | flags_on) & !flags_off);
            if !tracer.is_nil() {
                reference.tracer = tracer.clone();
            }
        } else {
            refs.insert(
                trace_ref_session(session),
                flags_on & !flags_off,
                tracer.clone(),
            );
        }
    });
}
