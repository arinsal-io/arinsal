//! Port events: the tracer references of a port that is closed or asked about, and the events
//! `open`, `send`, `receive`, `closed` and the like that a port reports to its tracers.
//!
//! Port of erts/emulator/beam/erl_trace.c (trace_port, trace_port_open, trace_port_send,
//! trace_port_receive), io.c (terminate_port: delete_all_trace_refs) and erl_bif_trace.c
//! (trace_info_pid on a port), OTP-29.1.1.

use super::flags::{RUNNING_PORTS, SEND, is_port_handle_traced_fl};
use super::raw::{self, ErtsTracer};
use super::tracee_refs::{
    change_port_tracer_refs, delete_unalive_port_refs, is_tracer_ref_enabled,
    may_remove_tracer_ref, snapshot_tracee_ref,
};
use super::tracer_nif::{ErtsTracerOpt, send_to_tracer_nif_raw};
use arinsal_term::{Atom, Term, atoms};
use smallvec::SmallVec;
use std::sync::atomic::Ordering;

/// The closed port's tracer references go with it (`delete_all_trace_refs` on its common part);
/// references of other tracees it traced with are dropped lazily by the enabled-checks.
// Port of erts/emulator/beam/io.c (terminate_port: delete_all_trace_refs), OTP-29.1.1.
pub(crate) fn port_closed(handle: &crate::port::Port) {
    if handle.trace_flags().load(Ordering::Relaxed) == 0 {
        return;
    }
    handle.tracee().with(*handle, |refs| {
        if !refs.is_empty() {
            refs.clear();
            handle.trace_flags().store(0, Ordering::Release);
        }
    });
}

/// Flags and tracer for an existing port, defaulting to zero and NIL for an inactive session.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_pid, `is_internal_port(pid_spec)`:
// erts_id2port_sflgs(.., ERTS_PORT_SFLGS_INVALID_LOOKUP)), OTP-29.1.1.
pub(crate) fn port_tracer_ref(session: u64, port: Term) -> Option<(u64, ErtsTracer)> {
    crate::port::port_tab_id2port_sflgs(port, crate::drv::SFLGS_INVALID_LOOKUP, |handle| {
        let found = handle.tracee().with(handle, |refs| {
            refs.iter()
                .find(|reference| reference.session.key() == session)
                .and_then(snapshot_tracee_ref)
        });
        let Some(found) = found else {
            return (0, ErtsTracer::nil());
        };
        match is_tracer_ref_enabled(
            (found.session.is_alive(), found.tracer.word()),
            port,
            None,
            ErtsTracerOpt::Enabled,
            atoms::TRACE_STATUS,
        ) {
            Some(true) => return (found.flags, found.tracer),
            None if may_remove_tracer_ref() => change_port_tracer_refs(&handle, |refs| {
                refs.retain(|tracer_ref| tracer_ref.session.key() != session);
            }),
            _ => {}
        }
        (0, ErtsTracer::nil())
    })
}

/// The `enabled` and `trace` callbacks of a port event class.
// Port of erts/emulator/beam/erl_trace.c (trace_port_open, trace_port, trace_port_receive,
// trace_port_send, trace_sched_ports_where: the TRACE_FUN_E_* and TRACE_FUN_T_* of each),
// OTP-29.1.1.
fn port_tracer_opts(class: u64) -> (ErtsTracerOpt, ErtsTracerOpt) {
    match class {
        SEND => (ErtsTracerOpt::ESend, ErtsTracerOpt::TSend),
        RUNNING_PORTS => (ErtsTracerOpt::ESchedPort, ErtsTracerOpt::TSchedPort),
        _ => (ErtsTracerOpt::EPorts, ErtsTracerOpt::TPorts),
    }
}

/// Arguments carried by the port's receive operation.
#[derive(Clone, Copy)]
pub(crate) enum PortReceive<'a> {
    Close,
    Command(&'a [u8]),
    Commandv(&'a crate::drv::ErlIOVec),
    Indexed(Atom, u32, &'a [u8]),
    Connect(Term),
}

pub(crate) fn emit_port_event(port: Term, class: u64, name: Atom, fields: &[Term]) {
    if crate::erl_process::erts_scheduler_if_started().is_none() {
        return;
    }
    crate::port::port_tab_lookup_raw(port, |handle| {
        emit_port_event_scoped(&handle, class, name, fields);
    });
}

/// `trace_port(prt, ...)`: the tracee is the port itself, which may already be out of the port
/// table while it terminates. `fields` are the message and, for a send, the receiver (for
/// `open`, the driver name).
// Port of erts/emulator/beam/erl_trace.c (trace_port, trace_port_open, trace_port_send),
// OTP-29.1.1.
pub(crate) fn emit_port_event_scoped(
    port_handle: &crate::port::Port,
    class: u64,
    name: Atom,
    fields: &[Term],
) {
    if !is_port_handle_traced_fl(port_handle, class) {
        return;
    }
    delete_unalive_port_refs(port_handle);
    let port = port_handle.id();
    let (enabled_opt, trace_opt) = port_tracer_opts(class);
    let msg = fields.first().copied().unwrap_or(Term::NIL);
    let extra = fields.get(1).copied();
    // The tracer words stay valid: changing the port's refs takes the port lock held here.
    let refs: SmallVec<[(raw::SessionRef, u64, Term); 2]> =
        port_handle.tracee().with(*port_handle, |refs| {
            refs.iter()
                .filter(|reference| reference.flags() & class != 0)
                .filter_map(|reference| {
                    let session = reference.session.reference()?;
                    Some((session, reference.flags(), reference.tracer.word()))
                })
                .collect()
        });
    for (session, flags, tracer) in refs {
        // `ref->session->send_tracing[bp_ix].on` (trace_port_send).
        if class == SEND && !session.get().send_tracing.active().on {
            continue;
        }
        let mut tnif = None;
        match is_tracer_ref_enabled(
            (session.is_alive(), tracer),
            port,
            Some(&mut tnif),
            enabled_opt,
            name,
        ) {
            Some(true) => send_to_tracer_nif_raw(
                None,
                None,
                tracer,
                flags,
                port,
                tnif,
                trace_opt,
                Term::atom(name),
                msg,
                extra,
                Term::atom(atoms::TRUE),
            ),
            Some(false) => {}
            None if may_remove_tracer_ref() => {
                let key = session.key();
                change_port_tracer_refs(port_handle, |refs| {
                    refs.retain(|tracer_ref| tracer_ref.session.key() != key);
                });
            }
            None => {}
        }
    }
}
