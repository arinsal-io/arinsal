//! Message events: `send` and `receive` with their event patterns, and sequential trace output.
//!
//! Port of erts/emulator/beam/erl_trace.c (trace_send, trace_send_session, trace_receive,
//! trace_receive_session, seq_trace_output_generic), erl_bif_trace.c (stage_trace_event_pattern,
//! consolidate_event_tracing) and erl_trace.h (ErtsTracingEvent), OTP-29.1.1.

use super::flags::{RECEIVE, SEND, SILENT};
use super::raw;
use super::session::{ErtsTraceSession, session_object};
use super::tracee_refs::{is_tracer_ref_enabled, may_remove_tracer_ref};
use super::tracer_nif::{ErtsTracerOpt, send_to_tracer_nif_raw};
use crate::{Pid, Process};
use arinsal_term::{Term, VecHeap, atoms, copy_term};
use std::ptr::NonNull;

/// `ErtsTracingEvent`: the state of a session's `send` or `receive` trace event pattern.
// Port of erts/emulator/beam/erl_trace.h (ErtsTracingEvent), OTP-29.1.1.
pub(super) struct ErtsTracingEvent {
    pub(super) on: bool,
    pub(super) match_spec: Option<crate::db::match_spec::MatchProgram>,
}

impl ErtsTracingEvent {
    pub(super) const fn new(on: bool) -> Self {
        Self {
            on,
            match_spec: None,
        }
    }
}

/// The `send_tracing` or `receive_tracing` of `session` for `event`.
fn tracing_events(session: &ErtsTraceSession, event: arinsal_term::Atom) -> &raw::TracingEvents {
    if event == atoms::SEND {
        &session.send_tracing
    } else {
        debug_assert!(event == atoms::RECEIVE);
        &session.receive_tracing
    }
}

/// Stage the send or receive trace event pattern: `set_event_trace` when `on`, otherwise
/// `clear_event_trace`.
// Port of erts/emulator/beam/erl_bif_trace.c (stage_trace_event_pattern, set_event_trace,
// clear_event_trace), OTP-29.1.1.
pub(crate) fn stage_trace_event_pattern(
    session: &raw::SessionRef,
    event: arinsal_term::Atom,
    match_spec: Option<crate::db::match_spec::MatchProgram>,
    on: bool,
) {
    tracing_events(session.get(), event).set_staging(ErtsTracingEvent { on, match_spec });
}

/// Clear the staged send and receive patterns when a session enters CLEARING.
// Port of erts/emulator/beam/erl_bif_trace.c (prepare_clear_all_trace_pattern:
// clear_event_trace), OTP-29.1.1.
pub(crate) fn stage_clear_event_patterns(session: &raw::SessionRef) {
    for event in [atoms::SEND, atoms::RECEIVE] {
        stage_trace_event_pattern(session, event, None, false);
    }
}

/// Copy the active event trace patterns into their staging slots after publication.
// Port of erts/emulator/beam/erl_bif_trace.c (consolidate_event_tracing), OTP-29.1.1.
pub(crate) fn consolidate_event_tracing(session: &raw::SessionRef) {
    for events in [&session.get().send_tracing, &session.get().receive_tracing] {
        let active = events.active();
        events.set_staging(ErtsTracingEvent {
            on: active.on,
            match_spec: active.match_spec.clone(),
        });
    }
}

/// `session->send_tracing[bp_ix].on` or `receive_tracing`.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_sessions), OTP-29.1.1.
pub(crate) fn event_is_on(session: &ErtsTraceSession, event: arinsal_term::Atom) -> bool {
    tracing_events(session, event).active().on
}

/// `session->send_tracing` or `receive_tracing` of the session with key `session`: whether it
/// is on, and its match program.
pub(crate) fn event_match_spec(
    session: u64,
    event: arinsal_term::Atom,
) -> (bool, Option<crate::db::match_spec::MatchProgram>) {
    session_object(session).map_or((true, None), |session| {
        let pattern = tracing_events(session.get(), event).active();
        (pattern.on, pattern.match_spec.clone())
    })
}

/// Trace a message as it enters the receiver's mailbox under MAIN.
// Port of erts/emulator/beam/erl_trace.c:854 (trace_receive), OTP-29.1.1.
pub(crate) fn trace_receive(receiver: &Process, from: Term, msg: Term) {
    // Port of erts/emulator/beam/erl_trace.c:887-895 (trace_receive_session), OTP-29.1.1:
    // a pid `from` is `(node_name, pid)`; an atom `from` (including `am_system` and
    // `am_clock_service`) is passed as the node-name slot and `am_undefined` as the sender.
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let (node, sender) = arinsal_term::raw::pid_node_name(from)
        .map_or((from, undefined), |node| (Term::atom(node), from));
    let probe = receiver;
    let tracee = receiver;
    let id = tracee.pid().into();
    raw::with_tracee_refs(probe, |refs| {
        for reference in refs
            .iter()
            .filter(|reference| reference.flags() & RECEIVE != 0)
        {
            let te = reference.session.pinned().receive_tracing.active();
            if !te.on {
                continue;
            }
            let mut scratch = VecHeap::new();
            let pam_result = match &te.match_spec {
                None => Term::atom(atoms::TRUE),
                Some(spec) => {
                    let self_ = crate::erl_process::ProcPtr::from_ptr(
                        std::ptr::from_ref(receiver).cast_mut(),
                    )
                    .expect("receiver address");
                    let result =
                        run_event_match(None, self_, spec, &[node, sender, msg], &mut scratch);
                    if result == Term::atom(atoms::FALSE) || reference.flags() & SILENT != 0 {
                        continue;
                    }
                    result
                }
            };
            let tracer = reference.tracer.word();
            let mut tnif = None;
            if is_tracer_ref_enabled(
                (reference.session.is_alive(), tracer),
                id,
                Some(&mut tnif),
                ErtsTracerOpt::EReceive,
                atoms::RECEIVE,
            ) == Some(true)
            {
                send_to_tracer_nif_raw(
                    None,
                    Some(tracee),
                    tracer,
                    reference.flags(),
                    id,
                    tnif,
                    ErtsTracerOpt::TReceive,
                    Term::atom(atoms::RECEIVE),
                    msg,
                    None,
                    pam_result,
                );
            }
        }
    });
}

