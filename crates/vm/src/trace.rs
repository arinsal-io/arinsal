//! Process and message tracing for ERTS trace sessions.
//!
//! Port of erts/emulator/beam/erl_trace.c, OTP-29.1.1.

use crate::{Process, Vm, VmError, process::Message};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::OwnedTerm;
use arinsal_sched::{Pid, RunCtx};
use arinsal_term::{Term, TermBuilder, VecHeap, copy_term, from_owned, global_atoms, to_owned};
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub(crate) mod raw;

pub(crate) const SEND: u64 = 1 << 4;
pub(crate) const RECEIVE: u64 = 1 << 5;
pub(crate) const SET_ON_SPAWN: u64 = 1 << 6;
pub(crate) const SET_ON_FIRST_SPAWN: u64 = 1 << 7;
pub(crate) const SET_ON_LINK: u64 = 1 << 8;
pub(crate) const PROCS: u64 = 1 << 11;
pub(crate) const RUNNING: u64 = 1 << 13;
pub(crate) const GC: u64 = 1 << 14;
pub(crate) const TIMESTAMP: u64 = 1;
pub(crate) const STRICT_MONOTONIC_TIMESTAMP: u64 = 2;
pub(crate) const MONOTONIC_TIMESTAMP: u64 = 4;
pub(crate) const CALL: u64 = 1 << 10;
pub(crate) const ARITY: u64 = 1 << 15;
pub(crate) const RETURN_TO: u64 = 1 << 16;

pub(crate) const SILENT: u64 = 1 << 17;
pub(crate) const FIRST_LINK: u64 = 1 << 9;
pub(crate) const GARBAGE_COLLECTION: u64 = 1 << 14;
pub(crate) const RUNNING_PORTS: u64 = 1 << 20;
pub(crate) const RUNNING_PROCS: u64 = 1 << 21;
pub(crate) const PORTS: u64 = 1 << 22;
pub(crate) const SCHEDULER_ID: u64 = 1 << 23;
pub(crate) const EXITING: u64 = 1 << 24;

#[derive(Clone)]
struct Entry {
    flags: u64,
    tracer: Tracer,
}

/// Trace-state snapshot queued immediately before a process link signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:618-655 (sig_enqueue_trace), OTP-29.1.1.
#[derive(Clone)]
pub(crate) struct LinkedTraceChange {
    session: u64,
    flags_on: u64,
    flags_off: u64,
    tracer: Tracer,
}

/// `ErtsTracer`: the tracer of one trace session on a tracee.
#[derive(Clone, Default)]
pub enum Tracer {
    #[default]
    Default,
    Pid(Pid),
    Port(u64),
    /// `erts_tracer_nif_clear` invalidates callback lookup by module when code changes.
    Module {
        module: String,
        state: OwnedTerm,
    },
}

struct TraceEvent<'a> {
    flags: u64,
    tracee: Term,
    name: &'a str,
    fields: &'a [Term],
    extra: Option<Term>,
}

struct CallEvent<'a> {
    pid: Pid,
    module: &'a str,
    function: &'a str,
    args: &'a [Term],
    flags: u64,
    extra: Option<Term>,
    actions: (bool, bool),
}

#[derive(Clone)]
pub(crate) struct CallActions {
    /// The trace session that owns this breakpoint.
    pub(crate) session: u64,
    pub(crate) return_trace: bool,
    pub(crate) exception_trace: bool,
    pub(crate) return_to: bool,
    /// The function breakpoint's tracer, copied into a return frame when needed.
    pub(crate) meta_tracer: Option<std::sync::Arc<crate::trace_bp::MetaTracer>>,
    /// A `call_time`/`call_memory` return frame.
    pub(crate) acc: Option<CallAcc>,
}

/// Port of erts/emulator/beam/beam_bp.c:1126-1150 (the call acc trace frame), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CallAcc {
    /// `BPF_TIME_TRACE_ACTIVE` and `BPF_MEM_TRACE_ACTIVE` bits of the breakpoint.
    pub(crate) flags: u32,
    /// The function the process was accounted to before this call (`trace_bp::func_id`).
    pub(crate) prev: Option<u32>,
}

/// Return actions recorded for a native entry frame.
#[derive(Clone)]
pub(crate) struct NativeTraceAction {
    pub(crate) session: u64,
    pub(crate) return_trace: bool,
    pub(crate) exception_trace: bool,
    pub(crate) return_to: bool,
    pub(crate) meta_tracer: Option<std::sync::Arc<crate::trace_bp::MetaTracer>>,
    pub(crate) acc: Option<CallAcc>,
}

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
        .find(|&kind| address == kind.address())
    }

    /// The kind passed in x1 by its return stub.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn from_index(index: u64) -> Option<Self> {
        Some(match index {
            0 => Self::ReturnTrace,
            1 => Self::ExceptionTrace,
            2 => Self::ReturnToTrace,
            3 => Self::CallTraceReturn,
            _ => return None,
        })
    }

    /// The return address that marks this kind of frame.
    // Port of erts/emulator/beam/erl_vm.h:314-319 (`BeamIsReturn*` compares `w` with the
    // `beam_*` CPs `beamasm_init` takes from the `erts_beamasm` module), OTP-29.1.1.
    pub(crate) fn address(self) -> usize {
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

/// `make_cp(&info->mfa.module)`: the MFA of the function at `function_pc`.
// Port of erts/emulator/beam/beam_bp.c:1253, OTP-29.1.1.
fn return_trace_mfa_term(function_pc: usize) -> Term {
    crate::proc_create::native_continuation_term(
        function_pc.saturating_sub(core::mem::size_of::<arinsal_term::ErtsCodeMfa>()),
    )
}

/// The function entry that follows the `ErtsCodeMFA` stored as a CP in a return_trace frame.
fn function_pc_from_mfa_word(word: Term) -> usize {
    (word.tagged_word() as usize).wrapping_add(core::mem::size_of::<arinsal_term::ErtsCodeMfa>())
}

/// `session->weak_id` of a trace frame: `am_default` for the legacy session, else a small.
// Port of erts/emulator/beam/erl_bif_trace.c:178 (`s->weak_id = am_default`) and beam_bp.c
// (`E[n] = session->weak_id`), OTP-29.1.1.
fn session_weak_id_term(process: &Process, session: u64) -> Term {
    let weak_id = session_ref(process, session)
        .map(|(_, weak_id)| weak_id)
        .unwrap_or(if session == 0 { -1 } else { session as i64 });
    if weak_id < 0 {
        Term::atom(arinsal_term::atoms::DEFAULT)
    } else {
        Term::small(weak_id).unwrap_or(Term::NIL)
    }
}

/// The session of a frame word: a weak id, `am_default`, a meta tracer id, or a session id.
pub(crate) fn session_id_from_frame_term(process: &Process, session: Term) -> Option<u64> {
    if session == Term::atom(arinsal_term::atoms::DEFAULT) {
        return Some(0);
    }
    session_id_from_frame_id(process, session.as_small()? as u64)
}

fn session_id_from_frame_id(process: &Process, id: u64) -> Option<u64> {
    session_id_from_weak_id(process, id as i64)
        .or_else(|| session_ref(process, id).is_some().then_some(id))
}

/// The decoded data words of a trace frame.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TraceFrame {
    /// A return_trace or exception_trace frame of the traced function at `function_pc`.
    Return {
        exception: bool,
        function_pc: usize,
        tracer: Term,
        session: Term,
    },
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
    let kind = TraceFrameKind::of(heap.stack_get(index)?.tagged_word() as usize)?;
    let data = |offset: usize| heap.stack_get(index + 1 + offset).unwrap_or(Term::NIL);
    let frame = match kind {
        TraceFrameKind::ReturnTrace | TraceFrameKind::ExceptionTrace => TraceFrame::Return {
            exception: kind == TraceFrameKind::ExceptionTrace,
            // erts `make_cp(&info->mfa.module)`: the MFA sits immediately before the function
            // entry (`ErtsCodeInfo` ends with `mfa`).
            function_pc: function_pc_from_mfa_word(data(0)),
            tracer: data(1),
            session: data(2),
        },
        TraceFrameKind::ReturnToTrace => TraceFrame::ReturnTo { session: data(0) },
        TraceFrameKind::CallTraceReturn => TraceFrame::CallAcc,
    };
    Some((frame, 1 + kind.data_words()))
}

/// The size, with its return address, of the trace frame at stack index `index`.
pub(crate) fn trace_frame_words_at(
    heap: &arinsal_term::ProcessHeap,
    index: usize,
) -> Option<usize> {
    heap.stack_get(index)
        .and_then(|word| TraceFrameKind::of(word.tagged_word() as usize))
        .map(|kind| 1 + kind.data_words())
}

struct CallMatchContext {
    /// `{message, Term}` result, copied out of the match program's scratch heap, which dies
    /// when the program run returns.
    message: RefCell<Option<(VecHeap, Term)>>,
    /// `print_process_info` text, captured before the program runs when it uses
    /// `{process_dump}`, and the heaps holding binaries built from it.
    dump: Option<Vec<u8>>,
    dump_heaps: RefCell<Vec<VecHeap>>,
    /// `{silent, Bool}` ran: the new silent state of the process in the session.
    silent: Cell<Option<bool>>,
    return_trace: Cell<bool>,
    exception_trace: Cell<bool>,
    trace_control_word: Cell<i64>,
    caller: Option<Term>,
    caller_line: Option<Term>,
    current_stacktraces: Vec<(VecHeap, Term)>,
    trace_actions: RefCell<Vec<(String, VecHeap, Vec<Term>)>>,
    /// The tracee's sequential trace state, edited by `set_seq_token` and written back after
    /// the match; `get_seq_token` terms live in `seq_heaps`.
    seq: RefCell<Option<(crate::seq_trace::Local, Pid)>>,
    seq_heaps: RefCell<Vec<VecHeap>>,
    /// `{self}`: the tracee's pid.
    self_pid: Option<Term>,
}

impl CallMatchContext {
    fn new(
        caller: Option<Term>,
        caller_line: Option<Term>,
        current_stacktraces: Vec<(VecHeap, Term)>,
        dump: Option<Vec<u8>>,
        trace_control_word: i64,
    ) -> Self {
        Self {
            message: RefCell::new(None),
            silent: Cell::new(None),
            return_trace: Cell::new(false),
            exception_trace: Cell::new(false),
            trace_control_word: Cell::new(trace_control_word),
            caller,
            caller_line,
            current_stacktraces,
            trace_actions: RefCell::new(Vec::new()),
            seq: RefCell::new(None),
            seq_heaps: RefCell::new(Vec::new()),
            self_pid: None,
            dump,
            dump_heaps: RefCell::new(Vec::new()),
        }
    }

    /// Copy the `{message, Term}` result into the tracee heap.
    // Port of erts/emulator/beam/erl_db_util.c:2452-2460 (matchPushC with ERTS_PAM_COPY_RESULT:
    // trace results live on the tracee heap), OTP-29.1.1.
    fn take_message(&self, process: &mut Process) -> Option<Term> {
        let (_heap, term) = self.message.borrow_mut().take()?;
        copy_term(
            term,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .ok()
    }

    fn with_self_pid(mut self, pid: Option<Term>) -> Self {
        self.self_pid = pid;
        self
    }

    fn with_seq(self, local: crate::seq_trace::Local, pid: Pid) -> Self {
        *self.seq.borrow_mut() = Some((local, pid));
        self
    }

    /// The edited sequential trace state, if the match changed it.
    fn take_seq(&self) -> Option<crate::seq_trace::Local> {
        self.seq
            .borrow_mut()
            .take()
            .map(|(local, _)| local)
            .filter(|local| local.changed)
    }

    /// An owned term as a term of this match.
    fn seq_term(&self, owned: &OwnedTerm) -> Result<Term, arinsal_ets::EtsError> {
        let mut heap = VecHeap::new();
        let term = from_owned(owned, &mut heap).map_err(|_| arinsal_ets::EtsError::BadArg)?;
        self.seq_heaps.borrow_mut().push(heap);
        Ok(term)
    }

    fn take_trace_actions(&self) -> Vec<(String, VecHeap, Vec<Term>)> {
        std::mem::take(&mut *self.trace_actions.borrow_mut())
    }
}

impl arinsal_ets::match_spec::MatchContext for CallMatchContext {
    fn self_pid(&self) -> Option<Term> {
        self.self_pid
    }

    fn trace_control_word(&self) -> Option<Term> {
        Term::small(self.trace_control_word.get())
    }

    fn trace_operation(
        &self,
        name: &str,
        arguments: &[Term],
    ) -> Result<Term, arinsal_ets::EtsError> {
        match name {
            "message" => {
                let value = *arguments.first().ok_or(arinsal_ets::EtsError::BadArg)?;
                // Port of erts/emulator/beam/erl_db_util.c:1622-1626 and :4857-4893,
                // OTP-29.1.1: `message` returns its value to the match runner, while `true`
                // means no extra trace payload. Later message actions replace earlier ones.
                if value == Term::atom(arinsal_term::atoms::TRUE) {
                    *self.message.borrow_mut() = None;
                    return Ok(value);
                }
                let mut heap = VecHeap::new();
                let copy = copy_term(value, &mut heap)?;
                *self.message.borrow_mut() = Some((heap, copy));
                Ok(value)
            }
            "set_tcw" => {
                let value = arguments
                    .first()
                    .and_then(|value| value.as_small())
                    .ok_or(arinsal_ets::EtsError::BadArg)?;
                let previous = self.trace_control_word.get();
                self.trace_control_word.set(value);
                Term::small(previous).ok_or(arinsal_ets::EtsError::BadArg)
            }
            "silent" => {
                match arguments.first().copied() {
                    Some(value) if value == Term::atom(arinsal_term::atoms::TRUE) => {
                        self.silent.set(Some(true));
                    }
                    Some(value) if value == Term::atom(arinsal_term::atoms::FALSE) => {
                        self.silent.set(Some(false));
                    }
                    _ => {}
                }
                Ok(Term::atom(arinsal_term::atoms::TRUE))
            }
            "display" => {
                // Port of erts/emulator/beam/erl_db_util.c:5091-5115 (dmc_display and
                // matchDisplay), OTP-29.1.1.
                let value = *arguments.first().ok_or(arinsal_ets::EtsError::BadArg)?;
                crate::natives::sys::display_match_spec(value)
                    .map_err(|_| arinsal_ets::EtsError::Unsupported("match-spec display"))?;
                Ok(Term::atom(arinsal_term::atoms::TRUE))
            }
            "enable_trace" | "disable_trace" | "trace" => {
                let mut heap = VecHeap::new();
                let copied = arguments
                    .iter()
                    .map(|&argument| copy_term(argument, &mut heap))
                    .collect::<Result<Vec<_>, _>>()?;
                self.trace_actions
                    .borrow_mut()
                    .push((name.to_owned(), heap, copied));
                Ok(Term::atom(arinsal_term::atoms::TRUE))
            }
            // Port of erts/emulator/beam/erl_db_util.c (matchIsSeqTrace, matchGetSeqToken),
            // OTP-29.1.1.
            "is_seq_trace" => Ok(Term::atom(
                if self
                    .seq
                    .borrow()
                    .as_ref()
                    .is_some_and(|(local, _)| local.has_token())
                {
                    arinsal_term::atoms::TRUE
                } else {
                    arinsal_term::atoms::FALSE
                },
            )),
            "get_seq_token" => {
                let owned = self
                    .seq
                    .borrow()
                    .as_ref()
                    .map_or(OwnedTerm::Nil, |(local, _)| local.token_owned());
                self.seq_term(&owned)
            }
            // Port of erts/emulator/beam/erl_db_util.c (matchSetSeqToken): `{set_seq_token,
            // Item, Value}` returns the previous value of the component.
            "set_seq_token" => {
                let [item, value] = arguments else {
                    return Err(arinsal_ets::EtsError::BadArg);
                };
                let name = item
                    .as_atom()
                    .and_then(|atom| global_atoms().text(atom))
                    .ok_or(arinsal_ets::EtsError::BadArg)?
                    .to_owned();
                let value = to_owned(*value).map_err(|_| arinsal_ets::EtsError::BadArg)?;
                let old = {
                    let mut seq = self.seq.borrow_mut();
                    let (local, pid) = seq.as_mut().ok_or(arinsal_ets::EtsError::BadArg)?;
                    local
                        .set_component(*pid, &name, &value)
                        .ok_or(arinsal_ets::EtsError::BadArg)?
                };
                self.seq_term(&old)
            }
            "caller" => Ok(self
                .caller
                .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED))),
            "caller_line" => Ok(self
                .caller_line
                .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED))),
            "current_stacktrace" => {
                let depth = arguments
                    .first()
                    .and_then(|value| value.as_small())
                    .and_then(|depth| usize::try_from(depth).ok())
                    .unwrap_or_else(|| self.current_stacktraces.len().saturating_sub(1));
                self.current_stacktraces
                    .get(depth.min(self.current_stacktraces.len().saturating_sub(1)))
                    .map(|(_, term)| *term)
                    .ok_or(arinsal_ets::EtsError::Unsupported(
                        "current stacktrace context",
                    ))
            }
            "return_trace" => {
                self.return_trace.set(true);
                Ok(Term::atom(arinsal_term::atoms::TRUE))
            }
            "exception_trace" => {
                self.exception_trace.set(true);
                Ok(Term::atom(arinsal_term::atoms::TRUE))
            }
            "process_dump" => {
                let dump = self
                    .dump
                    .as_deref()
                    .ok_or(arinsal_ets::EtsError::Unsupported(
                        "process_dump outside a process",
                    ))?;
                let mut heap = VecHeap::new();
                let binary = TermBuilder::new(&mut heap).binary(dump)?;
                self.dump_heaps.borrow_mut().push(heap);
                Ok(binary)
            }
            _ => Err(arinsal_ets::EtsError::Unsupported(
                "trace match specification operation",
            )),
        }
    }
}

/// `ErtsTracerRef` of a process or port in this runtime.
pub(crate) type TracerRef = arinsal_sched::ErtsTracerRef<Tracer>;

/// `ERTS_P_ALL_TRACE_FLAGS(p)`: the trace flags summary word of `pid`, read without a lock.
/// The process itself reads it through its own struct, others through the process table.
// Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS), OTP-29.1.1.
fn trace_flags_word(process: &Process, pid: Pid) -> u32 {
    if process.self_pid() == Some(pid)
        && let Some(probe) = process.signal_probe()
    {
        return probe.erts_trace_flags();
    }
    process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.scheduler().ok())
        .and_then(|scheduler| scheduler.erts_proc_trace_flags(pid))
        .unwrap_or(0)
}

/// `ERTS_TRACE_FLAGS(c_p)`: the summary word of the running process, read from its own
/// struct without comparing a pid against it. A process has its probe from its first
/// schedule-in to its exit, so a process that never ran under a scheduler traces nothing.
// Port of erts/emulator/beam/erl_process.h (ERTS_TRACE_FLAGS, `p->common.trace_flags`),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn c_p_trace_flags(process: &Process) -> u32 {
    process
        .signal_probe()
        .map_or(0, |probe| probe.erts_trace_flags())
}

/// `ERTS_IS_P_TRACED_FL(c_p, class)`.
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED_FL), OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_c_p_traced_fl(process: &Process, class: u64) -> bool {
    is_traced_word(c_p_trace_flags(process), class)
}

/// `ERTS_P_ALL_TRACE_FLAGS(c_p)` unless the running process is sensitive.
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED / ERTS_TRACE_FLAGS), OTP-29.1.1.
#[inline(always)]
pub(crate) fn c_p_flags(process: &Process) -> u64 {
    let word = c_p_trace_flags(process);
    if word & F_SENSITIVE != 0 {
        return 0;
    }
    u64::from(word)
}

/// Whether `pid` traces any event of `class`: its summary word.
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED_FL), OTP-29.1.1.
pub(crate) fn is_traced_fl(process: &Process, pid: Pid, class: u64) -> bool {
    is_traced_word(trace_flags_word(process, pid), class)
}

/// `ERTS_IS_P_TRACED_FL(p, class)` on the summary word the caller already read: the running
/// process reads it from its own struct (`c_p`), as `ctx.erts_trace_flags()` does.
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED_FL), OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_traced_word(word: u32, class: u64) -> bool {
    word & F_SENSITIVE == 0 && u64::from(word) & class != 0
}

/// `p->common.tracee.first_ref` of `pid`, under its trace lock.
// Port of erts/emulator/beam/erl_trace.c (get_tracer_ref on `&p->common`), OTP-29.1.1.
fn tracee_refs(process: &Process, pid: Pid) -> Vec<TracerRef> {
    if trace_flags_word(process, pid) == 0 {
        return Vec::new();
    }
    if process.self_pid() == Some(pid)
        && let Some(probe) = process.signal_probe()
    {
        return probe.erts_tracee().clone();
    }
    process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.scheduler().ok())
        .and_then(|scheduler| scheduler.erts_proc_tracee(pid))
        .unwrap_or_default()
}

/// The tracer reference of `session` on `pid`.
// Port of erts/emulator/beam/erl_trace.c:3637 (get_tracer_ref), OTP-29.1.1.
fn tracee_ref(process: &Process, session: u64, pid: Pid) -> Option<TracerRef> {
    tracee_refs(process, pid)
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)
}

/// Whether the tracer behind a reference still exists: the `enabled(trace_status)` answer of the
/// default tracer NIF. Module tracers answer through their own callbacks where they are called.
// Port of erts/emulator/beam/erl_trace.c:3374-3390 (erts_is_tracer_enabled) and
// erts/emulator/nifs/common/erl_tracer_nif.c (enabled), OTP-29.1.1.
fn tracer_exists(process: &Process, tracer: &Tracer) -> bool {
    match tracer {
        Tracer::Default | Tracer::Module { .. } => true,
        Tracer::Pid(pid) => process
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.scheduler().ok())
            .is_some_and(|scheduler| scheduler.lookup(*pid)),
        Tracer::Port(id) => process
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.ports.contains(*id)),
    }
}

/// The references of `pid` whose tracer is enabled. A dead tracer's reference is cleared and
/// deleted on the spot when `pid` is the process we run as, and skipped otherwise.
// Port of erts/emulator/beam/erl_trace.c:3305-3371 (is_tracer_ref_enabled: clear_tracer_ref +
// delete_tracer_ref only for `c_p->common.id == t_p->id`), OTP-29.1.1.
fn enabled_tracee_refs(process: &Process, pid: Pid) -> Vec<TracerRef> {
    let refs = tracee_refs(process, pid);
    let (live, dead): (Vec<_>, Vec<_>) = refs.into_iter().partition(|tracer_ref| {
        trace_session_alive(tracer_ref) && tracer_exists(process, &tracer_ref.tracer)
    });
    if !dead.is_empty() && process.self_pid() == Some(pid) {
        change_tracee(process, pid, |refs| {
            refs.retain(|tracer_ref| {
                !dead
                    .iter()
                    .any(|gone| std::sync::Arc::ptr_eq(&gone.session, &tracer_ref.session))
            });
        });
    }
    live
}

/// Run `change` on the tracer references of `pid` and publish the summary word; `None` when no
/// process has that pid. References left without flags are deleted.
// Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
// erts_sum_all_trace_flags), OTP-29.1.1.
fn change_tracee<R>(
    process: &Process,
    pid: Pid,
    change: impl FnOnce(&mut Vec<TracerRef>) -> R,
) -> Option<R> {
    let counted = |refs: &mut Vec<TracerRef>| {
        let out = change(refs);
        refs.retain(|tracer_ref| tracer_ref.flags != 0);
        out
    };
    if process.self_pid() == Some(pid)
        && let Some(probe) = process.signal_probe()
    {
        Some(probe.erts_change_tracee(F_SENSITIVE, counted))
    } else {
        process
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.scheduler().ok())
            .and_then(|scheduler| scheduler.erts_proc_change_tracee(pid, F_SENSITIVE, counted))
    }
}

/// `change` on the tracer references of `pid` with `ERTS_PROC_LOCKS_ALL` of it taken in erts lock
/// order from the process `ctx` acts as; `None` when no live process has that pid.
// Port of erts/emulator/beam/erl_bif_trace.c:853-863 and erl_db_util.c (set_match_trace:
// `erts_pid2proc(c_p, ERTS_PROC_LOCK_MAIN, pid, ERTS_PROC_LOCKS_ALL)`), OTP-29.1.1.
fn change_tracee_locked<R>(
    ctx: &mut RunCtx<'_, crate::Process>,
    pid: Pid,
    change: impl FnOnce(&mut Vec<TracerRef>) -> R,
) -> Option<R> {
    ctx.erts_pid2proc_opt(
        pid,
        arinsal_sched::ERTS_PROC_LOCKS_ALL,
        0,
        |_task, tracee| change_own_tracee(tracee, change),
    )
    .ok()
}

/// The same change on the process the context acts as.
fn change_own_tracee<R>(
    ctx: &RunCtx<'_, crate::Process>,
    change: impl FnOnce(&mut Vec<TracerRef>) -> R,
) -> R {
    ctx.erts_change_tracee(F_SENSITIVE, |refs| {
        let out = change(refs);
        refs.retain(|tracer_ref| tracer_ref.flags != 0);
        out
    })
}

/// `get_tracer_ref` list of a port (`prt->common.tracee.first_ref`), read under its trace lock.
// Port of erts/emulator/beam/erl_trace.c:3637 (get_tracer_ref on `&prt->common`), OTP-29.1.1.
fn port_tracee_refs(runtime: &crate::process::Runtime, port: u64) -> Vec<TracerRef> {
    runtime
        .ports
        .with(port, |handle| handle.tracee.lock().clone())
        .unwrap_or_default()
}

/// Change the tracer references of a port, drop the ones left without flags and publish the
/// summary word; `None` when no port has that id.
// Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
// erts_sum_all_trace_flags on a port common part), OTP-29.1.1.
fn change_port_tracee<R>(
    runtime: &crate::process::Runtime,
    port: u64,
    change: impl FnOnce(&mut Vec<TracerRef>) -> R,
) -> Option<R> {
    runtime.ports.with(port, |handle| {
        let mut refs = handle.tracee.lock();
        let out = change(&mut refs);
        refs.retain(|tracer_ref| tracer_ref.flags != 0);
        let all = refs.iter().fold(0u64, |all, r| all | r.flags);
        handle.trace_flags.store(
            u32::try_from(all).expect("trace flags are F_TRACE_FLAG bits below 32"),
            Ordering::Release,
        );
        out
    })
}

