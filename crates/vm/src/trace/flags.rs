//! The trace flag bits of a process or port, and the words that hold them.
//!
//! Port of erts/emulator/beam/erl_process.h (`F_TRACE_*`, `TRACEE_FLAGS`, `ERTS_IS_P_TRACED_FL`)
//! and erl_ptab.h (`ERTS_P_ALL_TRACE_FLAGS`), OTP-29.1.1.

use crate::Process;
use std::sync::atomic::Ordering;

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
pub(super) const RETURN_TO_MARK: u64 = 1 << 25;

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

/// `ERTS_P_ALL_TRACE_FLAGS(p)`: the trace flags summary word of the tracee `p`, read without
/// a lock.
// Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS), OTP-29.1.1.
#[inline(always)]
pub(super) fn trace_flags_word(p: &Process) -> u32 {
    p.erts_trace_flags()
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

/// `ERTS_IS_P_TRACED_FL(p, class)` on the summary word the caller already read: the running
/// process reads it from its own struct (`c_p`).
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED_FL), OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_traced_word(word: u32, class: u64) -> bool {
    word & F_SENSITIVE == 0 && u64::from(word) & class != 0
}

/// `F_SENSITIVE` (`F_TRACE_FLAG(0)`): kept in the trace flags summary word of the process.
// Port of erts/emulator/beam/erl_process.h (F_SENSITIVE), OTP-29.1.1.
pub(crate) use crate::F_SENSITIVE;

/// `ERTS_IS_P_TRACED`'s sensitive test (`ERTS_P_ALL_TRACE_FLAGS(p) & F_SENSITIVE`) on the
/// tracee `p`: its summary word, read without a lock.
// Port of erts/emulator/beam/erl_ptab.h:76 (ERTS_IS_P_SENSITIVE), OTP-29.1.1.
pub(crate) fn is_sensitive(p: &Process) -> bool {
    trace_flags_word(p) & F_SENSITIVE != 0
}

/// `IS_TRACED_FL(prt, class)` on a port's summary word.
// Port of erts/emulator/beam/io.c (IS_TRACED_FL(port, ...)), OTP-29.1.1.
pub(crate) fn is_port_handle_traced_fl(handle: &crate::port::Port, class: u64) -> bool {
    u64::from(handle.trace_flags().load(Ordering::Acquire)) & class != 0
}

/// `ERTS_P_ALL_TRACE_FLAGS(p)` of the tracee `p` unless it is sensitive: the OR of its
/// references' flags is the summary word itself.
// Port of erts/emulator/beam/erl_process.h (ERTS_IS_P_TRACED / ERTS_TRACE_FLAGS), OTP-29.1.1.
pub(crate) fn flags(p: &Process) -> u64 {
    let word = trace_flags_word(p);
    if word & F_SENSITIVE != 0 {
        return 0;
    }
    u64::from(word)
}

/// `TRACEE_FLAGS`: every process trace flag (`erts_trace_flag2bit(am_all)`).
// Port of erts/emulator/beam/erl_process.h:1786 (TRACEE_FLAGS), OTP-29.1.1.
pub(crate) const TRACEE_FLAGS: u64 = SEND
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
