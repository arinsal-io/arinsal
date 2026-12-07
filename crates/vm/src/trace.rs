//! Process and message tracing for ERTS trace sessions.
//!
//! Port of erts/emulator/beam/erl_trace.c, OTP-29.1.1.

use crate::natives::erl_bif_trace::{
    ERTS_NEW_PORTS_TRACE_CNT, ERTS_NEW_PROCS_TRACE_CNT, ERTS_TRACE_CLEANER,
    ERTS_TRACE_CLEANER_LISTS, erts_trace_session_0, erts_trace_session_list_lock,
};
use crate::{ErtsProcLocks, ErtsSchedulerData, Pid, ProcRef};
use crate::{Process, VmError, process::Message};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, TermBuilder, VecHeap, copy_term, from_owned, global_atoms, to_owned};
use smallvec::SmallVec;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

pub(crate) mod raw;

pub(crate) const SEND: u64 = 1 << 4;
pub(crate) const RECEIVE: u64 = crate::F_TRACE_RECEIVE as u64;
pub(crate) const SET_ON_SPAWN: u64 = 1 << 6;
pub(crate) const SET_ON_FIRST_SPAWN: u64 = 1 << 7;
pub(crate) const SET_ON_LINK: u64 = crate::F_TRACE_SOL as u64;
pub(crate) const PROCS: u64 = 1 << 11;
pub(crate) const RUNNING: u64 = 1 << 13;
pub(crate) const GC: u64 = 1 << 14;
pub(crate) const TIMESTAMP: u64 = 1;
pub(crate) const STRICT_MONOTONIC_TIMESTAMP: u64 = 2;
pub(crate) const MONOTONIC_TIMESTAMP: u64 = 4;
pub(crate) const CALL: u64 = 1 << 10;
pub(crate) const ARITY: u64 = 1 << 15;
pub(crate) const RETURN_TO: u64 = 1 << 16;
/// Temporary mark on a tracer ref whose return_to frame is being unwound.
// Port of erts/emulator/beam/erl_process.h:1771 (F_TRACE_RETURN_TO_MARK), OTP-29.1.1.
pub(crate) const RETURN_TO_MARK: u64 = 1 << 25;

pub(crate) const SILENT: u64 = 1 << 17;
pub(crate) const FIRST_LINK: u64 = crate::F_TRACE_SOL1 as u64;
pub(crate) const GARBAGE_COLLECTION: u64 = 1 << 14;
pub(crate) const RUNNING_PORTS: u64 = 1 << 20;
pub(crate) const RUNNING_PROCS: u64 = 1 << 21;
/// Both scheduling flags use the same event and tracer callbacks.
pub(crate) const SCHED_PROCS: u64 = RUNNING | RUNNING_PROCS;
pub(crate) const PORTS: u64 = 1 << 22;
pub(crate) const SCHEDULER_ID: u64 = 1 << 23;
pub(crate) const EXITING: u64 = 1 << 24;

#[derive(Clone)]
struct Entry {
    flags: u64,
    tracer: Tracer,
}

/// `ErtsTracer`: the tracer of one trace session on a tracee.
#[derive(Clone, Default, PartialEq)]
pub enum Tracer {
    #[default]
    Default,
    Pid(Pid),
    Port(Term),
    /// `erts_tracer_nif_clear` invalidates callback lookup by module when code changes.
    Module {
        module: String,
        state: OwnedTerm,
    },
}

struct TraceEvent<'a> {
    /// The `F_TRACE_*` class of the event, which says who reports it.
    class: u64,
    flags: u64,
    tracee: Term,
    name: &'a str,
    fields: &'a [Term],
    extra: Option<Term>,
}

struct CallEvent<'a> {
    pid: Pid,
    module: arinsal_term::Atom,
    function: arinsal_term::Atom,
    args: &'a [Term],
    flags: u64,
    extra: Option<Term>,
    actions: (bool, bool),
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

/// `make_cp(&info->mfa.module)`: the MFA of the function at `function_pc`.
// Port of erts/emulator/beam/beam_bp.c:1253, OTP-29.1.1.
fn return_trace_mfa_term(function_pc: usize) -> Term {
    arinsal_term::make_cp(arinsal_term::ErtsCodePtr::from_addr(
        function_pc.saturating_sub(core::mem::size_of::<arinsal_term::ErtsCodeMfa>()),
    ))
}

/// The function entry that follows the `ErtsCodeMFA` stored as a CP in a return_trace frame.
pub(crate) fn function_pc_from_mfa_word(word: Term) -> usize {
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

fn weak_id_term(weak_id: i64) -> Term {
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
pub(crate) fn trace_frame_words_at(process: &Process, index: usize) -> Option<usize> {
    let cp_size = arinsal_term::erts_cp_size();
    process
        .stack_get(index + cp_size - 1)
        .and_then(|word| TraceFrameKind::of(word.tagged_word() as usize))
        .map(|kind| cp_size + kind.data_words())
}

/// `ErtsTracerRef` of a process or port in this runtime.
pub(crate) type TracerRef = crate::ErtsTracerRef<Tracer, raw::SessionPointer>;
pub(crate) type TracerRefs = crate::ErtsTracee<Tracer, raw::SessionPointer>;
type TracerRefSnapshot = crate::TracerRefSnapshot<Tracer, raw::SessionRef>;

/// `ERTS_P_ALL_TRACE_FLAGS(p)`: the trace flags summary word of `pid`, read without a lock.
/// The process itself reads it through its own struct, others through the process table.
// Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS), OTP-29.1.1.
fn trace_flags_word(process: &Process, pid: Pid) -> u32 {
    if process.self_pid() == Some(pid) {
        return process.erts_trace_flags();
    }
    crate::erl_process::erts_scheduler_if_started()
        .and_then(|scheduler| scheduler.erts_proc_trace_flags(pid))
        .unwrap_or(0)
}

/// `ERTS_TRACE_FLAGS(c_p)`: the summary word of the running process, read from its own
/// struct without comparing a pid against it.
// Port of erts/emulator/beam/erl_process.h (ERTS_TRACE_FLAGS, `p->common.trace_flags`),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn c_p_trace_flags(process: &Process) -> u32 {
    process.erts_trace_flags()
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
/// process reads it from its own struct (`c_p`).
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED_FL), OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_traced_word(word: u32, class: u64) -> bool {
    word & F_SENSITIVE == 0 && u64::from(word) & class != 0
}

/// `p->common.tracee.first_ref` of `pid`, under its trace lock.
// Port of erts/emulator/beam/erl_trace.c (get_tracer_ref on `&p->common`), OTP-29.1.1.
fn tracee_refs(process: &Process, pid: Pid) -> Vec<TracerRefSnapshot> {
    if trace_flags_word(process, pid) == 0 {
        return Vec::new();
    }
    if process.self_pid() == Some(pid) {
        return process.snapshot_tracee();
    }
    crate::erl_process::erts_scheduler_if_started()
        .and_then(|scheduler| scheduler.erts_proc_tracee(pid))
        .unwrap_or_default()
}

/// The tracer reference of `session` on `pid`.
// Port of erts/emulator/beam/erl_trace.c:3637 (get_tracer_ref), OTP-29.1.1.
fn tracee_ref(process: &Process, session: u64, pid: Pid) -> Option<TracerRefSnapshot> {
    if let Some(probe) = running_probe(process, pid) {
        // `get_tracer_ref(&c_p->common, session)`: a list walk under MAIN, no copy of the list.
        return raw::with_tracee_refs(probe, |refs| {
            refs.iter()
                .find(|tracer_ref| tracer_ref.session.key() == session)
                .and_then(snapshot_tracee_ref)
        });
    }
    tracee_refs(process, pid)
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)
}

/// Whether the tracer behind a reference still exists: the `enabled(trace_status)` answer of the
/// default tracer NIF. Module tracers answer through their own callbacks where they are called.
// Port of erts/emulator/beam/erl_trace.c:3374-3390 (erts_is_tracer_enabled) and
// erts/emulator/nifs/common/erl_tracer_nif.c (enabled), OTP-29.1.1.
fn tracer_exists(tracer: &Tracer) -> bool {
    match tracer {
        Tracer::Default | Tracer::Module { .. } => true,
        Tracer::Pid(pid) => crate::erl_process::erts_scheduler_if_started()
            .is_some_and(|scheduler| scheduler.lookup(*pid)),
        Tracer::Port(id) => crate::port::is_live(*id),
    }
}

