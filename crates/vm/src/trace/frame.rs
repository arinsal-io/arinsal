//! Trace frames on the process stack: the kinds told by their return address, their layout, and
//! how they are decoded and pushed.
//!
//! Port of erts/emulator/beam/beam_code.h (BeamIsReturnTrace, BeamIsReturnToTrace,
//! BeamIsReturnCallAccTrace), beam_bp.c (do_call_trace, do_session_breakpoint) and
//! beam_common.h (erts_inspect_frame), OTP-29.1.1.

use super::ErtsTraceSession;
use crate::Process;
use arinsal_term::{Term, copy_term};

/// erts `beam_return_trace`, `beam_exception_trace`, `beam_return_to_trace` and
/// `beam_call_trace_return`: the kind of a trace frame, told by its return address.
// Port of erts/emulator/beam/beam_code.h (BeamIsReturnTrace, BeamIsReturnToTrace,
// BeamIsReturnCallAccTrace) and jit/beam_jit_main.cpp:255-270, OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TraceFrameKind {
    ReturnTrace,
    ExceptionTrace,
    ReturnToTrace,
    CallTraceReturn,
}

/// `BEAM_RETURN_TRACE_FRAME_SZ`: `&mfa`, tracer, session weak id.
pub(crate) const BEAM_RETURN_TRACE_FRAME_SZ: usize = 3;
/// `BEAM_RETURN_TO_TRACE_FRAME_SZ`: session weak id.
pub(crate) const BEAM_RETURN_TO_TRACE_FRAME_SZ: usize = 1;
/// `BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ`: previous function, breakpoint flags, session weak id.
pub(crate) const BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ: usize = 3;

impl TraceFrameKind {
    /// The kind of the trace frame whose return address is `address`.
    #[inline]
    pub(crate) fn of(address: usize) -> Option<Self> {
        // erts' BeamIsReturn* macros compare each return address with its exact stub.
        if address == 0 {
            return None;
        }
        [
            Self::ReturnTrace,
            Self::ExceptionTrace,
            Self::ReturnToTrace,
            Self::CallTraceReturn,
        ]
        .into_iter()
        .find(|&kind| address == kind.address().addr())
    }

    /// The return address that marks this kind of frame.
    // Port of erts/emulator/beam/erl_vm.h:314-319 (`BeamIsReturn*` compares `w` with the
    // `beam_*` CPs `beamasm_init` takes from the `erts_beamasm` module), OTP-29.1.1.
    pub(crate) fn address(self) -> arinsal_term::ErtsCodePtr {
        match self {
            Self::ReturnTrace => crate::beam_jit_main::beam_return_trace(),
            Self::ExceptionTrace => crate::beam_jit_main::beam_exception_trace(),
            Self::ReturnToTrace => crate::beam_jit_main::beam_return_to_trace(),
            Self::CallTraceReturn => crate::beam_jit_main::beam_call_trace_return(),
        }
    }

    /// The data words below the return address.
    pub(crate) fn data_words(self) -> usize {
        match self {
            Self::ReturnTrace | Self::ExceptionTrace => BEAM_RETURN_TRACE_FRAME_SZ,
            Self::ReturnToTrace => BEAM_RETURN_TO_TRACE_FRAME_SZ,
            Self::CallTraceReturn => BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ,
        }
    }
}

/// `make_cp(&info->mfa.module)`: the MFA of the `ErtsCodeInfo` at `info`.
// Port of erts/emulator/beam/beam_bp.c:1253, OTP-29.1.1.
fn return_trace_mfa_term(info: usize) -> Term {
    arinsal_term::make_cp(arinsal_term::ErtsCodePtr::from_addr(
        info + core::mem::offset_of!(arinsal_term::ErtsCodeInfo, mfa),
    ))
}

/// The function entry that follows the `ErtsCodeMFA` stored as a CP in a return_trace frame.
fn function_pc_from_mfa_word(word: Term) -> usize {
    arinsal_term::cp_val(word)
        .addr()
        .wrapping_add(core::mem::size_of::<arinsal_term::ErtsCodeMfa>())
}

