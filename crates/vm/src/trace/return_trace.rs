//! The return events of traced calls: `return_from`, `exception_from` and `return_to`, and the
//! runtime entry points the JIT calls for them.
//!
//! Port of erts/emulator/beam/erl_trace.c (erts_trace_return, erts_trace_exception,
//! erts_trace_return_to), beam_bp.c (erts_call_trace_return), beam_common.c (next_catch) and
//! jit/beam_jit_common.cpp (beam_jit_return_to_trace), OTP-29.1.1.

use super::flags::{CALL, F_SENSITIVE, RETURN_TO, RETURN_TO_MARK, TIMESTAMP};
use super::frame::{release_return_frame, trace_frame_words_at};
use super::raw;
use super::tracee_refs::{TracerRef, get_tracer_ref_from_weak_id};
use super::tracer_nif::{ErtsTracerOpt, send_to_tracer_nif_raw};
use crate::Process;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{Term, atoms};

/// Deliver an exception trace frame while the frame fields and the tracee's MAIN lock are live.
// Port of erts/emulator/beam/erl_trace.c:1113 (erts_trace_exception), OTP-29.1.1.
pub(crate) fn native_exception_event(
    p: &mut crate::CP<'_>,
    mfa: Term,
    tracer: Term,
    session: Term,
    class: Term,
    reason: Term,
) {
    trace_return_frame(p, mfa.word(), tracer, session, Some(class), reason);
    release_return_frame(p);
}

// Port of erts/emulator/beam/erl_trace.c:1058-1155 (erts_trace_return, erts_trace_exception),
// OTP-29.1.1. The breakpoint has already applied the call's SILENT and match-spec checks.
fn trace_return_frame(
    p: &mut crate::CP<'_>,
    mfa: u64,
    tracer: Term,
    session: Term,
    class: Option<Term>,
    value: Term,
) {
    let (tracer, flags) = if tracer == Term::atom(atoms::TRUE) {
        // The process tracer and flags.
        let Some(weak_id) = frame_weak_id(session) else {
            return;
        };
        let found = raw::with_tracee_refs(p.process(), |refs| {
            get_tracer_ref_from_weak_id(refs, weak_id)
                .map(|reference| (reference.tracer.word(), reference.flags()))
        });
        match found {
            Some((tracer, flags)) if flags & CALL != 0 => (tracer, flags),
            _ => return,
        }
    } else {
        // Meta tracing with the specified tracer and fixed flags.
        (tracer, CALL | TIMESTAMP)
    };
    if tracer == Term::NIL {
        return;
    }
    let Some((module, function, arity)) = crate::raw::beam_common_ffi::code_mfa(mfa) else {
        return;
    };
    let (mfa, rest) = p
        .heap_mut()
        .halloc(if class.is_some() { 7 } else { 4 })
        .split_at(4);
    let mfa = mfa.tuple3_at(Term::atom(module), Term::atom(function), trace_arity(arity));
    let (tag, value) = match class {
        Some(class) => (atoms::EXCEPTION_FROM, rest.tuple2_at(class, value)),
        None => (atoms::RETURN_FROM, value),
    };
    let id = p.pid().into();
    send_to_tracer_nif_raw(
        Some(p.as_non_null()),
        None,
        tracer,
        flags,
        id,
        None,
        ErtsTracerOpt::TCall,
        Term::atom(tag),
        mfa,
        Some(value),
        Term::atom(atoms::TRUE),
    );
}

/// Mark the live tracer reference named by a return_to frame's weak id.
// Port of erts/emulator/beam/beam_common.c:630-638 (next_catch), OTP-29.1.1.
pub(crate) fn mark_return_to_ref(process: &Process, session: Term) -> bool {
    let probe = process;
    let Some(weak_id) = frame_weak_id(session) else {
        return false;
    };
    raw::with_tracee_refs(probe, |refs| {
        let Some(reference) =
            get_tracer_ref_from_weak_id(refs, weak_id).filter(|r| return_to_traced(r))
        else {
            return false;
        };
        reference.set_mark(RETURN_TO_MARK as u32, true);
        true
    })
}

/// Send marked return-to events after `next_catch` positions the stack, or clear the marks
/// when it exhausts the stack.
// Port of erts/emulator/beam/beam_common.c:642-669 (next_catch), OTP-29.1.1.
pub(crate) fn finish_return_to_trace(p: &mut crate::CP<'_>, return_address: Option<usize>) {
    let probe = p.proc_ptr();
    raw::with_tracee_refs(&probe, |refs| {
        for reference in refs.iter() {
            if let Some(pc) = return_address {
                if reference.flags() & RETURN_TO_MARK == 0 {
                    continue;
                }
                trace_return_to(p, pc, reference);
            }
            reference.set_mark(RETURN_TO_MARK as u32, false);
        }
    })
}

fn frame_weak_id(session: Term) -> Option<i64> {
    if session == Term::atom(arinsal_term::atoms::DEFAULT) {
        Some(-1)
    } else {
        session.as_small()
    }
}

fn return_to_traced(reference: &TracerRef) -> bool {
    reference.flags() & RETURN_TO != 0 && !reference.tracer.is_nil()
}