/// `F_SENSITIVE` (`F_TRACE_FLAG(0)`): kept in the trace flags summary word of the process.
// Port of erts/emulator/beam/erl_process.h (F_SENSITIVE), OTP-29.1.1.
pub(crate) const F_SENSITIVE: u32 = 1 << 3;

/// `process_flag(sensitive, On)` on `c_p`: sets or clears `F_SENSITIVE` in its trace flags
/// summary word and returns the previous value. A sensitive process's summary is `F_SENSITIVE`
/// alone; clearing it stores the sum of its tracer refs' flags, none of which are in the
/// summary word yet (TRACE-TABLE-1).
// Port of erts/emulator/beam/bif.c:2173-2197 (process_flag_2, am_sensitive), OTP-29.1.1.
pub(crate) fn set_sensitive(ctx: &mut RunCtx<'_, crate::Process>, on: bool) -> bool {
    let old = ctx.erts_trace_flags() & F_SENSITIVE != 0;
    ctx.erts_set_sensitive(on, F_SENSITIVE);
    old
}

/// `ERTS_IS_P_TRACED`'s sensitive test (`ERTS_P_ALL_TRACE_FLAGS(p) & F_SENSITIVE`) on `pid`:
/// its summary word, read without a lock.
// Port of erts/emulator/beam/erl_ptab.h:76 (ERTS_IS_P_SENSITIVE), OTP-29.1.1.
pub(crate) fn is_sensitive(process: &Process, pid: Pid) -> bool {
    trace_flags_word(process, pid) & F_SENSITIVE != 0
}

/// One entry of a process's `save_calls` buffer.
// Port of erts/emulator/beam/erl_trace.c:70 (exp_send, exp_receive, exp_timeout), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) enum SavedCall {
    #[cfg_attr(
        target_arch = "x86_64",
        allow(
            dead_code,
            reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
        )
    )]
    Mfa(arinsal_term::Atom, arinsal_term::Atom, u32),
    Export(usize),
    Send,
    Receive,
    Timeout,
}

/// The circular `save_calls` buffer (`struct saved_calls`).
pub(crate) struct SavedCalls {
    len: usize,
    cur: usize,
    n: usize,
    ct: Vec<Option<SavedCall>>,
}

/// Whether `process` has a `save_calls` buffer (`ERTS_PROC_GET_SAVED_CALLS_BUF`).
#[inline(always)]
pub(crate) fn saves_calls(process: &Process) -> bool {
    crate::proc_create::raw::erts_psd_get::<SavedCalls>(
        &process.psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    )
    .is_some()
}

/// Replaces the `save_calls` buffer of `process` and returns the old length.
// Port of erts/emulator/beam/bif.c:1907-1950 (process_flag save_calls), OTP-29.1.1.
pub(crate) fn set_save_calls(process: &mut Process, len: usize) -> usize {
    let new = (len != 0).then(|| {
        Box::new(SavedCalls {
            len,
            cur: 0,
            n: 0,
            ct: vec![None; len],
        })
    });
    let old = crate::proc_create::raw::erts_psd_set(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
        new,
    );
    let was = old.as_ref().map_or(0, |scb| scb.len);
    if (was != 0) != (len != 0) {
        // Port of erts/emulator/beam/bif.h:99-104 (`ERTS_VBUMP_ALL_REDS`), OTP-29.1.1.
        // BEAMASM sets `fcalls` to 0 so the light-BIF return yields and the next entry
        // loads `ERTS_SAVE_CALLS_CODE_IX`. Zeroing only `reductions` leaves `w22` live.
        process.heap.abi.fcalls = 0;
    }
    was
}

/// Drops the buffer of an exiting process.
pub(crate) fn clear_save_calls(process: &mut Process) {
    crate::proc_create::raw::erts_psd_set::<SavedCalls>(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
        None,
    );
}

/// Records a call in the buffer of `process`, unless it is sensitive.
// Port of erts/emulator/beam/erl_trace.c:1409 (save_calls), OTP-29.1.1.
pub(crate) fn save_call(process: &mut Process, call: SavedCall) {
    if process
        .self_pid()
        .is_some_and(|pid| is_sensitive(process, pid))
    {
        return;
    }
    let Some(scb) = crate::proc_create::raw::erts_psd_get_mut::<SavedCalls>(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    ) else {
        return;
    };
    scb.ct[scb.cur] = Some(call);
    scb.cur += 1;
    if scb.cur >= scb.len {
        scb.cur = 0;
    }
    if scb.n < scb.len {
        scb.n += 1;
    }
}

/// Stores the caller's `Export *` in the same slot that erts stores in `saved_calls.ct`.
pub(crate) fn save_export_call(process: &mut Process, export: usize) {
    save_call(process, SavedCall::Export(export));
}

/// Records an export in the process's circular saved-call buffer.
// Port of erts/emulator/beam/erl_trace.c:1409-1425 (save_calls), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn save_calls(c_p: *mut ProcessHeader, export: usize) {
    let Some(process) = crate::native_hooks::enter_runtime(c_p) else {
        return;
    };
    save_export_call(process, export);
}

/// Reads the MFA stored in a stable export entry.
pub(crate) fn saved_export_mfa(
    export: usize,
) -> Option<(arinsal_term::Atom, arinsal_term::Atom, u32)> {
    crate::raw::beam_common_ffi::export_mfa(export)
}

/// Saved calls, newest first.
pub(crate) fn saved_calls(process: &Process) -> Option<Vec<SavedCall>> {
    let scb = crate::proc_create::raw::erts_psd_get::<SavedCalls>(
        &process.psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    )?;
    Some(
        (0..scb.n)
            .filter_map(|i| {
                let j = (scb.cur + scb.len - i - 1) % scb.len;
                scb.ct[j]
            })
            .collect(),
    )
}

/// `ERTS_IS_P_TRACED_FL(c_p, class)` on the process we run as.
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED_FL), OTP-29.1.1.
pub(crate) fn is_self_traced_fl(process: &Process, class: u64) -> bool {
    process
        .self_pid()
        .is_some_and(|pid| is_traced_fl(process, pid, class))
}

/// `ERTS_IS_P_TRACED_FL(p, class)` on a process found through `runtime`'s process table (the
/// dirty NIF caller of `enif_send` has no `Process` to read).
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED_FL), OTP-29.1.1.
pub(crate) fn is_pid_traced_fl(runtime: &crate::process::Runtime, pid: Pid, class: u64) -> bool {
    runtime
        .scheduler()
        .ok()
        .and_then(|scheduler| scheduler.erts_proc_trace_flags(pid))
        .is_some_and(|word| word & F_SENSITIVE == 0 && u64::from(word) & class != 0)
}

/// `IS_TRACED_FL(prt, class)` on a port's summary word.
// Port of erts/emulator/beam/io.c (IS_TRACED_FL(port, ...)), OTP-29.1.1.
pub(crate) fn is_port_handle_traced_fl(handle: &crate::port::PortHandle, class: u64) -> bool {
    u64::from(handle.trace_flags.load(Ordering::Acquire)) & class != 0
}

/// `new_procs_trace_flags` / `new_procs_tracer` (or the ports pair) of an `ErtsTraceSession`.
#[derive(Clone, Default)]
struct NewTracing {
    flags: u64,
    tracer: Option<Tracer>,
}

/// One trace session shared by its magic reference, tracee refs, and runtime list.
// Port of erts/emulator/beam/erl_trace.h:96-130 (ErtsTraceSession), OTP-29.1.1.
pub(crate) struct ErtsTraceSession {
    state: AtomicU32,
    tracer: std::sync::RwLock<Tracer>,
    name_atom: arinsal_term::Atom,
    weak_id: i64,
    new_procs: std::sync::RwLock<NewTracing>,
    new_ports: std::sync::RwLock<NewTracing>,
    pub(crate) on_load: std::sync::RwLock<crate::trace_bp::OnLoadPattern>,
    send_tracing: std::sync::RwLock<EventPattern>,
    receive_tracing: std::sync::RwLock<EventPattern>,
    links: raw::SessionLinks,
}

const TRACE_SESSION_ALIVE: u32 = 0;
const TRACE_SESSION_CLEARING: u32 = 1;
const TRACE_SESSION_DEAD: u32 = 2;

impl ErtsTraceSession {
    fn new(tracer: Tracer, name: String, weak_id: i64) -> std::sync::Arc<Self> {
        let name_atom = global_atoms().intern(&name).expect("trace session atom");
        std::sync::Arc::new(Self {
            state: AtomicU32::new(TRACE_SESSION_ALIVE),
            tracer: std::sync::RwLock::new(tracer),
            name_atom,
            weak_id,
            new_procs: std::sync::RwLock::new(NewTracing::default()),
            new_ports: std::sync::RwLock::new(NewTracing::default()),
            on_load: std::sync::RwLock::new(crate::trace_bp::OnLoadPattern::default()),
            send_tracing: std::sync::RwLock::new(EventPattern::new(true)),
            receive_tracing: std::sync::RwLock::new(EventPattern::new(true)),
            links: raw::SessionLinks::new(),
        })
    }

    pub(crate) fn legacy() -> std::sync::Arc<Self> {
        Self::new(Tracer::Default, "legacy".to_owned(), -1)
    }

    pub(crate) fn key(&self) -> u64 {
        if self.weak_id < 0 {
            0
        } else {
            self.weak_id as u64 + 1
        }
    }

    fn name(&self) -> String {
        global_atoms()
            .text(self.name_atom)
            .map_or_else(String::new, |name| name.to_string())
    }
}

fn trace_ref_session_key(reference: &TracerRef) -> u64 {
    reference
        .session
        .downcast_ref::<ErtsTraceSession>()
        .map_or(0, ErtsTraceSession::key)
}

fn same_trace_session(reference: &TracerRef, session: &ErtsTraceSession) -> bool {
    reference
        .session
        .downcast_ref::<ErtsTraceSession>()
        .is_some_and(|found| std::ptr::eq(found, session))
}

fn trace_session_alive(reference: &TracerRef) -> bool {
    reference
        .session
        .downcast_ref::<ErtsTraceSession>()
        .is_some_and(|session| session.state.load(Ordering::Acquire) == TRACE_SESSION_ALIVE)
}

fn trace_ref_session(
    session: &ErtsTraceSession,
) -> std::sync::Arc<dyn std::any::Any + Send + Sync> {
    raw::reference(session)
}

/// `for (s = &erts_trace_session_0; s; s = s->next)` under `erts_trace_session_list_lock` held
/// for read.
// Port of erts/emulator/beam/erl_process.c:12669-12682 (erl_create_process) and
// erl_bif_trace.c:217-235 (term_to_session), OTP-29.1.1.
pub(crate) fn walk_sessions(
    runtime: &crate::process::Runtime,
    f: impl for<'a> FnMut(&'a ErtsTraceSession) -> bool,
) {
    runtime
        .trace_session_list
        .walk(&runtime.erts_trace_session_0, f);
}

fn session_object_for_runtime(
    runtime: &crate::process::Runtime,
    session: u64,
) -> Option<std::sync::Arc<ErtsTraceSession>> {
    runtime
        .trace_session_list
        .find(&runtime.erts_trace_session_0, |entry| {
            entry.key() == session
        })
}

fn link_session(runtime: &crate::process::Runtime, session: &std::sync::Arc<ErtsTraceSession>) {
    runtime
        .trace_session_list
        .insert_after_head(&runtime.erts_trace_session_0, session);
}

fn unlink_session(runtime: &crate::process::Runtime, session: &std::sync::Arc<ErtsTraceSession>) {
    runtime.trace_session_list.remove(session);
}

/// Add a cleared session to `erts_trace_cleaner_wait_list` and wake the system cleaner.
// Port of erts/emulator/beam/erl_bif_trace.c:553-599 (smp_bp_finisher and
// send_trace_cleaner_notification), OTP-29.1.1.
fn queue_trace_session_cleaner(
    runtime: &crate::process::Runtime,
    session: &std::sync::Arc<ErtsTraceSession>,
) {
    runtime.trace_cleaner_lists.push_wait(session);
    let Some(cleaner) = runtime.reg.whereis_proc_str("erts_trace_cleaner") else {
        return;
    };
    let notify = global_atoms().intern("notify").expect("trace cleaner atom");
    let message = Message::from_heap_block(
        Term::atom(notify),
        arinsal_term::message::MessageHeapBlock::with_words(0),
    );
    crate::erl_trace::send_sys_msg_proc(cleaner, cleaner, message);
}

/// Release the previous cleaner round, then take the sessions that finished breakpoint clearing.
// Port of erts/emulator/beam/erl_bif_trace.c:605-646 (erts_trace_cleaner_check_0), OTP-29.1.1.
pub(crate) fn trace_cleaner_check(process: &Process) -> bool {
    let Some(runtime) = process.runtime else {
        return false;
    };
    runtime
        .trace_cleaner_lists
        .advance_round(|session| session.state.store(TRACE_SESSION_DEAD, Ordering::Release))
}

/// Remove refs of the sessions in the active cleaner round from its current process and ack it.
// Port of erts/emulator/beam/erl_bif_trace.c:680-729 (handle_trace_clean_rpc), OTP-29.1.1.
pub(crate) fn handle_trace_clean_rpc(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    _arg: Option<Box<dyn std::any::Any + Send>>,
    _reds: Option<&mut i32>,
    _heap: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Result<Term, VmError> {
    let Some(runtime) = process.runtime else {
        return Ok(Term::NIL);
    };
    runtime.trace_cleaner_lists.walk_do(|current| {
        ctx.erts_change_tracee(F_SENSITIVE, |refs| {
            refs.retain(|reference| !same_trace_session(reference, current));
        });
    });
    if let Some(cleaner) = runtime.reg.whereis_proc_str("erts_trace_cleaner")
        && let Some(pid) = ctx.pid().to_term()
    {
        let message =
            Message::from_heap_block(pid, arinsal_term::message::MessageHeapBlock::with_words(0));
        crate::erl_trace::send_sys_msg_proc(ctx.pid(), cleaner, message);
    }
    Ok(Term::NIL)
}

/// Delete clearing-session refs from one port. Ports are handled synchronously by the cleaner.
// Port of erts/emulator/beam/erl_trace.c:3746-3765 (delete_unalive_trace_refs), OTP-29.1.1.
pub(crate) fn delete_unalive_port_refs(runtime: &crate::process::Runtime, port: u64) {
    change_port_tracee(runtime, port, |refs| {
        refs.retain(trace_session_alive);
    });
}

pub(crate) fn session_object_for_process(
    process: &Process,
    session: u64,
) -> Option<std::sync::Arc<ErtsTraceSession>> {
    if session == 0 {
        return process
            .runtime
            .as_ref()
            .map(|runtime| runtime.erts_trace_session_0.clone());
    }
    process
        .runtime
        .as_ref()
        .and_then(|runtime| session_object_for_runtime(runtime, session))
}

/// The first session of the process's runtime that satisfies `test`.
fn find_session(
    process: &Process,
    test: impl Fn(&ErtsTraceSession) -> bool,
) -> Option<std::sync::Arc<ErtsTraceSession>> {
    let runtime = process.runtime.as_ref()?;
    runtime
        .trace_session_list
        .find(&runtime.erts_trace_session_0, test)
}

/// Run `f` on the session of `scope`; the legacy session (id 0) is created when missing.
fn with_session<R>(
    process: &Process,
    session: u64,
    f: impl FnOnce(&ErtsTraceSession) -> R,
) -> Option<R> {
    if session == 0 {
        let legacy = process.runtime.as_ref()?.erts_trace_session_0.clone();
        return Some(f(&legacy));
    }
    session_object_for_process(process, session).map(|session| f(&session))
}

/// `erts_change_new_p_tracing` and the count update of `erts_change_new_procs_tracing` /
/// `erts_change_new_ports_tracing`: `cnt` counts the sessions whose new-process (or new-port)
/// tracer is not nil.
// Port of erts/emulator/beam/erl_trace.c:545-607, OTP-29.1.1.
fn change_new_p_tracing(
    cnt: &AtomicU64,
    new_tracing: &mut NewTracing,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) {
    let was_tracer = new_tracing.tracer.is_some();
    if how_on {
        new_tracing.flags |= flags;
        new_tracing.tracer = Some(tracer);
    } else {
        new_tracing.flags &= !flags;
    }
    if new_tracing.flags == 0 {
        new_tracing.tracer = None;
    }
    match (was_tracer, new_tracing.tracer.is_some()) {
        (false, true) => {
            cnt.fetch_add(1, Ordering::Relaxed);
        }
        (true, false) => {
            cnt.fetch_sub(1, Ordering::Relaxed);
        }
        _ => {}
    }
}

// erl_trace.c: erts_trace_session_destructor.
arinsal_term::magic_payload!(TraceSessionHandle => erts_trace_session_destructor);
struct TraceSessionHandle {
    session: std::sync::Arc<ErtsTraceSession>,
    runtime: &'static crate::process::Runtime,
}

// Port of erts/emulator/beam/erl_bif_trace.c:1188-1213 (tracer_session_destructor), OTP-29.1.1.
impl Drop for TraceSessionHandle {
    fn drop(&mut self) {
        schedule_trace_session_destroy_aux(self.runtime, self.session.clone());
    }
}

#[derive(Clone)]
struct EventPattern {
    enabled: bool,
    match_spec: Option<OwnedTerm>,
}

impl EventPattern {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            match_spec: None,
        }
    }
}

/// Emit a dirty NIF `enif_send` trace event while the scheduler has released the task cell.
///
/// Port of erts/emulator/beam/erl_nif.c:1005 (trace_send), OTP-29.1.1.
pub(crate) fn emit_dirty_send(
    runtime: &crate::process::Runtime,
    subject: Pid,
    target: Term,
    message: Term,
) {
    emit_external_process_event(runtime, subject, SEND, "send", &[message, target]);
}

pub(crate) fn configure_session(
    process: &Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    pid: Pid,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) -> u64 {
    let Some(session_ref) = session_object_for_process(process, session) else {
        return 0;
    };
    // Port of erts/emulator/beam/erl_trace.c:3680-3830 (erts_change_proc_trace_session_flags),
    // OTP-29.1.1.
    let (before, _) = change_tracee_locked(ctx, pid, |refs| {
        apply_session_change(refs, &session_ref, how_on, flags, &tracer)
    })
    .unwrap_or((0, false));
    before
}

/// `start_trace` on a process: the tracee is locked with `ERTS_PROC_LOCKS_ALL`, so the change is
/// not interleaved with the tracee's signal handling (which holds its main lock), and a tracee
/// that keeps a live tracer is left alone. Returns whether the change was applied.
// Port of erts/emulator/beam/erl_bif_trace.c:853-863 and 1103-1108 (erts_internal_trace_3,
// start_trace: `erts_pid2proc(p, ERTS_PROC_LOCK_MAIN, pid_spec, ERTS_PROC_LOCKS_ALL)`),
// OTP-29.1.1.
pub(crate) fn start_trace(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    pid: Pid,
    how_on: bool,
    flags: u64,
    tracer: &Tracer,
) -> bool {
    let Some(session_ref) = session_object_for_process(process, session) else {
        return false;
    };
    ctx.erts_pid2proc_opt(
        pid,
        arinsal_sched::ERTS_PROC_LOCKS_ALL,
        0,
        |_task, tracee| {
            if how_on && traced_by_other(process, session, pid, tracer) {
                return false;
            }
            change_own_tracee(tracee, |refs| {
                apply_session_change(refs, &session_ref, how_on, flags, tracer)
            });
            true
        },
    )
    // A pid that exited meanwhile is left untraced, as `configure_session` does.
    .unwrap_or(true)
}

/// `get_tracer_ref` / `new_tracer_ref` and the flag change of one session: returns the flags
/// before and whether the session still traces. A new reference goes first.
// Port of erts/emulator/beam/erl_trace.c:3680-3830, OTP-29.1.1.
fn apply_session_change(
    refs: &mut Vec<TracerRef>,
    session: &ErtsTraceSession,
    how_on: bool,
    flags: u64,
    tracer: &Tracer,
) -> (u64, bool) {
    let at = refs
        .iter()
        .position(|reference| same_trace_session(reference, session));
    let before = at.map_or(0, |at| refs[at].flags);
    if how_on {
        match at {
            Some(at) => {
                refs[at].flags |= flags;
                refs[at].tracer = tracer.clone();
            }
            None => refs.insert(
                0,
                TracerRef {
                    session: trace_ref_session(session),
                    flags,
                    tracer: tracer.clone(),
                },
            ),
        }
    } else if let Some(at) = at {
        refs[at].flags &= !flags;
    }
    let traced = refs
        .iter()
        .any(|reference| same_trace_session(reference, session) && reference.flags != 0);
    (before, traced)
}

/// Configure flags on a port in one trace session.
// Port of erts/emulator/beam/erl_bif_trace.c:826-888 (start_trace port ref), OTP-29.1.1.
pub(crate) fn configure_port(
    process: &Process,
    session: u64,
    port: u64,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) -> u64 {
    let Some(runtime) = process.runtime.as_ref() else {
        return 0;
    };
    let Some(session_ref) = session_object_for_process(process, session) else {
        return 0;
    };
    change_port_tracee(runtime, port, |refs| {
        apply_session_change(refs, &session_ref, how_on, flags, &tracer).0
    })
    .unwrap_or(0)
}

/// `erts_change_new_ports_tracing`.
// Port of erts/emulator/beam/erl_trace.c:584-607, OTP-29.1.1.
pub(crate) fn configure_new_ports(
    process: &Process,
    session: u64,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) {
    let Some(runtime) = process.runtime.as_ref() else {
        return;
    };
    with_session(process, session, |s| {
        change_new_p_tracing(
            &runtime.erts_new_ports_trace_cnt,
            &mut s.new_ports.write().unwrap(),
            how_on,
            flags,
            tracer,
        );
    });
}

/// Apply the session defaults to a newly registered port.
// Port of erts/emulator/beam/erl_trace.c:615-639 (new port trace flags), OTP-29.1.1.
pub(crate) fn port_opened(runtime: &crate::process::Runtime, port: u64) {
    // io.c:422: `if (erts_refc_read(&erts_new_ports_trace_cnt, 0))`.
    if runtime.erts_new_ports_trace_cnt.load(Ordering::Relaxed) == 0 {
        return;
    }
    change_port_tracee(runtime, port, |refs| {
        walk_sessions(runtime, |session| {
            let (flags, tracer) = {
                let new_ports = session.new_ports.read().unwrap();
                (
                    new_ports.flags,
                    new_ports.tracer.clone().unwrap_or(Tracer::Default),
                )
            };
            if flags != 0 {
                apply_session_change(refs, session, true, flags, &tracer);
            }
            true
        });
    });
}

/// The closed port's tracer references go with it (`delete_all_trace_refs` on its common part);
/// references of other tracees it traced with are dropped lazily by the enabled-checks.
// Port of erts/emulator/beam/io.c (terminate_port: delete_all_trace_refs), OTP-29.1.1.
pub(crate) fn port_closed(handle: &crate::port::PortHandle) {
    let mut refs = handle.tracee.lock();
    if !refs.is_empty() {
        refs.clear();
        handle.trace_flags.store(0, Ordering::Release);
    }
}

/// The tracer entry of `port` in `session`, dropped first when its tracer is gone.
// Port of erts/emulator/beam/erl_trace.c:3322-3376 (is_tracer_ref_enabled: an enabled-check
// that finds the tracer dead deletes the tracer ref of a port), OTP-29.1.1.
fn live_port_entry(process: &Process, session: u64, port: u64) -> Option<Entry> {
    let runtime = process.runtime.as_ref()?;
    let found = port_tracee_refs(runtime, port)
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)?;
    if trace_session_alive(&found) && tracer_exists(process, &found.tracer) {
        return Some(Entry {
            flags: found.flags,
            tracer: found.tracer,
        });
    }
    change_port_tracee(runtime, port, |refs| {
        refs.retain(|tracer_ref| trace_ref_session_key(tracer_ref) != session);
    });
    None
}

pub(crate) fn port_flags(process: &Process, session: u64, port: u64) -> u64 {
    live_port_entry(process, session, port).map_or(0, |entry| entry.flags)
}

/// Whether `port` has a live trace session for `class`.
// Port of erts/emulator/beam/io.c:674 (`ERTS_IS_P_TRACED_FL(port, F_TRACE_PORTS)`), OTP-29.1.1.
pub(crate) fn port_trace_enabled(runtime: &crate::process::Runtime, port: u64, class: u64) -> bool {
    runtime
        .ports
        .with(port, |handle| {
            u64::from(handle.trace_flags.load(Ordering::Acquire)) & class != 0
        })
        .unwrap_or(false)
}

pub(crate) fn port_tracer(process: &Process, session: u64, port: u64) -> Option<Tracer> {
    live_port_entry(process, session, port).map(|entry| entry.tracer)
}

/// Emit a port event to its configured trace-session destinations.
// Port of erts/emulator/beam/erl_trace.c:1998-2053 (trace_port_open and trace_port), OTP-29.1.1.
pub(crate) fn emit_port_event(
    runtime: &crate::process::Runtime,
    port: u64,
    class: u64,
    name: &str,
    fields: &[Term],
) {
    let Ok(scheduler) = runtime.scheduler() else {
        return;
    };
    let Some(handle) = runtime.ports.get(port) else {
        return;
    };
    emit_port_event_scoped(&handle, scheduler, class, name, fields);
}