/// The references of `pid` whose tracer is enabled. A dead tracer's reference is cleared and
/// deleted on the spot when `pid` is the process we run as, and skipped otherwise.
// Port of erts/emulator/beam/erl_trace.c:3305-3371 (is_tracer_ref_enabled: clear_tracer_ref +
// delete_tracer_ref only for `c_p->common.id == t_p->id`), OTP-29.1.1.
fn enabled_tracee_refs(process: &Process, pid: Pid) -> Vec<TracerRefSnapshot> {
    let refs = tracee_refs(process, pid);
    let (live, dead): (Vec<_>, Vec<_>) = refs.into_iter().partition(|tracer_ref| {
        trace_session_alive(tracer_ref) && tracer_exists(&tracer_ref.tracer)
    });
    if !dead.is_empty() && process.self_pid() == Some(pid) {
        process.change_own_tracee::<_>(F_SENSITIVE, |refs| {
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
fn change_tracee_locked<R>(
    process: crate::ProcPtr,
    pid: Pid,
    change: impl FnOnce(&mut TracerRefs) -> R,
) -> Option<R> {
    crate::erts_proc_sched_data_ref(&process, |esdp| {
        process
            .erts_change_proc_tracee(esdp, pid, F_SENSITIVE, |_, _, refs| change(refs))
            .ok()
    })
    .expect("trace changes run on a scheduler")
}

/// `get_tracer_ref` list of a port (`prt->common.tracee.first_ref`), read under `prt->lock`.
// Port of erts/emulator/beam/erl_trace.c:3637 (get_tracer_ref on `&prt->common`), OTP-29.1.1.
fn port_handle_tracee_refs(handle: &crate::port::Port) -> Vec<TracerRefSnapshot> {
    handle.tracee.with(handle, |refs| {
        refs.iter().filter_map(snapshot_tracee_ref).collect()
    })
}

/// Take a counted session reference while a process or port tracee lock protects the raw link.
fn snapshot_tracee_ref(reference: &TracerRef) -> Option<TracerRefSnapshot> {
    Some(reference.snapshot(reference.session.reference()?))
}

/// Change the tracer references of a port, drop the ones left without flags and publish the
/// summary word; `None` when no port has that id.
// Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
// erts_sum_all_trace_flags on a port common part), OTP-29.1.1.
fn change_port_tracer_refs<R>(
    port: &crate::port::Port,
    change: impl FnOnce(&mut TracerRefs) -> R,
) -> R {
    port.tracee.with(port, |refs| {
        let out = change(refs);
        refs.retain(|tracer_ref| tracer_ref.flags() != 0);
        let all = refs.iter().fold(0u64, |all, r| all | r.flags());
        port.trace_flags.store(
            u32::try_from(all).expect("trace flags are F_TRACE_FLAG bits below 32"),
            Ordering::Release,
        );
        out
    })
}

/// `F_SENSITIVE` (`F_TRACE_FLAG(0)`): kept in the trace flags summary word of the process.
// Port of erts/emulator/beam/erl_process.h (F_SENSITIVE), OTP-29.1.1.
pub(crate) use crate::F_SENSITIVE;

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

/// Bytes of the `save_calls` buffer of `process`, 0 without one.
// Port of erts/emulator/beam/erl_process_dump.c:188-192 (erts_process_memory:
// `sizeof(struct saved_calls) + (scb->len-1) * sizeof(scb->ct[0])`), OTP-29.1.1.
pub(crate) fn saved_calls_bytes(process: &Process) -> usize {
    crate::proc_create::raw::erts_psd_get::<SavedCalls>(
        process.psd(),
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    )
    .map_or(0, |scb| {
        std::mem::size_of::<SavedCalls>() + scb.ct.len() * std::mem::size_of::<Option<SavedCall>>()
    })
}

/// Whether the process's PSD has a `save_calls` buffer (`ERTS_PROC_GET_SAVED_CALLS_BUF`).
#[inline(always)]
pub(crate) fn saves_calls(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
) -> bool {
    crate::proc_create::raw::erts_psd_get::<SavedCalls>(
        psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
    )
    .is_some()
}

/// Replaces the `save_calls` buffer of `process` and returns the old length.
// Port of erts/emulator/beam/bif.c:1907-1950 (process_flag save_calls), OTP-29.1.1.
pub(crate) fn set_save_calls(
    psd: &mut std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    len: usize,
) -> usize {
    let new = (len != 0).then(|| {
        Box::new(SavedCalls {
            len,
            cur: 0,
            n: 0,
            ct: vec![None; len],
        })
    });
    let old = crate::proc_create::raw::erts_psd_set(
        psd,
        crate::proc_create::raw::ERTS_PSD_SAVED_CALLS_BUF,
        new,
    );
    old.as_ref().map_or(0, |scb| scb.len)
}

/// Records a call in the buffer of `process`, unless it is sensitive.
// Port of erts/emulator/beam/erl_trace.c:1409 (save_calls), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn save_call(p: &mut crate::CP<'_>, call: SavedCall) {
    if p.process()
        .self_pid()
        .is_some_and(|pid| is_sensitive(p.process(), pid))
    {
        return;
    }
    let Some(scb) = crate::proc_create::raw::erts_psd_get_mut::<SavedCalls>(
        p.psd_mut(),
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
pub(crate) fn save_export_call(p: &mut crate::CP<'_>, export: usize) {
    save_call(p, SavedCall::Export(export));
}

/// Records an export in the process's circular saved-call buffer.
// Port of erts/emulator/beam/erl_trace.c:1409-1425 (save_calls), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn save_calls(c_p: *mut ProcessHeader, export: usize) {
    let p = &mut crate::CP::bif_p(c_p);
    save_export_call(p, export);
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
        process.psd(),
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

/// `IS_TRACED_FL(prt, class)` on a port's summary word.
// Port of erts/emulator/beam/io.c (IS_TRACED_FL(port, ...)), OTP-29.1.1.
pub(crate) fn is_port_handle_traced_fl(handle: &crate::port::Port, class: u64) -> bool {
    u64::from(handle.trace_flags.load(Ordering::Acquire)) & class != 0
}

/// Whether one port tracer accepts sends before a message to a dead pid is built.
// Port of erts/emulator/beam/io.c:5880-5895 (driver_deliver_term) and
// erl_trace.c:3400 (erts_is_tracer_ref_proc_enabled_send), OTP-29.1.1.
pub(crate) fn is_port_tracer_ref_enabled_send(port: &crate::port::Port) -> bool {
    delete_unalive_port_refs(port);
    port_handle_tracee_refs(port).into_iter().any(|reference| {
        call_enabled_tracer(&reference.tracer, port.id(), SEND, "send")
            == Term::atom(arinsal_term::atoms::TRACE)
    })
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
    ref_count: AtomicUsize,
    destroy_pending: AtomicBool,
    later_op: crate::ErtsThrPrgrLaterOp,
    state: AtomicU32,
    tracer: std::sync::RwLock<Tracer>,
    name_atom: arinsal_term::Atom,
    weak_id: i64,
    new_procs: std::sync::RwLock<NewTracing>,
    new_ports: std::sync::RwLock<NewTracing>,
    pub(crate) on_load: std::sync::RwLock<crate::trace_bp::OnLoadPattern>,
    send_tracing: std::sync::RwLock<[EventPattern; 2]>,
    receive_tracing: std::sync::RwLock<[EventPattern; 2]>,
    pub(crate) system_monitor: crate::erl_trace::system_monitor::SystemMonitor,
    links: raw::SessionLinks,
}

const TRACE_SESSION_ALIVE: u32 = 0;
const TRACE_SESSION_CLEARING: u32 = 1;
const TRACE_SESSION_DEAD: u32 = 2;

impl ErtsTraceSession {
    /// The stable weak id stored in per-process system monitor records.
    pub(crate) fn weak_id(&self) -> i64 {
        self.weak_id
    }

    /// The session tracer used by `system_monitor` to select the API and receiver.
    pub(crate) fn system_tracer(&self) -> Tracer {
        self.tracer.read().unwrap().clone()
    }

    fn create(tracer: Tracer, name_atom: arinsal_term::Atom) -> Box<Self> {
        Box::new(Self {
            ref_count: AtomicUsize::new(1),
            destroy_pending: AtomicBool::new(false),
            later_op: crate::ErtsThrPrgrLaterOp::new(),
            state: AtomicU32::new(TRACE_SESSION_ALIVE),
            tracer: std::sync::RwLock::new(tracer),
            name_atom,
            weak_id: 0,
            new_procs: std::sync::RwLock::new(NewTracing::default()),
            new_ports: std::sync::RwLock::new(NewTracing::default()),
            on_load: std::sync::RwLock::new(crate::trace_bp::OnLoadPattern::default()),
            send_tracing: std::sync::RwLock::new(std::array::from_fn(|_| EventPattern::new(true))),
            receive_tracing: std::sync::RwLock::new(std::array::from_fn(|_| {
                EventPattern::new(true)
            })),
            system_monitor: crate::erl_trace::system_monitor::SystemMonitor::new(),
            links: raw::SessionLinks::new(),
        })
    }

    pub(crate) fn legacy() -> Self {
        Self {
            ref_count: AtomicUsize::new(0),
            destroy_pending: AtomicBool::new(false),
            later_op: crate::ErtsThrPrgrLaterOp::new(),
            state: AtomicU32::new(TRACE_SESSION_ALIVE),
            tracer: std::sync::RwLock::new(Tracer::Default),
            name_atom: global_atoms()
                .intern("legacy")
                .expect("legacy trace session atom"),
            weak_id: -1,
            new_procs: std::sync::RwLock::new(NewTracing::default()),
            new_ports: std::sync::RwLock::new(NewTracing::default()),
            on_load: std::sync::RwLock::new(crate::trace_bp::OnLoadPattern::default()),
            send_tracing: std::sync::RwLock::new(std::array::from_fn(|_| EventPattern::new(true))),
            receive_tracing: std::sync::RwLock::new(std::array::from_fn(|_| {
                EventPattern::new(true)
            })),
            system_monitor: crate::erl_trace::system_monitor::SystemMonitor::new(),
            links: raw::SessionLinks::new(),
        }
    }

    fn is_legacy(&self) -> bool {
        self.weak_id < 0
    }

    pub(crate) fn key(&self) -> u64 {
        Self::key_of_weak_id(self.weak_id)
    }

    /// The key of the session with `weak_id` (the legacy session has -1).
    pub(crate) fn key_of_weak_id(weak_id: i64) -> u64 {
        if weak_id < 0 { 0 } else { weak_id as u64 + 1 }
    }

    /// The weak id a [`key`](Self::key) was made from.
    pub(crate) fn weak_id_of_key(key: u64) -> i64 {
        key as i64 - 1
    }

    fn name(&self) -> String {
        global_atoms()
            .text(self.name_atom)
            .map_or_else(String::new, |name| name.to_string())
    }
}

fn trace_ref_session_key(reference: &TracerRefSnapshot) -> u64 {
    reference.session.key()
}

fn same_trace_session(reference: &TracerRef, session: &ErtsTraceSession) -> bool {
    reference.session.same(session)
}

fn trace_session_alive(reference: &TracerRefSnapshot) -> bool {
    reference.session.is_alive()
}

fn trace_ref_session(session: &ErtsTraceSession) -> raw::SessionPointer {
    raw::SessionPointer::from_ref(session)
}

/// `for (s = &erts_trace_session_0; s; s = s->next)` under `erts_trace_session_list_lock` held
/// for read.
// Port of erts/emulator/beam/erl_process.c:12669-12682 (erl_create_process) and
// erl_bif_trace.c:217-235 (term_to_session), OTP-29.1.1.
pub(crate) fn walk_sessions(f: impl for<'a> FnMut(&'a ErtsTraceSession) -> bool) {
    erts_trace_session_list_lock().walk(erts_trace_session_0(), f);
}

/// A retained trace session identified by its session key.
pub(crate) fn session_object(session: u64) -> Option<raw::SessionRef> {
    if session == 0 {
        return Some(raw::reference(erts_trace_session_0()));
    }
    find_session(|entry| entry.key() == session)
}

/// Add a cleared session to `erts_trace_cleaner_wait_list` and wake the system cleaner.
// Port of erts/emulator/beam/erl_bif_trace.c:553-599 (smp_bp_finisher and
// send_trace_cleaner_notification), OTP-29.1.1.
pub(crate) fn finish_destroy_session(session: &raw::SessionRef) {
    ERTS_TRACE_CLEANER_LISTS.push_wait(session);
    let cleaner = ERTS_TRACE_CLEANER.get().expect("trace cleaner is running");
    let notify = global_atoms().intern("notify").expect("trace cleaner atom");
    let mut message = crate::erts_alloc_message_term(Term::atom(notify));
    message.set_from(Term::atom(arinsal_term::atoms::SYSTEM));
    let _ = crate::erl_process::erts_scheduler().erts_queue_message(cleaner, 0, message);
}

/// Release the previous cleaner round, then take the sessions that finished breakpoint clearing.
// Port of erts/emulator/beam/erl_bif_trace.c:605-646 (erts_trace_cleaner_check_0), OTP-29.1.1.
pub(crate) fn trace_cleaner_check() -> bool {
    ERTS_TRACE_CLEANER_LISTS
        .advance_round(|session| session.state.store(TRACE_SESSION_DEAD, Ordering::Release))
}

/// Remove refs of the sessions in the active cleaner round from its current process and ack it.
// Port of erts/emulator/beam/erl_bif_trace.c:680-729 (handle_trace_clean_rpc), OTP-29.1.1.
pub(crate) fn handle_trace_clean_rpc(
    c_p: *mut Process,
    _arg: Option<crate::process::RpcArg>,
    reds: Option<&mut i32>,
    _heap: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p.cast());
    ERTS_TRACE_CLEANER_LISTS.walk_do(|current| {
        p.process().change_own_tracee(F_SENSITIVE, |refs| {
            refs.retain(|reference| !same_trace_session(reference, current));
        });
    });
    let cleaner = ERTS_TRACE_CLEANER.get().expect("trace cleaner is running");
    let pid = Term::from(p.pid());
    crate::proc_create::raw::with_proc_sched_data(c_p, |esdp| {
        let message = crate::erts_alloc_message_term(pid);
        let _ = crate::erts_queue_proc_message(esdp, p.process(), cleaner, 0, message);
    });
    *reds.expect("trace-clean RPC counts reductions") = 0;
    Term::NIL
}

/// Delete clearing-session refs from one port, under its `prt->lock`.
// Port of erts/emulator/beam/erl_trace.c:3746-3765 (delete_unalive_trace_refs), OTP-29.1.1.
pub(crate) fn delete_unalive_port_refs(port: &crate::port::Port) {
    change_port_tracer_refs(port, |refs| {
        refs.retain(|reference| reference.session.is_alive());
    });
}

/// The first session in the global list that satisfies `test`.
fn find_session(test: impl Fn(&ErtsTraceSession) -> bool) -> Option<raw::SessionRef> {
    erts_trace_session_list_lock().find(erts_trace_session_0(), test)
}

/// Run `f` on the session of `scope`; the legacy session (id 0) is created when missing.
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
    session: raw::SessionRef,
}

#[derive(Clone)]
struct EventPattern {
    enabled: bool,
    match_spec: Option<Arc<(OwnedTerm, crate::db::match_spec::MatchProgram)>>,
}

impl EventPattern {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            match_spec: None,
        }
    }
}

