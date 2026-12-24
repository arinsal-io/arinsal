//! Process and message tracing for ERTS trace sessions.
//!
//! Port of erts/emulator/beam/erl_trace.c, OTP-29.1.1.

mod call;
mod flags;
mod frame;
mod match_actions;
mod message_events;
mod new_tracing;
mod port_events;
mod process_events;
pub(crate) mod raw;
mod return_trace;
mod save_calls;
mod session;
mod start;
#[cfg(test)]
mod tests;
mod tracee_refs;
mod tracer_nif;

pub(crate) use call::do_session_breakpoint;
pub(crate) use flags::{
    ARITY, CALL, EXITING, F_SENSITIVE, FIRST_LINK, GARBAGE_COLLECTION, GC, MONOTONIC_TIMESTAMP,
    PORTS, PROCS, RECEIVE, RETURN_TO, RUNNING, RUNNING_PORTS, RUNNING_PROCS, SCHED_PROCS,
    SCHEDULER_ID, SEND, SET_ON_FIRST_SPAWN, SET_ON_LINK, SET_ON_SPAWN, SILENT,
    STRICT_MONOTONIC_TIMESTAMP, TIMESTAMP, TRACEE_FLAGS, c_p_flags, c_p_trace_flags, flags,
    is_c_p_traced_fl, is_port_handle_traced_fl, is_sensitive, is_traced_word,
};
pub(crate) use frame::{
    BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ, BEAM_RETURN_TO_TRACE_FRAME_SZ, BEAM_RETURN_TRACE_FRAME_SZ,
    TraceFrame, TraceFrameKind, release_return_frame, trace_frame_at,
};
pub(crate) use match_actions::{
    match_caller, match_enable_disable_trace, match_silent, match_trace,
};
use message_events::ErtsTracingEvent;
pub(crate) use message_events::{
    consolidate_event_tracing, event_is_on, event_match_spec, send_seq_trace,
    stage_clear_event_patterns, stage_trace_event_pattern, trace_receive, trace_send,
};
pub(crate) use new_tracing::{
    configure_new_ports, configure_new_processes, erl_create_process_tracer_refs, new_port_tracing,
    new_process_tracing, port_opened,
};
pub(crate) use port_events::{
    PortReceive, emit_port_event, emit_port_event_scoped, port_closed, port_tracer_ref,
};
pub(crate) use process_events::{
    is_virtual_sched_traced, trace_gc, trace_proc, trace_sched, trace_sched_in, trace_virtual_sched,
};
pub use raw::ErtsTracer;
pub(crate) use raw::{AtomicErtsTracer, trace_port_receive};
pub(crate) use return_trace::{finish_return_to_trace, mark_return_to_ref, native_exception_event};
pub(crate) use save_calls::{
    SavedCall, SavedCalls, save_call, saved_calls, saved_calls_bytes, saved_export_mfa,
    saves_calls, set_save_calls,
};
pub(crate) use session::{
    ErtsTraceSession, begin_destroy_session, create_session, finish_destroy_session,
    handle_trace_clean_rpc, session_object, session_tracer, term_to_session, trace_cleaner_check,
    walk_sessions,
};
use session::{TRACE_SESSION_ALIVE, tracer_session_destructor};
pub(crate) use start::{handle_trace_change_state, start_port_trace, start_trace, start_tracee};
use tracee_refs::{
    TracerRef, change_port_tracer_refs, is_tracer_ref_enabled, may_remove_tracer_ref,
};
pub(crate) use tracee_refs::{
    TracerRefs, delete_unalive_port_refs, delete_unalive_refs, is_port_tracer_ref_enabled_send,
    trace_info_tracee,
};
use tracer_nif::send_to_tracer_nif_raw;
pub(crate) use tracer_nif::{
    ErtsTracerOpt, call_enabled_tracer, erts_term_to_tracer, erts_tracer_nif_clear,
    erts_tracer_to_term, init_tracer_nif, tracer_pid,
};