/// `trace_port(prt, ...)`: the tracee is the port itself, which may already be out of the port
/// table while it terminates.
pub(crate) fn emit_port_event_scoped(
    port_handle: &crate::port::PortHandle,
    scheduler: &arinsal_sched::Scheduler<Process>,
    class: u64,
    name: &str,
    fields: &[Term],
) {
    if !is_port_handle_traced_fl(port_handle, class) {
        return;
    }
    let port = port_handle.id();
    let runtime = port_handle.runtime().expect("a port has its runtime");
    delete_unalive_port_refs(runtime, port);
    let entries = port_handle
        .tracee
        .lock()
        .clone()
        .into_iter()
        .filter(|tracer_ref| tracer_ref.flags & class != 0)
        .map(|tracer_ref| {
            (
                trace_ref_session_key(&tracer_ref),
                Entry {
                    flags: tracer_ref.flags,
                    tracer: tracer_ref.tracer,
                },
            )
        })
        // Port of erts/emulator/beam/erl_trace.c:2230-2290 (trace_port_send): a session whose
        // send trace is off (`trace:send(Session, false, [])`) gets no send events.
        .filter(|(session, _)| {
            class & SEND == 0
                || session_object_for_runtime(runtime, *session)
                    .and_then(|session| event_pattern_for_session(&session, "send"))
                    .is_none_or(|pattern| pattern.enabled)
        })
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return;
    }
    let Some(port_term) = Term::port(port) else {
        return;
    };
    for entry in entries {
        let mut heap = VecHeap::new();
        let Ok(port_term) = copy_term(port_term, &mut heap) else {
            continue;
        };
        let Ok(mut values) = fields
            .iter()
            .map(|field| copy_term(*field, &mut heap))
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        values.splice(0..0, [port_term, crate::atom_cache::put(name)]);
        values.insert(
            0,
            crate::atom_cache::put(
                if entry.flags & (TIMESTAMP | MONOTONIC_TIMESTAMP | STRICT_MONOTONIC_TIMESTAMP) != 0
                {
                    "trace_ts"
                } else {
                    "trace"
                },
            ),
        );
        if entry.flags & TIMESTAMP != 0 {
            let micros = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros();
            let stamp = [
                (micros / 1_000_000 / 1_000_000) as i64,
                (micros / 1_000_000 % 1_000_000) as i64,
                (micros % 1_000_000) as i64,
            ]
            .map(|value| Term::small(value).unwrap_or(Term::NIL));
            if let Ok(stamp) = TermBuilder::new(&mut heap).tuple(&stamp) {
                values.push(stamp);
            }
        } else if entry.flags & (MONOTONIC_TIMESTAMP | STRICT_MONOTONIC_TIMESTAMP) != 0 {
            static START: OnceLock<std::time::Instant> = OnceLock::new();
            values.push(
                Term::small(
                    i64::try_from(
                        START
                            .get_or_init(std::time::Instant::now)
                            .elapsed()
                            .as_nanos(),
                    )
                    .unwrap_or(i64::MAX),
                )
                .unwrap_or(Term::NIL),
            );
        }
        let Ok(event) = TermBuilder::new(&mut heap).tuple(&values) else {
            continue;
        };
        let Ok(message) = Message::copy_from(event) else {
            continue;
        };
        match entry.tracer {
            Tracer::Pid(tracer) => {
                let _ = scheduler.send(tracer, tracer, message);
            }
            Tracer::Port(_) | Tracer::Module { .. } | Tracer::Default => {}
        }
    }
}

/// Emit a process trace event whose cause is a port operation rather than a process instruction.
pub(crate) fn emit_external_process_event(
    runtime: &crate::process::Runtime,
    subject: Pid,
    class: u64,
    name: &str,
    fields: &[Term],
) -> bool {
    let Ok(scheduler) = runtime.scheduler() else {
        return false;
    };
    // The caller holds no context of the tracee: the summary word first, then the references
    // under the tracee's trace lock.
    if scheduler
        .erts_proc_trace_flags(subject)
        .is_none_or(|word| word & F_SENSITIVE != 0 || u64::from(word) & class == 0)
    {
        return false;
    }
    let entries = scheduler
        .erts_proc_tracee(subject)
        .unwrap_or_default()
        .into_iter()
        .filter(|tracer_ref| tracer_ref.flags & class != 0)
        .map(|tracer_ref| Entry {
            flags: tracer_ref.flags,
            tracer: tracer_ref.tracer,
        })
        .collect::<Vec<_>>();
    let Some(subject_term) = subject.to_term() else {
        return false;
    };
    let mut traced = false;
    for entry in entries {
        let Tracer::Pid(tracer) = entry.tracer else {
            continue;
        };
        if tracer == subject {
            continue;
        }
        let mut heap = VecHeap::new();
        let mut values = Vec::with_capacity(fields.len() + 3);
        values.extend([
            Term::atom(arinsal_term::atoms::TRACE),
            subject_term,
            crate::atom_cache::put(name),
        ]);
        let Ok(fields) = fields
            .iter()
            .map(|field| copy_term(*field, &mut heap))
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        values.extend(fields);
        let Ok(event) = TermBuilder::new(&mut heap).tuple(&values) else {
            continue;
        };
        let Ok(message) = Message::copy_from(event) else {
            continue;
        };
        let _ = scheduler.send(subject, tracer, message);
        traced = true;
    }
    traced
}

pub(crate) fn traced_port_by_other(
    process: &mut Process,
    session: u64,
    port: u64,
    tracer: &Tracer,
) -> bool {
    let current = process
        .runtime
        .as_ref()
        .map(|runtime| port_tracee_refs(runtime, port))
        .unwrap_or_default()
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session && tracer_ref.flags != 0)
        .map(|tracer_ref| tracer_ref.tracer);
    let Some(current) = current else {
        return false;
    };
    let same = match (&current, tracer) {
        (Tracer::Default, Tracer::Default) => true,
        (Tracer::Pid(a), Tracer::Pid(b)) => a == b,
        (Tracer::Port(a), Tracer::Port(b)) => a == b,
        (
            Tracer::Module { module, state, .. },
            Tracer::Module {
                module: other_module,
                state: other_state,
                ..
            },
        ) => module == other_module && state == other_state,
        _ => false,
    };
    if same {
        return false;
    }
    let Some(runtime) = process.runtime.as_ref() else {
        return false;
    };
    match current {
        Tracer::Default => false,
        Tracer::Pid(tracer) => runtime
            .scheduler()
            .is_ok_and(|scheduler| scheduler.lookup(tracer)),
        Tracer::Port(tracer) => runtime.ports.contains(tracer),
        Tracer::Module { module, state } => {
            module_tracer_alive(process, &module, &state, Term::port(port))
        }
    }
}

pub(crate) fn new_port_flags(process: &Process, session: u64) -> u64 {
    get_new_p_tracing(process, session, |s| &s.new_ports).0
}

pub(crate) fn new_port_tracer(process: &Process, session: u64) -> Option<Tracer> {
    get_new_p_tracing(process, session, |s| &s.new_ports).1
}

/// Sessions that trace new processes, newest first.
// Port of erts/emulator/beam/erl_bif_trace.c:2441-2465 (trace_info_new), OTP-29.1.1.
pub(crate) fn new_process_session_refs(process: &Process) -> Vec<(String, i64)> {
    new_session_refs(process, |s| &s.new_procs)
}

/// Sessions that trace new ports, newest first.
pub(crate) fn new_port_session_refs(process: &Process) -> Vec<(String, i64)> {
    new_session_refs(process, |s| &s.new_ports)
}

fn new_session_refs(
    process: &Process,
    which: impl Fn(&ErtsTraceSession) -> &std::sync::RwLock<NewTracing>,
) -> Vec<(String, i64)> {
    let Some(runtime) = process.runtime.as_ref() else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    walk_sessions(runtime, |session| {
        if session.key() != 0 && which(session).read().unwrap().flags != 0 {
            refs.push((session.name(), session.weak_id));
        }
        true
    });
    refs.sort_unstable_by_key(|(_, weak_id)| std::cmp::Reverse(*weak_id));
    refs
}

pub(crate) fn port_session_refs(process: &Process, port: u64) -> Vec<(String, i64)> {
    let port_refs = process
        .runtime
        .as_ref()
        .map(|runtime| port_tracee_refs(runtime, port))
        .unwrap_or_default();
    let mut refs = port_refs
        .iter()
        .filter(|tracer_ref| tracer_ref.flags != 0 && trace_session_alive(tracer_ref))
        .filter_map(|tracer_ref| {
            tracer_ref
                .session
                .downcast_ref::<ErtsTraceSession>()
                .filter(|session| session.weak_id >= 0)
                .map(|session| (session.name(), session.weak_id))
        })
        .collect::<Vec<_>>();
    if port_refs
        .iter()
        .any(|tracer_ref| trace_ref_session_key(tracer_ref) == 0 && tracer_ref.flags != 0)
    {
        refs.push(("legacy".to_owned(), -1));
    }
    refs.sort_unstable_by_key(|(_, weak_id)| std::cmp::Reverse(*weak_id));
    refs
}

/// Whether `pid` is already traced in `session` by a live tracer other than `tracer`.
// Port of erts/emulator/beam/erl_bif_trace.c:853-863 (start_trace), OTP-29.1.1.
pub(crate) fn traced_by_other(
    process: &mut Process,
    session: u64,
    pid: Pid,
    tracer: &Tracer,
) -> bool {
    let current = tracee_ref(process, session, pid)
        .filter(|tracer_ref| tracer_ref.flags != 0)
        .map(|tracer_ref| tracer_ref.tracer);
    let Some(current) = current else {
        return false;
    };
    let same = match (&current, tracer) {
        (Tracer::Default, Tracer::Default) => true,
        (Tracer::Pid(a), Tracer::Pid(b)) => a == b,
        (Tracer::Port(a), Tracer::Port(b)) => a == b,
        (
            Tracer::Module { module, state, .. },
            Tracer::Module {
                module: other_module,
                state: other_state,
                ..
            },
        ) => module == other_module && state == other_state,
        _ => false,
    };
    if same {
        return false;
    }
    let Some(runtime) = process.runtime.as_ref() else {
        return false;
    };
    match current {
        Tracer::Default => false,
        Tracer::Pid(tracer) => runtime
            .scheduler()
            .is_ok_and(|scheduler| scheduler.lookup(tracer)),
        Tracer::Port(id) => runtime.ports.contains(id),
        Tracer::Module { module, state } => {
            module_tracer_alive(process, &module, &state, pid.to_term())
        }
    }
}

/// Whether a module tracer still answers `enabled(trace_status, ...)` with `trace` or `discard`.
// Port of erts/emulator/beam/erl_trace.c:3374-3390 (erts_is_tracer_enabled), OTP-29.1.1: a
// tracer whose module was deleted, purged or reloaded without the NIFs is no longer a tracer.
fn module_tracer_alive(
    process: &mut Process,
    module: &str,
    state: &OwnedTerm,
    tracee: Option<Term>,
) -> bool {
    let Some(tracee) = tracee else {
        return false;
    };
    let Ok(state) = from_owned(
        state,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    ) else {
        return false;
    };
    let result = crate::natives::nif::invoke_tracer(
        process,
        module,
        "enabled",
        None,
        &[Term::atom(arinsal_term::atoms::TRACE_STATUS), state, tracee],
    );
    result == Some(Term::atom(arinsal_term::atoms::TRACE))
        || result == Some(Term::atom(arinsal_term::atoms::DISCARD))
}

// Port of erts/emulator/beam/erl_process.c:12692-12705, OTP-29.1.1.
fn replace_session_flags(
    process: &Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    pid: Pid,
    flags: u64,
    tracer: Tracer,
) {
    let Some(session_ref) = session_object_for_process(process, session) else {
        return;
    };
    let _ = change_tracee_locked(ctx, pid, |refs| {
        refs.retain(|r| trace_ref_session_key(r) != session);
        if flags != 0 {
            refs.insert(
                0,
                TracerRef {
                    session: trace_ref_session(&session_ref),
                    flags,
                    tracer: tracer.clone(),
                },
            );
        }
    });
}

/// `ERTS_P_ALL_TRACE_FLAGS(pid)` unless the process is sensitive: the OR of its references'
/// flags is the summary word itself.
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED / ERTS_TRACE_FLAGS), OTP-29.1.1.
pub(crate) fn flags(process: &Process, pid: Pid) -> u64 {
    let word = trace_flags_word(process, pid);
    if word & F_SENSITIVE != 0 {
        return 0;
    }
    u64::from(word)
}

pub(crate) fn clear_runtime(runtime: &crate::process::Runtime) {
    walk_sessions(runtime, |session| {
        if session.key() != 0 {
            session.state.store(TRACE_SESSION_DEAD, Ordering::Release);
        }
        true
    });
}

/// Store the state of an ERTS send or receive trace event pattern.
// Port of erts/emulator/beam/erl_bif_trace.c:2800-2828 (stage_trace_event_pattern), OTP-29.1.1.
pub(crate) fn set_event_pattern(
    process: &Process,
    session: u64,
    event: &str,
    enabled: bool,
    match_spec: Option<OwnedTerm>,
) {
    let event = match event {
        "send" => "send",
        "receive" => "receive",
        _ => return,
    };
    let Some(session) = session_object_for_process(process, session) else {
        return;
    };
    let pattern = EventPattern {
        enabled,
        match_spec,
    };
    match event {
        "send" => *session.send_tracing.write().unwrap() = pattern,
        "receive" => *session.receive_tracing.write().unwrap() = pattern,
        _ => unreachable!(),
    }
}

fn event_pattern(process: &Process, session: u64, event: &str) -> Option<EventPattern> {
    let session = session_object_for_process(process, session)?;
    event_pattern_for_session(&session, event)
}

fn event_pattern_for_session(session: &ErtsTraceSession, event: &str) -> Option<EventPattern> {
    match event {
        "send" => Some(session.send_tracing.read().unwrap().clone()),
        "receive" => Some(session.receive_tracing.read().unwrap().clone()),
        _ => None,
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:2474-2505, OTP-29.1.1.
pub(crate) fn event_match_spec(
    process: &Process,
    session: u64,
    event: &str,
) -> (bool, Option<OwnedTerm>) {
    event_pattern(process, session, event)
        .map(|pattern| (pattern.enabled, pattern.match_spec))
        .unwrap_or((true, None))
}

pub(crate) fn event_session_refs(process: &Process, event: &str) -> Vec<(String, i64)> {
    let _ = event;
    session_refs(process)
}

/// Trace flags of `pid` in `session` that generate events: none for a sensitive process.
// Port of erts/emulator/beam/erl_trace.c:3798 (erts_sum_all_trace_flags), OTP-29.1.1.
pub(crate) fn active_session_flags(process: &Process, session: u64, pid: Pid) -> u64 {
    if is_sensitive(process, pid) {
        return 0;
    }
    session_flags(process, session, pid)
}

pub(crate) fn session_flags(process: &Process, session: u64, pid: Pid) -> u64 {
    tracee_ref(process, session, pid).map_or(0, |tracer_ref| tracer_ref.flags)
}

/// The flags `trace_info(Pid, flags)` reports: those of an enabled tracer only.
// Port of erts/emulator/beam/erl_bif_trace.c:1585-1650 (trace_info_tracee), OTP-29.1.1.
pub(crate) fn trace_info_flags(process: &Process, session: u64, pid: Pid) -> u64 {
    enabled_tracee_refs(process, pid)
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)
        .map_or(0, |tracer_ref| tracer_ref.flags)
}

fn set_session_flags(
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    pid: Pid,
    clear: u64,
    set: u64,
    tracer: Option<Tracer>,
) -> bool {
    change_tracee_locked(ctx, pid, |refs| {
        let Some(tracer_ref) = refs
            .iter_mut()
            .find(|reference| trace_ref_session_key(reference) == session)
        else {
            return false;
        };
        tracer_ref.flags = (tracer_ref.flags & !clear) | set;
        if let Some(tracer) = tracer {
            tracer_ref.tracer = tracer;
        }
        true
    })
    .unwrap_or(false)
}

fn trace_action_target(process: &Process, current: Pid, value: Term) -> Option<Pid> {
    if let Some(pid) = Pid::from_term(value) {
        return Some(pid);
    }
    let owned = to_owned(value).ok()?;
    let OwnedTerm::Atom(name) = &owned else {
        return None;
    };
    process
        .runtime
        .as_ref()?
        .reg
        .whereis_proc_str(name)
        .or_else(|| (name == "self").then_some(current))
}

fn trace_action_flags(value: Term) -> Option<(u64, Option<Tracer>)> {
    let mut flags = 0;
    let mut tracer = None;
    let owned = to_owned(value).ok()?;
    let values = match &owned {
        OwnedTerm::Atom(name) => {
            if name == "all" {
                return crate::natives::proc::trace_flag_bit("all").map(|bits| (bits, None));
            }
            std::slice::from_ref(&owned)
        }
        OwnedTerm::Nil => &[],
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems.as_slice(),
        _ => return None,
    };
    for flag in values {
        if let OwnedTerm::Atom(name) = flag {
            flags |= crate::natives::proc::trace_flag_bit(name)?;
            continue;
        }
        match flag {
            OwnedTerm::Tuple(fields)
                if fields.len() == 2
                    && fields.first() == Some(&OwnedTerm::Atom("tracer".into())) =>
            {
                let OwnedTerm::Pid {
                    node,
                    id,
                    serial,
                    creation,
                } = &fields[1]
                else {
                    return None;
                };
                if node != "nonode@nohost" || *creation != 0 {
                    return None;
                }
                tracer = Some(Tracer::Pid(Pid::from_term(Term::pid(*id, *serial)?)?));
            }
            _ => return None,
        }
    }
    Some((flags, tracer))
}

// Port of erts/emulator/beam/erl_trace.c:3374-3390 (erts_is_tracer_enabled), OTP-29.1.1.
fn match_trace_tracer_alive(process: &mut Process, tracee: Pid, tracer: &Tracer) -> bool {
    match tracer {
        Tracer::Default => true,
        Tracer::Pid(pid) => process.runtime.as_ref().is_some_and(|runtime| {
            runtime
                .scheduler()
                .is_ok_and(|scheduler| scheduler.lookup(*pid))
        }),
        Tracer::Port(port) => process
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.ports.contains(*port)),
        Tracer::Module { module, state } => {
            module_tracer_alive(process, module, state, tracee.to_term())
        }
    }
}

// Port of erts/emulator/beam/erl_db_util.c:251-267,3023-3090
// (set_match_trace and do_trace), OTP-29.1.1: the resolved session tracer is installed on the
// tracee, a nil tracer clears trace flags, and an inactive tracer rejects the update.
fn apply_match_trace_action(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    current: Pid,
    name: &str,
    args: &[Term],
) -> bool {
    let (target, clear, set, tracer) = match (name, args) {
        ("enable_trace", [flag]) => {
            let Some((flags, tracer)) = trace_action_flags(*flag) else {
                return false;
            };
            (current, 0, flags, tracer)
        }
        ("enable_trace", [target, flag]) => {
            let (Some(target), Some((flags, tracer))) = (
                trace_action_target(process, current, *target),
                trace_action_flags(*flag),
            ) else {
                return false;
            };
            (target, 0, flags, tracer)
        }
        ("disable_trace", [flag]) => {
            let Some((flags, _)) = trace_action_flags(*flag) else {
                return false;
            };
            (current, flags, 0, None)
        }
        ("disable_trace", [target, flag]) => {
            let (Some(target), Some((flags, _))) = (
                trace_action_target(process, current, *target),
                trace_action_flags(*flag),
            ) else {
                return false;
            };
            (target, flags, 0, None)
        }
        ("trace", [disable, enable]) => {
            let (Some((clear, _)), Some((set, tracer))) =
                (trace_action_flags(*disable), trace_action_flags(*enable))
            else {
                return false;
            };
            let tracer = tracer
                .or_else(|| process_tracer(process, session, current))
                .or_else(|| session_tracer(process, session));
            if tracer.is_none() {
                (current, u64::MAX, 0, None)
            } else {
                (current, clear, set, tracer)
            }
        }
        ("trace", [target, disable, enable]) => {
            let (Some(target), Some((clear, _)), Some((set, tracer))) = (
                trace_action_target(process, current, *target),
                trace_action_flags(*disable),
                trace_action_flags(*enable),
            ) else {
                return false;
            };
            let tracer = tracer
                .or_else(|| process_tracer(process, session, current))
                .or_else(|| session_tracer(process, session));
            if tracer.is_none() {
                (target, u64::MAX, 0, None)
            } else {
                (target, clear, set, tracer)
            }
        }
        _ => return false,
    };
    if let Some(tracer) = tracer.as_ref()
        && !match_trace_tracer_alive(process, target, tracer)
    {
        return false;
    }
    let applied = set_session_flags(ctx, session, target, clear, set, tracer.clone());
    if applied {
        return true;
    }
    if set == 0 {
        return true;
    }
    // Port of erts/emulator/beam/erl_db_util.c:2868-2901 (matchEnableTrace and matchTrace2),
    // OTP-29.1.1: enabling another process inherits the tracee's session tracer.
    let Some(tracer) = tracer
        .or_else(|| process_tracer(process, session, current))
        .or_else(|| session_tracer(process, session))
    else {
        return false;
    };
    replace_session_flags(process, ctx, session, target, set, tracer);
    true
}

// Port of erts/emulator/beam/erl_db_util.c:3007-3018 (matchSilent), OTP-29.1.1.
fn set_session_silent(process: &Process, session: u64, pid: Pid, silent: bool) {
    let _ = change_tracee(process, pid, |refs| {
        if let Some(tracer_ref) = refs
            .iter_mut()
            .find(|reference| trace_ref_session_key(reference) == session)
        {
            if silent {
                tracer_ref.flags |= SILENT;
            } else {
                tracer_ref.flags &= !SILENT;
            }
        }
    });
}

// Port of erts/emulator/beam/erl_trace.c:559-582, OTP-29.1.1.
pub(crate) fn configure_new_processes(
    process: &Process,
    session: u64,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) {
    let Some(runtime) = process.runtime.as_ref() else {
        return;
    };
    with_session(process, session, |s| {
        change_new_p_tracing(
            &runtime.erts_new_procs_trace_cnt,
            &mut s.new_procs.write().unwrap(),
            how_on,
            flags,
            tracer,
        );
    });
}

/// The new-process (or new-port) trace flags and tracer of `session`; a tracer that no longer
/// exists is dropped from the session.
// Port of erts/emulator/beam/erl_trace.c:495-545 (get_new_p_tracing), OTP-29.1.1.
fn get_new_p_tracing(
    process: &Process,
    session: u64,
    which: impl Fn(&ErtsTraceSession) -> &std::sync::RwLock<NewTracing>,
) -> (u64, Option<Tracer>) {
    let Some(session) = session_object_for_process(process, session) else {
        return (0, None);
    };
    get_new_p_tracing_from_session(process, &session, which(&session))
}

fn get_new_p_tracing_from_session(
    process: &Process,
    session: &ErtsTraceSession,
    new_tracing: &std::sync::RwLock<NewTracing>,
) -> (u64, Option<Tracer>) {
    if session.state.load(Ordering::Acquire) != TRACE_SESSION_ALIVE {
        return (0, None);
    }
    let (flags, tracer) = {
        let tracing = new_tracing.read().unwrap();
        (tracing.flags, tracing.tracer.clone())
    };
    if tracer
        .as_ref()
        .is_some_and(|tracer| !tracer_exists(process, tracer))
    {
        *new_tracing.write().unwrap() = NewTracing::default();
        return (0, None);
    }
    (flags, tracer)
}

pub(crate) fn new_process_flags(process: &Process, session: u64) -> u64 {
    get_new_p_tracing(process, session, |s| &s.new_procs).0
}

pub(crate) fn new_process_tracer(process: &Process, session: u64) -> Option<Tracer> {
    get_new_p_tracing(process, session, |s| &s.new_procs).1
}

pub(crate) fn tracer(process: &Process, pid: Pid) -> Option<Tracer> {
    process_tracer(process, 0, pid)
}

/// `delete_unalive_trace_refs` of the exiting process: references of destroyed sessions go
/// before the exit continues, so no event is delivered to them from the exit path.
// Port of erts/emulator/beam/erl_trace.c:3746 (delete_unalive_trace_refs), called from
// erl_process.c:14433 (erts_continue_exit_process), OTP-29.1.1.
pub(crate) fn delete_unalive_refs(ctx: &RunCtx<'_, crate::Process>, _process: &Process) {
    change_own_tracee(ctx, |refs| {
        refs.retain(|tracer_ref| {
            tracer_ref
                .session
                .downcast_ref::<ErtsTraceSession>()
                .is_some_and(|session| session.state.load(Ordering::Acquire) == TRACE_SESSION_ALIVE)
        });
    });
}

/// `delete_all_trace_refs` of the exiting process the context acts as.
// Port of erts/emulator/beam/erl_trace.c:3774 (delete_all_trace_refs), OTP-29.1.1.
pub(crate) fn clear(ctx: &RunCtx<'_, crate::Process>) {
    change_own_tracee(ctx, Vec::clear);
}

/// Keep only the `exiting` flag of an exiting process's trace entries, so its scheduling
/// events stay visible until `out_exited` while all other events stop at exit.
// Port of erts/emulator/beam/erl_process.c:14784 (delete_all_trace_refs after out_exited), OTP-29.1.1.
pub(crate) fn retain_exiting(ctx: &RunCtx<'_, crate::Process>) {
    change_own_tracee(ctx, |refs| {
        for tracer_ref in refs.iter_mut() {
            tracer_ref.flags &= EXITING;
        }
    });
}

/// Port of erts/emulator/beam/beam_bp.c:1115-1285 (generic entry breakpoint), OTP-29.1.1.
/// Emit a call event after the function entry has resolved its trace pattern.
pub(crate) fn call_event(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    module: &str,
    function: &str,
    args: &[Term],
    local: bool,
) -> Result<Vec<CallActions>, VmError> {
    call_event_scope(vm, process, ctx, module, function, args, local, false)
}

/// Call event of a BIF reached through its export entry.
// Port of erts/emulator/beam/emu/bif_instrs.tab:237 (is_bif_traced), OTP-29.1.1: a traced BIF
// dispatches through the export trampoline and then the BIF stub's code, so both global and
// local breakpoints fire.
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
pub(crate) fn bif_call_event(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    module: &str,
    function: &str,
    args: &[Term],
    scan: StackScan,
) -> Result<Vec<CallActions>, VmError> {
    let actions = call_event_scope(vm, process, ctx, module, function, args, false, true)?;
    Ok(dedupe_return_frames(process, actions, scan))
}

/// Outcome of running a trace match specification for a call.
struct CallMatch {
    /// The result was `false` or no clause matched: only the call message is dropped.
    suppress_call: bool,
    return_trace: bool,
    exception_trace: bool,
    extra: Option<Term>,
    /// `enable_trace`, `disable_trace` and `trace` calls, applied after the call event.
    trace_actions: Vec<(String, VecHeap, Vec<Term>)>,
}