/// The first return address at or after stack index `start` that is not a trace frame.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp (beam_jit_return_to_trace: the
// erts_inspect_frame loop), OTP-29.1.1.
fn return_to_target(process: &Process, start: usize) -> Option<usize> {
    let mut index = start;
    let cp_offset = arinsal_term::erts_cp_size() - 1;
    loop {
        if let Some(words) = trace_frame_words_at(process, index) {
            index += words;
            continue;
        }
        return Some(process.stack_get(index + cp_offset)?.tagged_word() as usize);
    }
}

// Port of erts/emulator/beam/erl_trace.c:1038 (erts_trace_return_to), OTP-29.1.1.
fn trace_return_to(p: &mut crate::CP<'_>, target: usize, reference: &TracerRef) {
    let mfa = if let Some(mfa) = crate::beam_ranges::erts_find_function_from_pc(target) {
        p.heap_mut()
            .halloc(4)
            .tuple3_at(mfa.module, mfa.function, trace_arity(mfa.arity as u32))
    } else {
        Term::atom(arinsal_term::atoms::UNDEFINED)
    };
    // Port of erts/emulator/beam/erl_trace.c (erts_trace_return_to), OTP-29.1.1.
    let id = p.pid().into();
    send_to_tracer_nif_raw(
        Some(p.as_non_null()),
        None,
        reference.tracer.word(),
        reference.flags(),
        id,
        None,
        ErtsTracerOpt::TCall,
        Term::atom(atoms::RETURN_TO),
        mfa,
        None,
        Term::atom(atoms::TRUE),
    );
}

fn trace_arity(arity: u32) -> Term {
    Term::small(i64::from(arity)).expect("arity is small")
}

/// Emits the return event from the x86 JIT's `return_trace` runtime call.
// Port of erts/emulator/beam/erl_trace.c:1062-1099 (erts_trace_return), OTP-29.1.1.
fn native_trace_return(p: &mut crate::CP<'_>, mfa: u64, value: Term, tracer: Term, session: Term) {
    // Port of erl_trace.c:1069-1070: consume the frame before resolving its tracer.
    release_return_frame(p);
    trace_return_frame(p, mfa, tracer, session, None, value);
}

/// Resolves a native return-to frame and sends its trace event.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1258-1290 (beam_jit_return_to_trace), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_return_to_trace(
    header: *mut ProcessHeader,
    session_weak_id: Term,
    continuation: *mut u64,
) {
    let p = &mut crate::CP::bif_p(header);
    let probe = p.proc_ptr();
    let Some(weak_id) = frame_weak_id(session_weak_id) else {
        return;
    };
    if probe.erts_trace_flags() & F_SENSITIVE != 0 {
        return;
    }
    let stop = p.heap().abi.stop as usize;
    let address = continuation as usize;
    if address < stop || !(address - stop).is_multiple_of(core::mem::size_of::<u64>()) {
        return;
    }
    let start = (address - stop) / core::mem::size_of::<u64>();
    raw::with_tracee_refs(&probe, |refs| {
        if let Some(reference) =
            get_tracer_ref_from_weak_id(refs, weak_id).filter(|r| return_to_traced(r))
            && let Some(pc) = return_to_target(p.process(), start)
        {
            trace_return_to(p, pc, reference);
        }
    });
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamJitReturnToTraceFn =
    beam_jit_return_to_trace;

/// Emits `{trace, Pid, return_from, MFA, Value}` for a native return trace.
// Port of erts/emulator/beam/erl_trace.c:1062-1099 (erts_trace_return), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_trace_return(
    header: *mut arinsal_beamasm::ProcessHeader,
    mfa: *mut arinsal_term::ErtsCodeMfa,
    value: Term,
    tracer: Term,
    session_id: Term,
) {
    let p = &mut crate::CP::bif_p(header);
    native_trace_return(p, mfa as usize as u64, value, tracer, session_id);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsTraceReturnFn = erts_trace_return;

/// Updates call time and memory accounting when a traced call frame returns.
// Port of erts/emulator/beam/beam_bp.c (erts_call_trace_return), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_call_trace_return(
    header: *mut ProcessHeader,
    previous_info: *const core::ffi::c_void,
    bp_flags: Term,
    session_weak_id: Term,
) {
    let p = &mut crate::CP::bif_p(header);
    // The frame holds `session->weak_id`; the session is the one of the tracee's ref for it.
    let weak_id = frame_weak_id(session_weak_id).expect("a call acc frame holds a session weak id");
    let session = raw::with_tracee_refs(p.process(), |refs| {
        get_tracer_ref_from_weak_id(refs, weak_id).map(|reference| reference.session)
    });
    let Some(session) = session else {
        return;
    };
    let bp_flags = bp_flags
        .as_small()
        .expect("a call acc frame holds its breakpoint flags") as u32;
    // The fragment passes the `ErtsCodeInfo` of a CP word and null otherwise.
    let previous = (!previous_info.is_null()).then_some(previous_info as usize);
    crate::trace_bp::call_trace_return(p, session, bp_flags, previous);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsCallTraceReturnFn =
    erts_call_trace_return;
