//! Tracer references of a tracee (a process or a port): finding them, asking the tracer whether
//! it wants an event, and removing the ones whose session or tracer is gone.
//!
//! Port of erts/emulator/beam/erl_trace.c (get_tracer_ref, get_tracer_ref_from_weak_id,
//! is_tracer_ref_enabled, erts_is_tracer_ref_proc_enabled, new_tracer_ref, delete_tracer_ref,
//! delete_unalive_trace_refs), OTP-29.1.1.

use super::ErtsTraceSession;
use super::flags::{F_SENSITIVE, trace_flags_word};
use super::raw::{self, ErtsTracer};
use super::tracer_nif::{ErtsTracerOpt, call_enabled_tracer};
use crate::{Pid, Process};
use arinsal_term::{Atom, Term, atoms};
use std::sync::atomic::Ordering;

/// `ErtsTracerRef` of a process or port in this runtime.
pub(super) type TracerRef = crate::ErtsTracerRef<ErtsTracer, raw::SessionPointer>;
pub(crate) type TracerRefs = crate::ErtsTracee<ErtsTracer, raw::SessionPointer>;
type TracerRefSnapshot = crate::TracerRefSnapshot<ErtsTracer, raw::SessionRef>;

/// `p->common.tracee.first_ref` of the tracee `p`, under its trace lock.
// Port of erts/emulator/beam/erl_trace.c (get_tracer_ref on `&p->common`), OTP-29.1.1.
pub(super) fn tracee_refs(p: &Process) -> Vec<TracerRefSnapshot> {
    if trace_flags_word(p) == 0 {
        return Vec::new();
    }
    p.snapshot_tracee()
}

/// Whether `reference` of the tracee `t_p_id` wants the event: `Some(true)` for `trace`,
/// `Some(false)` for `discard`, `None` when the reference is to be removed (its session is gone
/// or its tracer answered `remove`). A caller removes it only when it is the tracee itself, or
/// the tracee is a port, on a normal scheduler ([`may_remove_tracer_ref`]).
// Port of erts/emulator/beam/erl_trace.c (is_tracer_ref_enabled), OTP-29.1.1.
pub(super) fn is_tracer_ref_enabled(
    (alive, tracer): (bool, Term),
    t_p_id: Term,
    tnif_ret: Option<&mut Option<raw::TracerNifRef>>,
    topt: ErtsTracerOpt,
    tag: Atom,
) -> Option<bool> {
    if alive {
        let result = call_enabled_tracer(tracer, tnif_ret, topt, Term::atom(tag), t_p_id);
        if result == Term::atom(atoms::TRACE) {
            return Some(true);
        }
        if result == Term::atom(atoms::DISCARD) {
            return Some(false);
        }
    }
    None
}

// Port of erts/emulator/beam/erl_trace.c (is_tracer_ref_enabled: `esdp &&
// !ERTS_SCHEDULER_IS_DIRTY(esdp)`), OTP-29.1.1.
pub(super) fn may_remove_tracer_ref() -> bool {
    crate::erts_get_scheduler_id() != 0
}

/// The references of `c_p`, the tracee we run as, whose tracer is still there. A dead
/// tracer's reference is deleted on the spot on a normal scheduler.
// Port of erts/emulator/beam/erl_trace.c (erts_is_tracer_ref_proc_enabled with `t_p == c_p`),
// OTP-29.1.1.
fn enabled_tracee_refs(c_p: &Process) -> Vec<TracerRefSnapshot> {
    let t_p_id = c_p.id();
    let enabled = |reference: &TracerRefSnapshot| {
        reference.session.is_alive()
            && call_enabled_tracer(
                reference.tracer.word(),
                None,
                ErtsTracerOpt::Enabled,
                Term::atom(atoms::TRACE_STATUS),
                t_p_id,
            ) == Term::atom(atoms::TRACE)
    };
    let (live, dead): (Vec<_>, Vec<_>) = tracee_refs(c_p).into_iter().partition(enabled);
    if !dead.is_empty() && may_remove_tracer_ref() {
        c_p.change_own_tracee::<_>(F_SENSITIVE, |refs| {
            refs.retain(|reference| {
                !dead
                    .iter()
                    .any(|gone| gone.session.key() == reference.session.key())
            });
        });
    }
    live
}

/// `change` on the tracer references of `pid` with `ERTS_PROC_LOCKS_ALL` of it taken in erts lock
/// order from `c_p`; `None` when no live process has that pid.
// Port of erts/emulator/beam/erl_bif_trace.c:853-863 and erl_db_util.c (set_match_trace:
// `erts_pid2proc(c_p, ERTS_PROC_LOCK_MAIN, pid, ERTS_PROC_LOCKS_ALL)`), OTP-29.1.1.
pub(super) fn change_tracee_locked<R>(
    process: crate::ProcPtr,
    pid: Pid,
    change: impl FnOnce(&mut TracerRefs) -> R,
) -> Option<R> {
    process.erts_change_proc_tracee(pid, F_SENSITIVE, |_, _, refs| change(refs))
}