/// Run the match specification of a traced call, if any.
// Port of erts/emulator/beam/erl_trace.c:1263-1297 (erts_call_trace, PAM program), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The call and its match program are separate inputs.
fn run_call_match(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    spec: Option<&std::sync::Arc<crate::trace_bp::MatchSpec>>,
    session: u64,
    (module, function): (&str, &str),
    args: &[Term],
) -> Result<CallMatch, VmError> {
    let Some(spec) = spec else {
        return Ok(CallMatch {
            suppress_call: false,
            return_trace: false,
            exception_trace: false,
            extra: None,
            trace_actions: Vec::new(),
        });
    };
    let dump = if spec.uses_process_dump {
        crate::natives::proc::process_dump(Some(&*vm), process, ctx).ok()
    } else {
        None
    };
    // Port of erts/emulator/beam/erl_trace.c:1266-1267, OTP-29.1.1.
    let against = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .list_from_iter(args.iter().copied())
        .map_err(|error| VmError::Unsupported(format!("trace subject: {error:?}")))?;
    let program = spec
        .program(|source| {
            let specification = from_owned(
                source,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| ())?;
            arinsal_ets::match_spec::MatchProgram::compile_trace(specification).map_err(|_| ())
        })
        .map_err(|()| VmError::Unsupported("invalid trace match specification".into()))?;
    let current_stacktraces = if spec.uses_current_stacktrace {
        current_stacktraces(process)?
    } else {
        Vec::new()
    };
    let (caller, caller_line) = if spec.uses_caller {
        caller_info(process, module, function)?
    } else {
        (None, None)
    };
    let context = CallMatchContext::new(
        caller,
        caller_line,
        current_stacktraces,
        dump,
        crate::natives::sys::trace_control_word_value(process),
    )
    .with_seq(crate::seq_trace::Local::of(process), ctx.pid())
    .with_self_pid(ctx.pid().to_term());
    let result = program
        .run_with_context(
            against,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            &context,
        )
        .map_err(|error| VmError::Unsupported(format!("trace match spec execution: {error:?}")))?;
    crate::natives::sys::set_trace_control_word_value(process, context.trace_control_word.get());
    if let Some(local) = context.take_seq() {
        local.commit(process);
    }
    if let Some(silent) = context.silent.get() {
        set_session_silent(process, session, ctx.pid(), silent);
    }
    // Port of erts/emulator/beam/erl_trace.c:1293-1297 (erts_call_trace), OTP-29.1.1.
    // A false result (`{message,false}`) only drops the call message;
    // {return_trace} and {exception_trace} still apply.
    let suppress_call =
        result.is_none_or(|result| result == Term::atom(arinsal_term::atoms::FALSE));
    Ok(CallMatch {
        suppress_call,
        return_trace: context.return_trace.get(),
        exception_trace: context.exception_trace.get(),
        extra: if suppress_call {
            None
        } else {
            context.take_message(process)
        },
        trace_actions: context.take_trace_actions(),
    })
}

#[allow(clippy::too_many_arguments)] // Shared body of the call and BIF call events.
fn call_event_scope(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    module: &str,
    function: &str,
    args: &[Term],
    local: bool,
    bif: bool,
) -> Result<Vec<CallActions>, VmError> {
    use crate::trace_bp::{
        BPF_MEM_TRACE_ACTIVE, BPF_TIME_TRACE_ACTIVE, HIT_COUNT_ACTIVE, HIT_GLOBAL, HIT_LOCAL,
        HIT_META,
    };
    let pid = ctx.pid();
    // Port of erts/emulator/beam/beam_bp.c:1004 (erts_generic_breakpoint), OTP-29.1.1: a
    // sensitive process runs no session breakpoint.
    if is_sensitive(process, pid) {
        return Ok(Vec::new());
    }
    let arity = args.len() as u8;
    let hits = crate::trace_bp::hits(process, module, function, arity);
    if hits.is_empty() {
        return Ok(Vec::new());
    }
    let mut actions = Vec::new();
    // The export entry holds the global call trace, the function's code the others; a traced
    // BIF dispatches through both.
    let site_flags = if bif {
        u32::MAX
    } else if local {
        !HIT_GLOBAL
    } else {
        HIT_GLOBAL
    };
    for hit in hits {
        let mut bp_flags = hit.flags & site_flags;
        let flags = active_session_flags(process, hit.session, pid);
        // Port of erts/emulator/beam/beam_bp.c:1017-1060 (do_session_breakpoint), OTP-29.1.1.
        let acc_flags = BPF_TIME_TRACE_ACTIVE | BPF_MEM_TRACE_ACTIVE;
        if bp_flags & (HIT_LOCAL | HIT_GLOBAL | acc_flags) != 0 && flags & CALL == 0 {
            // The session does not trace calls of this process.
            bp_flags &= !(HIT_LOCAL | HIT_GLOBAL | acc_flags);
        } else if bp_flags & (HIT_LOCAL | HIT_GLOBAL) != 0
            && !session_call_enabled(process, ctx, hit.session, pid)
        {
            bp_flags &= !(HIT_LOCAL | HIT_GLOBAL);
        } else if bp_flags & (HIT_LOCAL | HIT_GLOBAL) != 0 {
            let local_hit = bp_flags & HIT_LOCAL != 0;
            let outcome = run_call_match(
                vm,
                process,
                ctx,
                hit.local_ms.as_ref(),
                hit.session,
                (module, function),
                args,
            )?;
            // The match specification may have changed the silent state.
            let call_was_enabled = flags & CALL != 0;
            let flags = active_session_flags(process, hit.session, pid);
            let silent = flags & SILENT != 0;
            let mut extra = outcome.extra;
            if call_was_enabled && !silent && !outcome.suppress_call {
                emit_call_event(
                    vm,
                    process,
                    ctx,
                    CallEvent {
                        pid,
                        module,
                        function,
                        args,
                        flags,
                        extra: extra.take(),
                        actions: (outcome.return_trace, outcome.exception_trace),
                    },
                    Some(hit.session),
                )?;
            }
            // Port of erts/emulator/beam/erl_trace.c:1270-1302 (erts_call_trace), OTP-29.1.1:
            // the current event uses the pre-match tracer and flags; match trace actions affect
            // later events from the tracee.
            for (name, _heap, arguments) in outcome.trace_actions {
                let _ = apply_match_trace_action(process, ctx, hit.session, pid, &name, &arguments);
            }
            if !silent {
                let return_to = !outcome.suppress_call
                    && local_hit
                    && active_session_flags(process, hit.session, pid) & RETURN_TO != 0;
                if outcome.return_trace || outcome.exception_trace || return_to {
                    actions.push(CallActions {
                        session: hit.session,
                        return_trace: outcome.return_trace,
                        exception_trace: outcome.exception_trace,
                        return_to,
                        meta_tracer: None,
                        acc: None,
                    });
                }
            }
        }
        if bp_flags & HIT_META != 0
            && let Some(meta) = hit.meta_tracer.as_ref()
            // Port of erts/emulator/beam/erl_trace.c:1211-1240 (erts_call_trace, meta branch),
            // OTP-29.1.1: `remove` clears the meta tracer of the breakpoint.
            && module_call_enabled(process, ctx, &meta.tracer(), pid).unwrap_or_else(|| {
                meta.clear();
                false
            })
        {
            // Meta trace: fixed flags, independent of the process flags.
            let outcome = run_call_match(
                vm,
                process,
                ctx,
                hit.meta_ms.as_ref(),
                hit.session,
                (module, function),
                args,
            )?;
            {
                if !outcome.suppress_call {
                    emit_meta_call_event(
                        process,
                        ctx,
                        meta,
                        module,
                        function,
                        args,
                        outcome.extra,
                    )?;
                }
                // The call event uses the pre-match state; trace actions affect later events.
                for (name, _heap, arguments) in outcome.trace_actions {
                    let _ =
                        apply_match_trace_action(process, ctx, hit.session, pid, &name, &arguments);
                }
                if outcome.return_trace || outcome.exception_trace {
                    actions.push(CallActions {
                        session: hit.session,
                        return_trace: outcome.return_trace,
                        exception_trace: outcome.exception_trace,
                        return_to: false,
                        meta_tracer: Some(meta.clone()),
                        acc: None,
                    });
                }
            }
        }
        // Port of erts/emulator/beam/beam_bp.c:1090-1092 (ERTS_BPF_COUNT_ACTIVE), OTP-29.1.1.
        if bp_flags & HIT_COUNT_ACTIVE != 0
            && let Some(count) = hit.count.as_ref()
        {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if bp_flags & acc_flags != 0 {
            let ci = crate::trace_bp::func_id(module, function, arity);
            let mut prev = None;
            if bp_flags & BPF_TIME_TRACE_ACTIVE != 0
                && let Some(bdt) = hit.time.as_ref()
            {
                let time = arinsal_sched::erl_time_sup::monotonic_time_raw_nanos();
                prev = crate::trace_bp::trace_call_acc(
                    process,
                    pid,
                    hit.session,
                    false,
                    ci,
                    time,
                    bdt,
                );
            }
            if bp_flags & BPF_MEM_TRACE_ACTIVE != 0
                && let Some(bdt) = hit.memory.as_ref()
            {
                let adjustment = crate::trace_bp::call_memory_adjustment(process, hit.session);
                // The initial call of a process starts counting from zero.
                let allocated =
                    if adjustment.is_none() && is_initial_call(process, module, function, arity) {
                        0
                    } else {
                        process.allocated_words(adjustment.unwrap_or(0))
                    };
                prev = crate::trace_bp::trace_call_acc(
                    process,
                    pid,
                    hit.session,
                    true,
                    ci,
                    allocated,
                    bdt,
                );
            }
            actions.push(CallActions {
                session: hit.session,
                return_trace: false,
                exception_trace: false,
                return_to: false,
                meta_tracer: None,
                acc: Some(CallAcc {
                    flags: bp_flags & acc_flags,
                    prev,
                }),
            });
        }
    }
    Ok(actions)
}

/// Whether the process tracer of `session` wants the call event of `pid`, removing a tracer
/// module that answers `remove`.
// Port of erts/emulator/beam/erl_trace.c:1194-1210 (erts_call_trace, process tracer branch) and
// :3305-3371 (is_tracer_ref_enabled), OTP-29.1.1: `trace_status` and then `call` are asked
// before the match specification runs, so a discarded call pushes no return trace frame.
fn session_call_enabled(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    pid: Pid,
) -> bool {
    let tracer = tracee_ref(process, session, pid).map(|tracer_ref| tracer_ref.tracer);
    let Some(tracer) = tracer else {
        return false;
    };
    match module_call_enabled(process, ctx, &tracer, pid) {
        Some(enabled) => enabled,
        None => {
            // The tracee is the current process, so the tracer is removed right away.
            replace_session_flags(process, ctx, session, pid, 0, Tracer::Default);
            false
        }
    }
}

/// `Some(enabled)` for the call event of `pid`, or `None` when a tracer module answers
/// `trace_status` with `remove` (or no longer has its NIFs).
// Port of erts/emulator/beam/erl_trace.c:3270-3303 (call_enabled_tracer), OTP-29.1.1.
fn module_call_enabled(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    tracer: &Tracer,
    pid: Pid,
) -> Option<bool> {
    let Tracer::Module { module, state, .. } = tracer else {
        return Some(true);
    };
    let (Some(tracee), Ok(state)) = (
        pid.to_term(),
        from_owned(
            state,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        ),
    ) else {
        return Some(false);
    };
    crate::natives::nif::refresh_hub(process, ctx);
    let status = crate::natives::nif::invoke_tracer(
        process,
        module,
        "enabled",
        None,
        &[Term::atom(arinsal_term::atoms::TRACE_STATUS), state, tracee],
    );
    if status.is_none_or(|status| status == Term::atom(arinsal_term::atoms::REMOVE)) {
        return None;
    }
    let call = crate::natives::nif::invoke_tracer(
        process,
        module,
        "enabled",
        Some("enabled_call"),
        &[Term::atom(arinsal_term::atoms::CALL), state, tracee],
    );
    Some(call == Some(Term::atom(arinsal_term::atoms::TRACE)))
}

/// Whether `module:function/arity` is the initial call of the process.
pub(crate) fn is_initial_call(process: &Process, module: &str, function: &str, arity: u8) -> bool {
    // Port of erts/emulator/beam/beam_bp.c:1107-1111 (erts_call_trace memory accounting:
    // `c_p->u.initial` equals the breakpoint's MFA), OTP-29.1.1.
    let names = arinsal_term::global_atoms();
    process.initial_mfa.is_some_and(|(m, f, a)| {
        a == arity && names.text(m) == Some(module) && names.text(f) == Some(function)
    })
}

/// The call event of a meta trace: fixed `call` and `timestamp` flags.
// Port of erts/emulator/beam/erl_trace.c:1213-1260 (erts_call_trace, meta trace branch),
// OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The call and its tracer are separate inputs.
fn emit_meta_call_event(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    meta: &crate::trace_bp::MetaTracer,
    module: &str,
    function: &str,
    args: &[Term],
    extra: Option<Term>,
) -> Result<(), VmError> {
    let mfa = call_mfa_term(process, module, function, args, false)?;
    emit_meta(process, ctx, meta, "call", &[mfa], extra, true);
    Ok(())
}

/// Send a trace event of the traced process to a meta tracer.
#[allow(clippy::too_many_arguments)] // The event and its meta tracer are separate inputs.
fn emit_meta(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    meta: &crate::trace_bp::MetaTracer,
    name: &str,
    fields: &[Term],
    extra: Option<Term>,
    remove_dead: bool,
) {
    let tracer = meta.tracer();
    emit_meta_tracer(
        process,
        ctx,
        &tracer,
        name,
        fields,
        extra,
        Some(meta),
        remove_dead,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_meta_tracer(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    tracer: &Tracer,
    name: &str,
    fields: &[Term],
    extra: Option<Term>,
    meta: Option<&crate::trace_bp::MetaTracer>,
    remove_dead: bool,
) {
    let subject = ctx.pid();
    let Some(subject_term) = subject.to_term() else {
        return;
    };
    // Port of erts/emulator/nifs/common/erl_tracer_nif.c:127-155 (enabled): a dead tracer is
    // removed, and nothing is traced when tracer and tracee are the same.
    match tracer {
        Tracer::Default => return,
        Tracer::Pid(pid) => {
            let alive = process
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.scheduler().ok())
                .is_some_and(|scheduler| scheduler.lookup(*pid));
            if !alive {
                if remove_dead && let Some(meta) = meta {
                    meta.clear();
                }
                return;
            }
        }
        Tracer::Port(id) => {
            let alive = process
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime.ports.contains(*id));
            if !alive {
                if remove_dead && let Some(meta) = meta {
                    meta.clear();
                }
                return;
            }
        }
        Tracer::Module { module, state, .. } => {
            let Some(state) = from_owned(
                state,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .ok() else {
                return;
            };
            crate::natives::nif::refresh_hub(process, ctx);
            let status = crate::natives::nif::invoke_tracer(
                process,
                module,
                "enabled",
                None,
                &[
                    Term::atom(arinsal_term::atoms::TRACE_STATUS),
                    state,
                    subject_term,
                ],
            );
            if status == Some(Term::atom(arinsal_term::atoms::REMOVE)) {
                if remove_dead && let Some(meta) = meta {
                    meta.clear();
                }
                return;
            }
            if status != Some(Term::atom(arinsal_term::atoms::TRACE)) {
                return;
            }
        }
    }
    let entry = Entry {
        flags: CALL | TIMESTAMP,
        tracer: tracer.clone(),
    };
    deliver(
        process,
        ctx,
        subject,
        subject_term,
        &entry,
        name,
        fields,
        extra,
    );
}

/// A trace frame at the top of the stack.
enum SpecialFrame {
    /// A return_trace, exception_trace or call time/memory frame.
    Trace,
    /// A return_to frame of a session (`session->weak_id`).
    ReturnTo(Term),
}

/// Where a traced call looks for the trace frames already on the stack.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StackScan {
    /// The run of trace frames on top of the stack (a call to Erlang code).
    Top,
    /// The current function's frame is dropped by the tail call: the run of trace frames
    /// below it.
    #[cfg_attr(
        target_arch = "x86_64",
        allow(
            dead_code,
            reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
        )
    )]
    AfterFrame,
}

/// The trace frames on top of the stack, innermost first, up to the first real return address.
// Port of erts/emulator/beam/beam_bp.c:938-980 (fixup_cp_before_trace), OTP-29.1.1.
fn special_frames(process: &Process, first_only: bool, skip_frame: bool) -> Vec<SpecialFrame> {
    let bridge = crate::native_bridge::bridge_return_address();
    let mut frames = Vec::new();
    let mut index = 0;
    if skip_frame {
        // Skip the Y registers up to the frame's own return address.
        while let Some(word) = process.heap.stack_get(index) {
            let raw = word.tagged_word() as usize;
            if TraceFrameKind::of(raw).is_some()
                || raw == bridge
                || crate::native_bridge::is_native_function_at(raw)
            {
                break;
            }
            index += 1;
        }
    }
    while let Some((frame, words)) = trace_frame_at(&process.heap, index) {
        if first_only && !frames.is_empty() {
            break;
        }
        frames.push(match frame {
            TraceFrame::ReturnTo { session } => SpecialFrame::ReturnTo(session),
            TraceFrame::Return { .. } | TraceFrame::CallAcc => SpecialFrame::Trace,
        });
        index += words;
    }
    frames
}

/// Drop the return_to frames a session already has on top of the stack, and the call time or
/// memory frames that would sit on another trace frame: tail recursion must not grow the stack.
// Port of erts/emulator/beam/beam_bp.c:1181-1250 (do_call_trace, return_to_trace) and
// :1119-1150 (do_session_breakpoint, call acc frame), OTP-29.1.1.
pub(crate) fn dedupe_return_frames(
    process: &Process,
    actions: Vec<CallActions>,
    scan: StackScan,
) -> Vec<CallActions> {
    if actions.is_empty() {
        return actions;
    }
    // Only return_to frames need the whole run of trace frames; the rest only the top one.
    let first_only = !actions.iter().any(|action| action.return_to);
    // Port of erts/emulator/beam/beam_bp.c (fixup_cp_before_trace), OTP-29.1.1: the run of
    // trace frames above the CP. A BIF reached by a tail apply returns straight into its
    // caller's trace frames, and a return_to frame of the session already there means no new
    // one is pushed.
    let mut frames = match scan {
        StackScan::Top => special_frames(process, first_only, false),
        StackScan::AfterFrame => special_frames(process, first_only, true),
    };
    let mut actions = actions;
    for action in &mut actions {
        if action.return_to {
            let weak_id = session_weak_id_term(process, action.session);
            if frames.iter().any(
                |frame| matches!(frame, SpecialFrame::ReturnTo(session) if *session == weak_id),
            ) {
                action.return_to = false;
            } else {
                frames.insert(0, SpecialFrame::ReturnTo(weak_id));
            }
        }
        if action.return_trace || action.exception_trace {
            frames.insert(0, SpecialFrame::Trace);
        }
        if action.acc.is_some() {
            if frames.is_empty() {
                frames.insert(0, SpecialFrame::Trace);
            } else {
                action.acc = None;
            }
        }
    }
    actions
        .into_iter()
        .filter(|action| {
            action.return_to
                || action.return_trace
                || action.exception_trace
                || action.acc.is_some()
        })
        .collect()
}

/// The frame of a call time/memory accounted call returns.
// Port of erts/emulator/beam/emu/trace_instrs.tab:54-70 (i_call_trace_return), OTP-29.1.1.
pub(crate) fn call_acc_return(
    process: &mut Process,
    pid: Pid,
    session: u64,
    bp_flags: u32,
    prev: Option<u32>,
) {
    // Port of erts/emulator/beam/beam_bp.c (erts_call_trace_return) and
    // :1022 (get_tracer_ref): the return frame resolves its session through the process.
    if session_flags(process, session, pid) == 0 {
        return;
    }
    crate::trace_bp::call_trace_return(process, pid, session, bp_flags, prev);
}

/// Capture the process dump up front when a match specification uses `{process_dump}`.
// Port of erts/emulator/beam/erl_db_util.c:2756-2765 (matchProcessDump), OTP-29.1.1.
fn process_dump_for(
    specification: &OwnedTerm,
    vm: Option<&Vm>,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) -> Option<Vec<u8>> {
    fn uses(term: &OwnedTerm) -> bool {
        match term {
            OwnedTerm::Tuple(fields) => {
                matches!(fields.as_slice(), [OwnedTerm::Atom(name)] if name == "process_dump")
                    || fields.iter().any(uses)
            }
            OwnedTerm::List { elems, tail } => elems.iter().any(uses) || uses(tail),
            OwnedTerm::Map(pairs) => pairs.iter().any(|(key, value)| uses(key) || uses(value)),
            _ => false,
        }
    }
    if !uses(specification) {
        return None;
    }
    crate::natives::proc::process_dump(vm, process, ctx).ok()
}

fn emit_call_event(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    event: CallEvent<'_>,
    session: Option<u64>,
) -> Result<(bool, bool), VmError> {
    let CallEvent {
        pid,
        module,
        function,
        args,
        flags,
        extra,
        actions,
    } = event;
    let call = call_mfa_term(process, module, function, args, flags & ARITY != 0)?;
    let fields = if let Some(extra) = extra {
        vec![call, extra]
    } else {
        vec![call]
    };
    emit_filtered(
        Some(vm),
        process,
        ctx,
        pid,
        CALL,
        "call",
        &fields,
        session,
        None,
    );
    Ok(actions)
}

/// The `{M, F, Args}` (or `{M, F, Arity}`) tuple of a call event.
// Port of erts/emulator/beam/erl_trace.c:1330-1350 (erts_call_trace, mfa_tuple), OTP-29.1.1.
fn call_mfa_term(
    process: &mut Process,
    module: &str,
    function: &str,
    args: &[Term],
    arity_only: bool,
) -> Result<Term, VmError> {
    let mut values = vec![
        Term::atom(
            global_atoms()
                .intern(module)
                .map_err(|_| VmError::Unsupported("module atom".into()))?,
        ),
        Term::atom(
            global_atoms()
                .intern(function)
                .map_err(|_| VmError::Unsupported("function atom".into()))?,
        ),
    ];
    if arity_only {
        values.push(
            Term::small(args.len() as i64)
                .ok_or_else(|| VmError::Unsupported("trace arity".into()))?,
        );
    } else {
        let args = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .list_from_iter(args.iter().copied())
            .map_err(|error| VmError::Unsupported(format!("trace args: {error:?}")))?;
        values.push(args);
    }
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .tuple(&values)
        .map_err(|error| VmError::Unsupported(format!("trace call: {error:?}")))
}

// Port of erts/emulator/beam/erl_db_util.c:5335-5370 (matchCaller and matchCallerLine),
// OTP-29.1.1.
fn caller_info(
    process: &mut Process,
    target_module: &str,
    target_function: &str,
) -> Result<(Option<Term>, Option<Term>), VmError> {
    // The caller is the function of the first return address on the stack (erts
    // `erts_inspect_frame` + `erts_lookup_function_info` on the CP).
    {
        let mut index = 0;
        loop {
            let Some(word) = process.heap.stack_get(index) else {
                return Ok((None, None));
            };
            let raw_address = word.tagged_word() as usize;
            if let Some(native) =
                crate::native_bridge::native_stack_frame_at(raw_address.saturating_sub(1))
            {
                if native.module_atom
                    != global_atoms()
                        .intern(target_module)
                        .map_err(|_| VmError::Unsupported("caller module atom".into()))?
                    || native.function_atom
                        != global_atoms()
                            .intern(target_function)
                            .map_err(|_| VmError::Unsupported("caller function atom".into()))?
                {
                    let mfa = [
                        Term::atom(native.module_atom),
                        Term::atom(native.function_atom),
                        Term::small(i64::from(native.arity))
                            .ok_or_else(|| VmError::Unsupported("caller arity".into()))?,
                    ];
                    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                    let caller = TermBuilder::new(&mut heap)
                        .tuple(&mfa)
                        .map_err(|error| VmError::Unsupported(format!("caller MFA: {error:?}")))?;
                    let caller_line =
                        if let (Some(file), Some(line)) = (native.file_term, native.line) {
                            let line = Term::small(i64::from(line))
                                .ok_or_else(|| VmError::Unsupported("caller line".into()))?;
                            let source = TermBuilder::new(&mut heap).tuple(&[file, line]).map_err(
                                |error| {
                                    VmError::Unsupported(format!("caller source line: {error:?}"))
                                },
                            )?;
                            Some(
                                TermBuilder::new(&mut heap)
                                    .tuple(&[mfa[0], mfa[1], mfa[2], source])
                                    .map_err(|error| {
                                        VmError::Unsupported(format!("caller line: {error:?}"))
                                    })?,
                            )
                        } else {
                            None
                        };
                    return Ok((Some(caller), caller_line));
                }
                index += 1;
                continue;
            }
            index += 1;
        }
    };
}

// Port of erts/emulator/beam/erl_db_util.c:5375-5421 (matchCurrentStacktrace), OTP-29.1.1.
fn current_stacktraces(process: &mut Process) -> Result<Vec<(VecHeap, Term)>, VmError> {
    // Port of erts/emulator/beam/erl_db_util.c:2955-2978 (matchCurrentStacktrace):
    // `erts_save_stacktrace` only, no `rp->i` current frame.
    let trace = crate::stacktrace::build(process, 64)?;
    let owned = to_owned(trace)
        .map_err(|error| VmError::Unsupported(format!("match stacktrace copy: {error:?}")))?;
    let OwnedTerm::List { elems, .. } = &owned else {
        return Err(VmError::Unsupported(
            "match stacktrace is not a list".into(),
        ));
    };
    let callers = elems.as_slice();
    // Port of erts/emulator/beam/error.h:206 (MAX_BACKTRACE_SIZE), OTP-29.1.1. Capture once
    // at the runtime maximum, then apply each match-spec's requested depth to the saved callers.
    let backtrace_depth = crate::erl_init::erts_backtrace_depth();
    let maximum = backtrace_depth.min(callers.len());
    let mut traces = Vec::with_capacity(maximum + 1);
    for depth in 0..=maximum {
        let trace = OwnedTerm::List {
            elems: callers[..depth].to_vec(),
            tail: Box::new(OwnedTerm::Nil),
        };
        let mut heap = VecHeap::new();
        let term = from_owned(&trace, &mut heap)
            .map_err(|error| VmError::Unsupported(format!("match stacktrace build: {error:?}")))?;
        traces.push((heap, term));
    }
    Ok(traces)
}

/// Runs a native entry breakpoint with the scheduler context that owns its trace callbacks.
// Port of erts/emulator/beam/beam_bp.c (erts_generic_breakpoint), OTP-29.1.1.
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
pub(crate) fn executor_native_call_event(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    function: &crate::NativeFunction,
    local: bool,
) -> Result<Vec<NativeTraceAction>, VmError> {
    let args = vm.x_regs()?[..usize::from(function.arity)].to_vec();
    generic_breakpoint_actions(
        vm,
        process,
        ctx,
        function.module,
        function.function,
        &args,
        local,
    )
}