/// Trace a send under the sender's MAIN lock. The tracer NIF can reenter the sender.
// Port of erts/emulator/beam/erl_trace.c (trace_send, trace_send_session), OTP-29.1.1.
#[cold]
pub(crate) fn trace_send(c_p: *mut Process, to: Term, msg: Term) {
    let probe = crate::CP::bif_p(c_p.cast()).proc_ptr();
    let tracee = probe.process();
    let id = tracee.pid().into();
    raw::for_each_tracer_ref(tracee, |reference| {
        if reference.flags() & SEND == 0 {
            return false;
        }
        let te = reference.session.pinned().send_tracing.active();
        if !te.on {
            return false;
        }
        let mut scratch = VecHeap::new();
        let pam_result = match &te.match_spec {
            None => Term::atom(atoms::TRUE),
            Some(spec) => {
                let result = run_event_match(
                    Some(&mut crate::CP::bif_p(c_p.cast())),
                    probe,
                    spec,
                    &[to, msg],
                    &mut scratch,
                );
                if result == Term::atom(atoms::FALSE) || reference.flags() & SILENT != 0 {
                    return false;
                }
                result
            }
        };
        // `dhndl = erts_thr_progress_unmanaged_delay()`, after the match spec has run.
        let delay = crate::erts_thr_progress_unmanaged_delay();
        let missing = if let Some(pid) = Pid::from_term(to) {
            // `!erts_proc_lookup(to)` under `dhndl`.
            crate::erl_process::proc_tab_lookup(pid, |_| ()).is_none()
        } else {
            arinsal_term::raw::pid_node_name(to).is_some()
                && arinsal_term::raw::external_dist_entry(to).map(NonNull::as_ptr)
                    == Some(arinsal_term::erts_this_dist_entry())
        };
        let what = if missing {
            atoms::SEND_TO_NON_EXISTING_PROCESS
        } else {
            atoms::SEND
        };
        let tracer = reference.tracer.word();
        let mut tnif = None;
        let remove = match is_tracer_ref_enabled(
            (reference.session.is_alive(), tracer),
            id,
            Some(&mut tnif),
            ErtsTracerOpt::ESend,
            what,
        ) {
            Some(true) => {
                send_to_tracer_nif_raw(
                    NonNull::new(c_p),
                    Some(tracee),
                    tracer,
                    reference.flags(),
                    id,
                    tnif,
                    ErtsTracerOpt::TSend,
                    Term::atom(what),
                    msg,
                    Some(to),
                    pam_result,
                );
                false
            }
            Some(false) => false,
            None => may_remove_tracer_ref(),
        };
        delay.continue_();
        remove
    });
}

// Port of erts/emulator/beam/erl_db_util.c:1631 (erts_match_set_run_trace), OTP-29.1.1.
// `c_p` is `NULL` for a receive event and the tracee itself for a send event; `self_` is the
// process the program's `{self}` names.
fn run_event_match(
    c_p: Option<&mut crate::CP<'_>>,
    self_: crate::erl_process::ProcPtr,
    program: &crate::db::match_spec::MatchProgram,
    arguments: &[Term],
    scratch: &mut VecHeap,
) -> Term {
    // The result is `false` when nothing matched or `{message,false}`, `true` when there is no
    // message payload, else the payload (erts_match_set_run_trace).
    // `ERTS_PAM_TMP_RESULT`: the payload leaves the pseudo process by a copy.
    program.run_trace_temporary(c_p, self_, arguments, |result| copy_term(result, scratch))
}

/// Send a sequential trace event with no current Erlang process.
// Port of erts/emulator/beam/erl_trace.c:1023 (seq_trace_output_generic), OTP-29.1.1.
pub(crate) fn send_seq_trace(
    tracee: Option<&crate::Process>,
    tracer: Term,
    flags: u64,
    label: Term,
    detail: Term,
) {
    send_to_tracer_nif_raw(
        None,
        tracee,
        tracer,
        flags,
        label,
        None,
        ErtsTracerOpt::Default,
        Term::atom(atoms::SEQ_TRACE),
        detail,
        None,
        Term::atom(atoms::TRUE),
    );
}