/// `session->weak_id` of a trace frame: `am_default` for the legacy session, else a small.
// Port of erts/emulator/beam/erl_bif_trace.c:178 (`s->weak_id = am_default`) and beam_bp.c
// (`E[n] = session->weak_id`), OTP-29.1.1.
fn session_weak_id_term(session: u64) -> Term {
    // `key()` is `weak_id + 1` (0 for the legacy session, weak id -1), so the session key
    // names the weak id that erts reads from `g->session->weak_id`.
    weak_id_term(ErtsTraceSession::weak_id_of_key(session))
}

pub(super) fn weak_id_term(weak_id: i64) -> Term {
    match weak_id {
        weak_id if weak_id < 0 => Term::atom(arinsal_term::atoms::DEFAULT),
        weak_id => Term::small(weak_id).unwrap_or(Term::NIL),
    }
}

/// The decoded data words of a trace frame.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TraceFrame {
    /// A return_trace or exception_trace frame of the traced function at `function_pc`.
    Return { function_pc: usize },
    /// A return_to frame.
    ReturnTo { session: Term },
    /// A call time/memory frame.
    CallAcc,
}

/// The trace frame whose return address is at stack index `index`, and its size with the
/// return address. Port of erts/emulator/beam/beam_common.h (erts_inspect_frame) followed by
/// the `BeamIsReturn*` tests of its callers, OTP-29.1.1.
pub(crate) fn trace_frame_at(
    heap: &arinsal_term::ProcessHeap,
    index: usize,
) -> Option<(TraceFrame, usize)> {
    let cp_size = arinsal_term::erts_cp_size();
    let kind = TraceFrameKind::of(heap.stack_get(index + cp_size - 1)?.tagged_word() as usize)?;
    let data = |offset: usize| {
        heap.stack_get(index + cp_size + offset)
            .unwrap_or(Term::NIL)
    };
    let frame = match kind {
        TraceFrameKind::ReturnTrace | TraceFrameKind::ExceptionTrace => TraceFrame::Return {
            // erts `make_cp(&info->mfa.module)`: the MFA sits immediately before the function
            // entry (`ErtsCodeInfo` ends with `mfa`).
            function_pc: function_pc_from_mfa_word(data(0)),
        },
        TraceFrameKind::ReturnToTrace => TraceFrame::ReturnTo { session: data(0) },
        TraceFrameKind::CallTraceReturn => TraceFrame::CallAcc,
    };
    Some((frame, cp_size + kind.data_words()))
}

/// The size, with its return address (and optional frame pointer), of the trace frame at `index`.
pub(super) fn trace_frame_words_at(process: &Process, index: usize) -> Option<usize> {
    let cp_size = arinsal_term::erts_cp_size();
    process
        .stack_get(index + cp_size - 1)
        .and_then(|word| TraceFrameKind::of(word.tagged_word() as usize))
        .map(|kind| cp_size + kind.data_words())
}

/// The run of trace frames on top of the stack holds the return_to frame of the session.
// Port of erts/emulator/beam/beam_bp.c:938-980 (fixup_cp_before_trace, `return_to_trace`),
// OTP-29.1.1.
fn return_to_on_stack(process: &Process, weak_id: Term) -> bool {
    let mut index = 0;
    while let Some((frame, words)) = trace_frame_at(&process.heap, index) {
        if matches!(frame, TraceFrame::ReturnTo { session } if session == weak_id) {
            return true;
        }
        index += words;
    }
    false
}

/// The return_to frame of a local call, unless the session already has one on top.
// Port of erts/emulator/beam/beam_bp.c:1181-1250 (do_call_trace, MATCH_SET_RETURN_TO_TRACE),
// OTP-29.1.1.
pub(super) fn push_return_to_frame(p: &mut crate::CP<'_>, session: u64, objv: &mut [Term]) {
    let weak_id = session_weak_id_term(session);
    if return_to_on_stack(p.process(), weak_id) {
        return;
    }
    push_trace_frame(
        p,
        TraceFrameKind::ReturnToTrace,
        [weak_id, Term::NIL, Term::NIL],
        objv,
    );
}