/// The session breakpoints of a call of `module:function(args...)` through the code info of
/// the function (`local`) or of its export entry: the trace events are sent and the return
/// frames to push are returned.
// Port of erts/emulator/beam/beam_bp.c:1004-1008 (erts_generic_breakpoint: the
// do_session_breakpoint loop), OTP-29.1.1.
pub(crate) fn generic_breakpoint_actions(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    module: &str,
    function: &str,
    args: &[Term],
    local: bool,
) -> Result<Vec<NativeTraceAction>, VmError> {
    let actions = call_event(vm, process, ctx, module, function, args, local)?;
    let actions = dedupe_return_frames(process, actions, StackScan::Top);
    Ok(actions
        .into_iter()
        // Port of erts/emulator/beam/beam_bp.c (do_call_trace: MATCH_SET_RX_TRACE), OTP-29.1.1:
        // an exception_trace frame also reports a normal return, like return_trace.
        .map(|action| NativeTraceAction {
            session: action.session,
            return_trace: action.return_trace || action.exception_trace,
            exception_trace: action.exception_trace,
            return_to: action.return_to,
            meta_tracer: action.meta_tracer,
            acc: action.acc,
        })
        .collect())
}

fn meta_tracer_term(
    meta: &crate::trace_bp::MetaTracer,
    heap: &mut VecHeap,
) -> Result<Term, VmError> {
    let owned = match meta.tracer() {
        Tracer::Default => OwnedTerm::Nil,
        Tracer::Pid(pid) => OwnedTerm::Pid {
            node: "nonode@nohost".into(),
            id: pid.number(),
            serial: pid.serial(),
            creation: 0,
        },
        Tracer::Port(id) => OwnedTerm::Port {
            node: "nonode@nohost".into(),
            id,
            creation: 0,
        },
        Tracer::Module { module, state } => OwnedTerm::List {
            elems: vec![OwnedTerm::Atom(module)],
            tail: Box::new(state),
        },
    };
    from_owned(&owned, heap)
        .map_err(|error| VmError::Unsupported(format!("meta tracer term: {error:?}")))
}

fn tracer_from_term(term: Term) -> Result<Tracer, VmError> {
    let owned = to_owned(term)
        .map_err(|error| VmError::Unsupported(format!("meta tracer frame: {error:?}")))?;
    match &owned {
        OwnedTerm::Nil => Ok(Tracer::Default),
        OwnedTerm::Pid {
            node,
            id,
            serial,
            creation: 0,
        } if node == "nonode@nohost" => Ok(Tracer::Pid(Pid::new(*id, *serial))),
        OwnedTerm::Port {
            node,
            id,
            creation: 0,
        } if node == "nonode@nohost" => Ok(Tracer::Port(*id)),
        OwnedTerm::List { elems, tail } => {
            let Some(OwnedTerm::Atom(module)) = elems.first() else {
                return Err(VmError::Unsupported("invalid meta tracer frame".into()));
            };
            let state = if elems.len() == 1 {
                tail.as_ref().clone()
            } else {
                OwnedTerm::List {
                    elems: elems[1..].to_vec(),
                    tail: tail.clone(),
                }
            };
            Ok(Tracer::Module {
                module: module.clone(),
                state,
            })
        }
        _ => Err(VmError::Unsupported("invalid meta tracer frame".into())),
    }
}

/// A trace event a return through a trace frame leaves for the scheduler, which owns the
/// tracer context.
pub(crate) enum NativeReturnEvent {
    /// `return_from` of the traced function at `function_pc` (erts `return_trace`).
    Return {
        function_pc: usize,
        tracer: Term,
        session: Term,
        value: Term,
    },
    /// `return_to` of `target`, the function the return continues in (erts
    /// `beam_jit_return_to_trace`).
    ReturnTo {
        session: u64,
        target: Option<(String, String, u8)>,
    },
}

/// Returns through the trace frame of `kind` whose return address was just popped: its data
/// words are at stack index 0 and the caller's return address follows. A call time/memory frame
/// is accounted here; the other kinds leave their event for the scheduler. The frame and the
/// caller's return address are removed with `drop_words`; the return address is returned.
// Port of erts/emulator/beam/jit/arm/instr_trace.cpp (emit_return_trace,
// emit_i_call_trace_return, emit_i_return_to_trace: the runtime call, `emit_deallocate` of the
// frame, then `emit_return_do`) and jit/beam_jit_common.cpp (beam_jit_return_to_trace),
// OTP-29.1.1.
pub(crate) fn return_through_trace_frame(
    process: &mut Process,
    x0: Term,
    kind: TraceFrameKind,
    mut drop_words: impl FnMut(&mut Process, usize),
) -> Option<(Option<NativeReturnEvent>, Term)> {
    let words = kind.data_words();
    let caller = process.heap.stack_get(words)?;
    let data = |process: &Process, offset: usize| {
        process
            .heap
            .stack_get(offset)
            .and_then(Term::as_small)
            .unwrap_or(0)
    };
    let session_of = |offset: usize| {
        process
            .heap
            .stack_get(offset)
            .and_then(|word| session_id_from_frame_term(process, word))
            .unwrap_or(0)
    };
    let event = match kind {
        TraceFrameKind::ReturnTrace | TraceFrameKind::ExceptionTrace => {
            Some(NativeReturnEvent::Return {
                function_pc: process
                    .heap
                    .stack_get(0)
                    .map(function_pc_from_mfa_word)
                    .unwrap_or(0),
                tracer: process.heap.stack_get(1).unwrap_or(Term::NIL),
                session: process.heap.stack_get(2).unwrap_or(Term::NIL),
                value: x0,
            })
        }
        TraceFrameKind::ReturnToTrace => Some(NativeReturnEvent::ReturnTo {
            session: session_of(0),
            // The frame after this one names the function returned to.
            target: return_to_target(process, words),
        }),
        TraceFrameKind::CallTraceReturn => {
            let session = session_of(2);
            let flags = data(process, 1) as u32;
            let prev = process
                .heap
                .stack_get(0)
                .and_then(Term::as_small)
                .map(|prev| prev as u32);
            if let Some(pid) = process.self_pid() {
                call_acc_return(process, pid, session, flags, prev);
            }
            None
        }
    };
    drop_words(process, words + 1);
    Some((event, caller))
}

/// Pushes one erts trace frame per action of a traced call, below the caller's return address
/// on top of the stack; `live` is the traced function's arity, the X registers that are roots
/// if a collection is needed. `function_pc` is a pc in the traced function (erts `&mfa`).
// Port of erts/emulator/beam/beam_bp.c:1205-1275 (do_call_trace: the return_to frame, then the
// return/exception trace frame) and :1119-1150 (do_session_breakpoint: the call acc frame),
// OTP-29.1.1.
pub(crate) fn push_native_trace_frame(
    process: &mut Process,
    function_pc: usize,
    actions: &[NativeTraceAction],
    objv: &mut [Term],
) -> Result<(), VmError> {
    let mut frames: SmallVec<[(TraceFrameKind, [Term; 3]); 2]> = SmallVec::new();
    let mut tracer_heap = VecHeap::new();
    let mut tracer_roots = Vec::new();
    let mut tracer_words = 0;
    let small = |value: i64| Term::small(value).unwrap_or(Term::NIL);
    let session_word = |session: u64| session_weak_id_term(process, session);
    for action in actions {
        if action.return_to {
            frames.push((
                TraceFrameKind::ReturnToTrace,
                [session_word(action.session), Term::NIL, Term::NIL],
            ));
        }
        if action.return_trace || action.exception_trace {
            let kind = if action.exception_trace {
                TraceFrameKind::ExceptionTrace
            } else {
                TraceFrameKind::ReturnTrace
            };
            let tracer = if let Some(meta) = action.meta_tracer.as_ref() {
                let tracer = meta_tracer_term(meta, &mut tracer_heap)?;
                tracer_words += arinsal_term::size_object(tracer);
                tracer_roots.push((frames.len(), tracer));
                tracer
            } else {
                Term::atom(arinsal_term::atoms::TRUE)
            };
            // Port of beam_bp.c:1249-1253: `&info->mfa`, a copy of the tracer, session weak id.
            frames.push((
                kind,
                [
                    return_trace_mfa_term(function_pc),
                    tracer,
                    session_word(action.session),
                ],
            ));
        }
        if let Some(acc) = action.acc {
            frames.push((
                TraceFrameKind::CallTraceReturn,
                [
                    acc.prev.map_or(Term::NIL, |prev| small(i64::from(prev))),
                    small(i64::from(acc.flags)),
                    session_word(action.session),
                ],
            ));
        }
    }
    if frames.is_empty() {
        return Ok(());
    }
    let frame_words: usize = frames.iter().map(|(kind, _)| 1 + kind.data_words()).sum();
    // Port of erts/emulator/beam/beam_bp.c:1206-1219 (erts_generic_breakpoint), OTP-29.1.1:
    // collect with the function's arguments as roots when the trace frames do not fit.
    let heap_words = frame_words + tracer_words;
    let needed = heap_words
        + if process.heap.native_active() {
            arinsal_term::S_RESERVED
        } else {
            0
        };
    if !process.heap.gc_enabled() && process.heap.free_words() < needed {
        // Port of erts/emulator/beam/erl_gc.c:780-783 (garbage_collect with F_DISABLE_GC):
        // the need is satisfied in a fresh heap fragment and the collection is left for later.
        process.delay_heap_collection(heap_words);
    } else {
        process.ensure_objv(needed, objv);
    }
    for (index, tracer) in tracer_roots {
        frames[index].1[1] = copy_term(
            tracer,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|error| VmError::Unsupported(format!("meta tracer frame copy: {error:?}")))?;
    }
    if !process.heap.reserve_stack(frame_words) {
        return Err(VmError::Unsupported("native trace stack limit".into()));
    }
    // The last frame pushed is on top.
    let mut index = 0;
    for (kind, data) in frames.iter().rev() {
        process.heap.stack_set(
            index,
            crate::proc_create::native_continuation_term(kind.address()),
        );
        for (offset, word) in data.iter().take(kind.data_words()).enumerate() {
            process.heap.stack_set(index + 1 + offset, *word);
        }
        index += 1 + kind.data_words();
    }
    process.return_trace_frames += frames
        .iter()
        .filter(|(kind, _)| {
            matches!(
                kind,
                TraceFrameKind::ReturnTrace | TraceFrameKind::ExceptionTrace
            )
        })
        .count() as isize;
    Ok(())
}

/// Emit the `return_from` event of a return_trace or exception_trace frame left by a return,
/// or the `exception_from` event of an exception_trace frame left by an exception when
/// `exception` is set.
// Port of erts/emulator/beam/jit/arm/instr_trace.cpp (return_trace -> erts_trace_return) and
// erts/emulator/beam/beam_common.c:622-640 (next_catch -> erts_trace_exception), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // erts passes the copied frame fields separately.
pub(crate) fn native_return_event(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    function_pc: usize,
    tracer: Term,
    session: Term,
    value: Term,
    exception: bool,
) -> Result<(), VmError> {
    let result = native_return_event_inner(
        vm,
        process,
        ctx,
        function_pc,
        tracer,
        session,
        value,
        exception,
    );
    release_return_frame(process);
    result
}

/// A return or exception trace frame left the stack.
pub(crate) fn release_return_frame(process: &mut Process) {
    consume_return_trace_frame(process);
}

fn consume_return_trace_frame(process: &mut Process) {
    debug_assert!(process.return_trace_frames > 0);
    process.return_trace_frames -= 1;
}

#[allow(clippy::too_many_arguments)] // Mirrors erts_trace_return and erts_trace_exception.
fn native_return_event_inner(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    function_pc: usize,
    tracer: Term,
    session: Term,
    value: Term,
    exception: bool,
) -> Result<(), VmError> {
    let Some(function) = crate::native_function_at(function_pc) else {
        return Ok(());
    };
    let pid = ctx.pid();
    let (meta_tracer, session) = if tracer == Term::atom(arinsal_term::atoms::TRUE) {
        let Some(session) = session_id_from_frame_term(process, session) else {
            return Ok(());
        };
        let flags = active_session_flags(process, session, pid);
        if flags & CALL == 0 || flags & SILENT != 0 {
            return Ok(());
        }
        (None, Some(session))
    } else {
        (Some(tracer_from_term(tracer)?), None)
    };
    let mfa = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .tuple(&[
            Term::atom(
                global_atoms()
                    .intern(function.module)
                    .map_err(|_| VmError::Unsupported("trace module atom".into()))?,
            ),
            Term::atom(
                global_atoms()
                    .intern(function.function)
                    .map_err(|_| VmError::Unsupported("trace function atom".into()))?,
            ),
            Term::small(i64::from(function.arity))
                .ok_or_else(|| VmError::Unsupported("trace arity".into()))?,
        ])
        .map_err(|error| VmError::Unsupported(format!("trace MFA: {error:?}")))?;
    let name = if exception {
        "exception_from"
    } else {
        "return_from"
    };
    if let Some(tracer) = meta_tracer {
        emit_meta_tracer(
            process,
            ctx,
            &tracer,
            name,
            &[mfa, value],
            None,
            None,
            false,
        );
    } else {
        emit_filtered(
            Some(vm),
            process,
            ctx,
            pid,
            CALL,
            name,
            &[mfa, value],
            session,
            None,
        );
    }
    Ok(())
}

/// Emit the return or exception events of a traced BIF whose call event ran inline.
// Port of erts/emulator/beam/emu/trace_instrs.tab:25-70 (return_trace), applied to BIFs as in
// erts/emulator/beam/beam_bp.c:321-330 (erts_export_is_bif_traced), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The BIF identity and outcome stay explicit.
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
pub(crate) fn bif_return_events(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    actions: &[CallActions],
    module: &str,
    function: &str,
    arity: u8,
    outcome: Result<Term, Term>,
    site: Option<(usize, usize)>,
) -> Result<(), VmError> {
    if actions.is_empty() {
        return Ok(());
    }
    let atom_of = |name: &str| {
        global_atoms()
            .intern(name)
            .map(Term::atom)
            .map_err(|_| VmError::Unsupported("trace return atom".into()))
    };
    // Only call time and memory frames: no event carries the MFA.
    let mfa = if actions.iter().any(|action| action.acc.is_none()) {
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .tuple(&[
                atom_of(module)?,
                atom_of(function)?,
                Term::small(i64::from(arity)).unwrap_or(Term::NIL),
            ])
            .map_err(|error| VmError::Unsupported(format!("trace return MFA: {error:?}")))?
    } else {
        Term::NIL
    };
    let pid = ctx.pid();
    // The frames pop innermost first: the last action pushed its frames last.
    for action in actions.iter().rev() {
        if let Some(acc) = action.acc {
            call_acc_return(process, pid, action.session, acc.flags, acc.prev);
            continue;
        }
        let (name, wanted, value) = match outcome {
            Ok(value) => (
                "return_from",
                action.return_trace || action.exception_trace,
                value,
            ),
            Err(class_and_reason) => ("exception_from", action.exception_trace, class_and_reason),
        };
        if wanted {
            if let Some(meta) = action.meta_tracer.as_ref() {
                emit_meta(process, ctx, meta, name, &[mfa, value], None, false);
            } else {
                emit_filtered(
                    Some(vm),
                    process,
                    ctx,
                    pid,
                    CALL,
                    name,
                    &[mfa, value],
                    Some(action.session),
                    None,
                );
            }
        }
        if action.return_to && outcome.is_err() {
            // The unwinding to a catch reports the return_to of the catching function.
            process.cold_mut().bif_return_to.push(action.session);
        }
        if action.return_to && outcome.is_ok() {
            let flags = active_session_flags(process, action.session, pid);
            if flags & RETURN_TO != 0 && flags & SILENT == 0 {
                let target = caller_mfa_name(process, site);
                emit_return_to(vm, process, ctx, action.session, target)?;
            }
        }
    }
    Ok(())
}

/// The function a traced BIF call returns to: the one that holds the native call site, else
/// the one of the return address on the stack top (erts `erts_lookup_function_info` on the CP).
#[cfg_attr(
    target_arch = "x86_64",
    allow(
        dead_code,
        reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
    )
)]
fn caller_mfa_name(
    process: &Process,
    site: Option<(usize, usize)>,
) -> Option<(String, String, u8)> {
    let pc = match site {
        Some((usize::MAX, pc)) => match process.native_retry_site() {
            Some((resume_pc, call_site)) if call_site == pc => resume_pc,
            _ => pc,
        },
        _ => (process.heap.stack_get(0)?.tagged_word() as usize).checked_sub(1)?,
    };
    let function = crate::native_function_at(pc)?;
    Some((
        function.module.to_owned(),
        function.function.to_owned(),
        function.arity,
    ))
}

/// The catching function gets the `return_to` event of every session that had a return_to
/// frame on the unwound stack.
// Port of erts/emulator/beam/beam_common.c:585-700 (next_catch, have_return_to_trace),
// OTP-29.1.1.
pub(crate) fn unwound_return_to(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    sessions: &[u64],
    target: Option<(String, String, u8)>,
) -> Result<(), VmError> {
    let pid = ctx.pid();
    let mut done = Vec::new();
    for session in sessions {
        if done.contains(session) {
            continue;
        }
        done.push(*session);
        let flags = active_session_flags(process, *session, pid);
        if flags & RETURN_TO == 0 || flags & SILENT != 0 {
            continue;
        }
        emit_return_to(vm, process, ctx, *session, target.clone())?;
    }
    Ok(())
}

/// Emits the `return_to` event of a return_to frame for `target`, the function the return
/// continues in.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp (beam_jit_return_to_trace), OTP-29.1.1.
pub(crate) fn native_return_to_event(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    target: Option<(String, String, u8)>,
) -> Result<(), VmError> {
    let flags = flags(process, ctx.pid());
    if flags & RETURN_TO == 0 || flags & SILENT != 0 {
        return Ok(());
    }
    emit_return_to(vm, process, ctx, session, target)
}

/// The function of the first return address at or after stack index `start` that is not a
/// trace frame.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp (beam_jit_return_to_trace: the
// erts_inspect_frame loop), OTP-29.1.1.
fn return_to_target(process: &Process, start: usize) -> Option<(String, String, u8)> {
    let mut index = start;
    loop {
        if let Some(words) = trace_frame_words_at(&process.heap, index) {
            index += words;
            continue;
        }
        let raw = process.heap.stack_get(index)?.tagged_word() as usize;
        // The exit bridge stands for the caller's continuation beneath it.
        if let Some(function) = crate::native_function_at(raw) {
            return Some((
                function.module.to_owned(),
                function.function.to_owned(),
                function.arity,
            ));
        }
        index += 1;
    }
}

fn emit_return_to(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    session: u64,
    target: Option<(String, String, u8)>,
) -> Result<(), VmError> {
    let mfa = if let Some((module, function, arity)) = target {
        let values = [
            Term::atom(
                global_atoms()
                    .intern(&module)
                    .map_err(|_| VmError::Unsupported("return_to module atom".into()))?,
            ),
            Term::atom(
                global_atoms()
                    .intern(&function)
                    .map_err(|_| VmError::Unsupported("return_to function atom".into()))?,
            ),
            Term::small(i64::from(arity))
                .ok_or_else(|| VmError::Unsupported("return_to arity".into()))?,
        ];
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .tuple(&values)
            .map_err(|error| VmError::Unsupported(format!("return_to MFA: {error:?}")))?
    } else {
        Term::atom(arinsal_term::atoms::UNDEFINED)
    };
    emit_filtered(
        Some(vm),
        process,
        ctx,
        ctx.pid(),
        RETURN_TO,
        "return_to",
        &[mfa],
        Some(session),
        None,
    );
    Ok(())
}

/// The child's tracer refs, set in `erl_create_process` before the child can run and before
/// the `spawn` / `spawned` events: first the new-process defaults of every session, then the
/// parent's set-on-spawn / set-on-link refs, which replace a same-session default. A sensitive
/// parent passes nothing on (`ERTS_IS_P_TRACED(parent)` is false).
// Port of erts/emulator/beam/erl_process.c:12666-12719 (erl_create_process:
// erts_get_new_proc_tracing, new_tracer_ref, get_tracer_ref, erts_tracer_update), OTP-29.1.1.
pub(crate) fn erl_create_process_tracer_refs(
    process: &Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    spawned: &mut arinsal_sched::SpawnedProcess<<crate::Process as arinsal_sched::Task>::Message>,
    parent: Pid,
    linked: bool,
) {
    // erl_process.c:12669: the session list is walked only when some session has a tracer for
    // new processes (`erts_new_procs_trace_cnt`).
    let runtime = process.runtime.expect("a spawning process has a runtime");
    let walk_new_procs = runtime.erts_new_procs_trace_cnt.load(Ordering::Relaxed) != 0;
    if !walk_new_procs && trace_flags_word(process, parent) == 0 {
        return;
    }
    let entries = if is_sensitive(process, parent) {
        Vec::new()
    } else {
        tracee_refs(process, parent)
    };
    // The parent's `set_on_first_*` flags are consumed as the child inherits them.
    let mut inherited = Vec::new();
    for tracer_ref in entries {
        let flags = tracer_ref.flags;
        let inherits_spawn = flags & (SET_ON_SPAWN | SET_ON_FIRST_SPAWN) != 0;
        let inherits_link = linked && flags & (SET_ON_LINK | FIRST_LINK) != 0;
        if !inherits_spawn && !inherits_link {
            continue;
        }
        let mut child_flags = flags;
        let mut clear_parent = 0;
        if flags & SET_ON_FIRST_SPAWN != 0 {
            child_flags &= !(SET_ON_SPAWN | SET_ON_FIRST_SPAWN);
            clear_parent |= SET_ON_SPAWN | SET_ON_FIRST_SPAWN;
        }
        if linked && flags & FIRST_LINK != 0 {
            child_flags &= !(SET_ON_LINK | FIRST_LINK);
            clear_parent |= SET_ON_LINK | FIRST_LINK;
        }
        if clear_parent != 0 {
            configure_session(
                process,
                ctx,
                trace_ref_session_key(&tracer_ref),
                parent,
                false,
                clear_parent,
                tracer_ref.tracer.clone(),
            );
        }
        inherited.push((
            trace_ref_session_key(&tracer_ref),
            tracer_ref.session,
            child_flags,
            tracer_ref.tracer,
        ));
    }
    // The child's refs are written in place, under the locks its creator holds; the parent's
    // trace flags replace a same-session new-process default.
    spawned.erts_change_tracee::<crate::Process, _>(F_SENSITIVE, |refs| {
        if walk_new_procs {
            walk_sessions(runtime, |session| {
                let (flags, tracer) =
                    get_new_p_tracing_from_session(process, session, &session.new_procs);
                if flags != 0 {
                    apply_session_change(
                        refs,
                        session,
                        true,
                        flags,
                        &tracer.unwrap_or(Tracer::Pid(parent)),
                    );
                }
                true
            });
        }
        for (session_key, session, flags, tracer) in inherited {
            refs.retain(|r| trace_ref_session_key(r) != session_key);
            if flags != 0 {
                refs.insert(
                    0,
                    TracerRef {
                        session,
                        flags,
                        tracer,
                    },
                );
            }
        }
    });
}

/// The `spawn` / `link` events of the parent and the `spawned` / `getting_linked` events of the
/// child, after the child's tracer refs are set.
// Port of erts/emulator/beam/erl_process.c:12872-12902 (erl_create_process: trace_proc_spawn),
// OTP-29.1.1.
pub(crate) fn spawned(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    child: Pid,
    mfa: Term,
    linked: bool,
) {
    let parent = ctx.pid();
    if let Some(child_term) = child.to_term() {
        emit(
            Some(vm),
            process,
            ctx,
            parent,
            PROCS,
            "spawn",
            &[child_term, mfa],
        );
        if linked {
            // Port of erts/emulator/beam/erl_process.c:12884-12888 (erl_create_process link
            // trace), OTP-29.1.1.
            emit(Some(vm), process, ctx, parent, PROCS, "link", &[child_term]);
        }
    }
    if let Some(parent_term) = parent.to_term() {
        emit(
            Some(vm),
            process,
            ctx,
            child,
            PROCS,
            "spawned",
            &[parent_term, mfa],
        );
        if linked {
            emit(
                Some(vm),
                process,
                ctx,
                child,
                PROCS,
                "getting_linked",
                &[parent_term],
            );
        }
    }
}