pub(crate) fn configure_session(
    process: crate::ProcPtr,
    session: u64,
    pid: Pid,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) -> u64 {
    let Some(session_ref) = session_object(session) else {
        return 0;
    };
    // Port of erts/emulator/beam/erl_trace.c:3680-3830 (erts_change_proc_trace_session_flags),
    // OTP-29.1.1.
    let (before, _) = change_tracee_locked(process, pid, |refs| {
        apply_session_change(refs, session_ref.get(), how_on, flags, &tracer)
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
    process: crate::ProcPtr,
    session: &raw::SessionRef,
    pid: Pid,
    how_on: bool,
    flags: u64,
    tracer: &Tracer,
) -> Option<bool> {
    crate::erts_proc_sched_data_ref(&process, |esdp| {
        process
            .erts_change_proc_tracee(esdp, pid, F_SENSITIVE, |tracee, locks, refs| {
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
            .ok()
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
    tracer: &Tracer,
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
        && tracee.proc_state().load(Ordering::Relaxed) & crate::psflg::MSG_SIG_IN_Q != 0
    {
        crate::erts_proc_notify_new_message(tracee, locks);
    }
    true
}

/// `get_tracer_ref` / `new_tracer_ref` and the flag change of one session: returns the flags
/// before and whether the session still traces. A new reference goes first.
// Port of erts/emulator/beam/erl_trace.c:3680-3830, OTP-29.1.1.
fn apply_session_change(
    refs: &mut TracerRefs,
    session: &ErtsTraceSession,
    how_on: bool,
    flags: u64,
    tracer: &Tracer,
) -> (u64, bool) {
    if let Some(reference) = refs.find_mut(|reference| same_trace_session(reference, session)) {
        let before = reference.flags();
        if how_on {
            reference.set_flags(before | flags);
            reference.tracer = tracer.clone();
        } else {
            reference.set_flags(before & !flags);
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
    tracer: &Tracer,
) -> Option<bool> {
    port.is_alive().then(|| {
        change_port_tracer_refs(port, |refs| {
            start_tracee(session, port.id(), refs, how_on, flags, tracer, None)
        })
    })
}

/// `erts_change_new_ports_tracing`.
// Port of erts/emulator/beam/erl_trace.c:584-607, OTP-29.1.1.
pub(crate) fn configure_new_ports(
    session: &raw::SessionRef,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) {
    change_new_p_tracing(
        &ERTS_NEW_PORTS_TRACE_CNT,
        &mut session.get().new_ports.write().unwrap(),
        how_on,
        flags,
        tracer,
    );
}

/// Apply the session defaults to a newly registered port.
// Port of erts/emulator/beam/erl_trace.c:615-639 (new port trace flags), OTP-29.1.1.
/// The caller holds the new port's lock (`create_port` returns it locked).
pub(crate) fn port_opened(port: &crate::port::Port) {
    // io.c:422: `if (erts_refc_read(&erts_new_ports_trace_cnt, 0))`.
    if ERTS_NEW_PORTS_TRACE_CNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    change_port_tracer_refs(port, |refs| {
        walk_sessions(|session| {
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
pub(crate) fn port_closed(handle: &crate::port::Port) {
    handle.tracee.with(handle, |refs| {
        if !refs.is_empty() {
            refs.clear();
            handle.trace_flags.store(0, Ordering::Release);
        }
    });
}

/// The tracer entry of `port` in `session`, dropped first when its tracer is gone.
// Port of erts/emulator/beam/erl_trace.c:3322-3376 (is_tracer_ref_enabled: an enabled-check
// that finds the tracer dead deletes the tracer ref of a port), OTP-29.1.1.
// erl_bif_trace.c:1688 (trace_info_tracee): `erts_id2port_sflgs(.., INVALID_LOOKUP)`.
fn live_port_entry(session: u64, port: Term) -> Option<Entry> {
    crate::port::erts_port()
        .id2port_sflgs(port, crate::drv::SFLGS_INVALID_LOOKUP, |handle| {
            let found = port_handle_tracee_refs(handle)
                .into_iter()
                .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)?;
            if trace_session_alive(&found) && tracer_exists(&found.tracer) {
                return Some(Entry {
                    flags: found.flags,
                    tracer: found.tracer,
                });
            }
            change_port_tracer_refs(handle, |refs| {
                refs.retain(|tracer_ref| tracer_ref.session.key() != session);
            });
            None
        })
        .flatten()
}

pub(crate) fn port_flags(session: u64, port: Term) -> u64 {
    live_port_entry(session, port).map_or(0, |entry| entry.flags)
}

/// Whether `port` has a live trace session for `class`.
// Port of erts/emulator/beam/io.c:674 (`ERTS_IS_P_TRACED_FL(port, F_TRACE_PORTS)`), OTP-29.1.1.
pub(crate) fn port_trace_enabled(port: Term, class: u64) -> bool {
    crate::port::erts_port()
        .lookup_raw(port, |handle| {
            u64::from(handle.trace_flags.load(Ordering::Acquire)) & class != 0
        })
        .unwrap_or(false)
}

pub(crate) fn port_tracer(session: u64, port: Term) -> Option<Tracer> {
    live_port_entry(session, port).map(|entry| entry.tracer)
}

/// Emit a port event to its configured trace-session destinations.
// Port of erts/emulator/beam/erl_trace.c:1998-2053 (trace_port_open and trace_port), OTP-29.1.1.
pub(crate) fn emit_port_event(port: Term, class: u64, name: &str, fields: &[Term]) {
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return;
    };
    crate::port::erts_port().lookup_raw(port, |handle| {
        emit_port_event_scoped(handle, scheduler, class, name, fields);
    });
}

/// `trace_port(prt, ...)`: the tracee is the port itself, which may already be out of the port
/// table while it terminates.
pub(crate) fn emit_port_event_scoped(
    port_handle: &crate::port::Port,
    scheduler: &crate::Scheduler,
    class: u64,
    name: &str,
    fields: &[Term],
) {
    if !is_port_handle_traced_fl(port_handle, class) {
        return;
    }
    let port = port_handle.id();
    delete_unalive_port_refs(port_handle);
    let entries = port_handle_tracee_refs(port_handle)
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
                || session_object(*session)
                    .and_then(|session| event_pattern_for_session(session.get(), "send"))
                    .is_none_or(|pattern| pattern.enabled)
        })
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return;
    }
    for entry in entries {
        let mut heap = VecHeap::new();
        let port = copy_term(port, &mut heap);
        let mut values = fields
            .iter()
            .map(|field| copy_term(*field, &mut heap))
            .collect::<Vec<_>>();
        values.splice(0..0, [port, crate::atom_cache::put(name)]);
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

pub(crate) fn new_port_flags(session: u64) -> u64 {
    get_new_p_tracing(session, |s| &s.new_ports).0
}

pub(crate) fn new_port_tracer(session: u64) -> Option<Tracer> {
    get_new_p_tracing(session, |s| &s.new_ports).1
}

/// Sessions that trace new processes, newest first.
// Port of erts/emulator/beam/erl_bif_trace.c:2441-2465 (trace_info_new), OTP-29.1.1.
pub(crate) fn new_process_session_refs() -> Vec<(String, i64)> {
    new_session_refs(|s| &s.new_procs)
}

/// Sessions that trace new ports, newest first.
pub(crate) fn new_port_session_refs() -> Vec<(String, i64)> {
    new_session_refs(|s| &s.new_ports)
}

fn new_session_refs(
    which: impl Fn(&ErtsTraceSession) -> &std::sync::RwLock<NewTracing>,
) -> Vec<(String, i64)> {
    let mut refs = Vec::new();
    walk_sessions(|session| {
        if session.key() != 0 && which(session).read().unwrap().flags != 0 {
            refs.push((session.name(), session.weak_id));
        }
        true
    });
    refs.sort_unstable_by_key(|(_, weak_id)| std::cmp::Reverse(*weak_id));
    refs
}

pub(crate) fn port_session_refs(port: Term) -> Vec<(String, i64)> {
    let port_refs = crate::port::erts_port()
        .id2port_sflgs(
            port,
            crate::drv::SFLGS_INVALID_LOOKUP,
            port_handle_tracee_refs,
        )
        .unwrap_or_default();
    let mut refs = port_refs
        .iter()
        .filter(|tracer_ref| tracer_ref.flags != 0 && trace_session_alive(tracer_ref))
        .filter(|tracer_ref| tracer_ref.session.weak_id() >= 0)
        .map(|tracer_ref| (tracer_ref.session.name(), tracer_ref.session.weak_id()))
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
fn traced_by_other(id: Term, current: &Tracer, tracer: &Tracer) -> bool {
    let same = match (current, tracer) {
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
    match current {
        Tracer::Default => false,
        Tracer::Pid(tracer) => crate::erl_process::erts_scheduler_if_started()
            .is_some_and(|scheduler| scheduler.lookup(*tracer)),
        Tracer::Port(id) => crate::port::is_live(*id),
        Tracer::Module { module, state } => module_tracer_alive(module, state, Some(id)),
    }
}

/// Whether a module tracer still answers `enabled(trace_status, ...)` with `trace` or `discard`.
// Port of erts/emulator/beam/erl_trace.c:3374-3390 (erts_is_tracer_enabled), OTP-29.1.1: a
// tracer whose module was deleted, purged or reloaded without the NIFs is no longer a tracer.
fn module_tracer_alive(module: &str, state: &OwnedTerm, tracee: Option<Term>) -> bool {
    let Some(tracee) = tracee else {
        return false;
    };
    let mut scratch = VecHeap::new();
    let Ok(state) = from_owned(state, &mut scratch) else {
        return false;
    };
    let result = crate::natives::nif::invoke_tracer(
        None,
        None,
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
    process: crate::ProcPtr,
    session: u64,
    pid: Pid,
    flags: u64,
    tracer: Tracer,
) {
    let Some(session_ref) = session_object(session) else {
        return;
    };
    let _ = change_tracee_locked(process, pid, |refs| {
        refs.retain(|r| r.session.key() != session);
        if flags != 0 {
            refs.insert(trace_ref_session(session_ref.get()), flags, tracer.clone());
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

/// Store the state of an ERTS send or receive trace event pattern.
// Port of erts/emulator/beam/erl_bif_trace.c:2800-2828 (stage_trace_event_pattern), OTP-29.1.1.
pub(crate) fn stage_event_pattern(
    session: &raw::SessionRef,
    event: &str,
    enabled: bool,
    match_spec: Option<(OwnedTerm, crate::db::match_spec::MatchProgram)>,
) {
    let staging = crate::trace_bp::erts_staging_bp_ix();
    let pattern = EventPattern {
        enabled,
        match_spec: match_spec.map(Arc::new),
    };
    match event {
        "send" => session.get().send_tracing.write().unwrap()[staging] = pattern,
        "receive" => session.get().receive_tracing.write().unwrap()[staging] = pattern,
        _ => unreachable!(),
    }
}

/// Clear the staged send and receive patterns when a session enters CLEARING.
// Port of erts/emulator/beam/erl_bif_trace.c:2780 (clear_event_trace), OTP-29.1.1.
pub(crate) fn stage_clear_event_patterns(session: &raw::SessionRef) {
    let staging = crate::trace_bp::erts_staging_bp_ix();
    session.get().send_tracing.write().unwrap()[staging] = EventPattern::new(false);
    session.get().receive_tracing.write().unwrap()[staging] = EventPattern::new(false);
}

/// Copy the active event trace patterns into their staging slots after publication.
// Port of erts/emulator/beam/erl_bif_trace.c:2830 (consolidate_event_tracing), OTP-29.1.1.
pub(crate) fn consolidate_event_tracing(session: &raw::SessionRef) {
    let active = crate::trace_bp::erts_active_bp_ix();
    for event in [&session.get().send_tracing, &session.get().receive_tracing] {
        let mut event = event.write().unwrap();
        event[active ^ 1] = event[active].clone();
    }
}

fn event_pattern(session: u64, event: &str) -> Option<EventPattern> {
    let session = session_object(session)?;
    event_pattern_for_session(session.get(), event)
}

fn event_pattern_for_session(session: &ErtsTraceSession, event: &str) -> Option<EventPattern> {
    let active = crate::trace_bp::erts_active_bp_ix();
    match event {
        "send" => Some(session.send_tracing.read().unwrap()[active].clone()),
        "receive" => Some(session.receive_tracing.read().unwrap()[active].clone()),
        _ => None,
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:2474-2505, OTP-29.1.1.
pub(crate) fn event_match_spec(session: u64, event: &str) -> (bool, Option<OwnedTerm>) {
    event_pattern(session, event)
        .map(|pattern| {
            (
                pattern.enabled,
                pattern.match_spec.map(|spec| spec.0.clone()),
            )
        })
        .unwrap_or((true, None))
}

/// Trace flags of `pid` in `session` that generate events: none for a sensitive process.
// Port of erts/emulator/beam/erl_trace.c:3798 (erts_sum_all_trace_flags), OTP-29.1.1.
pub(crate) fn active_session_flags(process: &Process, session: u64, pid: Pid) -> u64 {
    if is_sensitive(process, pid) {
        return 0;
    }
    session_flags(process, session, pid)
}

fn session_flags(process: &Process, session: u64, pid: Pid) -> u64 {
    if let Some(probe) = running_probe(process, pid) {
        // `ref ? ref->flags : 0` of `get_tracer_ref(&c_p->common, session)` under MAIN.
        return raw::with_tracee_refs(probe, |refs| {
            refs.iter()
                .find(|tracer_ref| tracer_ref.session.key() == session)
                .map_or(0, |tracer_ref| tracer_ref.flags())
        });
    }
    tracee_ref(process, session, pid).map_or(0, |tracer_ref| tracer_ref.flags)
}

/// The probe of `process` when `pid` is the process we run as: `c_p` holds MAIN, so its refs are
/// read without TRACE and without a copy.
// Port of erts/emulator/beam/erl_trace.c:3637 (get_tracer_ref on `&c_p->common`), OTP-29.1.1.
fn running_probe(process: &Process, pid: Pid) -> Option<&Process> {
    (process.self_pid() == Some(pid)).then_some(process)
}

/// The tracer and flags reported by a trace-info RPC running in the tracee.
// Port of erts/emulator/beam/erl_bif_trace.c:1585-1650 (trace_info_tracee), OTP-29.1.1.
pub(crate) fn trace_info_tracee(process: &Process, session: u64) -> (u64, Tracer) {
    let pid = process.self_pid().expect("trace-info receiver has a pid");
    enabled_tracee_refs(process, pid)
        .into_iter()
        .find(|tracer_ref| trace_ref_session_key(tracer_ref) == session)
        .map_or((0, Tracer::Default), |reference| {
            (reference.flags, reference.tracer)
        })
}

fn trace_action_target(current: Pid, value: Term) -> Option<Pid> {
    if let Some(pid) = Pid::from_term(value) {
        return Some(pid);
    }
    let owned = to_owned(value).ok()?;
    let OwnedTerm::Atom(name) = &owned else {
        return None;
    };
    crate::register::whereis_proc_str(name).or_else(|| (name == "self").then_some(current))
}

fn trace_action_flags(value: Term) -> Option<(u64, Option<Tracer>)> {
    let mut flags = 0;
    let mut tracer = None;
    let owned = to_owned(value).ok()?;
    let values = match &owned {
        OwnedTerm::Atom(name) => {
            if name == "all" {
                return crate::natives::erl_bif_trace::trace_flag_bit("all")
                    .map(|bits| (bits, None));
            }
            std::slice::from_ref(&owned)
        }
        OwnedTerm::Nil => &[],
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems.as_slice(),
        _ => return None,
    };
    for flag in values {
        if let OwnedTerm::Atom(name) = flag {
            flags |= crate::natives::erl_bif_trace::trace_flag_bit(name)?;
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
fn match_trace_tracer_alive(tracee: Pid, tracer: &Tracer) -> bool {
    match tracer {
        Tracer::Default => true,
        Tracer::Pid(pid) => crate::erl_process::erts_scheduler_if_started()
            .is_some_and(|scheduler| scheduler.lookup(*pid)),
        Tracer::Port(port) => crate::port::is_live(*port),
        Tracer::Module { module, state } => module_tracer_alive(module, state, tracee.to_term()),
    }
}

/// `get_proc_tracer`: the session's own tracer, else the tracer of the session's ref in `refs`.
// Port of erts/emulator/beam/erl_db_util.c:223-230 (get_proc_tracer), OTP-29.1.1.
fn get_proc_tracer(session: &ErtsTraceSession, refs: &TracerRefs) -> Tracer {
    let tracer = session.tracer.read().unwrap().clone();
    if !matches!(tracer, Tracer::Default) {
        return tracer;
    }
    refs.iter()
        .find(|reference| reference.session.same(session))
        .map_or(Tracer::Default, |reference| reference.tracer.clone())
}

/// Set the flags and tracer of the tracee's ref in `session`, creating it when enabling. A ref
/// left without flags is deleted by the locked change that publishes the summary word.
// Port of erts/emulator/beam/erl_db_util.c:182-221 (set_tracee_flags), OTP-29.1.1.
fn set_tracee_flags(
    refs: &mut TracerRefs,
    tracer: Tracer,
    session: &ErtsTraceSession,
    d_flags: u64,
    e_flags: u64,
) -> bool {
    let nil = matches!(tracer, Tracer::Default);
    if refs
        .find_mut(|reference| reference.session.same(session))
        .is_none()
    {
        if nil || e_flags == 0 {
            return false;
        }
        refs.insert(trace_ref_session(session), 0, Tracer::Default);
    }
    let reference = refs
        .find_mut(|reference| reference.session.same(session))
        .expect("tracer ref of the session");
    let flags = if nil {
        reference.flags() & !TRACEE_FLAGS
    } else {
        (reference.flags() & !d_flags) | e_flags
    };
    // `ret`: true when the tracer or the flags changed.
    let changed = reference.tracer != tracer || reference.flags() != flags;
    reference.tracer = tracer;
    reference.set_flags(flags);
    changed
}

/// `TRACEE_FLAGS`: every process trace flag (`erts_trace_flag2bit(am_all)`).
// Port of erts/emulator/beam/erl_process.h:1786 (TRACEE_FLAGS), OTP-29.1.1.
const TRACEE_FLAGS: u64 = SEND
    | RECEIVE
    | SET_ON_SPAWN
    | SET_ON_FIRST_SPAWN
    | SET_ON_LINK
    | FIRST_LINK
    | PROCS
    | CALL
    | RUNNING
    | GC
    | TIMESTAMP
    | STRICT_MONOTONIC_TIMESTAMP
    | MONOTONIC_TIMESTAMP
    | ARITY
    | RETURN_TO
    | SILENT
    | RUNNING_PROCS
    | PORTS
    | RUNNING_PORTS
    | SCHEDULER_ID
    | EXITING;

/// `erts_trace_flag2bit`: the bit of one flag atom.
// Port of erts/emulator/beam/erl_bif_trace.c:746 (erts_trace_flag2bit), OTP-29.1.1.
fn trace_flag2bit(flag: Term) -> Option<u64> {
    let name = global_atoms().text(flag.as_atom()?)?;
    crate::natives::erl_bif_trace::trace_flag_bit(name)
}

/// `matchEnableTrace`, `matchEnableTrace2`, `matchDisableTrace` and `matchDisableTrace2` of
/// `db_prog_match`: change one trace flag of `c_p`, or of `target` (a pid or registered name),
/// in the program's session while the program runs, so the tracee's next event sees it. The
/// target is locked with ALL (MAIN may be handed off for lock order, as in `get_proc`).
/// `false` is `FAIL_TERM`.
// Port of erts/emulator/beam/erl_db_util.c:2825-2880 (matchEnableTrace, matchEnableTrace2,
// matchDisableTrace, matchDisableTrace2), :182-221 (set_tracee_flags) and :223-249
// (update_tracee_flags), OTP-29.1.1.
pub(crate) fn match_enable_disable_trace(
    c_p: crate::ProcPtr,
    session: u64,
    flag: Term,
    target: Option<Term>,
    enable: bool,
) -> bool {
    let current = c_p.self_pid().expect("a traced process has a pid");
    let Some(session) = session_object(session) else {
        return false;
    };
    let session = session.get();
    let Some(n) = trace_flag2bit(flag) else {
        return false;
    };
    let target = match target {
        Some(target) => match trace_action_target(current, target) {
            Some(target) => target,
            None => return false,
        },
        None => current,
    };
    let (d_flags, e_flags) = if enable { (0, n) } else { (n, 0) };
    change_tracee_locked(c_p, target, |refs| {
        // `get_proc_tracer(c_p, ...)` for the target of the 2-argument forms.
        let tracer = if target == current {
            get_proc_tracer(session, refs)
        } else {
            raw::with_tracee_refs(c_p.process(), |own| get_proc_tracer(session, own))
        };
        set_tracee_flags(refs, tracer, session, d_flags, e_flags);
    })
    .is_some()
}

/// `matchTrace2` and `matchTrace3` of `db_prog_match`: `Some(changed)` is `am_true`/`am_false`
/// of `set_match_trace`, `None` is `FAIL_TERM`.
// Port of erts/emulator/beam/erl_db_util.c:3023-3095 (matchTrace2, matchTrace3) and :251-264
// (set_match_trace), OTP-29.1.1.
pub(crate) fn match_trace(
    c_p: crate::ProcPtr,
    session: u64,
    (disable, enable): (Term, Term),
    target: Option<Term>,
) -> Option<bool> {
    let current = c_p.self_pid().expect("a traced process has a pid");
    let session_ref = session_object(session)?;
    let session = session_ref.get();
    let probe = c_p.process();
    // The default tracer is sampled before the target is locked.
    let mut tracer = raw::with_tracee_refs(probe, |refs| get_proc_tracer(session, refs));
    let (d_flags, d_tracer) = trace_action_flags(disable)?;
    let (e_flags, e_tracer) = trace_action_flags(enable)?;
    if let Some(explicit) = e_tracer.or(d_tracer) {
        tracer = explicit;
    }
    let target = match target {
        Some(target) => trace_action_target(current, target)?,
        None => current,
    };
    if !matches!(tracer, Tracer::Default)
        && session.state.load(Ordering::Acquire) == TRACE_SESSION_ALIVE
        && !match_trace_tracer_alive(target, &tracer)
    {
        return None;
    }
    change_tracee_locked(c_p, target, |refs| {
        set_tracee_flags(refs, tracer, session, d_flags, e_flags)
    })
}

/// `matchSilent` of `db_prog_match`: `{silent, true | false}` sets or clears the silent flag of
/// `c_p`'s ref in the program's session; any other value changes nothing.
// Port of erts/emulator/beam/erl_db_util.c:3004-3021 (matchSilent), OTP-29.1.1.
pub(crate) fn match_silent(c_p: &Process, session: u64, value: Term) {
    if value == Term::atom(arinsal_term::atoms::TRUE) {
        set_session_silent(c_p, session, true);
    } else if value == Term::atom(arinsal_term::atoms::FALSE) {
        set_session_silent(c_p, session, false);
    }
}

/// The function and line of the return address on top of `c_p`'s stack (`c_p->stop[0]`), as
/// `{caller}` and `{caller_line}` report it; `None` is `undefined`.
pub(crate) struct MatchCaller {
    pub(crate) module: Term,
    pub(crate) function: Term,
    pub(crate) arity: Term,
    /// The file and line of the call, `None` when the location is invalid.
    pub(crate) location: Option<(Term, Term)>,
}

/// `matchCaller` and `matchCallerLine` of `db_prog_match`: look up the return address at
/// `c_p->stop[0]`.
// Port of erts/emulator/beam/erl_db_util.c:2879-2943 (matchCaller, matchCallerLine), OTP-29.1.1.
pub(crate) fn match_caller(c_p: &Process) -> Option<MatchCaller> {
    // `is_not_CP(t)`: a word that is no code address names no function.
    let cp_offset = arinsal_term::erts_cp_size() - 1;
    let word = c_p.stack_get(cp_offset)?.tagged_word() as usize;
    let mut native = std::mem::MaybeUninit::uninit();
    let native =
        crate::beam_ranges::erts_lookup_function_info(&mut native, word.saturating_sub(1), true);
    if !native.present() {
        return None;
    }
    let mfa = native.mfa();
    let location = (native.loc() != crate::beam_ranges::LINE_INVALID_LOCATION).then(|| {
        (
            native.file(),
            Term::make_small(i64::from(crate::beam_ranges::loc_line(native.loc()))),
        )
    });
    Some(MatchCaller {
        module: crate::native_hooks::from_raw(mfa.module),
        function: crate::native_hooks::from_raw(mfa.function),
        arity: Term::make_small(mfa.arity as i64),
        location,
    })
}

// Port of erts/emulator/beam/erl_db_util.c:3007-3018 (matchSilent), OTP-29.1.1.
fn set_session_silent(process: &Process, session: u64, silent: bool) {
    process.change_own_tracee::<_>(F_SENSITIVE, |refs| {
        if let Some(reference) = refs.find_mut(|reference| reference.session.key() == session) {
            let flags = reference.flags();
            reference.set_flags(if silent {
                flags | SILENT
            } else {
                flags & !SILENT
            });
        }
    });
}

// Port of erts/emulator/beam/erl_trace.c:559-582, OTP-29.1.1.
pub(crate) fn configure_new_processes(
    session: &raw::SessionRef,
    how_on: bool,
    flags: u64,
    tracer: Tracer,
) {
    change_new_p_tracing(
        &ERTS_NEW_PROCS_TRACE_CNT,
        &mut session.get().new_procs.write().unwrap(),
        how_on,
        flags,
        tracer,
    );
}

/// The new-process (or new-port) trace flags and tracer of `session`; a tracer that no longer
/// exists is dropped from the session.
// Port of erts/emulator/beam/erl_trace.c:495-545 (get_new_p_tracing), OTP-29.1.1.
fn get_new_p_tracing(
    session: u64,
    which: impl Fn(&ErtsTraceSession) -> &std::sync::RwLock<NewTracing>,
) -> (u64, Option<Tracer>) {
    let Some(session) = session_object(session) else {
        return (0, None);
    };
    get_new_p_tracing_from_session(session.get(), which(session.get()))
}

fn get_new_p_tracing_from_session(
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
    if tracer.as_ref().is_some_and(|tracer| !tracer_exists(tracer)) {
        *new_tracing.write().unwrap() = NewTracing::default();
        return (0, None);
    }
    (flags, tracer)
}

pub(crate) fn new_process_flags(session: u64) -> u64 {
    get_new_p_tracing(session, |s| &s.new_procs).0
}

pub(crate) fn new_process_tracer(session: u64) -> Option<Tracer> {
    get_new_p_tracing(session, |s| &s.new_procs).1
}

/// `delete_unalive_trace_refs` of the exiting process: references of destroyed sessions go
/// before the exit continues, so no event is delivered to them from the exit path.
// Port of erts/emulator/beam/erl_trace.c:3746 (delete_unalive_trace_refs), called from
// erl_process.c:14433 (erts_continue_exit_process), OTP-29.1.1.
pub(crate) fn delete_unalive_refs(refs: &mut TracerRefs) {
    refs.retain(|tracer_ref| tracer_ref.session.is_alive());
}

/// `delete_all_trace_refs` of the exiting process.
// Port of erts/emulator/beam/erl_trace.c:3774 (delete_all_trace_refs), OTP-29.1.1.
pub(crate) fn clear(c_p: &crate::Process) {
    c_p.change_own_tracee(F_SENSITIVE, TracerRefs::clear);
}

/// Outcome of running a trace match specification for a call.
struct CallMatch {
    /// The result was `false` or no clause matched: only the call message is dropped.
    suppress_call: bool,
    return_trace: bool,
    exception_trace: bool,
    extra: Option<Term>,
}

/// Run the match specification of a traced call, if any.
// Port of erts/emulator/beam/erl_trace.c:1263-1297 (erts_call_trace, PAM program), OTP-29.1.1.
fn run_call_match(
    p: &mut crate::CP<'_>,
    spec: Option<&std::sync::Arc<crate::trace_bp::MatchSpec>>,
    args: &[Term],
) -> Result<CallMatch, VmError> {
    let Some(spec) = spec else {
        return Ok(CallMatch {
            suppress_call: false,
            return_trace: false,
            exception_trace: false,
            extra: None,
        });
    };
    let program = &spec.program;
    // Port of erts/emulator/beam/erl_trace.c:1266-1267 (erts_call_trace): the call's arguments
    // are the program's argument array.
    let mut return_flags = 0;
    let result = program
        .run_trace(p, args, 0, &mut return_flags)
        .map_err(|error| VmError::Unsupported(format!("trace match spec execution: {error:?}")))?;
    // Port of erts/emulator/beam/erl_trace.c:1293-1297 (erts_call_trace), OTP-29.1.1.
    // A false result (`{message,false}`) only drops the call message;
    // {return_trace} and {exception_trace} still apply. `true` means no message payload, any
    // other result is the payload, already on the tracee heap.
    let suppress_call =
        result.is_none_or(|result| result == Term::atom(arinsal_term::atoms::FALSE));
    Ok(CallMatch {
        suppress_call,
        return_trace: return_flags & crate::db::match_spec::MATCH_SET_RETURN_TRACE != 0,
        exception_trace: return_flags & crate::db::match_spec::MATCH_SET_EXCEPTION_TRACE != 0,
        extra: result
            .filter(|&result| !suppress_call && result != Term::atom(arinsal_term::atoms::TRUE)),
    })
}

/// One session's breakpoint of a call: sends the call events, counts, accounts call time and
/// memory and pushes the return frames, each one right away below the caller's return address
/// as erts does. Returns the breakpoint flags of the session, with the trace bits cleared
/// when the session does not trace calls of this process.
// Port of erts/emulator/beam/beam_bp.c (do_session_breakpoint and do_call_trace), OTP-29.1.1.
pub(crate) fn do_session_breakpoint(
    p: &mut crate::CP<'_>,
    ci: usize,
    mfa: &arinsal_term::ErtsCodeMfa,
    reg: &mut [Term],
    g: &crate::trace_bp::GenericBp,
) -> Result<u32, VmError> {
    use crate::proc_create::raw::{ERTS_PSD_CALL_MEMORY_BP, ERTS_PSD_CALL_TIME_BP};
    use crate::trace_bp::{
        BPF_COUNT_ACTIVE, BPF_GLOBAL_TRACE, BPF_LOCAL_TRACE, BPF_MEM_TRACE, BPF_MEM_TRACE_ACTIVE,
        BPF_META_TRACE, BPF_TIME_TRACE, BPF_TIME_TRACE_ACTIVE,
    };
    if !g.session.is_alive() {
        return Ok(0);
    }
    let ref_flags = get_tracer_ref_flags(p.process(), g.session);
    let bp = g.data(crate::trace_bp::erts_active_bp_ix());
    let mut bp_flags = bp.flags;
    let acc_flags = BPF_TIME_TRACE_ACTIVE | BPF_MEM_TRACE_ACTIVE;
    if bp_flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE | acc_flags) != 0
        && ref_flags.is_none_or(|flags| flags & CALL == 0)
    {
        // The session does not trace calls of this process.
        bp_flags &= !(BPF_LOCAL_TRACE
            | BPF_GLOBAL_TRACE
            | BPF_TIME_TRACE
            | BPF_TIME_TRACE_ACTIVE
            | BPF_MEM_TRACE
            | BPF_MEM_TRACE_ACTIVE);
    } else if bp_flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
        let session = g.session.key();
        let pid = p.pid();
        if !session_call_enabled(p, session, pid) {
            bp_flags &= !(BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE);
        } else {
            let (module, function) = mfa_atoms(mfa);
            let function_pc = g.orig_instr();
            let local_hit = bp_flags & BPF_LOCAL_TRACE != 0;
            let outcome = run_call_match(p, bp.local_ms.as_ref(), reg)?;
            // The match specification may have changed the silent state.
            let flags = active_session_flags(p.process(), session, pid);
            let silent = flags & SILENT != 0;
            let mut extra = outcome.extra;
            if !silent && !outcome.suppress_call {
                emit_call_event(
                    p,
                    CallEvent {
                        pid,
                        module,
                        function,
                        args: reg,
                        flags,
                        extra: extra.take(),
                        actions: (outcome.return_trace, outcome.exception_trace),
                    },
                    Some(session),
                )?;
            }
            if !silent {
                let return_to = !outcome.suppress_call
                    && local_hit
                    && active_session_flags(p.process(), session, pid) & RETURN_TO != 0;
                if return_to {
                    push_return_to_frame(p, session, reg);
                }
                if outcome.return_trace || outcome.exception_trace {
                    push_return_trace_frame(
                        p,
                        function_pc,
                        outcome.exception_trace,
                        session,
                        None,
                        reg,
                    )?;
                }
            }
        }
    }
    if bp_flags & BPF_META_TRACE != 0
        && let Some(meta) = bp.meta_tracer.as_ref()
        // Port of erts/emulator/beam/erl_trace.c:1211-1240 (erts_call_trace, meta branch),
        // OTP-29.1.1: `remove` clears the meta tracer of the breakpoint.
        && tracer_call_enabled(&meta.tracer(), p.pid()).unwrap_or_else(|| {
            meta.clear();
            false
        })
    {
        // Meta trace: fixed flags, independent of the process flags.
        let (module, function) = mfa_atoms(mfa);
        let function_pc = g.orig_instr();
        let outcome = run_call_match(p, bp.meta_ms.as_ref(), reg)?;
        if !outcome.suppress_call {
            emit_meta_call_event(p, meta, module, function, reg, outcome.extra)?;
        }
        if outcome.return_trace || outcome.exception_trace {
            push_return_trace_frame(
                p,
                function_pc,
                outcome.exception_trace,
                g.session.key(),
                Some(meta),
                reg,
            )?;
        }
    }
    if bp_flags & BPF_COUNT_ACTIVE != 0
        && let Some(count) = &bp.count
    {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if bp_flags & acc_flags != 0 {
        let mut prev_info = None;
        if bp_flags & BPF_TIME_TRACE_ACTIVE != 0 {
            let time = crate::trace_bp::get_mtime();
            prev_info = crate::trace_bp::erts_trace_call_acc(
                p,
                g.session,
                ci,
                |_| time,
                ERTS_PSD_CALL_TIME_BP,
                bp.time.as_deref().expect("an active call_time breakpoint"),
            );
        }
        if bp_flags & BPF_MEM_TRACE_ACTIVE != 0 {
            let words = p.process().allocated_words(0);
            let initial_call = is_initial_call(p.process(), mfa);
            prev_info = crate::trace_bp::erts_trace_call_acc(
                p,
                g.session,
                ci,
                // The initial call of a process starts counting from zero.
                |allocated| match allocated {
                    None if initial_call => 0,
                    allocated => words + allocated.unwrap_or(0),
                },
                ERTS_PSD_CALL_MEMORY_BP,
                bp.memory
                    .as_deref()
                    .expect("an active call_memory breakpoint"),
            );
        }
        // No call acc frame on top of another trace frame, so tail recursion does not grow
        // the stack.
        if trace_frame_words_at(p.process(), 0).is_none() {
            let need = arinsal_term::erts_cp_size() + BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ;
            if p.heap().heap_words_left() < need {
                p.erts_garbage_collect(need, reg);
            }
            push_frame_words(
                p,
                TraceFrameKind::CallTraceReturn,
                &[
                    // `make_cp(erts_codeinfo_to_code(prev_info))`.
                    prev_info.map_or(Term::NIL, |prev| {
                        arinsal_term::make_cp(arinsal_term::ErtsCodePtr::from_addr(
                            prev + core::mem::size_of::<arinsal_term::ErtsCodeInfo>(),
                        ))
                    }),
                    Term::make_small(i64::from(bp_flags)),
                    weak_id_term(g.session.weak_id()),
                ],
            );
        }
    }
    Ok(bp_flags)
}

/// The module and function atoms of a code info's MFA.
fn mfa_atoms(mfa: &arinsal_term::ErtsCodeMfa) -> (arinsal_term::Atom, arinsal_term::Atom) {
    let atom = |word: u64| {
        crate::native_hooks::from_raw(word)
            .as_atom()
            .expect("the MFA of a code info holds atoms")
    };
    (atom(mfa.module), atom(mfa.function))
}

/// `get_tracer_ref(&c_p->common, session)` and the `flags` of the ref: a list walk under the
/// MAIN lock `c_p` holds.
// Port of erts/emulator/beam/erl_trace.c (get_tracer_ref), OTP-29.1.1.
#[inline(always)]
fn get_tracer_ref_flags(c_p: &Process, session: raw::SessionPointer) -> Option<u64> {
    raw::with_tracee_refs(c_p, |refs| {
        refs.iter()
            .find(|tracer_ref| tracer_ref.session == session)
            .map(|tracer_ref| tracer_ref.flags())
    })
}

/// Whether the process tracer of `session` wants the call event of `pid`, removing a tracer
/// module that answers `remove`.
// Port of erts/emulator/beam/erl_trace.c:1194-1210 (erts_call_trace, process tracer branch) and
// :3305-3371 (is_tracer_ref_enabled), OTP-29.1.1: `trace_status` and then `call` are asked
// before the match specification runs, so a discarded call pushes no return trace frame.
fn session_call_enabled(p: &mut crate::CP<'_>, session: u64, pid: Pid) -> bool {
    let tracer = tracee_ref(p.process(), session, pid).map(|tracer_ref| tracer_ref.tracer);
    let Some(tracer) = tracer else {
        return false;
    };
    match tracer_call_enabled(&tracer, pid) {
        Some(enabled) => enabled,
        None => {
            // The tracee is the current process, so the tracer is removed right away.
            replace_session_flags(p.proc_ptr(), session, pid, 0, Tracer::Default);
            false
        }
    }
}

/// `Some(enabled)` for the call event of `pid`, or `None` when a tracer module answers
/// `trace_status` with `remove` (or no longer has its NIFs).
// Port of erts/emulator/beam/erl_trace.c:3270-3303 (call_enabled_tracer), OTP-29.1.1.
fn tracer_call_enabled(tracer: &Tracer, pid: Pid) -> Option<bool> {
    let mut scratch = VecHeap::new();
    let (module, state) = tracer_nif_state(tracer, &mut scratch)?;
    let tracee = Term::from(pid);
    let status = crate::natives::nif::invoke_tracer(
        None,
        None,
        module,
        "enabled",
        None,
        &[Term::atom(arinsal_term::atoms::TRACE_STATUS), state, tracee],
    );
    if status.is_none_or(|status| status == Term::atom(arinsal_term::atoms::REMOVE)) {
        return None;
    }
    let call = crate::natives::nif::invoke_tracer(
        None,
        None,
        module,
        "enabled",
        Some("enabled_call"),
        &[Term::atom(arinsal_term::atoms::CALL), state, tracee],
    );
    Some(call == Some(Term::atom(arinsal_term::atoms::TRACE)))
}

/// Whether `mfa` is the initial call of the process (`c_p->u.initial`).
// Port of erts/emulator/beam/beam_bp.c (do_session_breakpoint, the call_memory branch),
// OTP-29.1.1.
fn is_initial_call(process: &Process, mfa: &arinsal_term::ErtsCodeMfa) -> bool {
    let initial = process.initial_mfa();
    initial.function == mfa.function && initial.module == mfa.module && initial.arity == mfa.arity
}

/// The call event of a meta trace: fixed `call` and `timestamp` flags.
// Port of erts/emulator/beam/erl_trace.c:1213-1260 (erts_call_trace, meta trace branch),
// OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The call and its tracer are separate inputs.
fn emit_meta_call_event(
    p: &mut crate::CP<'_>,
    meta: &crate::trace_bp::MetaTracer,
    module: arinsal_term::Atom,
    function: arinsal_term::Atom,
    args: &[Term],
    extra: Option<Term>,
) -> Result<(), VmError> {
    let mfa = call_mfa_term(p, module, function, args, false);
    let mut fields = SmallVec::<[Term; 2]>::new();
    fields.push(mfa);
    fields.extend(extra);
    let tracee = p.pid().into();
    deliver(
        p,
        true,
        &meta.tracer(),
        TraceEvent {
            class: CALL,
            flags: CALL | TIMESTAMP,
            tracee,
            name: "call",
            fields: &fields,
            extra: None,
        },
    );
    Ok(())
}

fn emit_call_event(
    p: &mut crate::CP<'_>,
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
    let call = call_mfa_term(p, module, function, args, flags & ARITY != 0);
    let fields = if let Some(extra) = extra {
        vec![call, extra]
    } else {
        vec![call]
    };
    emit_filtered_without_ctx(p, pid, CALL, "call", &fields, session);
    Ok(actions)
}

/// The `{M, F, Args}` (or `{M, F, Arity}`) tuple of a call event.
// Port of erts/emulator/beam/erl_trace.c:1330-1350 (erts_call_trace, mfa_tuple), OTP-29.1.1.
fn call_mfa_term(
    p: &mut crate::CP<'_>,
    module: arinsal_term::Atom,
    function: arinsal_term::Atom,
    args: &[Term],
    arity_only: bool,
) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let third = if arity_only {
        Term::make_small(args.len() as i64)
    } else {
        builder.list_from_iter(args.iter().copied())
    };
    builder.tuple3(Term::atom(module), Term::atom(function), third)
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
        Tracer::Port(id) => return Ok(id),
        Tracer::Module { module, state } => OwnedTerm::List {
            elems: vec![OwnedTerm::Atom(module)],
            tail: Box::new(state),
        },
    };
    from_owned(&owned, heap)
        .map_err(|error| VmError::Unsupported(format!("meta tracer term: {error:?}")))
}

pub(crate) fn tracer_from_term(term: Term) -> Result<Tracer, VmError> {
    if term.is_port() {
        return Ok(Tracer::Port(term));
    }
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
fn push_return_to_frame(p: &mut crate::CP<'_>, session: u64, objv: &mut [Term]) {
    let weak_id = session_weak_id_term(session);
    if return_to_on_stack(p.process(), weak_id) {
        return;
    }
    push_trace_frame(
        p,
        TraceFrameKind::ReturnToTrace,
        [weak_id, Term::NIL, Term::NIL],
        None,
        objv,
    );
}

/// The return_trace or exception_trace frame of the traced function at `function_pc`.
// Port of erts/emulator/beam/beam_bp.c:1252-1272 (do_call_trace, MATCH_SET_RX_TRACE), OTP-29.1.1:
// an exception_trace frame also reports a normal return, like return_trace.
fn push_return_trace_frame(
    p: &mut crate::CP<'_>,
    function_pc: usize,
    exception_trace: bool,
    session: u64,
    meta: Option<&std::sync::Arc<crate::trace_bp::MetaTracer>>,
    objv: &mut [Term],
) -> Result<(), VmError> {
    let kind = if exception_trace {
        TraceFrameKind::ExceptionTrace
    } else {
        TraceFrameKind::ReturnTrace
    };
    let (tracer, tracer_heap) = match meta {
        Some(meta) => {
            let mut heap = VecHeap::new();
            let tracer = meta_tracer_term(meta, &mut heap)?;
            (tracer, Some((heap, tracer)))
        }
        None => (Term::atom(arinsal_term::atoms::TRUE), None),
    };
    push_trace_frame(
        p,
        kind,
        [
            return_trace_mfa_term(function_pc),
            tracer,
            session_weak_id_term(session),
        ],
        tracer_heap,
        objv,
    );
    Ok(())
}

/// `E -= CP_SIZE + <frame size>; E[...] = ...; c_p->stop = E` of a trace frame, which the
/// caller has made room for.
// Port of erts/emulator/beam/beam_bp.c (do_call_trace and do_session_breakpoint, the frame
// stores), OTP-29.1.1.
#[inline(always)]
fn push_frame_words(p: &mut crate::CP<'_>, kind: TraceFrameKind, data: &[Term]) {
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
            let fp = heap.abi.frame_pointer as usize;
            heap.stack_set(
                0,
                arinsal_term::make_cp(arinsal_term::ErtsCodePtr::from_addr(fp)),
            );
            heap.stack_set(1, arinsal_term::make_cp(kind.address()));
            heap.abi.frame_pointer = heap.abi.stop;
        }
    }
    for (offset, word) in data.iter().enumerate() {
        heap.stack_set(cp_size + offset, *word);
    }
}

/// Pushes one erts trace frame below the caller's return address on top of the stack;
/// `objv` are the traced function's arguments, the X registers that are roots if a collection
/// is needed. A meta tracer in `data[1]` is copied to the process heap first.
// Port of erts/emulator/beam/beam_bp.c (do_call_trace: the return_to frame, then the
// return/exception trace frame), OTP-29.1.1.
fn push_trace_frame(
    p: &mut crate::CP<'_>,
    kind: TraceFrameKind,
    mut data: [Term; 3],
    tracer: Option<(VecHeap, Term)>,
    objv: &mut [Term],
) {
    let tracer_words = tracer
        .as_ref()
        .map_or(0, |(_, tracer)| arinsal_term::size_object(*tracer));
    let need = arinsal_term::erts_cp_size() + kind.data_words() + tracer_words;
    if p.heap().heap_words_left() < need {
        p.erts_garbage_collect(need, objv);
    }
    if let Some((_heap, tracer)) = tracer {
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
    if tracer == Term::NIL {
        return;
    }
    let send = |p: &mut crate::CP<'_>, tracer: &Tracer, flags| {
        let Some((module, function, arity)) = crate::raw::beam_common_ffi::code_mfa(mfa) else {
            return;
        };
        let hp = p
            .heap_mut()
            .alloc_halloc(if class.is_some() { 7 } else { 4 });
        let mfa = arinsal_term::tuple3_at(
            hp,
            Term::atom(module),
            Term::atom(function),
            trace_arity(arity),
        );
        let (name, value) = match class {
            Some(class) => (
                "exception_from",
                arinsal_term::tuple2_at(hp.wrapping_add(4), class, value),
            ),
            None => ("return_from", value),
        };
        send_return_event(p, tracer, flags, name, &[mfa, value]);
    };
    if tracer == Term::atom(arinsal_term::atoms::TRUE) {
        let probe = p.proc_ptr();
        let Some(weak_id) = frame_weak_id(session) else {
            return;
        };
        raw::with_tracee_refs(&probe, |refs| {
            if let Some(reference) = get_tracer_ref_from_weak_id(refs, weak_id)
                && reference.flags() & CALL != 0
                && !matches!(reference.tracer, Tracer::Default)
            {
                send(p, &reference.tracer, reference.flags());
            }
        });
    } else {
        let tracer = tracer_from_term(tracer).expect("valid tracer on the return frame");
        send(p, &tracer, CALL | TIMESTAMP);
    }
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

// Port of erts/emulator/beam/erl_trace.c:3650 (get_tracer_ref_from_weak_id), OTP-29.1.1.
fn get_tracer_ref_from_weak_id(refs: &TracerRefs, weak_id: i64) -> Option<&TracerRef> {
    refs.iter()
        .find(|reference| reference.session.weak_id() == weak_id)
}

fn return_to_traced(reference: &TracerRef) -> bool {
    reference.flags() & RETURN_TO != 0 && !matches!(reference.tracer, Tracer::Default)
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
        let hp = p.heap_mut().alloc_halloc(4);
        arinsal_term::tuple3_at(
            hp,
            crate::native_hooks::from_raw(mfa.module),
            crate::native_hooks::from_raw(mfa.function),
            trace_arity(mfa.arity as u32),
        )
    } else {
        Term::atom(arinsal_term::atoms::UNDEFINED)
    };
    send_return_event(p, &reference.tracer, reference.flags(), "return_to", &[mfa]);
}

fn trace_arity(arity: u32) -> Term {
    Term::small(i64::from(arity)).expect("arity is small")
}

fn send_return_event(
    p: &mut crate::CP<'_>,
    tracer: &Tracer,
    flags: u64,
    name: &str,
    fields: &[Term],
) {
    let probe = p.proc_ptr();
    let tracee = probe.process();
    let id = tracee.pid().into();
    send_to_tracer_nif_raw(
        Some(p.as_non_null()),
        Some(tracee),
        tracer,
        TraceEvent {
            class: CALL,
            flags,
            tracee: id,
            name,
            fields,
            extra: None,
        },
    );
}

/// The child's tracer refs, set in `erl_create_process` before the child can run and before
/// the `spawn` / `spawned` events: first the new-process defaults of every session, then the
/// parent's set-on-spawn / set-on-link refs, which replace a same-session default. A sensitive
/// parent passes nothing on (`ERTS_IS_P_TRACED(parent)` is false).
// Port of erts/emulator/beam/erl_process.c:12666-12719 (erl_create_process:
// erts_get_new_proc_tracing, new_tracer_ref, get_tracer_ref, erts_tracer_update), OTP-29.1.1.
pub(crate) fn erl_create_process_tracer_refs(
    process: crate::ProcPtr,
    spawned: &mut crate::SpawnedProcess,
    parent: Pid,
    linked: bool,
) {
    // erl_process.c:12669: the session list is walked only when some session has a tracer for
    // new processes (`erts_new_procs_trace_cnt`).
    let walk_new_procs = ERTS_NEW_PROCS_TRACE_CNT.load(Ordering::Relaxed) != 0;
    if !walk_new_procs && trace_flags_word(&process, parent) == 0 {
        return;
    }
    let entries = if is_sensitive(&process, parent) {
        Vec::new()
    } else {
        tracee_refs(&process, parent)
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
                trace_ref_session_key(&tracer_ref),
                parent,
                false,
                clear_parent,
                tracer_ref.tracer.clone(),
            );
        }
        inherited.push((
            trace_ref_session_key(&tracer_ref),
            raw::SessionPointer::from_ref(tracer_ref.session.get()),
            child_flags,
            tracer_ref.tracer,
        ));
    }
    // The child's refs are written in place, under the locks its creator holds; the parent's
    // trace flags replace a same-session new-process default.
    spawned.erts_change_tracee::<_>(F_SENSITIVE, |refs| {
        if walk_new_procs {
            walk_sessions(|session| {
                let (flags, tracer) = get_new_p_tracing_from_session(session, &session.new_procs);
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
            refs.retain(|r| r.session.key() != session_key);
            if flags != 0 {
                refs.insert(session, flags, tracer);
            }
        }
    });
}

/// The `spawn` / `link` events of the parent and the `spawned` / `getting_linked` events of the
/// child, after the child's tracer refs are set.
// Port of erts/emulator/beam/erl_process.c:12872-12902 (erl_create_process: trace_proc_spawn),
// OTP-29.1.1.
pub(crate) fn spawned(parent: &crate::Process, child: &crate::Process, mfa: Term, linked: bool) {
    let child_id = child.pid().into();
    trace_proc(parent, "spawn", &[child_id, mfa]);
    if linked {
        trace_proc(parent, "link", &[child_id]);
    }
    let parent_id = parent.pid().into();
    trace_proc(child, "spawned", &[parent_id, mfa]);
    if linked {
        trace_proc(child, "getting_linked", &[parent_id]);
    }
}

/// Whether `erl_create_process` emits any spawn event: the parent or the child (whose tracer
/// refs are already set) traces `procs`.
// Port of erts/emulator/beam/erl_process.c:12872 and 12889 (`ERTS_IS_P_TRACED_FL(parent,
// F_TRACE_PROCS)`, `ERTS_IS_P_TRACED_FL(p, F_TRACE_PROCS)`), OTP-29.1.1.
pub(crate) fn spawn_interested(
    process: &Process,
    parent: Pid,
    child: &crate::SpawnedProcess,
) -> bool {
    flags(process, parent) & PROCS != 0 || is_traced_word(child.erts_trace_flags(), PROCS)
}

/// Apply one ordered `TRACE_CHANGE_STATE` operation to the receiving process.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8524-8565 (handle_trace_change_state), OTP-29.1.1.
pub(crate) fn handle_trace_change_state(
    c_p: &Process,
    flags_on: u64,
    flags_off: u64,
    tracer: &Tracer,
    session: &raw::SessionRef,
) {
    let session = session.get();
    c_p.change_own_tracee::<_>(F_SENSITIVE, |refs| {
        if let Some(reference) = refs.find_mut(|reference| same_trace_session(reference, session)) {
            reference.set_flags((reference.flags() | flags_on) & !flags_off);
            if !matches!(tracer, Tracer::Default) {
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

/// Emit a schedule event for the process whose MAIN lock the caller holds.
pub(crate) fn trace_sched(tracee: crate::ProcPtr, flags: u64, name: &str) {
    // Port of erts/emulator/beam/erl_trace.c:704 (trace_sched), OTP-29.1.1.
    raw::for_each_tracer_ref(&tracee, |reference| {
        reference.flags() & flags != 0 && trace_sched_session(tracee, name, reference)
    });
}

/// Check a schedule-in ref's status before selecting its event, including call-only refs.
// Port of erts/emulator/beam/erl_process.c:10521 (trace_schedule_in), OTP-29.1.1.
pub(crate) fn trace_sched_in(tracee: crate::ProcPtr, flags: u64, name: &str) {
    raw::for_each_tracer_ref(&tracee, |reference| {
        let enabled = tracer_ref_enabled(reference, tracee.pid().into(), 0, "trace_status");
        if enabled == Term::atom(arinsal_term::atoms::TRACE) {
            reference.flags() & flags != 0 && trace_sched_session(tracee, name, reference)
        } else {
            remove_tracer_ref(enabled)
        }
    });
}

// Port of erts/emulator/beam/erl_trace.c:719 (trace_sched_session), OTP-29.1.1.
fn trace_sched_session(tracee: crate::ProcPtr, name: &str, reference: &TracerRef) -> bool {
    let id = tracee.pid().into();
    let enabled = tracer_ref_enabled(reference, id, RUNNING_PROCS, name);
    if enabled != Term::atom(arinsal_term::atoms::TRACE) {
        return remove_tracer_ref(enabled);
    }
    let current = tracee.as_non_null();
    let mfa = if tracee.proc_state().load(Ordering::Relaxed) & crate::psflg::EXITING == 0 {
        raw::running_mfa(current)
    } else {
        None
    };
    send_to_tracer_nif_raw(
        Some(current),
        Some(tracee.process()),
        &reference.tracer,
        TraceEvent {
            class: RUNNING_PROCS,
            flags: reference.flags(),
            tracee: id,
            name,
            fields: &[mfa.unwrap_or_else(|| Term::small(0).expect("small zero"))],
            extra: None,
        },
    );
    false
}

/// Emit a process event to the live tracee refs under MAIN.
// Port of erts/emulator/beam/erl_trace.c (trace_proc), OTP-29.1.1.
pub(crate) fn trace_proc(tracee: &crate::Process, name: &str, fields: &[Term]) {
    if !is_traced_word(tracee.erts_trace_flags(), PROCS) {
        return;
    }
    let id = tracee.pid().into();
    raw::for_each_tracer_ref(tracee, |reference| {
        let flags = reference.flags();
        if flags & PROCS != 0
            && tracer_ref_enabled(reference, id, PROCS, name)
                == Term::atom(arinsal_term::atoms::TRACE)
        {
            send_to_tracer_nif_raw(
                None,
                Some(tracee),
                &reference.tracer,
                TraceEvent {
                    class: PROCS,
                    flags,
                    tracee: id,
                    name,
                    fields,
                    extra: None,
                },
            );
        }
        false
    });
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
            let pattern = reference.session.event_pattern("receive");
            if !pattern.enabled {
                continue;
            }
            let mut scratch = VecHeap::new();
            let extra = match pattern.match_spec {
                None => None,
                Some(spec) => {
                    let Some(extra) =
                        run_event_match(None, id, &spec.1, &[node, sender, msg], &mut scratch)
                    else {
                        continue;
                    };
                    if reference.flags() & SILENT != 0 {
                        continue;
                    }
                    extra
                }
            };
            if tracer_ref_enabled(reference, id, RECEIVE, "receive")
                == Term::atom(arinsal_term::atoms::TRACE)
            {
                send_to_tracer_nif_raw(
                    None,
                    Some(tracee),
                    &reference.tracer,
                    TraceEvent {
                        class: RECEIVE,
                        flags: reference.flags(),
                        tracee: id,
                        name: "receive",
                        fields: &[msg],
                        extra,
                    },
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
        let pattern = reference.session.event_pattern("send");
        if !pattern.enabled {
            return false;
        }
        let mut scratch = VecHeap::new();
        let extra = match pattern.match_spec {
            None => None,
            Some(spec) => {
                let result = run_event_match(
                    Some(&mut crate::CP::bif_p(c_p.cast())),
                    id,
                    &spec.1,
                    &[to, msg],
                    &mut scratch,
                );
                let Some(message) = result else {
                    return false;
                };
                if reference.flags() & SILENT != 0 {
                    return false;
                }
                message
            }
        };
        let delay = crate::erts_thr_progress_unmanaged_delay();
        let missing = if let Some(pid) = Pid::from_term(to) {
            !crate::erl_process::erts_scheduler().erts_proc_lookup(pid)
        } else {
            arinsal_term::raw::pid_node_name(to).is_some()
                && arinsal_term::raw::external_dist_entry_addr(to)
                    == Some(arinsal_term::this_node_dist_entry_addr())
        };
        let name = if missing {
            "send_to_non_existing_process"
        } else {
            "send"
        };
        let enabled = tracer_ref_enabled(reference, id, SEND, name);
        let remove = if enabled == Term::atom(arinsal_term::atoms::TRACE) {
            send_to_tracer_nif_raw(
                NonNull::new(c_p),
                Some(tracee),
                &reference.tracer,
                TraceEvent {
                    class: SEND,
                    flags: reference.flags(),
                    tracee: id,
                    name,
                    fields: &[msg, to],
                    extra,
                },
            );
            false
        } else {
            remove_tracer_ref(enabled)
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
    self_: Term,
    program: &crate::db::match_spec::MatchProgram,
    arguments: &[Term],
    scratch: &mut VecHeap,
) -> Option<Option<Term>> {
    // The result is `false` when nothing matched or `{message,false}`, `true` when there is no
    // message payload, else the payload (erts_match_set_run_trace).
    // `ERTS_PAM_TMP_RESULT`: the payload leaves the pseudo process by a copy.
    let result = program
        .run_trace_temporary(c_p, self_, arguments, |result| {
            Ok(result.map(|result| copy_term(result, scratch)))
        })
        .ok()??;
    (result != Term::atom(arinsal_term::atoms::FALSE))
        .then_some((result != Term::atom(arinsal_term::atoms::TRUE)).then_some(result))
}

pub(crate) fn emit_process(
    c_p: &mut crate::CP<'_>,
    subject: Pid,
    class: u64,
    name: &str,
    fields: &[Term],
) {
    emit_filtered_without_ctx(c_p, subject, class, name, fields, None);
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
    session_weak_id: u64,
    continuation: *mut u64,
) {
    let p = &mut crate::CP::bif_p(header);
    let probe = p.proc_ptr();
    let Some(weak_id) = frame_weak_id(crate::native_hooks::from_raw(session_weak_id)) else {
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
    let p = &mut crate::CP::bif_p(header);
    native_trace_return(
        p,
        mfa as usize as u64,
        crate::native_hooks::from_raw(value),
        crate::native_hooks::from_raw(tracer),
        crate::native_hooks::from_raw(session_id),
    );
}

/// Updates call time and memory accounting when a traced call frame returns.
// Port of erts/emulator/beam/beam_bp.c (erts_call_trace_return), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_call_trace_return(
    header: *mut ProcessHeader,
    previous_info: *const core::ffi::c_void,
    bp_flags: u64,
    session_weak_id: u64,
) {
    let p = &mut crate::CP::bif_p(header);
    // The frame holds `session->weak_id`; the session is the one of the tracee's ref for it.
    let weak_id = frame_weak_id(crate::native_hooks::from_raw(session_weak_id))
        .expect("a call acc frame holds a session weak id");
    let session = raw::with_tracee_refs(p.process(), |refs| {
        get_tracer_ref_from_weak_id(refs, weak_id).map(|reference| reference.session)
    });
    let Some(session) = session else {
        return;
    };
    let bp_flags = crate::native_hooks::from_raw(bp_flags)
        .as_small()
        .expect("a call acc frame holds its breakpoint flags") as u32;
    // The fragment passes the `ErtsCodeInfo` of a CP word and null otherwise.
    let previous = (!previous_info.is_null()).then_some(previous_info as usize);
    crate::trace_bp::call_trace_return(p, session, bp_flags, previous);
}

fn emit_filtered_without_ctx(
    c_p: &mut crate::CP<'_>,
    subject: Pid,
    class: u64,
    name: &str,
    fields: &[Term],
    session: Option<u64>,
) {
    let process = c_p.process();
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
            event_pattern(*sid, event).is_none_or(|pattern| pattern.enabled)
        })
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>();
    let Some(subject_term) = subject.to_term() else {
        return;
    };
    for entry in entries {
        deliver(
            c_p,
            false,
            &entry.tracer,
            TraceEvent {
                class,
                flags: entry.flags,
                tracee: subject_term,
                name,
                fields,
                extra: None,
            },
        );
    }
}

/// Send one trace event to its tracer.
// Port of erts/emulator/nifs/common/erl_tracer_nif.c:204-260 (trace) and
// erts/emulator/beam/erl_trace.c:3150-3260 (send_to_tracer_nif), OTP-29.1.1.
/// `tracee_is_c_p`: the traced process is `process` itself (erts `send_to_tracer_nif(p,
/// &p->common, ...)` passes the same `Process *` as `c_p` and as the tracee).
fn deliver(c_p: &mut crate::CP<'_>, tracee_is_c_p: bool, tracer: &Tracer, event: TraceEvent<'_>) {
    let process = c_p.process();
    // Receive, process and port tracing pass c_p == NULL (erl_trace.c).
    let c_p = (event.class & (RECEIVE | PROCS | PORTS | RUNNING_PORTS) == 0
        && process
            .self_pid()
            .is_some_and(|pid| Term::from(pid) == event.tracee))
    .then(|| c_p.as_non_null());
    if let Some(pid) = Pid::from_term(event.tracee) {
        if let Some(tracee) = tracee_is_c_p
            .then_some(process)
            .filter(|tracee| tracee.pid() == pid)
        {
            send_to_tracer_nif(c_p, Some(tracee), tracer, event);
        } else if let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() {
            scheduler.with_proc_lookup(pid, |tracee| {
                send_to_tracer_nif(c_p, Some(tracee), tracer, event);
            });
        }
    } else {
        send_to_tracer_nif(c_p, None, tracer, event);
    }
}

fn send_to_tracer_nif(
    c_p: Option<NonNull<Process>>,
    tracee: Option<&crate::Process>,
    tracer: &Tracer,
    event: TraceEvent<'_>,
) {
    // Port of erts/emulator/beam/erl_trace.c:1037-1160 (erts_trace_return_to, erts_trace_return,
    // erts_trace_exception), OTP-29.1.1: return events go to trace/5 without asking enabled/3;
    // their call event already did.
    // The call event itself was asked about before its match specification ran.
    if matches!(
        event.name,
        "call" | "return_from" | "exception_from" | "return_to"
    ) || call_enabled_tracer(tracer, event.tracee, event.class, event.name)
        == Term::atom(arinsal_term::atoms::TRACE)
    {
        send_to_tracer_nif_raw(c_p, tracee, tracer, event);
    }
}

// Port of erts/emulator/beam/erl_trace.c:3280 (call_enabled_tracer), OTP-29.1.1.
pub(crate) fn call_enabled_tracer(tracer: &Tracer, tracee: Term, class: u64, name: &str) -> Term {
    let mut heap = VecHeap::new();
    let tag = crate::atom_cache::put(name);
    let remove = crate::atom_cache::put("remove");
    let action = tracer_nif_state(tracer, &mut heap).and_then(|(module, state)| {
        crate::natives::nif::invoke_tracer(
            None,
            None,
            module,
            "enabled",
            tracer_enabled_callback(class),
            &[tag, state, tracee],
        )
    });
    if tag == Term::atom(arinsal_term::atoms::TRACE_STATUS) {
        match action {
            Some(action) if action != remove => Term::atom(arinsal_term::atoms::TRACE),
            _ => remove,
        }
    } else {
        action.unwrap_or(Term::atom(arinsal_term::atoms::DISCARD))
    }
}

// Port of erts/emulator/beam/erl_trace.c:3305 (is_tracer_ref_enabled), OTP-29.1.1.
fn tracer_ref_enabled(reference: &TracerRef, tracee: Term, class: u64, name: &str) -> Term {
    if reference.session.is_alive() {
        call_enabled_tracer(&reference.tracer, tracee, class, name)
    } else {
        crate::atom_cache::put("remove")
    }
}

fn remove_tracer_ref(action: Term) -> bool {
    action == crate::atom_cache::put("remove")
        && arinsal_erts_process::current_normal_scheduler().is_some()
}

// Port of erts/emulator/beam/erl_trace.c:3181 (send_to_tracer_nif_raw), OTP-29.1.1.
fn send_to_tracer_nif_raw(
    c_p: Option<NonNull<Process>>,
    tracee: Option<&crate::Process>,
    tracer: &Tracer,
    event: TraceEvent<'_>,
) {
    // Keep the tracer state live through the synchronous callback.
    let mut local_heap = VecHeap::new();
    let Some((module, state)) = tracer_nif_state(tracer, &mut local_heap) else {
        return;
    };
    let tag = crate::atom_cache::put(event.name);
    let data = event.fields.first().copied().unwrap_or(Term::NIL);
    // Port of erts/emulator/beam/erl_trace.c:3195-3206 (send_to_tracer_nif_raw), OTP-29.1.1:
    // the second event field is `extra`, except for call events where it is the match spec
    // result; send and receive carry that result separately.
    let (extra, match_spec_result) = if event.name == "call" {
        (None, event.fields.get(1).copied())
    } else {
        (event.fields.get(1).copied(), event.extra)
    };
    // Port of erts/emulator/beam/erl_trace.c:3216-3219 (F_TRACE_SCHED_NO option), OTP-29.1.1.
    let scheduler_id = (event.flags & SCHEDULER_ID != 0).then(|| {
        Term::small(crate::erts_get_scheduler_id() as i64).expect("scheduler ID is small")
    });
    let timestamp = if event.flags & TIMESTAMP != 0 {
        Some(Term::atom(arinsal_term::atoms::TIMESTAMP))
    } else if event.flags & STRICT_MONOTONIC_TIMESTAMP != 0 {
        Some(Term::atom(arinsal_term::atoms::STRICT_MONOTONIC))
    } else if event.flags & MONOTONIC_TIMESTAMP != 0 {
        Some(Term::atom(arinsal_term::atoms::MONOTONIC))
    } else {
        None
    };
    raw::with_tracer_options(
        extra,
        match_spec_result.filter(|&term| term != Term::atom(arinsal_term::atoms::TRUE)),
        scheduler_id,
        timestamp,
        |options| {
            let _ = crate::natives::nif::invoke_tracer(
                c_p,
                tracee,
                module,
                "trace",
                tracer_trace_callback(event.class),
                &[tag, state, event.tracee, data, options],
            );
        },
    );
}

/// Send a sequential trace event with no current Erlang process.
// Port of erts/emulator/beam/erl_trace.c:1023 (seq_trace_output_generic), OTP-29.1.1.
pub(crate) fn send_seq_trace(
    tracee: &crate::Process,
    tracer: &Tracer,
    flags: u64,
    label: Term,
    detail: Term,
) {
    send_to_tracer_nif_raw(
        None,
        Some(tracee),
        tracer,
        TraceEvent {
            class: 0,
            flags,
            tracee: label,
            name: "seq_trace",
            fields: &[detail],
            extra: None,
        },
    );
}

// Port of erts/emulator/beam/erl_ptab.h (ERTS_TRACER_MODULE and ERTS_TRACER_STATE), OTP-29.1.1.
fn tracer_nif_state<'a>(tracer: &'a Tracer, local_heap: &mut VecHeap) -> Option<(&'a str, Term)> {
    match tracer {
        Tracer::Default => None,
        Tracer::Pid(pid) => Some(("erl_tracer", Term::from(*pid))),
        Tracer::Port(port) => Some(("erl_tracer", *port)),
        Tracer::Module { module, state } => Some((module, from_owned(state, local_heap).ok()?)),
    }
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

pub(crate) fn create_session(name: arinsal_term::Atom, tracer: Tracer) -> (raw::SessionRef, i64) {
    let session = erts_trace_session_list_lock().insert_after_head(
        erts_trace_session_0(),
        ErtsTraceSession::create(tracer, name),
    );
    let weak_id = session.weak_id();
    (session, weak_id)
}

pub(crate) fn session_handle(
    _process: &Process,
    session: raw::SessionRef,
) -> arinsal_term::MagicBin {
    // Port of erts/emulator/beam/erl_bif_trace.c (trace_session_create) and
    // erl_binary.h:416 (erts_make_magic_ref_in_array): ErtsTraceSession is
    // 248 bytes on macOS arm64 and is allocated in an aligned magic binary.
    let mut refn = [0; 3];
    crate::unique::erts_make_magic_ref_in_array(&mut refn);
    arinsal_term::MagicBin::with_erts_payload_size_and_refn(
        TraceSessionHandle { session },
        248,
        refn,
    )
}

pub(crate) fn session_tracer(session: u64) -> Option<Tracer> {
    session_object(session).map(|session| session.get().tracer.read().unwrap().clone())
}

/// Return the sessions that trace `pid` for `trace:session_info/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:1667-1737 (trace_info_pid), OTP-29.1.1.
pub(crate) fn process_session_refs(process: &Process) -> Vec<(String, i64)> {
    let pid = process.self_pid().expect("trace-info receiver has a pid");
    let mut refs = tracee_refs(process, pid)
        .iter()
        .filter(|tracer_ref| tracer_ref.flags != 0 && trace_session_alive(tracer_ref))
        .map(|tracer_ref| (tracer_ref.session.name(), tracer_ref.session.weak_id()))
        .collect::<Vec<_>>();
    refs.sort_unstable_by_key(|(_, weak_id)| std::cmp::Reverse(*weak_id));
    refs
}

pub(crate) fn session_refs() -> Vec<(String, i64)> {
    let mut refs = Vec::new();
    walk_sessions(|session| {
        if session.key() != 0 {
            refs.push((session.name(), session.weak_id));
        }
        true
    });
    refs.sort_unstable_by_key(|(_, weak_id)| std::cmp::Reverse(*weak_id));
    refs.push(("legacy".to_owned(), -1));
    refs
}

pub(crate) fn session_ref(session: u64) -> Option<(String, i64)> {
    if session == 0 {
        return Some(("legacy".to_owned(), -1));
    }
    session_object(session).map(|entry| (entry.name(), entry.get().weak_id))
}

/// Resolve a weak or strong trace session term and retain the session.
// Port of erts/emulator/beam/erl_bif_trace.c:201-265 (term_to_session), OTP-29.1.1.
pub(crate) fn term_to_session(term: Term, allow_dead: bool) -> Option<raw::SessionRef> {
    let (2, [first, second]) = crate::natives::raw::tuple_prefix::<2>(term)? else {
        return None;
    };
    if let (Some(name), Some(id)) = (first.as_atom(), second.as_small()) {
        return find_session(|session| {
            !session.is_legacy() && session.name_atom == name && session.weak_id == id
        })
        .filter(|session| allow_dead || session.is_alive());
    }
    let (2, [name, id]) = crate::natives::raw::tuple_prefix::<2>(second)? else {
        return None;
    };
    first.with_magic_payload::<TraceSessionHandle, _>(|payload| {
        let session = &payload.session;
        if name.as_atom() != Some(session.get().name_atom)
            || id.as_small() != Some(session.weak_id())
            || (!allow_dead && !session.is_alive())
        {
            return None;
        }
        Some(session.clone())
    })?
}

/// Mark a session CLEARING and remove its owned tracer state before staged pattern removal.
// Port of erts/emulator/beam/erl_bif_trace.c:1352-1380 (trace_session_destroy), OTP-29.1.1.
pub(crate) fn begin_destroy_session(session: &ErtsTraceSession) -> bool {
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
    erts_trace_session_list_lock().remove(session);
    *session.tracer.write().unwrap() = Tracer::Default;
    *session.new_procs.write().unwrap() = NewTracing::default();
    *session.new_ports.write().unwrap() = NewTracing::default();
    *session.on_load.write().unwrap() = crate::trace_bp::OnLoadPattern::default();
    true
}

/// Handle the final session reference as `tracer_session_destructor` does.
// Port of erts/emulator/beam/erl_bif_trace.c:1188-1213, OTP-29.1.1.
pub(crate) fn session_reference_zero(session: &ErtsTraceSession) {
    match session.state.load(Ordering::Acquire) {
        TRACE_SESSION_ALIVE => {
            if session
                .destroy_pending
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            crate::natives::erl_bif_trace::schedule_trace_session_destroy_aux(session);
        }
        TRACE_SESSION_DEAD => raw::free_after_thread_progress(session),
        TRACE_SESSION_CLEARING => {
            panic!("the cleaner retains a trace session reference while it is clearing")
        }
        _ => unreachable!("trace session state is valid"),
    }
}

#[cfg(test)]
mod tests {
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
            "-module(trace_t3a_receive_timer_source). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:recv(S,[{[clock_service,undefined,'_'],[],[]}],[]), P=spawn(fun() -> receive go -> ok end, erlang:send_after(1,self(),ping), receive ping -> ok end end), 1=trace:process(S,P,true,['receive']), P ! go, Result=receive {trace,P,'receive',ping} -> clock_service_source after 1000 -> missing end, trace:session_destroy(S), Result.",
        );
    }

    #[test]
    fn receive_timeout_event_matches_otp() {
        trace_pattern_diff(
            "trace_t3a_receive_timeout",
            "-module(trace_t3a_receive_timeout). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> ok end, receive after 1 -> ok end end), 1=erlang:trace(P,true,['receive']), P ! go, receive {trace,P,'receive',timeout} -> ok after 1000 -> missing end.",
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("trace_t4_sessions", "run", &[], 2)
            .unwrap_or_else(|error| panic!("session VM error: {error:?}"));
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn trace_session_destroy_is_idempotent() {
        trace_pattern_diff(
            "trace_destroy_breakpoint",
            r#"
                -module(trace_destroy_breakpoint).
                -export([run/0]).
                run() ->
                    MFA = {erlang, self, 0},
                    S = trace:session_create(trace_test, self(), []),
                    1 = trace:function(S, MFA, true, []),
                    {traced, global} = trace:info(S, MFA, traced),
                    [{trace_test, _}] = Before = trace:session_info(MFA),
                    true = trace:session_destroy(S),
                    [] = trace:session_info(MFA),
                    false = trace:session_destroy(S),
                    Before.
            "#,
        );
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