/// The return_trace or exception_trace frame of the traced function whose (or whose export's)
/// `ErtsCodeInfo` is at `info`.
// Port of erts/emulator/beam/beam_bp.c:1252-1272 (do_call_trace, MATCH_SET_RX_TRACE), OTP-29.1.1:
// an exception_trace frame also reports a normal return, like return_trace.
pub(super) fn push_return_trace_frame(
    p: &mut crate::CP<'_>,
    info: usize,
    exception_trace: bool,
    session: u64,
    tracer: Term,
    objv: &mut [Term],
) {
    let kind = if exception_trace {
        TraceFrameKind::ExceptionTrace
    } else {
        TraceFrameKind::ReturnTrace
    };
    push_trace_frame(
        p,
        kind,
        [
            return_trace_mfa_term(info),
            tracer,
            session_weak_id_term(session),
        ],
        objv,
    );
}

/// `E -= CP_SIZE + <frame size>; E[...] = ...; c_p->stop = E` of a trace frame, which the
/// caller has made room for.
// Port of erts/emulator/beam/beam_bp.c (do_call_trace and do_session_breakpoint, the frame
// stores), OTP-29.1.1.
#[inline(always)]
pub(super) fn push_frame_words(p: &mut crate::CP<'_>, kind: TraceFrameKind, data: &[Term]) {
    let cp_size = arinsal_term::erts_cp_size();
    let heap = p.heap_mut();
    assert!(
        heap.reserve_stack(cp_size + data.len()),
        "no room for a trace frame after the garbage collection"
    );
    match arinsal_term::erts_frame_layout() {
        arinsal_term::ErtsFrameLayout::Ra => {
            heap.stack_set(0, arinsal_term::make_cp(kind.address()));
        }
        arinsal_term::ErtsFrameLayout::FpRa => {
            let fp = heap.abi.frame_pointer() as usize;
            heap.stack_set(
                0,
                arinsal_term::make_cp(arinsal_term::ErtsCodePtr::from_addr(fp)),
            );
            heap.stack_set(1, arinsal_term::make_cp(kind.address()));
            heap.abi.set_frame_pointer(heap.abi.stop);
        }
    }
    for (offset, word) in data.iter().enumerate() {
        heap.stack_set(cp_size + offset, *word);
    }
}

/// Pushes one erts trace frame below the caller's return address on top of the stack;
/// `objv` are the traced function's arguments, the X registers that are roots if a collection
/// is needed. A tracer in `data[1]` is copied to the process heap first (`copy_object`).
// Port of erts/emulator/beam/beam_bp.c (do_call_trace: the return_to frame, then the
// return/exception trace frame), OTP-29.1.1.
fn push_trace_frame(
    p: &mut crate::CP<'_>,
    kind: TraceFrameKind,
    mut data: [Term; 3],
    objv: &mut [Term],
) {
    // A meta tracer lives in its own memory, which a collection of `p` does not move.
    let tracer = matches!(
        kind,
        TraceFrameKind::ReturnTrace | TraceFrameKind::ExceptionTrace
    )
    .then_some(data[1])
    .filter(|tracer| !tracer.is_immed());
    let tracer_words = tracer.map_or(0, arinsal_term::size_object);
    let need = arinsal_term::erts_cp_size() + kind.data_words() + tracer_words;
    if p.heap().heap_words_left() < need {
        p.erts_garbage_collect(need, objv);
    }
    if let Some(tracer) = tracer {
        data[1] = copy_term(tracer, &mut arinsal_term::ProcessHeapHandle(p.heap_mut()));
    }
    push_frame_words(p, kind, &data[..kind.data_words()]);
    if matches!(
        kind,
        TraceFrameKind::ReturnTrace | TraceFrameKind::ExceptionTrace
    ) {
        p.heap_mut().abi.return_trace_frames += 1;
    }
}

/// A return or exception trace frame left the stack.
pub(crate) fn release_return_frame(p: &mut crate::CP<'_>) {
    debug_assert!(p.heap().abi.return_trace_frames > 0);
    p.heap_mut().abi.return_trace_frames -= 1;
}