/// Whether `erl_create_process` emits any spawn event: the parent or the child (whose tracer
/// refs are already set) traces `procs`.
// Port of erts/emulator/beam/erl_process.c:12872 and 12889 (`ERTS_IS_P_TRACED_FL(parent,
// F_TRACE_PROCS)`, `ERTS_IS_P_TRACED_FL(p, F_TRACE_PROCS)`), OTP-29.1.1.
pub(crate) fn spawn_interested(
    process: &Process,
    parent: Pid,
    child: &arinsal_sched::SpawnedProcess<<crate::Process as arinsal_sched::Task>::Message>,
) -> bool {
    flags(process, parent) & PROCS != 0
        || child
            .erts_trace_flags::<crate::Process>()
            .is_some_and(|word| is_traced_word(word, PROCS))
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:618-655 (sig_enqueue_trace), OTP-29.1.1.
pub(crate) fn linked(
    process: &Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    from: Pid,
) -> Vec<LinkedTraceChange> {
    if is_sensitive(process, from) {
        return Vec::new();
    }
    let source_entries = tracee_refs(process, from)
        .into_iter()
        .filter(|tracer_ref| tracer_ref.flags & (SET_ON_LINK | FIRST_LINK) != 0)
        .map(|tracer_ref| {
            (
                trace_ref_session_key(&tracer_ref),
                Entry {
                    flags: tracer_ref.flags,
                    tracer: tracer_ref.tracer,
                },
            )
        })
        .collect::<Vec<_>>();
    source_entries
        .into_iter()
        .map(|(session, entry)| {
            let first_link = entry.flags & FIRST_LINK != 0;
            if first_link {
                configure_session(
                    process,
                    ctx,
                    session,
                    from,
                    false,
                    SET_ON_LINK | FIRST_LINK,
                    entry.tracer.clone(),
                );
            }
            LinkedTraceChange {
                session,
                flags_on: entry.flags,
                flags_off: if first_link {
                    SET_ON_LINK | FIRST_LINK
                } else {
                    0
                },
                tracer: entry.tracer,
            }
        })
        .collect()
}

/// Apply one ordered `TRACE_CHANGE_STATE` operation to the receiving process.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8524-8565 (handle_trace_change_state), OTP-29.1.1.
pub(crate) fn apply_linked_trace_change(
    process: &Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    pid: Pid,
    change: &LinkedTraceChange,
) {
    configure_session(
        process,
        ctx,
        change.session,
        pid,
        true,
        change.flags_on,
        change.tracer.clone(),
    );
    if change.flags_off != 0 {
        configure_session(
            process,
            ctx,
            change.session,
            pid,
            false,
            change.flags_off,
            change.tracer.clone(),
        );
    }
}

/// Emit an event to its configured pid tracer. The global atomic keeps the
/// untraced send and receive paths to one predictable, uncontended read.
pub(crate) fn emit(
    vm: Option<&mut Vm>,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    subject: Pid,
    class: u64,
    name: &str,
    fields: &[Term],
) {
    emit_filtered(vm, process, ctx, subject, class, name, fields, None, None);
}

pub(crate) fn receive_event(
    vm: Option<&mut Vm>,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    message: Term,
    from: Term,
) {
    // Port of erts/emulator/beam/erl_trace.c:887-895 (trace_receive_session), OTP-29.1.1:
    // a pid `from` is `(node_name, pid)`; an atom `from` (including `am_system` and
    // `am_clock_service`) is passed as the node-name slot and `am_undefined` as the sender.
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let (node, from) = match Pid::from_term(from).and_then(Pid::to_term) {
        Some(pid) => (Term::atom(arinsal_term::atoms::NONAME), pid),
        None if from.as_atom().is_some() => (from, undefined),
        None => (undefined, undefined),
    };
    emit_filtered(
        vm,
        process,
        ctx,
        ctx.pid(),
        RECEIVE,
        "receive",
        &[message],
        None,
        Some(&[node, from, message]),
    );
}

// Port of erts/emulator/beam/emu/msg_instrs.tab:276, OTP-29.1.1.
pub(crate) fn timeout_event(
    vm: Option<&mut Vm>,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) {
    let node = Term::atom(arinsal_term::atoms::CLOCK_SERVICE);
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let timeout = Term::atom(arinsal_term::atoms::TIMEOUT);
    emit_filtered(
        vm,
        process,
        ctx,
        ctx.pid(),
        RECEIVE,
        "receive",
        &[timeout],
        None,
        Some(&[node, undefined, timeout]),
    );
}

/// Whether a send from `process` can skip every trace hook: no trace entry was ever published
/// for it, it carries no sequential trace token and it does not save calls. The three are
/// read once, like `ERTS_TRACE_FLAGS(c_p)` and `have_seqtrace(token)` in `erts_send_message`.
/// A process without a signal probe (not scheduled yet) reports false.
// Port of erts/emulator/beam/erl_message.c (erts_send_message: the trace flags and the seq
// trace token are tested before any send trace work), OTP-29.1.1.
#[inline(always)]
pub(crate) fn send_hooks_idle(process: &Process) -> bool {
    process.seq_trace_token.is_none()
        && !saves_calls(process)
        && process
            .signal_probe()
            .is_some_and(|probe| probe.erts_trace_flags() == 0)
}

pub(crate) fn emit_process(
    process: &mut Process,
    subject: Pid,
    class: u64,
    name: &str,
    fields: &[Term],
) {
    emit_filtered_without_ctx(process, subject, class, name, fields, None);
}

/// Emits the return event from the x86 JIT's `return_trace` runtime call.
// Port of erts/emulator/beam/erl_trace.c:1062-1099 (erts_trace_return), OTP-29.1.1.
fn native_trace_return(process: &mut Process, mfa: u64, value: Term, tracer: Term, session: Term) {
    // Port of erl_trace.c:1069-1070: consume the frame before resolving its tracer.
    consume_return_trace_frame(process);
    let Some(pid) = process.self_pid() else {
        return;
    };
    if tracer == Term::NIL {
        return;
    }
    let Some((module, function, arity)) = crate::raw::beam_common_ffi::code_mfa(mfa) else {
        return;
    };
    let Some(arity) = Term::small(i64::from(arity)) else {
        return;
    };
    let Ok(mfa) = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .tuple(&[Term::atom(module), Term::atom(function), arity])
    else {
        return;
    };
    if tracer == Term::atom(arinsal_term::atoms::TRUE) {
        let Some(session) = session_id_from_frame_term(process, session) else {
            return;
        };
        if process_tracer(process, session, pid).is_none()
            || active_session_flags(process, session, pid) & (CALL | SILENT) != CALL
        {
            return;
        }
        emit_filtered_without_ctx(
            process,
            pid,
            CALL,
            "return_from",
            &[mfa, value],
            Some(session),
        );
    } else {
        let Ok(tracer) = tracer_from_term(tracer) else {
            return;
        };
        emit_meta_return_without_ctx(process, pid, &tracer, mfa, value);
    }
}

/// Resolves the frame's weak trace-session id through the process's active trace sessions.
// Port of erl_trace.c (`get_tracer_ref_from_weak_id`), OTP-29.1.1.
pub(crate) fn session_id_from_weak_id(process: &Process, weak_id: i64) -> Option<u64> {
    if weak_id == -1 {
        return Some(0);
    }
    find_session(process, |session| session.weak_id == weak_id).map(|session| session.key())
}

fn emit_meta_return_without_ctx(
    process: &mut Process,
    subject: Pid,
    tracer: &Tracer,
    mfa: Term,
    value: Term,
) {
    if is_sensitive(process, subject) {
        return;
    }
    let Some(subject_term) = subject.to_term() else {
        return;
    };
    let entry = Entry {
        flags: CALL | TIMESTAMP,
        tracer: tracer.clone(),
    };
    if let Tracer::Module { module, state } = &entry.tracer {
        let event = TraceEvent {
            flags: entry.flags,
            tracee: subject_term,
            name: "return_from",
            fields: &[mfa, value],
            extra: None,
        };
        emit_module(process, None, module, state, event);
        return;
    }
    let mut values = vec![
        crate::atom_cache::put("trace_ts"),
        subject_term,
        crate::atom_cache::put("return_from"),
        mfa,
        value,
    ];
    if let Some(stamp) = timestamp_term(process, entry.flags) {
        values.push(stamp);
    }
    match entry.tracer {
        Tracer::Pid(pid) if pid != subject => {
            let mut scratch = VecHeap::new();
            let Ok(event) = TermBuilder::new(&mut scratch).tuple(&values) else {
                return;
            };
            let Ok(message) = Message::copy_from(event) else {
                return;
            };
            if let Some(runtime) = process.runtime
                && let Ok(scheduler) = runtime.scheduler()
            {
                let _ = scheduler.send(subject, pid, message);
            }
        }
        Tracer::Port(id) => {
            let Ok(event) =
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                    .tuple(&values)
            else {
                return;
            };
            if let Some(port) = Term::port(id) {
                let _ = crate::port::trace_command(process, port, event);
            }
        }
        Tracer::Default | Tracer::Pid(_) | Tracer::Module { .. } => {}
    }
}

/// Resolves a native return-to frame and sends its trace event.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1258-1290 (beam_jit_return_to_trace), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_jit_return_to_trace(
    header: *mut ProcessHeader,
    session_weak_id: u64,
    continuation: *mut u64,
) {
    let Some(process) = crate::native_hooks::enter_runtime(header) else {
        return;
    };
    let Some(pid) = process.self_pid() else {
        return;
    };
    let Some(session) =
        session_id_from_frame_term(process, crate::native_hooks::from_raw(session_weak_id))
    else {
        return;
    };
    if is_sensitive(process, pid) || active_session_flags(process, session, pid) & RETURN_TO == 0 {
        return;
    }
    let stop = process.heap.abi.stop as usize;
    let address = continuation as usize;
    if address < stop || !(address - stop).is_multiple_of(core::mem::size_of::<u64>()) {
        return;
    }
    let start = (address - stop) / core::mem::size_of::<u64>();
    let Some((module, function, arity)) = return_to_target(process, start) else {
        return;
    };
    let names = global_atoms();
    let (Some(module), Some(function)) = (names.get(&module), names.get(&function)) else {
        return;
    };
    let Ok(mfa) =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)).tuple(&[
            Term::atom(module),
            Term::atom(function),
            Term::small(i64::from(arity)).unwrap_or(Term::NIL),
        ])
    else {
        return;
    };
    emit_filtered_without_ctx(process, pid, RETURN_TO, "return_to", &[mfa], Some(session));
}

/// Emits `{trace, Pid, return_from, MFA, Value}` for a native return trace.
// Port of erts/emulator/beam/erl_trace.c:1062-1099 (erts_trace_return), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_trace_return(
    header: *mut arinsal_beamasm::ProcessHeader,
    mfa: *mut arinsal_term::ErtsCodeMfa,
    value: u64,
    tracer: u64,
    session_id: u64,
) {
    let Some(process) = crate::native_hooks::enter_runtime(header) else {
        return;
    };
    native_trace_return(
        process,
        mfa as usize as u64,
        crate::native_hooks::from_raw(value),
        crate::native_hooks::from_raw(tracer),
        crate::native_hooks::from_raw(session_id),
    );
}

/// Updates call time and memory accounting when a traced call frame returns.
// Port of erts/emulator/beam/beam_bp.c:1352-1415 (erts_call_trace_return), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_call_trace_return(
    header: *mut ProcessHeader,
    previous_info: *const core::ffi::c_void,
    bp_flags: u64,
    session_weak_id: u64,
) {
    let Some(process) = crate::native_hooks::enter_runtime(header) else {
        return;
    };
    let Some(pid) = process.self_pid() else {
        return;
    };
    let Some(session) =
        session_id_from_frame_term(process, crate::native_hooks::from_raw(session_weak_id))
    else {
        return;
    };
    let Some(flags) = crate::native_hooks::from_raw(bp_flags)
        .as_small()
        .and_then(|flags| u32::try_from(flags).ok())
    else {
        return;
    };
    let previous = if previous_info.is_null() {
        None
    } else {
        let Some((module, function, arity)) =
            crate::raw::beam_common_ffi::code_mfa(previous_info as usize as u64)
        else {
            return;
        };
        let names = global_atoms();
        let (Some(module), Some(function)) = (names.text(module), names.text(function)) else {
            return;
        };
        u8::try_from(arity)
            .ok()
            .map(|arity| crate::trace_bp::func_id(module, function, arity))
    };
    call_acc_return(process, pid, session, flags, previous);
}

fn emit_filtered_without_ctx(
    process: &mut Process,
    subject: Pid,
    class: u64,
    name: &str,
    fields: &[Term],
    session: Option<u64>,
) {
    if !is_traced_fl(process, subject, class) {
        return;
    }
    let entries = enabled_tracee_refs(process, subject)
        .into_iter()
        .filter(|tracer_ref| {
            tracer_ref.flags & class != 0
                && session.is_none_or(|wanted| trace_ref_session_key(tracer_ref) == wanted)
        })
        .map(|tracer_ref| {
            (
                trace_ref_session_key(&tracer_ref),
                Entry {
                    flags: tracer_ref.flags,
                    tracer: tracer_ref.tracer,
                },
            )
        })
        // Port of erts/emulator/beam/erl_trace.c:795-800 (trace_send_session, `if (!te->on)`):
        // a session whose send or receive trace is off gets no such event.
        .filter(|(sid, _)| {
            let event = match name {
                "send" | "send_to_non_existing_process" => "send",
                "receive" => "receive",
                _ => return true,
            };
            event_pattern(process, *sid, event).is_none_or(|pattern| pattern.enabled)
        })
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>();
    let Some(subject_term) = subject.to_term() else {
        return;
    };
    for entry in entries {
        if let Tracer::Module { module, state } = &entry.tracer {
            let event = TraceEvent {
                flags: entry.flags,
                tracee: subject_term,
                name,
                fields,
                extra: None,
            };
            emit_module(process, None, module, state, event);
            continue;
        }
        let mut values = Vec::with_capacity(3 + fields.len());
        values.extend([
            crate::atom_cache::put(
                if entry.flags & (TIMESTAMP | MONOTONIC_TIMESTAMP | STRICT_MONOTONIC_TIMESTAMP) != 0
                {
                    "trace_ts"
                } else {
                    "trace"
                },
            ),
            subject_term,
            crate::atom_cache::put(name),
        ]);
        values.extend_from_slice(fields);
        if let Some(stamp) = timestamp_term(process, entry.flags) {
            values.push(stamp);
        }
        match entry.tracer {
            Tracer::Default => continue,
            // A process never traces itself: the default tracer discards such events.
            Tracer::Pid(pid) if pid == subject => continue,
            Tracer::Pid(pid) => {
                // Port of erts/emulator/beam/erl_trace.c:3240 (send_to_tracer_nif_raw ->
                // erts_nif_call_function) and erts/emulator/nifs/common/erl_tracer_nif.c:237-253,
                // OTP-29.1.1: `alloc_heap` of the process-bound NIF env (erl_nif.c:207-237)
                // HAllocs the tuple on the tracee, `enif_send` copies it into the tracer's
                // message, and the call frees the tuple's fragment.
                crate::natives::nif::erts_nif_call_function(process, |process| {
                    let Ok(event) =
                        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                            .tuple(&values)
                    else {
                        return;
                    };
                    let Ok(message) = Message::copy_from(event) else {
                        return;
                    };
                    if let Some(runtime) = &process.runtime
                        && let Ok(scheduler) = runtime.scheduler()
                    {
                        let _ = scheduler.send(subject, pid, message);
                    }
                });
            }
            Tracer::Port(id) => {
                // Port of erts/emulator/beam/erl_trace.c:3240 (send_to_tracer_nif_raw ->
                // erts_nif_call_function) and erts/emulator/nifs/common/erl_tracer_nif.c:237-253,
                // OTP-29.1.1: the port copies this term synchronously.
                crate::natives::nif::erts_nif_call_function(process, |process| {
                    let Ok(event) =
                        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                            .tuple(&values)
                    else {
                        return;
                    };
                    if let Some(port) = Term::port(id) {
                        let _ = crate::port::trace_command(process, port, event);
                    }
                });
            }
            Tracer::Module { .. } => unreachable!(),
        }
    }
}

/// `{trace, Pid, in|out, MFA}` of `trace_sched_session`: `p->current`, else
/// `erts_find_function_from_pc(p->i)`, else `0`.
///
/// Port of erts/emulator/beam/erl_trace.c:745-760 (trace_sched_session), OTP-29.1.1.
pub(crate) fn running_mfa(process: &mut Process, subject: Pid) -> Result<Option<Term>, VmError> {
    if flags(process, subject) & RUNNING == 0 {
        return Ok(None);
    }
    // Port of erts/emulator/beam/erl_process.c:12604 (`p->current = &p->u.initial`): a process
    // that has not run yet is at its initial function. Arinsal keeps that MFA in `initial_mfa`
    // rather than a pointer into `p->u.initial`.
    if !process.entry_started()
        && let Some((module, function, arity)) = process.initial_mfa
    {
        return running_mfa_tuple(
            process,
            Term::atom(module),
            Term::atom(function),
            u32::from(arity),
        );
    }

    let mut current = process.heap.abi.current as *const arinsal_term::ErtsCodeMfa;
    if current.is_null() {
        // `if (!p->current) p->current = erts_find_function_from_pc(p->i)`
        if let Some(mfa) =
            crate::native_bridge::erts_find_function_from_pc(process.heap.abi.i as usize)
        {
            process.heap.abi.current = mfa.cast();
            current = mfa;
        }
    }
    if current.is_null() {
        // A dirty NIF wrapper: erts names the NIF through `c_p->current`; when that pointer is
        // still unset, name the function the wrapper scheduled.
        if let Some((module, function, arity)) = crate::erl_nfunc_sched::trampoline_mfa(process) {
            return running_mfa_from_names(process, module, function, arity);
        }
        return Ok(None);
    }
    let Some((module, function, arity)) = crate::raw::beam_common_ffi::code_mfa(current as u64)
    else {
        return Ok(None);
    };
    running_mfa_tuple(process, Term::atom(module), Term::atom(function), arity)
}

fn running_mfa_from_names(
    process: &mut Process,
    module: &str,
    function: &str,
    arity: u32,
) -> Result<Option<Term>, VmError> {
    let module = global_atoms()
        .intern(module)
        .map_err(|_| VmError::Unsupported("running module atom".into()))?;
    let function = global_atoms()
        .intern(function)
        .map_err(|_| VmError::Unsupported("running function atom".into()))?;
    running_mfa_tuple(process, Term::atom(module), Term::atom(function), arity)
}

fn running_mfa_tuple(
    process: &mut Process,
    module: Term,
    function: Term,
    arity: u32,
) -> Result<Option<Term>, VmError> {
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .tuple(&[
            module,
            function,
            Term::small(i64::from(arity))
                .ok_or_else(|| VmError::Unsupported("running arity".into()))?,
        ])
        .map(Some)
        .map_err(|error| VmError::Unsupported(format!("running MFA: {error:?}")))
}

#[allow(clippy::too_many_arguments)] // Trace event identity and routing stay explicit at emission sites.
fn emit_filtered(
    vm: Option<&mut Vm>,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    subject: Pid,
    class: u64,
    name: &str,
    fields: &[Term],
    session: Option<u64>,
    match_args: Option<&[Term]>,
) {
    if !is_traced_fl(process, subject, class) {
        return;
    }
    let entries = enabled_tracee_refs(process, subject)
        .into_iter()
        .filter(|tracer_ref| {
            tracer_ref.flags & class != 0
                && session.is_none_or(|wanted| trace_ref_session_key(tracer_ref) == wanted)
        })
        .map(|tracer_ref| {
            (
                trace_ref_session_key(&tracer_ref),
                Entry {
                    flags: tracer_ref.flags,
                    tracer: tracer_ref.tracer,
                },
            )
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return;
    }
    let Some(subject_term) = subject.to_term() else {
        return;
    };
    for (session, entry) in entries {
        let mut extra = None;
        // Port of erts/emulator/beam/erl_trace.c:805-832 (trace_send), OTP-29.1.1: a send to a
        // dead local process is filtered by the send pattern but reported under its own name.
        let pattern_name = if name == "send_to_non_existing_process" {
            "send"
        } else {
            name
        };
        if matches!(pattern_name, "send" | "receive")
            && let Some(pattern) = event_pattern(process, session, pattern_name)
        {
            if !pattern.enabled {
                continue;
            }
            if let Some(specification) = pattern.match_spec {
                let generated_args;
                let arguments = if let Some(arguments) = match_args {
                    arguments
                } else if pattern_name == "send" && fields.len() >= 2 {
                    generated_args = [fields[1], fields[0]];
                    &generated_args
                } else {
                    fields
                };
                let dump = process_dump_for(&specification, vm.as_deref(), process, ctx);
                let against =
                    match TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                        .list_from_iter(arguments.iter().copied())
                    {
                        Ok(against) => against,
                        Err(_) => continue,
                    };
                let specification = match from_owned(
                    &specification,
                    &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
                ) {
                    Ok(specification) => specification,
                    Err(_) => continue,
                };
                let program =
                    match arinsal_ets::match_spec::MatchProgram::compile_trace(specification) {
                        Ok(program) => program,
                        Err(_) => continue,
                    };
                let context = CallMatchContext::new(
                    None,
                    None,
                    Vec::new(),
                    dump,
                    crate::natives::sys::trace_control_word_value(process),
                )
                .with_self_pid(Some(subject_term));
                let result = program.run_with_context(
                    against,
                    &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
                    &context,
                );
                crate::natives::sys::set_trace_control_word_value(
                    process,
                    context.trace_control_word.get(),
                );
                if let Some(silent) = context.silent.get() {
                    set_session_silent(process, session, subject, silent);
                }
                if !result.is_ok_and(|result| {
                    result.is_some_and(|value| value != Term::atom(arinsal_term::atoms::FALSE))
                }) || session_flags(process, session, subject) & SILENT != 0
                {
                    continue;
                }
                extra = context.take_message(process);
            }
        }
        deliver(
            process,
            ctx,
            subject,
            subject_term,
            &entry,
            name,
            fields,
            extra,
        );
    }
}

/// Send one trace event to the tracer of `entry`.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c:204-260 (trace) and
// erts/emulator/beam/erl_trace.c:3150-3260 (send_to_tracer_nif), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The event and its tracer are separate inputs.
fn deliver(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    subject: Pid,
    subject_term: Term,
    entry: &Entry,
    name: &str,
    fields: &[Term],
    extra: Option<Term>,
) {
    if let Tracer::Module { module, state } = &entry.tracer {
        let event = TraceEvent {
            flags: entry.flags,
            tracee: subject_term,
            name,
            fields,
            extra,
        };
        emit_module(process, Some(ctx), module, state, event);
        return;
    }
    let mut values = Vec::with_capacity(3 + fields.len() + 1);
    values.extend([
        crate::atom_cache::put(
            if entry.flags & (TIMESTAMP | MONOTONIC_TIMESTAMP | STRICT_MONOTONIC_TIMESTAMP) != 0 {
                "trace_ts"
            } else {
                "trace"
            },
        ),
        subject_term,
        crate::atom_cache::put(name),
    ]);
    values.extend_from_slice(fields);
    if let Some(extra) = extra {
        values.push(extra);
    }
    if entry.flags & SCHEDULER_ID != 0 {
        values.push(
            Term::small(ctx.scheduler_id().unwrap_or(0) as i64)
                .unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED)),
        );
    }
    if let Some(stamp) = timestamp_term(process, entry.flags) {
        values.push(stamp);
    }
    // Port of erts/emulator/nifs/common/erl_tracer_nif.c:237-253 (enif_make_tuple_from_array
    // in the tracee env, then enif_send copies it), OTP-29.1.1. A full heap must not drop
    // the event, so the tuple may land in a heap fragment.
    match &entry.tracer {
        Tracer::Default => {}
        Tracer::Pid(pid) if *pid == subject => {}
        Tracer::Pid(pid) => {
            // Port of erts/emulator/beam/erl_trace.c (send_to_tracer_nif: the message is built
            // in temporary storage and copied into the tracer's message), OTP-29.1.1: the
            // tracee's heap, possibly mid-unwind, is not touched.
            let mut scratch = VecHeap::new();
            let Ok(event) = TermBuilder::new(&mut scratch).tuple(&values) else {
                return;
            };
            let Ok(message) = Message::copy_from(event) else {
                return;
            };
            let _ = ctx.send(*pid, message);
        }
        Tracer::Port(id) => {
            let Ok(event) =
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                    .tuple(&values)
            else {
                return;
            };
            if let Some(port) = Term::port(*id) {
                let _ = crate::port::trace_command(process, port, event);
            }
        }
        Tracer::Module { .. } => unreachable!(),
    }
}

/// The timestamp field of a trace message for the timestamp flags in `flags`.
// Port of erts/emulator/beam/erl_trace.c:3221-3234 and :2970-3010 (patch_ts, erts_trace_ts):
// `timestamp` wins over `strict_monotonic_timestamp`, which wins over `monotonic_timestamp`.
fn timestamp_term(process: &mut Process, flags: u64) -> Option<Term> {
    if flags & (TIMESTAMP | STRICT_MONOTONIC_TIMESTAMP | MONOTONIC_TIMESTAMP) == 0 {
        return None;
    }
    if flags & TIMESTAMP != 0 {
        // erl_trace.c: `get_now(&ms, &s, &us)` then the {Mega, Sec, Micro} tuple.
        return crate::natives::erl_time_sup::now_tuple(process).ok();
    }
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    let monotonic = TermBuilder::new(&mut heap)
        .int_from_i128(arinsal_sched::erl_time_sup::monotonic_time_nanos())
        .ok()?;
    if flags & STRICT_MONOTONIC_TIMESTAMP != 0 {
        let unique = TermBuilder::new(&mut heap)
            .int_from_i128(arinsal_sched::unique::next_unique_monotonic())
            .ok()?;
        return TermBuilder::new(&mut heap).tuple(&[monotonic, unique]).ok();
    }
    Some(monotonic)
}

fn emit_module(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    module: &str,
    owned_state: &OwnedTerm,
    event: TraceEvent<'_>,
) {
    let scheduler_id = ctx.as_ref().and_then(|ctx| ctx.scheduler_id()).or_else(|| {
        // Port of erts/emulator/beam/erl_process.h:2649 (`erts_get_scheduler_id`).
        arinsal_sched::current_normal_scheduler().map(|worker| worker + 1)
    });
    if let Some(ctx) = ctx {
        crate::natives::nif::refresh_hub(process, ctx);
    }
    let Some(state) = from_owned(
        owned_state,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .ok() else {
        return;
    };
    let tag = crate::atom_cache::put(event.name);
    // Port of erts/emulator/beam/erl_trace.c:1037-1160 (erts_trace_return_to, erts_trace_return,
    // erts_trace_exception), OTP-29.1.1: return events go to trace/5 without asking enabled/3;
    // their call event already did.
    // The call event itself was asked about before its match specification ran.
    if !matches!(
        event.name,
        "call" | "return_from" | "exception_from" | "return_to"
    ) {
        let action = crate::natives::nif::invoke_tracer(
            process,
            module,
            "enabled",
            tracer_enabled_callback(event.flags),
            &[tag, state, event.tracee],
        );
        if action != Some(Term::atom(arinsal_term::atoms::TRACE)) {
            return;
        }
    }
    let data = event.fields.first().copied().unwrap_or(Term::NIL);
    let mut options = Vec::new();
    // Port of erts/emulator/beam/erl_trace.c:3195-3206 (send_to_tracer_nif_raw), OTP-29.1.1:
    // the second event field is `extra`, except for call events where it is the match spec
    // result; send and receive carry that result separately.
    let (extra, match_spec_result) = if event.name == "call" {
        (None, event.fields.get(1).copied())
    } else {
        (event.fields.get(1).copied(), event.extra)
    };
    if let Some(extra) = extra {
        options.push((Term::atom(arinsal_term::atoms::EXTRA), extra));
    }
    if let Some(result) = match_spec_result {
        options.push((Term::atom(arinsal_term::atoms::MATCH_SPEC_RESULT), result));
    }
    // Port of erts/emulator/beam/erl_trace.c:3216-3219 (F_TRACE_SCHED_NO option), OTP-29.1.1.
    if event.flags & SCHEDULER_ID != 0
        && let Some(id) = scheduler_id.and_then(|id| Term::small(id as i64))
    {
        options.push((Term::atom(arinsal_term::atoms::SCHEDULER_ID), id));
    }
    if event.flags & TIMESTAMP != 0 {
        options.push((
            Term::atom(arinsal_term::atoms::TIMESTAMP),
            Term::atom(arinsal_term::atoms::TIMESTAMP),
        ));
    } else if event.flags & STRICT_MONOTONIC_TIMESTAMP != 0 {
        options.push((
            Term::atom(arinsal_term::atoms::TIMESTAMP),
            Term::atom(arinsal_term::atoms::STRICT_MONOTONIC),
        ));
    } else if event.flags & MONOTONIC_TIMESTAMP != 0 {
        options.push((
            Term::atom(arinsal_term::atoms::TIMESTAMP),
            Term::atom(arinsal_term::atoms::MONOTONIC),
        ));
    }
    let mut random = || arinsal_sched::erts_sched_local_random(0);
    let Ok(options) = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .flatmap_from_pairs_with_random(&options, &mut random)
    else {
        return;
    };
    let _ = crate::natives::nif::invoke_tracer(
        process,
        module,
        "trace",
        tracer_trace_callback(event.flags),
        &[tag, state, event.tracee, data, options],
    );
}

// Port of erts/emulator/beam/erl_trace.c:732-763, 829-840, 1457-1472 and 1400-1410,
// OTP-29.1.1: the callback type is selected from the trace class, independently of the event tag.
fn tracer_enabled_callback(flags: u64) -> Option<&'static str> {
    Some(if flags & SEND != 0 {
        "enabled_send"
    } else if flags & RECEIVE != 0 {
        "enabled_receive"
    } else if flags & CALL != 0 {
        "enabled_call"
    } else if flags & RUNNING_PROCS != 0 {
        "enabled_running_procs"
    } else if flags & RUNNING_PORTS != 0 {
        "enabled_running_ports"
    } else if flags & GARBAGE_COLLECTION != 0 {
        "enabled_garbage_collection"
    } else if flags & PROCS != 0 {
        "enabled_procs"
    } else if flags & PORTS != 0 {
        "enabled_ports"
    } else {
        return None;
    })
}