/// `get_tracer_ref` list of a port (`prt->common.tracee.first_ref`), read under `prt->lock`.
// Port of erts/emulator/beam/erl_trace.c:3637 (get_tracer_ref on `&prt->common`), OTP-29.1.1.
fn port_handle_tracee_refs(handle: &crate::port::Port) -> Vec<TracerRefSnapshot> {
    handle.tracee().with(*handle, |refs| {
        refs.iter().filter_map(snapshot_tracee_ref).collect()
    })
}

/// Take a counted session reference while a process or port tracee lock protects the raw link.
pub(super) fn snapshot_tracee_ref(reference: &TracerRef) -> Option<TracerRefSnapshot> {
    Some(reference.snapshot(reference.session.reference()?))
}

/// Change the tracer references of a port, drop the ones left without flags and publish the
/// summary word; `None` when no port has that id.
// Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
// erts_sum_all_trace_flags on a port common part), OTP-29.1.1.
pub(super) fn change_port_tracer_refs<R>(
    port: &crate::port::Port,
    change: impl FnOnce(&mut TracerRefs) -> R,
) -> R {
    port.tracee().with(*port, |refs| {
        let out = change(refs);
        refs.retain(|tracer_ref| tracer_ref.flags() != 0);
        let all = refs.iter().fold(0u64, |all, r| all | r.flags());
        port.trace_flags().store(
            u32::try_from(all).expect("trace flags are F_TRACE_FLAG bits below 32"),
            Ordering::Release,
        );
        out
    })
}

/// Whether one port tracer accepts sends before a message to a dead pid is built.
// Port of erts/emulator/beam/io.c:5880-5895 (driver_deliver_term) and
// erl_trace.c:3400 (erts_is_tracer_ref_proc_enabled_send), OTP-29.1.1.
pub(crate) fn is_port_tracer_ref_enabled_send(port: &crate::port::Port) -> bool {
    delete_unalive_port_refs(port);
    port_handle_tracee_refs(port).into_iter().any(|reference| {
        call_enabled_tracer(
            reference.tracer.word(),
            None,
            ErtsTracerOpt::TSend,
            Term::atom(atoms::SEND),
            port.id(),
        ) == Term::atom(atoms::TRACE)
    })
}

pub(super) fn trace_ref_session_key(reference: &TracerRefSnapshot) -> u64 {
    reference.session.key()
}

pub(super) fn same_trace_session(reference: &TracerRef, session: &ErtsTraceSession) -> bool {
    reference.session.same(session)
}

pub(super) fn trace_ref_session(session: &ErtsTraceSession) -> raw::SessionPointer {
    raw::SessionPointer::from_ref(session)
}

/// Delete clearing-session refs from one port, under its `prt->lock`.
// Port of erts/emulator/beam/erl_trace.c:3746-3765 (delete_unalive_trace_refs), OTP-29.1.1.
pub(crate) fn delete_unalive_port_refs(port: &crate::port::Port) {
    change_port_tracer_refs(port, |refs| {
        refs.retain(|reference| reference.session.is_alive());
    });
}

/// The tracer and flags reported by a trace-info RPC running in the tracee.
// Port of erts/emulator/beam/erl_bif_trace.c:1585-1650 (trace_info_tracee), OTP-29.1.1.
pub(crate) fn trace_info_tracee(process: &Process, session: u64) -> (u64, ErtsTracer) {
    enabled_tracee_refs(process)
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)
        .map_or((0, ErtsTracer::nil()), |reference| {
            (reference.flags, reference.tracer)
        })
}

/// `delete_unalive_trace_refs` of the exiting process: references of destroyed sessions go
/// before the exit continues, so no event is delivered to them from the exit path.
// Port of erts/emulator/beam/erl_trace.c:3746 (delete_unalive_trace_refs), called from
// erl_process.c:14433 (erts_continue_exit_process), OTP-29.1.1.
pub(crate) fn delete_unalive_refs(refs: &mut TracerRefs) -> i32 {
    let mut reds = 0;
    refs.retain(|tracer_ref| {
        let alive = tracer_ref.session.is_alive();
        reds += if alive { 1 } else { 11 };
        alive
    });
    reds
}

/// `get_tracer_ref(&p->common, session)`.
// Port of erts/emulator/beam/erl_trace.c (get_tracer_ref), OTP-29.1.1.
#[inline]
pub(super) fn find_session_ref(
    refs: &TracerRefs,
    session: raw::SessionPointer,
) -> Option<&TracerRef> {
    refs.iter().find(|reference| reference.session == session)
}

/// `get_tracer_ref(&c_p->common, session)` and the `flags` of the ref: a list walk under the
/// MAIN lock `c_p` holds.
// Port of erts/emulator/beam/erl_trace.c (get_tracer_ref), OTP-29.1.1.
#[inline(always)]
pub(super) fn get_tracer_ref_flags(c_p: &Process, session: raw::SessionPointer) -> Option<u64> {
    raw::with_tracee_refs(c_p, |refs| {
        refs.iter()
            .find(|tracer_ref| tracer_ref.session == session)
            .map(|tracer_ref| tracer_ref.flags())
    })
}

// Port of erts/emulator/beam/erl_trace.c:3650 (get_tracer_ref_from_weak_id), OTP-29.1.1.
pub(super) fn get_tracer_ref_from_weak_id(refs: &TracerRefs, weak_id: i64) -> Option<&TracerRef> {
    refs.iter()
        .find(|reference| reference.session.weak_id() == weak_id)
}