// Port of erts/emulator/beam/erl_trace.c:755-763, 829-840, 1457-1472 and 1400-1410,
// OTP-29.1.1: the callback type is selected from the trace class, independently of the event tag.
fn tracer_trace_callback(flags: u64) -> Option<&'static str> {
    Some(if flags & SEND != 0 {
        "trace_send"
    } else if flags & RECEIVE != 0 {
        "trace_receive"
    } else if flags & CALL != 0 {
        "trace_call"
    } else if flags & RUNNING_PROCS != 0 {
        "trace_running_procs"
    } else if flags & RUNNING_PORTS != 0 {
        "trace_running_ports"
    } else if flags & GARBAGE_COLLECTION != 0 {
        "trace_garbage_collection"
    } else if flags & PROCS != 0 {
        "trace_procs"
    } else if flags & PORTS != 0 {
        "trace_ports"
    } else {
        return None;
    })
}

pub(crate) fn create_session(
    process: &Process,
    name: String,
    tracer: Tracer,
) -> (std::sync::Arc<ErtsTraceSession>, i64) {
    let runtime = process
        .runtime
        .as_ref()
        .expect("trace sessions belong to a runtime");
    let weak_id = runtime.next_trace_weak_id.fetch_add(1, Ordering::Relaxed) as i64;
    let session = ErtsTraceSession::new(tracer, name, weak_id);
    link_session(runtime, &session);
    (session, weak_id)
}

pub(crate) fn session_handle(
    process: &Process,
    session: std::sync::Arc<ErtsTraceSession>,
) -> arinsal_term::MagicBin {
    let runtime = process.runtime.expect("trace sessions belong to a runtime");
    // Port of erts/emulator/beam/erl_bif_trace.c (trace_session_create): ErtsTraceSession is
    // 248 bytes on macOS arm64 and is allocated in an aligned magic binary.
    arinsal_term::MagicBin::with_erts_payload_size_and_refn(
        TraceSessionHandle { session, runtime },
        248,
        arinsal_sched::unique::ordinary_ref_words(process.next_ref()),
    )
}

pub(crate) fn session_arc_from_magic_ref(
    handle: &arinsal_etf::MagicHandle,
) -> Option<std::sync::Arc<ErtsTraceSession>> {
    arinsal_term::magic_handle_owner(handle)?
        .downcast_ref::<TraceSessionHandle>()
        .map(|payload| payload.session.clone())
}

pub(crate) fn session_from_magic_ref(handle: &arinsal_etf::MagicHandle) -> Option<u64> {
    session_arc_from_magic_ref(handle).map(|session| session.key())
}

pub(crate) fn session_tracer(process: &Process, session: u64) -> Option<Tracer> {
    session_object_for_process(process, session)
        .map(|session| session.tracer.read().unwrap().clone())
}

/// Resolve the weak `{Name, Id}` handle exposed by `trace:session_info/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:208-239 (trace session lookup), OTP-29.1.1.
pub(crate) fn session_id(process: &Process, name: &str, weak_id: i64) -> Option<u64> {
    find_session(process, |session| {
        session.weak_id == weak_id && session.name() == name
    })
    .map(|session| session.key())
}

pub(crate) fn process_tracer(process: &Process, session: u64, pid: Pid) -> Option<Tracer> {
    // Port of erts/emulator/beam/erl_bif_trace.c:1585-1650 (trace_info_tracee), OTP-29.1.1.
    enabled_tracee_refs(process, pid)
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)
        .map(|tracer_ref| tracer_ref.tracer)
}

/// Return the sessions that trace `pid` for `trace:session_info/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:1667-1737 (trace_info_pid), OTP-29.1.1.
pub(crate) fn process_session_refs(process: &Process, pid: Pid) -> Vec<(String, i64)> {
    let mut refs = tracee_refs(process, pid)
        .iter()
        .filter(|tracer_ref| tracer_ref.flags != 0 && trace_session_alive(tracer_ref))
        .filter_map(|tracer_ref| {
            tracer_ref
                .session
                .downcast_ref::<ErtsTraceSession>()
                .filter(|session| session.weak_id >= 0)
                .map(|session| (session.name(), session.weak_id))
        })
        .collect::<Vec<_>>();
    refs.sort_unstable_by_key(|(_, weak_id)| std::cmp::Reverse(*weak_id));
    refs
}

pub(crate) fn session_refs(process: &Process) -> Vec<(String, i64)> {
    let mut refs = Vec::new();
    if let Some(runtime) = process.runtime.as_ref() {
        walk_sessions(runtime, |session| {
            if session.key() != 0 {
                refs.push((session.name(), session.weak_id));
            }
            true
        });
    }
    refs.sort_unstable_by_key(|(_, weak_id)| std::cmp::Reverse(*weak_id));
    refs.push(("legacy".to_owned(), -1));
    refs
}

pub(crate) fn session_ref(process: &Process, session: u64) -> Option<(String, i64)> {
    if session == 0 {
        return Some(("legacy".to_owned(), -1));
    }
    session_object_for_process(process, session).map(|entry| (entry.name(), entry.weak_id))
}

/// Resolve a `trace_session` magic binary directly to the object in its payload.
// Port of erts/emulator/beam/erl_bif_trace.c:201-265 (term_to_session), OTP-29.1.1.
pub(crate) fn session_object_from_term(
    process: &Process,
    term: Term,
) -> Option<std::sync::Arc<ErtsTraceSession>> {
    let owned = to_owned(term).ok()?;
    match &owned {
        OwnedTerm::MagicRef(handle) => session_arc_from_magic_ref(handle),
        OwnedTerm::Tuple(fields) => match fields.as_slice() {
            [OwnedTerm::MagicRef(handle), _] => session_arc_from_magic_ref(handle),
            [OwnedTerm::Ref { ids, .. }, _] if ids.len() >= 2 => {
                let weak_id = ids[0] as i64 | (i64::from(ids[1]) << 32);
                session_id_from_weak_id(process, weak_id)
                    .and_then(|key| session_object_for_process(process, key))
            }
            [OwnedTerm::Atom(name), OwnedTerm::Int(weak_id)] => session_id(process, name, *weak_id)
                .and_then(|key| session_object_for_process(process, key)),
            _ => None,
        },
        OwnedTerm::Ref { ids, .. } if ids.len() >= 2 => {
            let weak_id = ids[0] as i64 | (i64::from(ids[1]) << 32);
            session_id_from_weak_id(process, weak_id)
                .and_then(|key| session_object_for_process(process, key))
        }
        _ => None,
    }
}

/// Mark a session CLEARING and remove its owned tracer state before staged pattern removal.
// Port of erts/emulator/beam/erl_bif_trace.c:1352-1380 (trace_session_destroy), OTP-29.1.1.
pub(crate) fn begin_destroy_session(
    runtime: &crate::process::Runtime,
    session: &std::sync::Arc<ErtsTraceSession>,
) -> bool {
    if session
        .state
        .compare_exchange(
            TRACE_SESSION_ALIVE,
            TRACE_SESSION_CLEARING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return false;
    }
    unlink_session(runtime, session);
    *session.tracer.write().unwrap() = Tracer::Default;
    *session.new_procs.write().unwrap() = NewTracing::default();
    *session.new_ports.write().unwrap() = NewTracing::default();
    *session.on_load.write().unwrap() = crate::trace_bp::OnLoadPattern::default();
    *session.send_tracing.write().unwrap() = EventPattern::new(false);
    *session.receive_tracing.write().unwrap() = EventPattern::new(false);
    crate::natives::erts_debug::session_destroyed_runtime(runtime, session.key());
    true
}

/// Publish a session to the cleaner after its staged trace patterns crossed all barriers.
pub(crate) fn finish_destroy_session(
    runtime: &crate::process::Runtime,
    session: &std::sync::Arc<ErtsTraceSession>,
) {
    queue_trace_session_cleaner(runtime, session);
}

/// Schedule the magic-binary destructor path on a scheduler before it seizes code permission.
// Port of erts/emulator/beam/erl_bif_trace.c:1189-1203 (tracer_session_destructor), OTP-29.1.1.
fn schedule_trace_session_destroy_aux(
    runtime: &'static crate::process::Runtime,
    session: std::sync::Arc<ErtsTraceSession>,
) {
    let work: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
        trace_session_destroy_aux(runtime, session.clone());
    });
    let scheduler = runtime
        .scheduler()
        .expect("trace session destructor runs before scheduler shutdown");
    let scheduler_id = arinsal_sched::current_normal_scheduler().map_or(1, |id| id + 1);
    scheduler.erts_schedule_misc_aux_work(scheduler_id, move || work());
}

/// Finish a destructor-initiated destroy under aux code permission and the node breakpoint barrier.
// Port of erts/emulator/beam/erl_bif_trace.c:1324-1348 (trace_session_destroy_aux), OTP-29.1.1.
fn trace_session_destroy_aux(
    runtime: &'static crate::process::Runtime,
    session: std::sync::Arc<ErtsTraceSession>,
) {
    let session_key = std::sync::Arc::as_ptr(&session) as usize;
    let retry_session = session.clone();
    let work: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
        trace_session_destroy_aux(runtime, retry_session.clone());
    });
    if !crate::natives::code::try_seize_code_mod_permission_aux(runtime, session_key, work) {
        return;
    }
    if !begin_destroy_session(runtime, &session) {
        crate::natives::code::release_code_mod_permission(runtime);
        return;
    }
    let functions = crate::natives::proc::bp_functions("_", "_", None);
    let functions =
        crate::trace_bp::stage_clear_session_runtime(runtime, session.key(), &functions);
    let finish = crate::trace_bp::TraceFinish::destroy_session(functions, session);
    crate::natives::proc::schedule_trace_finish_aux(runtime, finish);
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_difftest::{CallResult, RefErl};

    fn trace_pattern_diff(name: &str, source: &str) {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace_pattern differential test");
            return;
        };
        let beam = reference.compile_named(name, source, &[]).unwrap();
        reference.load(name, &beam).unwrap();
        let expected = reference.call(name, "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm.eval_scheduled(name, "run", &[], 1).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_pattern_refresh_updates_matching_function_entries_like_otp() {
        trace_pattern_diff(
            "trace_refresh_entries",
            "-module(trace_refresh_entries). -export([run/0,f/0,g/0]). run() -> N=erlang:trace_pattern({trace_refresh_entries,'_','_'},true,[local]), F0=erlang:trace_info({trace_refresh_entries,f,0},traced), G0=erlang:trace_info({trace_refresh_entries,g,0},traced), 1=erlang:trace_pattern({trace_refresh_entries,f,0},false,[local]), F1=erlang:trace_info({trace_refresh_entries,f,0},traced), G1=erlang:trace_info({trace_refresh_entries,g,0},traced), {N,F0,G0,F1,G1}. f() -> ok. g() -> ok.",
        );
    }

    #[test]
    #[ignore = "manual benchmark for no-op trace refreshes"]
    fn trace_refresh_noop_benchmark() {
        let reference = RefErl::start().expect("OTP 29.1.1 is required for this benchmark");
        let source = "-module(trace_refresh_bench). -export([run/0]). run() -> loop(1000). loop(0) -> ok; loop(N) -> erlang:trace_pattern({'_','_','_'},false,[local]), erlang:trace(all,false,[all]), loop(N-1).";
        let beam = reference
            .compile_named("trace_refresh_bench", source, &[])
            .unwrap();
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let start = std::time::Instant::now();
        vm.eval_scheduled("trace_refresh_bench", "run", &[], 1)
            .unwrap();
        eprintln!(
            "trace refresh benchmark: 1000 rounds in {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn send_event_pattern_false_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_send_pattern",
            "-module(trace_t3a_send_pattern). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:send(S,false,[]), P=spawn(fun() -> receive go -> Parent ! done end end), trace:process(S,P,true,[send]), P ! go, receive done -> ok after 1000 -> timeout end, Result=receive {trace,P,send,_,_} -> unexpected after 0 -> quiet end, trace:session_destroy(S), Result.",
        );
    }

    #[test]
    fn event_match_spec_info_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_event_info",
            "-module(trace_t3a_event_info). -export([run/0]). run() -> 1=erlang:trace_pattern(send,false,[]), Before=erlang:trace_info(send,match_spec), 1=erlang:trace_pattern(send,true,[]), Enabled=erlang:trace_info(send,match_spec), Spec=[{'_',[],[{message,4711}]}], 1=erlang:trace_pattern(send,Spec,[]), Active=erlang:trace_info(send,match_spec), 1=erlang:trace_pattern(send,false,[]), Disabled=erlang:trace_info(send,match_spec), {Before,Enabled,Active,Disabled}.",
        );
    }

    #[test]
    fn receive_event_match_spec_uses_sender_and_message_like_otp() {
        trace_pattern_diff(
            "trace_t3a_receive_match_spec",
            "-module(trace_t3a_receive_match_spec). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:recv(S,[{[node(),'$1',go],[{is_pid,'$1'}],[]}],[]), P=spawn(fun() -> receive go -> Parent!hello end end), 1=trace:process(S,P,true,['receive']), P!go, receive hello -> ok end, Result=receive {trace,P,'receive',go} -> is_pid(P) after 1000 -> missing end, trace:session_destroy(S), Result.",
        );
    }

    #[test]
    fn receive_timer_source_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_receive_timer_source",
            "-module(trace_t3a_receive_timer_source). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:recv(S,[{[clock_service,undefined,'_'],[],[]}],[]), P=spawn(fun() -> erlang:send_after(1,self(),ping), receive ping -> ok end end), 1=trace:process(S,P,true,['receive']), Result=receive {trace,P,'receive',ping} -> clock_service_source after 1000 -> missing end, trace:session_destroy(S), Result.",
        );
    }

    #[test]
    fn receive_timeout_event_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_receive_timeout",
            "-module(trace_t3a_receive_timeout). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive after 1 -> ok end end), 1=erlang:trace(P,true,['receive']), receive {trace,P,'receive',timeout} -> ok after 1000 -> missing end.",
        );
    }

    #[test]
    fn trace_existing_then_all_clear_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_existing_clear",
            "-module(trace_t3a_existing_clear). -export([run/0]). run() -> Tracer=spawn(fun receiver/0), N=erlang:trace(existing,true,[send,{tracer,Tracer}]), {flags,[send]}=erlang:trace_info(self(),flags), {tracer,Tracer}=erlang:trace_info(self(),tracer), M=erlang:trace(all,false,[all]), {flags,[]}=erlang:trace_info(self(),flags), {tracer,[]}=erlang:trace_info(self(),tracer), N=:=M. receiver() -> receive _ -> receiver() end.",
        );
    }

    #[test]
    fn trace_spawn_link_events_match_otp() {
        trace_pattern_diff(
            "trace_t3a_spawn_link_events",
            "-module(trace_t3a_spawn_link_events). -export([run/0,child/1]). run() -> Parent=self(), 1=erlang:trace(Parent,true,[procs,set_on_first_spawn]), ParentFlags=erlang:trace_info(Parent,flags), Child=spawn_link(trace_t3a_spawn_link_events,child,[Parent]), ChildFlags=erlang:trace_info(Child,flags), Spawned=receive {trace,Child,spawned,Parent,_MFA} -> true after 1000 -> false end, Linked=receive {trace,Child,getting_linked,Parent} -> true after 1000 -> false end, Child!go, receive done -> ok end, {ParentFlags,ChildFlags,Spawned,Linked}. child(Parent) -> receive go -> Parent!done end.",
        );
    }

    #[test]
    fn tracer_can_set_call_pattern_while_tracee_waits() {
        trace_pattern_diff(
            "trace_t3a_tracer_sets_pattern",
            "-module(trace_t3a_tracer_sets_pattern). -export([run/0,foo/0]). run() -> Parent=self(), Tracer=spawn(fun() -> 1=erlang:trace(Parent,true,[call]), receive {apply,From} -> N=erlang:trace_pattern({trace_t3a_tracer_sets_pattern,foo,0},true,[]), From!{apply_result,N} end end), Tracer!{apply,self()}, N=receive {apply_result,Result} -> Result after 1000 -> timeout end, foo(), Event=receive {trace,Parent,call,{trace_t3a_tracer_sets_pattern,foo,[]}} -> true after 1000 -> false end, {N,Event}. foo() -> ok.",
        );
    }

    #[test]
    fn child_can_set_call_pattern_without_tracing_the_caller() {
        trace_pattern_diff(
            "trace_t3a_child_sets_pattern",
            "-module(trace_t3a_child_sets_pattern). -export([run/0]). run() -> Parent=self(), Tracer=spawn(fun() -> receive apply_pattern -> N=erlang:trace_pattern({trace_t3a_child_sets_pattern,no_such,0},true,[]), Parent!{pattern_result,N} end end), Tracer!apply_pattern, receive {pattern_result,N} -> N after 1000 -> timeout end.",
        );
    }

    #[test]
    fn send_event_match_spec_uses_destination_and_message_arguments() {
        trace_pattern_diff(
            "trace_t3a_send_match_spec",
            "-module(trace_t3a_send_match_spec). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:send(S,[{['$1','_'],[{is_pid,'$1'}],[{message,4711}]}],[]), P=spawn(fun() -> receive go -> Parent!hello end end), 1=trace:process(S,P,true,[send]), P!go, receive {trace,P,send,hello,Parent,4711} -> {is_pid(P),is_pid(Parent),4711} after 1000 -> missing end.",
        );
    }

    #[test]
    fn trace_pattern_local_call_event_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_call",
            "-module(trace_t3a_call). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_call,f,0},true,[local]), P ! go, receive {trace,P,call,{trace_t3a_call,f,[]}} -> ok after 1000 -> missing end. f() -> ok.",
        );
    }

    #[test]
    fn trace_pattern_call_count_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_count",
            "-module(trace_t3a_count). -export([run/0]). run() -> erlang:trace_pattern({trace_t3a_count,f,0},true,[call_count]), f(), erlang:trace_info({trace_t3a_count,f,0},call_count). f() -> ok.",
        );
    }

    #[test]
    fn trace_pattern_match_spec_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_ms",
            "-module(trace_t3a_ms). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(ok), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_ms,f,1}, [{'_',[],[]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_ms,f,[ok]}} -> ok after 1000 -> missing end. f(_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_message_action_keeps_heap_terms_alive_like_otp() {
        trace_pattern_diff(
            "trace_t3a_ms_message",
            "-module(trace_t3a_ms_message). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f({payload,42}), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_ms_message,f,1}, [{['$1'],[],[{message,['$1']}]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_ms_message,f,[{payload,42}]},[{payload,42}]} -> receive done -> ok after 1000 -> no_done end; Other -> Other after 1000 -> missing end. f(_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_matches_function_arguments_like_otp() {
        trace_pattern_diff(
            "trace_t3a_ms_args",
            "-module(trace_t3a_ms_args). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(a), f(#{b=>c}), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_ms_args,f,1}, [{['$1'],[{'==','$1',#{b=>c}}],[{return_trace}]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_ms_args,f,[#{b:=c}]}} -> receive {trace,P,return_from,{trace_t3a_ms_args,f,1},ok} -> ok after 1000 -> missing_return end after 1000 -> missing_call end. f(_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_global_export_call_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_global",
            "-module(trace_t3a_global). -export([run/0, f/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> trace_t3a_global:f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_global,f,0},true,[global]), P ! go, receive {trace,P,call,{trace_t3a_global,f,[]}} -> ok after 1000 -> missing end. f() -> ok.",
        );
    }

    #[test]
    fn trace_pattern_return_trace_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_return",
            "-module(trace_t3a_return). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_return,f,0}, [{'_',[],[{return_trace}]}],[local]), P ! go, receive {trace,P,return_from,{trace_t3a_return,f,0},ok} -> ok after 1000 -> missing end. f() -> ok.",
        );
    }

    #[test]
    fn trace_pattern_message_true_omits_extra_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_message_true",
            "-module(trace_t3a_message_true). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(a,a), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_message_true,f,2}, [{'_',[],[{message,4711},{message,true}]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_message_true,f,[a,a]}} -> receive done -> ok after 1000 -> no_done end; Other -> Other after 1000 -> missing end. f(_,_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_silent_flag_updates_match_otp() {
        trace_pattern_diff(
            "trace_t3a_silent_flag",
            "-module(trace_t3a_silent_flag). -export([run/0,f/1]). run() -> Parent=self(), P=spawn(fun() -> receive go -> trace_t3a_silent_flag:f(start), trace_t3a_silent_flag:f(c), trace_t3a_silent_flag:f(stop), trace_t3a_silent_flag:f(d), Parent ! done end end), erlang:trace(P,true,[call,silent]), erlang:trace_pattern({trace_t3a_silent_flag,f,1}, [{[start],[],[{silent,false},{message,start}]},{[stop],[],[{silent,true},{message,stop}]},{['$1'],[],[{message,'$1'}]}],[global]), P ! go, receive done -> flush([]) end. flush(A) -> receive {trace,_,call,Call,Extra} -> flush([{Call,Extra}|A]); {trace,_,call,Call} -> flush([{Call,none}|A]) after 20 -> lists:reverse(A) end. f(_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_silent_global_match_spec_matches_suite() {
        trace_pattern_diff(
            "trace_t3a_silent_global_suite",
            "-module(trace_t3a_silent_global_suite). -export([run/0,runner/1,f1/1]).\nrun() -> Parent=self(), P=spawn(trace_t3a_silent_global_suite,runner,[Parent]), erlang:trace(P,true,[call,silent]), erlang:trace_pattern({trace_t3a_silent_global_suite,f1,1}, [{[start],[],[{silent,false},{message,start}]},{[stop],[],[{silent,true},{message,stop}]},{[miss],[],[{silent,neither_true_nor_false},{message,miss}]},{['$1'],[],[{message,'$1'}]}],[global]), P ! go, receive done -> flush([]) end.\nrunner(Parent) -> receive go -> trace_t3a_silent_global_suite:f1(a), trace_t3a_silent_global_suite:f1(miss), trace_t3a_silent_global_suite:f1(b), trace_t3a_silent_global_suite:f1(start), trace_t3a_silent_global_suite:f1(c), f1(d), trace_t3a_silent_global_suite:f1(miss), trace_t3a_silent_global_suite:f1(e), trace_t3a_silent_global_suite:f1(stop), trace_t3a_silent_global_suite:f1(f), Parent ! done end.\nflush(A) -> receive {trace,_,call,Call,Extra} -> flush([{call,Call,Extra}|A]); {trace,_,call,Call} -> flush([{call,Call,none}|A]) after 20 -> lists:reverse(A) end.\nf1(_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_silent_local_match_spec_matches_suite() {
        trace_pattern_diff(
            "trace_t3a_silent_local_suite",
            "-module(trace_t3a_silent_local_suite). -export([run/0,runner/1,f1/1]).\nrun() -> Parent=self(), P=spawn(trace_t3a_silent_local_suite,runner,[Parent]), erlang:trace(P,true,[call,silent]), erlang:trace_pattern({trace_t3a_silent_local_suite,f1,1}, [{[start],[],[{silent,false},{message,start}]},{[stop],[],[{silent,true},{message,stop}]},{['$1'],[],[{message,'$1'}]}],[local]), P ! go, receive done -> flush([]) end.\nrunner(Parent) -> receive go -> trace_t3a_silent_local_suite:f1(a), f1(b), trace_t3a_silent_local_suite:f1(start), trace_t3a_silent_local_suite:f1(c), f1(d), f1(stop), trace_t3a_silent_local_suite:f1(e), f1(f), Parent ! done end.\nflush(A) -> receive {trace,_,call,Call,Extra} -> flush([{call,Call,Extra}|A]); {trace,_,call,Call} -> flush([{call,Call,none}|A]) after 20 -> lists:reverse(A) end.\nf1(_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_caller_line_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_caller_line",
            "-module(trace_t3a_caller_line). -export([run/0,runner/1,f2/0,f3/0]).\nrun() -> Parent=self(), P=spawn(trace_t3a_caller_line,runner,[Parent]), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_caller_line,f2,0}, [{[],[],[{message,{caller_line}}]}],[global]), P ! go, receive {trace,P,call,{trace_t3a_caller_line,f2,[]},Caller} -> Caller after 1000 -> missing end.\nrunner(Parent) -> receive go -> f3(), Parent ! done end.\nf3() -> trace_t3a_caller_line:f2(), ok.\nf2() -> ok.",
        );
    }

    #[test]
    fn trace_pattern_message_false_keeps_return_trace_matches_otp() {
        trace_pattern_diff(
            "trace_t3b_msg_false",
            "-module(trace_t3b_msg_false). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(1), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3b_msg_false,f,1}, [{'_',[],[{return_trace},{message,false}]}],[local]), P ! go, receive {trace,P,return_from,{trace_t3b_msg_false,f,1},ok} -> receive {trace,P,call,_} -> call_traced after 200 -> ok end after 1000 -> missing end. f(_) -> ok.",
        );
    }

    #[test]
    fn trace_pattern_bif_return_and_apply_match_otp() {
        trace_pattern_diff(
            "trace_t3b_bif_apply",
            "-module(trace_t3b_bif_apply). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> catch erlang:apply(erlang,error,[x]), catch erlang:throw(y), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({erlang,error,1}, [{'_',[],[{exception_trace}]}],[global]), erlang:trace_pattern({erlang,throw,1}, [{'_',[],[{exception_trace}]}],[global]), P ! go, receive done -> ok end, flush(). flush() -> receive {trace,_,Tag,MFA,R} -> [{Tag,MFA,R}|flush()]; {trace,_,Tag,MFA} -> [{Tag,MFA}|flush()] after 300 -> [] end.",
        );
    }

    #[test]
    fn trace_pattern_on_load_state_matches_otp() {
        trace_pattern_diff(
            "trace_t3b_on_load",
            "-module(trace_t3b_on_load). -export([run/0]). run() -> A=erlang:trace_pattern(on_load, [], []), B=erlang:trace_info(on_load, traced), C=erlang:trace_pattern(on_load, true, [local]), D=erlang:trace_info(on_load, traced), E=erlang:trace_pattern(on_load, false, [local]), F=erlang:trace_info(on_load, match_spec), G=catch erlang:trace_pattern({'_',foo,1}, true, []), {A,B,C,D,E,F,element(1,G)}.",
        );
    }

    #[test]
    fn trace_pattern_exception_trace_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_exception",
            "-module(trace_t3a_exception). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> try f() catch error:boom -> ok end, Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_exception,f,0}, [{'_',[],[{exception_trace}]}],[local]), P ! go, receive {trace,P,exception_from,{trace_t3a_exception,f,0},{error,boom}} -> ok after 1000 -> missing end. f() -> erlang:error(boom).",
        );
    }

    #[test]
    fn trace_pattern_exception_trace_includes_successful_return_like_otp() {
        trace_pattern_diff(
            "trace_t3a_exception_return",
            "-module(trace_t3a_exception_return). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_exception_return,f,0}, [{'_',[],[{exception_trace}]}],[local]), P ! go, receive {trace,P,return_from,{trace_t3a_exception_return,f,0},ok} -> receive done -> ok after 1000 -> trace_only end after 1000 -> missing end. f() -> ok.",
        );
    }

    #[test]
    fn trace_pattern_return_to_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_return_to",
            "-module(trace_t3a_return_to). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> worker(Parent) end), erlang:trace(P,true,[call,return_to]), erlang:trace_pattern({trace_t3a_return_to,f,0},true,[local]), P ! go, receive {trace,P,return_to,{trace_t3a_return_to,worker,1}} -> ok after 1000 -> missing end. worker(Parent) -> receive go -> f(), Parent ! done end. f() -> ok.",
        );
    }

    #[test]
    fn return_to_trace_preserves_live_y_registers_like_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping return_to stack differential test");
            return;
        };
        let source = "-module(trace_t3a_return_to_stack). -export([run/0,g/1,h/1]). run() -> [t(Action,FlagMode) || Action <- [none,return_trace,exception_trace], FlagMode <- [call,return_to]]. t(Action,FlagMode) -> Tracer=spawn(fun() -> receive after infinity -> ok end end), OldGL=group_leader(), GL=spawn(fun Loop() -> receive {io_request,From,ReplyAs,_} -> From ! {io_reply,ReplyAs,ok}, Loop(); stop -> ok end end), true=group_leader(GL,self()), Actions=case Action of none -> []; return_trace -> [return_trace]; exception_trace -> [exception_trace] end, Mprog=[{'_',[],Actions}], Flags=case FlagMode of call -> [call]; return_to -> [call,return_to] end, erlang:trace_pattern({trace_t3a_return_to_stack,'_','_'},Mprog,[local]), erlang:trace(self(),true,[{tracer,Tracer}|Flags]), A=g(3), R=try io:format(\"\",[]) of V -> V catch C:E -> {C,E} end, erlang:trace(self(),false,[{tracer,Tracer}|Flags]), erlang:trace_pattern({trace_t3a_return_to_stack,'_','_'},false,[local]), true=group_leader(OldGL,self()), GL ! stop, {A,R}. g(X) -> h(X)+1. h(X) -> X*2.";
        let module = "trace_t3a_return_to_stack";
        let beam = reference.compile_named(module, source, &[]).unwrap();
        reference.load(module, &beam).unwrap();
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let expected = reference.call(module, "run", &[]);
        let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_send_flag_is_recorded_and_cleared() {
        trace_pattern_diff(
            "trace_u_send",
            "-module(trace_u_send). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,[send]), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,[send]), {On,erlang:trace_info(P,flags)}.",
        );
    }

    #[test]
    fn trace_receive_flag_is_recorded() {
        trace_pattern_diff(
            "trace_u_recv",
            "-module(trace_u_recv). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,['receive']), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,['receive']), {On,erlang:trace_info(P,flags)}.",
        );
    }

    #[test]
    fn trace_procs_flags_are_recorded() {
        trace_pattern_diff(
            "trace_u_procs",
            "-module(trace_u_procs). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,[procs,set_on_spawn,set_on_link]), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,[procs,set_on_spawn,set_on_link]), {On,erlang:trace_info(P,flags)}.",
        );
    }

    #[test]
    fn trace_timestamp_flags_are_recorded() {
        trace_pattern_diff(
            "trace_u_ts",
            "-module(trace_u_ts). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,[timestamp,monotonic_timestamp,strict_monotonic_timestamp]), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,[timestamp,monotonic_timestamp,strict_monotonic_timestamp]), {On,erlang:trace_info(P,flags)}.",
        );
    }

    #[test]
    fn trace_receive_message_shape_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace differential test");
            return;
        };
        let beam = reference.compile_named("trace_t1_shape", "-module(trace_t1_shape). -export([run/0]). run() -> Parent=self(), Child=spawn(fun() -> receive ping -> ok end end), erlang:trace(Child,true,['receive']), Child ! ping, receive {trace,Child,'receive',ping} -> {trace,is_pid(Child),'receive',ping} after 1000 -> timeout end.", &[]).unwrap();
        reference.load("trace_t1_shape", &beam).unwrap();
        let expected = reference.call("trace_t1_shape", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm.eval_scheduled("trace_t1_shape", "run", &[], 2).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_send_message_shape_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace send differential test");
            return;
        };
        let source = "-module(trace_t1_send). -export([run/0]). run() -> Parent=self(), Child=spawn(fun() -> receive go -> Parent ! done end end), erlang:trace(Child,true,[send]), Child ! go, receive {trace,Child,send,done,Parent} -> {send,is_pid(Child)} after 1000 -> timeout end.";
        let beam = reference
            .compile_named("trace_t1_send", source, &[])
            .unwrap();
        reference.load("trace_t1_send", &beam).unwrap();
        let expected = reference.call("trace_t1_send", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm.eval_scheduled("trace_t1_send", "run", &[], 2).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_timestamp_event_shape_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace timestamp differential test");
            return;
        };
        let source = "-module(trace_t1_timestamp). -export([run/0]). run() -> Parent=self(), Child=spawn(fun() -> receive ping -> ok end end), erlang:trace(Child,true,['receive',timestamp]), Child ! ping, receive {trace_ts,Child,'receive',ping,Stamp} -> {timestamp,is_tuple(Stamp),tuple_size(Stamp)} after 1000 -> timeout end.";
        let beam = reference
            .compile_named("trace_t1_timestamp", source, &[])
            .unwrap();
        reference.load("trace_t1_timestamp", &beam).unwrap();
        let expected = reference.call("trace_t1_timestamp", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t1_timestamp", "run", &[], 2)
            .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_info_flags_and_tracer_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace_info differential test");
            return;
        };
        let source = "-module(trace_t1_info). -export([run/0]). run() -> P=self(), erlang:trace(P,true,[send,timestamp]), {erlang:trace_info(P,flags),element(1,erlang:trace_info(P,tracer)),is_pid(element(2,erlang:trace_info(P,tracer)))}.";
        let beam = reference
            .compile_named("trace_t1_info", source, &[])
            .unwrap();
        reference.load("trace_t1_info", &beam).unwrap();
        let expected = reference.call("trace_t1_info", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm.eval_scheduled("trace_t1_info", "run", &[], 2).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_sessions_keep_independent_process_flags() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace session differential test");
            return;
        };
        let source = "-module(trace_t4_sessions). -export([run/0]). run() -> Parent=self(), A=trace:session_create(a,Parent,[]), B=trace:session_create(b,Parent,[]), P=spawn(fun() -> receive go -> Parent ! payload, receive stop -> ok end end end), trace:process(A,P,true,[send]), trace:process(B,P,true,['receive']), P ! go, R1=receive {trace,P,send,payload,Parent} -> true after 1000 -> false end, R2=receive {trace,P,'receive',go} -> true after 1000 -> false end, I1=trace:info(A,P,flags), I2=trace:info(B,P,flags), P ! stop, trace:session_destroy(A), trace:session_destroy(B), {R1,R2,I1,I2}.";
        let beam = reference
            .compile_named("trace_t4_sessions", source, &[])
            .unwrap();
        reference.load("trace_t4_sessions", &beam).unwrap();
        let expected = reference.call("trace_t4_sessions", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t4_sessions", "run", &[], 2)
            .unwrap_or_else(|error| panic!("session VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_session_destroy_is_idempotent() {
        let _node = crate::boot::test_node();
        let mut process = Process::new();
        process.runtime = crate::erl_init::erts_runtime();
        let (session, weak_id) = create_session(
            &process,
            "trace_test".to_owned(),
            Tracer::Pid(Pid::new(7005, 1)),
        );
        let session_id = session.key();
        crate::trace_bp::set_trace_pattern(
            &process,
            session_id,
            &[crate::trace_bp::BpFunction {
                module: "trace_test".into(),
                function: "function".into(),
                arity: 0,
                entry: 0,
                exported: true,
            }],
            None,
            None,
            crate::trace_bp::BreakOp::Set,
            crate::trace_bp::TracePatternFlags::default(),
            &Tracer::Default,
        );
        let traced = |process: &Process| {
            crate::trace_bp::function_info(
                process,
                session_id,
                "trace_test",
                "function",
                0,
                crate::trace_bp::WANT_TRACE,
                false,
            )
            .got
        };
        similar_asserts::assert_eq!(traced(&process), crate::trace_bp::GOT_GLOBAL);
        similar_asserts::assert_eq!(session.weak_id, weak_id);
        let session_ref = session_object_for_process(&process, session_id).unwrap();
        let runtime = process.runtime.as_ref().unwrap();
        assert!(begin_destroy_session(runtime, &session_ref));
        let functions = [crate::trace_bp::BpFunction {
            module: "trace_test".into(),
            function: "function".into(),
            arity: 0,
            entry: 0,
            exported: true,
        }];
        let functions = crate::trace_bp::stage_clear_session(&process, session_id, &functions);
        crate::trace_bp::commit_staged(&process);
        crate::trace_bp::consolidate_staged(&process, &functions);
        finish_destroy_session(runtime, &session_ref);
        similar_asserts::assert_eq!(traced(&process), 0);
        assert!(!begin_destroy_session(runtime, &session_ref));
    }

    #[test]
    fn trace_sessions_store_flags_independently() {
        trace_pattern_diff(
            "trace_u_sessions",
            "-module(trace_u_sessions). -export([run/0]). run() -> P=self(), A=trace:session_create(a,P,[]), B=trace:session_create(b,P,[]), 1=trace:process(A,P,true,[send]), 1=trace:process(B,P,true,['receive']), R={trace:info(A,P,flags),trace:info(B,P,flags)}, trace:session_destroy(A), trace:session_destroy(B), R.",
        );
    }

    #[test]
    fn trace_session_info_all_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace session info differential test");
            return;
        };
        let source = "-module(trace_t4_session_info). -export([run/0]). run() -> Before=trace:session_info(all), S=trace:session_create(sample,self(),[]), During=trace:session_info(all), 1=trace:process(S,self(),true,[send]), Tracees=trace:session_info(self()), true=trace:session_destroy(S), After=trace:session_info(all), {Before,During,Tracees,After}.";
        let beam = reference
            .compile_named("trace_t4_session_info", source, &[])
            .unwrap();
        reference.load("trace_t4_session_info", &beam).unwrap();
        let expected = reference.call("trace_t4_session_info", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t4_session_info", "run", &[], 2)
            .unwrap_or_else(|error| panic!("session info VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_session_info_process_and_port_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping per-tracee session info differential test");
            return;
        };
        let source = "-module(trace_t4_tracee_info). -export([run/0]). run() -> S=trace:session_create(sample,self(),[]), 1=trace:process(S,self(),true,[procs]), Port=hd(erlang:ports()), 1=trace:port(S,Port,true,[ports]), Result={trace:session_info(self()),trace:session_info(Port)}, trace:session_destroy(S), Result.";
        let beam = reference
            .compile_named("trace_t4_tracee_info", source, &[])
            .unwrap();
        reference.load("trace_t4_tracee_info", &beam).unwrap();
        let expected = reference.call("trace_t4_tracee_info", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t4_tracee_info", "run", &[], 2)
            .unwrap_or_else(|error| panic!("per-tracee session info VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_session_destroy_while_tracee_is_suspended_matches_otp() {
        trace_pattern_diff(
            "trace_t4_destroy_mid_trace",
            "-module(trace_t4_destroy_mid_trace). -export([run/0]). run() -> Parent=self(), Session=trace:session_create(sample,Parent,[]), Tracee=spawn(fun() -> receive begin_trace -> Parent!ready, receive continue_trace -> Parent!finished end end end), 1=trace:process(Session,Tracee,true,[send]), Tracee!begin_trace, receive ready -> ok end, true=trace:session_destroy(Session), Tracee!continue_trace, receive finished -> ok end, Event=receive {trace,Tracee,send,finished,Parent} -> leaked after 25 -> clean end, {Event,trace:session_info(Tracee)}.",
        );
    }

    #[test]
    fn trace_session_destroy_info_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace session destroy differential test");
            return;
        };
        let source = "-module(trace_t4_destroy_info). -export([run/0,exported/1]). run() -> S=trace:session_create(sample,self(),[]), Exp={trace_t4_destroy_info,exported,1}, Loc={trace_t4_destroy_info,local,1}, CallMS=[{[arg],[],[]}], SendMS=[{[self(),message],[],[]}], RecvMS=[{[node(),self(),message],[],[]}], A=trace:function(S,Exp,CallMS,[global]), B=trace:function(S,Loc,CallMS,[local]), C=trace:function(S,on_load,CallMS,[local]), D=trace:send(S,SendMS,[]), E=trace:recv(S,RecvMS,[]), F=trace:process(S,new_processes,true,[all]), G=trace:port(S,new_ports,true,[all]), H=trace:process(S,self(),true,[procs]), [Port|_]=erlang:ports(), I=trace:port(S,Port,true,[ports]), Info={[A,B,C,D,E,F,G,H,I],[trace:session_info(X) || X <- [Exp,Loc,on_load,send,'receive',new_processes,new_ports,self(),Port]],[trace:info(S,X,traced) || X <- [Exp,Loc,on_load]],[trace:info(S,X,flags) || X <- [new_processes,new_ports,self(),Port]],[norm_ms(trace:info(S,send,match_spec)),norm_ms(trace:info(S,'receive',match_spec))]}, true=trace:session_destroy(S), After=[trace:session_info(X) || X <- [Exp,Loc,on_load,send,'receive',new_processes,new_ports,self(),Port]], {Info,After}. norm_ms({match_spec,[{[Pid,message],[],[]}]}) -> {match_spec,[{[is_pid(Pid),message],[],[]}]}; norm_ms({match_spec,[{[Node,Pid,message],[],[]}]}) -> {match_spec,[{[Node,is_pid(Pid),message],[],[]}]}. exported(_) -> ok. local(_) -> ok.";
        let beam = reference
            .compile_named("trace_t4_destroy_info", source, &[])
            .unwrap();
        reference.load("trace_t4_destroy_info", &beam).unwrap();
        let expected = reference.call("trace_t4_destroy_info", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t4_destroy_info", "run", &[], 2)
            .unwrap_or_else(|error| panic!("trace session destroy VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_session_gc_drop_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping trace session GC differential test");
            return;
        };
        let source = "-module(trace_t4_session_gc). -export([run/0,helper/0]). run() -> erts_debug:set_internal_state(available_internal_state,true), Before=trace:session_info(all), make_session(self()), erase(session), garbage_collect(), wait(5), After=trace:session_info(all), Functions=trace:session_info({trace_t4_session_gc,helper,0}), {Before,After,Functions}. make_session(Parent) -> Session=trace:session_create(sample,Parent,[]), put(session,Session), 1=trace:process(Session,Parent,true,[send]), 1=trace:function(Session,{trace_t4_session_gc,helper,0},true,[global]), ok. wait(0) -> ok; wait(N) -> ok=erts_debug:set_internal_state(wait,thread_progress), wait(N-1). helper() -> ok.";
        let beam = reference
            .compile_named("trace_t4_session_gc", source, &[])
            .unwrap();
        reference.load("trace_t4_session_gc", &beam).unwrap();
        let expected = reference.call("trace_t4_session_gc", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t4_session_gc", "run", &[], 2)
            .unwrap_or_else(|error| panic!("trace session GC VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_session_dropped_with_process_dictionary_entry_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping process dictionary session GC test");
            return;
        };
        // The dictionary is a GC root on the process heap: erasing the only strong handle and
        // collecting destroys the session, and the weak handle then fails with badarg.
        let source = "-module(trace_t8_dict_gc). -export([run/0]). run() -> erts_debug:set_internal_state(available_internal_state,true), [put({k,I},lists:seq(1,I*7)) || I <- lists:seq(1,13)], Weak=make_session(), erase(session), garbage_collect(), wait(5), After=trace:session_info(all), {'EXIT',{Reason,_}}=(catch trace:info(Weak,on_load,traced)), {After,Reason,length(get())}. make_session() -> {_,Weak}=Session=trace:session_create(sample,self(),[]), put(session,Session), 1=trace:process(Weak,self(),true,[procs]), Weak. wait(0) -> ok; wait(N) -> ok=erts_debug:set_internal_state(wait,thread_progress), wait(N-1).";
        let beam = reference
            .compile_named("trace_t8_dict_gc", source, &[])
            .unwrap();
        reference.load("trace_t8_dict_gc", &beam).unwrap();
        let expected = reference.call("trace_t8_dict_gc", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t8_dict_gc", "run", &[], 2)
            .unwrap_or_else(|error| panic!("dictionary session GC VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn weak_trace_session_handles_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping weak trace session differential test");
            return;
        };
        let source = "-module(trace_t4_weak_handle). -export([run/0,helper/0]). run() -> Parent=self(), {_,Weak}=trace:session_create(sample,Parent,[]), 1=trace:process(Weak,Parent,true,[send]), 1=trace:function(Weak,{trace_t4_weak_handle,helper,0},true,[local]), [Weak]=trace:session_info({trace_t4_weak_handle,helper,0}), Flags=trace:info(Weak,Parent,flags), Destroyed=trace:session_destroy(Weak), {Flags,Destroyed,trace:session_info(all)}. helper() -> ok.";
        let beam = reference
            .compile_named("trace_t4_weak_handle", source, &[])
            .unwrap();
        reference.load("trace_t4_weak_handle", &beam).unwrap();
        let expected = reference.call("trace_t4_weak_handle", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t4_weak_handle", "run", &[], 2)
            .unwrap_or_else(|error| panic!("weak session handle VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_session_routes_call_events_and_keeps_legacy_info_isolated() {
        trace_pattern_diff(
            "trace_t4_session_call",
            "-module(trace_t4_session_call). -export([run/0, f/0]). run() -> Parent=self(), S=trace:session_create(sample,undefined,[]), Tracer=spawn(fun() -> 1=trace:process(S,Parent,true,[call]), Count=trace:function(S,{trace_t4_session_call,f,0},true,[global]), Parent!{ready,Count}, receive Event={trace,Parent,call,{trace_t4_session_call,f,[]}} -> Parent!Event after 1000 -> ok end end), {ready,PatternCount}=receive Ready -> Ready after 1000 -> timeout end, SessionFlags=trace:info(S,Parent,flags), LegacyFlags=erlang:trace_info(Parent,flags), Pattern=trace:info(S,{trace_t4_session_call,f,0},traced), trace_t4_session_call:f(), Event=receive {trace,Pid,call,{trace_t4_session_call,f,[]}} when Pid =:= Parent -> {trace,is_pid(Pid),call,{trace_t4_session_call,f,[]}} after 1000 -> missing end, {is_pid(Tracer),PatternCount,SessionFlags,LegacyFlags,Pattern,Event}. f() -> ok.",
        );
    }

    #[test]
    fn call_trace_flags_do_not_cross_trace_sessions() {
        trace_pattern_diff(
            "trace_t4_session_call_isolation",
            "-module(trace_t4_session_call_isolation). -export([run/0,f/0]). run() -> Parent=self(), A=trace:session_create(a,Parent,[]), B=trace:session_create(b,Parent,[]), 1=trace:process(A,Parent,true,[call]), 1=trace:function(B,{trace_t4_session_call_isolation,f,0},true,[global]), trace_t4_session_call_isolation:f(), Event=receive {trace,Parent,call,{trace_t4_session_call_isolation,f,[]}} -> unexpected after 0 -> quiet end, trace:session_destroy(A), trace:session_destroy(B), Event. f() -> ok.",
        );
    }

    #[test]
    fn trace_session_inherits_process_flags_on_spawn() {
        trace_pattern_diff(
            "trace_t4_session_spawn",
            "-module(trace_t4_session_spawn). -export([run/0]). run() -> Parent=self(), S=trace:session_create(sample,undefined,[]), 1=trace:process(S,Parent,true,[send,set_on_spawn]), P=spawn(fun() -> Parent!ready, receive hello -> Parent!ack end end), receive ready -> ok after 1000 -> timeout end, P!hello, receive ack -> ok after 1000 -> timeout end, (fun Collect(0,Acc) -> lists:reverse(Acc); Collect(N,Acc) -> receive {trace,Tracee,send,Message,To} when (Tracee =:= Parent orelse Tracee =:= P) andalso (Message =:= hello orelse Message =:= ack) -> Collect(N-1,[{is_pid(Tracee),Message,is_pid(To)}|Acc]) after 1000 -> timeout end end)(2,[]).",
        );
    }

    #[test]
    fn trace_pattern_with_empty_flags_is_a_global_call_trace() {
        trace_pattern_diff(
            "trace_t5_empty_flags",
            "-module(trace_t5_empty_flags). -export([run/0,f/1]). f(X) -> X. run() -> Me=self(), T=spawn(fun() -> receive {go,From} -> erlang:trace(From,true,[call]), erlang:trace_pattern({trace_t5_empty_flags,f,1},[],[]), From ! armed, receive stop -> ok end end end), T!{go,Me}, receive armed -> ok end, trace_t5_empty_flags:f(1), receive {trace,Me,call,{trace_t5_empty_flags,f,[1]}} -> T!stop, ok after 1000 -> timeout end.",
        );
    }

    #[test]
    fn match_trace_action_updates_tracee_before_next_receive() {
        trace_pattern_diff(
            "trace_t3_match_action_order",
            "-module(trace_t3_match_action_order). -export([run/0,control/3]). run() -> Parent=self(), Tracee=spawn(fun() -> receive stop -> Parent!done end end), 1=erlang:trace(Tracee,true,['receive',{tracer,Parent}]), 1=erlang:trace_pattern({trace_t3_match_action_order,control,3},[{['$1','$2','$3'],[],[{trace,'$1','$2','$3'}]}],[{meta,Parent}]), _Controller=spawn(fun() -> control(Tracee,['receive'],[]), Tracee!stop end), receive done -> ok after 1000 -> timeout end, Result=receive {trace,Tracee,'receive',stop} -> unexpected after 0 -> quiet end, erlang:trace_pattern({trace_t3_match_action_order,control,3},false,[meta]), Result. control(_,_,_) -> ok.",
        );
    }

    #[test]
    fn match_trace_action_does_not_restore_a_dead_tracer() {
        trace_pattern_diff(
            "trace_t3_dead_tracer_action",
            "-module(trace_t3_dead_tracer_action). -export([run/0,f/1]). run() -> Self=self(), TFun=fun F() -> receive M -> Self!M, F() end end, {Tracer,MRef}=spawn_monitor(TFun), MetaTracer=spawn_link(TFun), 1=erlang:trace_pattern({trace_t3_dead_tracer_action,f,1},[{'_',[],[{message,false},{trace,[],[call,{const,{tracer,Tracer}}]}]}],[{meta,MetaTracer}]), f(1), {tracer,Tracer}=erlang:trace_info(self(),tracer), exit(Tracer,stop), receive {'DOWN',MRef,_,_,_} -> ok end, f(2), Result=erlang:trace_info(self(),tracer), erlang:trace_pattern({trace_t3_dead_tracer_action,f,1},false,[meta]), Result. f(_) -> ok.",
        );
    }

    #[test]
    fn send_pattern_message_results_outlive_the_match_program() {
        trace_pattern_diff(
            "trace_t7_send_message",
            "-module(trace_t7_send_message). -export([run/0,sender/0]). sender() -> receive {go,To,M} -> To ! M, sender() end. run() -> R=spawn(fun L() -> receive _ -> L() end end), S=spawn(trace_t7_send_message,sender,[]), 1=erlang:trace(S,true,[send]), erlang:trace_pattern(send,[{['_','_'],[],[{message,\"4711\"}]}],[]), Strings=[begin S ! {go,R,m}, receive {trace,S,send,m,R,X} -> X after 1000 -> timeout end end || _ <- lists:seq(1,8)], erlang:trace_pattern(send,[{['_','_'],[],[{message,{process_dump}}]}],[]), S ! {go,R,m}, Dump=receive {trace,S,send,m,R,D} -> is_binary(D) after 1000 -> timeout end, {Strings,Dump}.",
        );
    }

    #[test]
    fn new_process_tracing_reaches_funs_spawned_with_spawn_1() {
        trace_pattern_diff(
            "trace_t6_new_fun_spawn",
            "-module(trace_t6_new_fun_spawn). -export([run/0]). run() -> Me=self(), T=spawn(fun() -> erlang:trace(new,true,[send]), Me!armed, receive stop -> ok end end), receive armed -> ok end, W=spawn(fun() -> receive go -> Me!done end end), {flags,F}=erlang:trace_info(W,flags), W!go, receive done -> ok end, T!stop, F.",
        );
    }
}

#[cfg(test)]
mod runtime_symbol_tests {
    #[test]
    fn save_calls_symbol_has_erts_signature() {
        let _: extern "C" fn(*mut arinsal_beamasm::ProcessHeader, usize) = super::save_calls;
    }
}
