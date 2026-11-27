//! Introspection natives implemented by the emulator debug modules.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_dirty_3, erts_debug_dirty_cpu_2,
// erts_debug_dirty_io_2, erts_debug_flat_size_1, erts_debug_same_2), erl_bif_info.c
// (erts_debug_get_internal_state_1, erts_debug_set_internal_state_2), and erl_bif_trace.c
// (erts_internal_system_monitor_1/3), OTP-29.1.1.

use crate::process::Message;
use crate::receive::{FS_MON_MSGQ_LEN_HIGH, FS_MON_MSGQ_LEN_LOW};
use crate::{Process, Vm, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::{BigInt, OwnedTerm};
use arinsal_sched::{Pid, RunCtx, SchedulerType};
use arinsal_term::{
    ProcessHeap, Term, TermBuilder, copy_term, from_owned, global_atoms, term_sequence, to_owned,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static INTERNAL_STATE: AtomicBool = AtomicBool::new(false);

static JIT_ASM_DUMP: AtomicBool = AtomicBool::new(false);
static TEST_LONG_GC_SLEEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UNIQUE_MONOTONIC_INTEGER_STATE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);
static BINARY_LOOP_LIMIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UNICODE_LOOP_LIMIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(40_000);

/// The `unicode_loop_limit` debug state (`max_loop_limit` of erl_unicode.c).
pub(crate) fn unicode_loop_limit() -> u64 {
    UNICODE_LOOP_LIMIT.load(Ordering::Relaxed)
}

/// The `binary_loop_limit` debug state: zero means no limit.
pub(crate) fn binary_loop_limit() -> u64 {
    BINARY_LOOP_LIMIT.load(Ordering::Relaxed)
}
const MONITOR_LARGE_HEAP: u8 = 1;
const MONITOR_LONG_GC: u8 = 2;
const MONITOR_LONG_SCHEDULE: u8 = 4;
const MONITOR_BUSY_PORT: u8 = 16;
const MONITOR_BUSY_DIST_PORT: u8 = 32;

#[derive(Clone)]
pub(crate) struct SystemMonitorState {
    pub(crate) receiver: OwnedTerm,
    pub(crate) options: HashMap<&'static str, MonitorOption>,
    key: Option<u64>,
}

#[derive(Clone)]
pub(crate) enum MonitorOption {
    Bool(bool),
    Limit(u64),
    Queue(u64, u64),
}

/// An exiting system monitor process stops being the monitor.
// Port of erts/emulator/beam/erl_process.c:14397-14400 (erts_continue_exit_process:
// erts_system_monitor_clear), OTP-29.1.1.
pub(crate) fn monitor_process_exited(process: &Process, pid: arinsal_sched::Pid) {
    let runtime = process.runtime;
    system_monitor_clear_receiver(runtime, pid);
}

/// `erts_system_monitor_clear` for the monitors whose receiver is `pid`.
// Port of erts/emulator/beam/erl_trace.c (erts_system_monitor_clear), OTP-29.1.1.
pub(crate) fn system_monitor_clear_receiver(
    runtime: &crate::process::Runtime,
    pid: arinsal_sched::Pid,
) {
    let Some(owned) = pid.to_term().and_then(|term| to_owned(term).ok()) else {
        return;
    };
    let mut changed = false;
    {
        let mut state = runtime.system_monitor.lock().unwrap();
        if state.as_ref().is_some_and(|state| state.receiver == owned) {
            *state = None;
            changed = true;
        }
    }
    {
        let mut sessions = runtime.session_monitors.lock().unwrap();
        let before = sessions.len();
        sessions.retain(|(_, state)| state.receiver != owned);
        changed |= sessions.len() != before;
    }
    if changed {
        refresh_system_monitor_flags(runtime);
    }
}

pub(crate) fn session_destroyed_runtime(runtime: &crate::process::Runtime, key: u64) {
    runtime
        .session_monitors
        .lock()
        .unwrap()
        .retain(|(owner, _)| *owner != key);
    refresh_system_monitor_flags(runtime);
}

/// Every active monitor: the legacy one and those of dynamic sessions.
fn monitor_states(runtime: &crate::process::Runtime) -> Vec<SystemMonitorState> {
    let mut states: Vec<_> = runtime
        .system_monitor
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .map(|mut state| {
            state.key = None;
            state
        })
        .collect();
    states.extend(
        runtime
            .session_monitors
            .lock()
            .unwrap()
            .iter()
            .map(|(key, state)| {
                let mut state = state.clone();
                state.key = Some(*key);
                state
            }),
    );
    states
}

fn refresh_system_monitor_flags(runtime: &crate::process::Runtime) {
    let mut flags = 0;
    for state in &monitor_states(runtime) {
        if matches!(
            state.options.get("large_heap"),
            Some(MonitorOption::Limit(_))
        ) {
            flags |= MONITOR_LARGE_HEAP;
        }
        if matches!(state.options.get("long_gc"), Some(MonitorOption::Limit(_))) {
            flags |= MONITOR_LONG_GC;
        }
        if matches!(
            state.options.get("long_schedule"),
            Some(MonitorOption::Limit(_))
        ) {
            flags |= MONITOR_LONG_SCHEDULE;
        }
        if matches!(
            state.options.get("busy_port"),
            Some(MonitorOption::Bool(true))
        ) {
            flags |= MONITOR_BUSY_PORT;
        }
        if matches!(
            state.options.get("busy_dist_port"),
            Some(MonitorOption::Bool(true))
        ) {
            flags |= MONITOR_BUSY_DIST_PORT;
        }
    }
    runtime.system_monitor_flags.store(flags, Ordering::Relaxed);
    // Port of erts/emulator/beam/erl_bif_trace.c:3453-3473 (set_sysmon_global_limit for
    // ERTS_SYSMON_LONG_SCHEDULE: the lowest enabled limit of all sessions, 0 when off),
    // OTP-29.1.1.
    let long_schedule = monitor_states(runtime)
        .iter()
        .filter_map(|state| match state.options.get("long_schedule") {
            Some(MonitorOption::Limit(limit)) if *limit != 0 => Some(*limit),
            _ => None,
        })
        .min()
        .unwrap_or(0);
    crate::raw::erl_process_ffi::erts_system_monitor_long_schedule
        .store(long_schedule, Ordering::Relaxed);
    // Port of erts/emulator/beam/erl_bif_trace.c:3501-3513 (set_sysmon_global_limit for
    // ERTS_SYSMON_LONG_MSGQ, the lowest enabled upper limit, and the highest lower limit,
    // -1 when off), OTP-29.1.1. A process notices the change at its next schedule-in.
    let queues = || {
        monitor_states(runtime).into_iter().filter_map(|state| {
            match state.options.get("long_message_queue") {
                Some(&MonitorOption::Queue(off, on)) => Some((off, on)),
                _ => None,
            }
        })
    };
    let long_msgq_on = queues()
        .map(|(_, on)| on)
        .filter(|on| *on != 0)
        .min()
        .unwrap_or(0);
    let long_msgq_off = queues()
        .map(|(off, _)| i64::try_from(off).unwrap_or(i64::MAX))
        .max()
        .unwrap_or(-1);
    crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on
        .store(long_msgq_on, Ordering::Relaxed);
    crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_off
        .store(long_msgq_off, Ordering::Relaxed);
    // Port of erl_gc.c:803 (`if (erts_system_monitor_long_gc)`), OTP-29.1.1.
    arinsal_term::set_gc_clock_for_long_gc(flags & MONITOR_LONG_GC != 0);
}

/// Emit the monitor events that are observable from the VM's collection hook.
// Port of erts/emulator/beam/erl_gc.c:904-920 and erl_trace.c:1604-1741, OTP-29.1.1.
pub(crate) fn after_collection(process: &mut Process, elapsed_nanoseconds: u64) {
    // Port of erl_gc.c:904-920: long_gc and large_heap are global flags tested
    // before any monitor state is touched.
    let runtime = process.runtime;
    if runtime.system_monitor_flags.load(Ordering::Relaxed) == 0 {
        return;
    }
    for state in monitor_states(runtime) {
        after_collection_one(process, elapsed_nanoseconds, &state);
    }
}

fn after_collection_one(
    process: &mut Process,
    elapsed_nanoseconds: u64,
    state: &SystemMonitorState,
) {
    let runtime = process.runtime;
    let flags = runtime.system_monitor_flags.load(Ordering::Relaxed);
    if flags == 0 {
        return;
    }
    let Some(pid) = process.self_pid() else {
        return;
    };
    let OwnedTerm::Pid {
        node,
        id: receiver_id,
        serial: receiver_generation,
        creation: 0,
    } = &state.receiver
    else {
        return;
    };
    if node != "nonode@nohost" {
        return;
    }
    let receiver = arinsal_sched::Pid::new(*receiver_id, *receiver_generation);
    let sizes = crate::natives::proc::monitor_heap_sizes(process);
    let mut events = Vec::new();
    if flags & MONITOR_LARGE_HEAP != 0
        && let Some(MonitorOption::Limit(limit)) = state.options.get("large_heap")
        // erl_gc.c: `size = HEAP_SIZE(p) + (OLD_HEND(p) - OLD_HEAP(p))`.
        && (sizes[1].1 + sizes[0].1) as u64 >= *limit
    {
        events.push(("large_heap", sizes.to_vec()));
    }
    if flags & MONITOR_LONG_GC != 0 {
        let delay = TEST_LONG_GC_SLEEP.load(Ordering::Relaxed);
        if delay != 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
    }
    let elapsed_ms = elapsed_nanoseconds / 1_000_000
        + if flags & MONITOR_LONG_GC != 0 {
            TEST_LONG_GC_SLEEP.load(Ordering::Relaxed)
        } else {
            0
        };
    if flags & MONITOR_LONG_GC != 0
        && elapsed_ms > 0
        && let Some(MonitorOption::Limit(limit)) = state.options.get("long_gc")
        && elapsed_ms > *limit
    {
        let mut values = vec![("timeout", elapsed_ms as usize)];
        values.extend(sizes);
        events.push(("long_gc", values));
    }
    for (kind, values) in events {
        send_system_monitor_event(process, runtime, pid, receiver, kind, values);
    }
}

fn send_system_monitor_event(
    process: &mut Process,
    runtime: &'static crate::process::Runtime,
    pid: arinsal_sched::Pid,
    receiver: arinsal_sched::Pid,
    kind: &str,
    values: Vec<(&str, usize)>,
) {
    let fields = values
        .into_iter()
        .map(|(name, value)| {
            OwnedTerm::tuple(vec![OwnedTerm::atom(name), OwnedTerm::Int(value as i64)])
        })
        .collect();
    let event = OwnedTerm::Tuple(vec![
        OwnedTerm::atom("monitor"),
        OwnedTerm::Pid {
            node: "nonode@nohost".into(),
            id: pid.number(),
            serial: pid.serial(),
            creation: 0,
        },
        OwnedTerm::atom(kind),
        OwnedTerm::list(fields),
    ]);
    if let Ok(term) = from_owned(
        &event,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    ) && let Ok(message) = Message::copy_from(term)
    {
        enqueue_sysmon(runtime, pid, receiver, message);
    }
}

/// Emit long-schedule events after a scheduler execution slice.
// Port of erts/emulator/beam/erl_trace.c:1510-1595, OTP-29.1.1.
/// Whether a long_schedule system monitor is active, so a schedule-in records its start time.
// Port of erts/emulator/beam/jit/arm/process_main.cpp:84-85,173-180 (start_time only set when
// erts_system_monitor_long_schedule != 0), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn long_schedule_monitored(process: &Process) -> bool {
    process.runtime.system_monitor_flags.load(Ordering::Relaxed) & MONITOR_LONG_SCHEDULE != 0
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn after_schedule(process: &mut Process, elapsed_nanoseconds: u64) {
    after_schedule_mfa(process, elapsed_nanoseconds, [None, None]);
}

/// The `{in, MFA}` / `{out, MFA}` of a long_schedule event: `undefined` without a function.
type ScheduleMfas = [Option<(&'static str, &'static str, u8)>; 2];

// Port of erts/emulator/beam/erl_trace.c:1528-1538 (monitor_long_schedule_proc: every
// session whose limit the time exceeds), OTP-29.1.1.
fn after_schedule_mfa(process: &mut Process, elapsed_nanoseconds: u64, mfas: ScheduleMfas) {
    let runtime = process.runtime;
    for state in monitor_states(runtime) {
        after_schedule_one(process, elapsed_nanoseconds, &state, mfas);
    }
}

/// `erts_timestamp_millis()`: milliseconds of the OS monotonic clock, without time correction.
// Port of erts/emulator/beam/utils.c:3372 (erts_timestamp_millis with
// ERTS_HAVE_OS_MONOTONIC_TIME_SUPPORT: ERTS_MONOTONIC_TO_MSEC(erts_os_monotonic_time())),
// OTP-29.1.1.
pub(crate) fn erts_timestamp_millis() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (now.tv_sec as u64) * 1000 + (now.tv_nsec as u64) / 1_000_000
}

/// `check_monitor_long_schedule(c_p, start_time, start_time_i)`: report a slice that ran
/// longer than the lowest `long_schedule` limit; each session then tests its own limit.
// Port of erts/emulator/beam/beam_common.c:347-356 (check_monitor_long_schedule), OTP-29.1.1.
pub(crate) fn check_monitor_long_schedule(
    process: &mut Process,
    start_time: u64,
    start_time_i: usize,
    i: usize,
) {
    let diff = erts_timestamp_millis() as i64 - start_time as i64;
    if diff > 0
        && diff as u64
            > crate::raw::erl_process_ffi::erts_system_monitor_long_schedule.load(Ordering::Relaxed)
    {
        // `erts_find_function_from_pc(start_time_i)` and `erts_find_function_from_pc(c_p->i)`.
        let mfa = |pc: usize| {
            crate::beam_ranges::erts_find_function_from_pc(pc).map(|mfa| {
                let (module, function, arity) = crate::native_bridge::mfa_names(mfa);
                (module, function, arity as u8)
            })
        };
        let mfas = [mfa(start_time_i), mfa(i)];
        after_schedule_mfa(process, diff as u64 * 1_000_000, mfas);
    }
}

fn after_schedule_one(
    process: &mut Process,
    elapsed_nanoseconds: u64,
    state: &SystemMonitorState,
    [mfa_in, mfa_out]: ScheduleMfas,
) {
    let runtime = process.runtime;
    let flags = runtime.system_monitor_flags.load(Ordering::Relaxed);
    if flags & MONITOR_LONG_SCHEDULE == 0 {
        return;
    }
    let Some(pid) = process.self_pid() else {
        return;
    };
    let Some(MonitorOption::Limit(limit)) = state.options.get("long_schedule") else {
        return;
    };
    let elapsed_ms = elapsed_nanoseconds / 1_000_000;
    if elapsed_ms <= *limit {
        return;
    }
    let OwnedTerm::Pid {
        node,
        id: receiver_id,
        serial: receiver_generation,
        creation: 0,
    } = &state.receiver
    else {
        return;
    };
    if node != "nonode@nohost" {
        return;
    }
    let receiver = arinsal_sched::Pid::new(*receiver_id, *receiver_generation);
    if let Some(message) = long_schedule_message(pid, elapsed_ms, [mfa_in, mfa_out]) {
        enqueue_sysmon(runtime, pid, receiver, message);
    }
}

/// Build a long-schedule event in the system-message heap fragment.
// Port of erts/emulator/beam/erl_trace.c:1477-1528 (monitor_long_schedule_proc_session), OTP-29.1.1.
fn long_schedule_message(
    pid: arinsal_sched::Pid,
    elapsed_ms: u64,
    [mfa_in, mfa_out]: ScheduleMfas,
) -> Option<Message> {
    let words = 20
        + usize::from(mfa_in.is_some()) * 4
        + usize::from(mfa_out.is_some()) * 4
        + usize::from(elapsed_ms > arinsal_term::MAX_SMALL as u64) * 2;
    let pid = pid.to_term()?;
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(words);
    let mut builder = TermBuilder::new(&mut heap);
    let timeout = builder.int_from_u64(elapsed_ms);
    let in_mfa = match mfa_in {
        Some((module, function, arity)) => {
            let module = Term::atom(global_atoms().intern(module).ok()?);
            let function = Term::atom(global_atoms().intern(function).ok()?);
            builder.tuple3(module, function, Term::small(i64::from(arity))?)
        }
        None => Term::atom(arinsal_term::atoms::UNDEFINED),
    };
    let out_mfa = match mfa_out {
        Some((module, function, arity)) => {
            let module = Term::atom(global_atoms().intern(module).ok()?);
            let function = Term::atom(global_atoms().intern(function).ok()?);
            builder.tuple3(module, function, Term::small(i64::from(arity))?)
        }
        None => Term::atom(arinsal_term::atoms::UNDEFINED),
    };
    let timeout = builder.tuple2(Term::atom(arinsal_term::atoms::TIMEOUT), timeout);
    let in_term = builder.tuple2(Term::atom(arinsal_term::atoms::IN), in_mfa);
    let out_term = builder.tuple2(Term::atom(arinsal_term::atoms::OUT), out_mfa);
    let list = builder.cons(out_term, Term::NIL);
    let list = builder.cons(in_term, list);
    let list = builder.cons(timeout, list);
    let message = builder
        .tuple(&[
            Term::atom(arinsal_term::atoms::MONITOR),
            pid,
            Term::atom(arinsal_term::atoms::LONG_SCHEDULE),
            list,
        ])
        .ok()?;
    debug_assert_eq!(heap.len(), words);
    Some(Message::from_heap_block(message, heap))
}

/// Emit a long-schedule event for a port task that ran longer than the monitor limit.
// Port of erts/emulator/beam/erl_trace.c:1591 (monitor_long_schedule_port), OTP-29.1.1.
/// Whether a `long_schedule` system monitor is on.
pub(crate) fn runtime_long_schedule_monitored(runtime: &crate::process::Runtime) -> bool {
    runtime.system_monitor_flags.load(Ordering::Relaxed) & MONITOR_LONG_SCHEDULE != 0
}

pub(crate) fn after_port_task(
    runtime: &'static crate::process::Runtime,
    port: Term,
    from: arinsal_sched::Pid,
    operation: &str,
    elapsed_nanoseconds: u64,
) {
    if runtime.system_monitor_flags.load(Ordering::Relaxed) & MONITOR_LONG_SCHEDULE == 0 {
        return;
    }
    let Ok(port) = to_owned(port) else {
        return;
    };
    for state in monitor_states(runtime) {
        let Some(MonitorOption::Limit(limit)) = state.options.get("long_schedule") else {
            continue;
        };
        let elapsed_ms = elapsed_nanoseconds / 1_000_000;
        if elapsed_ms <= *limit {
            continue;
        }
        let OwnedTerm::Pid {
            node,
            id: receiver_id,
            serial: receiver_generation,
            creation: 0,
        } = &state.receiver
        else {
            continue;
        };
        if node != "nonode@nohost" {
            continue;
        }
        let receiver = arinsal_sched::Pid::new(*receiver_id, *receiver_generation);
        let event = OwnedTerm::Tuple(vec![
            OwnedTerm::atom("monitor"),
            port.clone(),
            OwnedTerm::atom("long_schedule"),
            OwnedTerm::list(vec![
                OwnedTerm::tuple(vec![
                    OwnedTerm::atom("timeout"),
                    OwnedTerm::Int(elapsed_ms as i64),
                ]),
                OwnedTerm::tuple(vec![OwnedTerm::atom("port_op"), OwnedTerm::atom(operation)]),
            ]),
        ]);
        let mut heap = ProcessHeap::with_words(64);
        if let Ok(term) = from_owned(&event, &mut heap)
            && let Ok(message) = Message::copy_from(term)
        {
            enqueue_sysmon(runtime, from, receiver, message);
        }
    }
}

/// `erts_chk_sys_mon_long_msgq_on`: after messages joined the message queue.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1978-1985 (erts_chk_sys_mon_long_msgq_on),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_chk_sys_mon_long_msgq_on(process: &mut Process) {
    if process.inbox.flags() & FS_MON_MSGQ_LEN_HIGH != 0
        && process.inbox.len() as u64
            >= crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed)
    {
        monitor_long_msgq_on(process);
    }
}

/// `erts_chk_sys_mon_long_msgq_off`: after messages left the message queue.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1987-1994 (erts_chk_sys_mon_long_msgq_off),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_chk_sys_mon_long_msgq_off(process: &mut Process) {
    if process.inbox.flags() & FS_MON_MSGQ_LEN_LOW != 0
        && process.inbox.len() as i64
            <= crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_off
                .load(Ordering::Relaxed)
    {
        monitor_long_msgq_off(process);
    }
}

/// The long_message_queue part of the schedule-in: without any limit drop every low session
/// and `FS_MON_MSGQ_LEN_HIGH`; with one, forget the low sessions whose limit is gone and
/// check the upper limits again at the next growth of the queue.
// Port of erts/emulator/beam/erl_process.c:10195-10204 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn schedule_in_long_msgq(process: &mut Process) {
    if crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed) == 0 {
        erts_clear_all_msgq_low_sessions(process);
        *process.inbox.flags_mut() &= !FS_MON_MSGQ_LEN_HIGH;
    } else {
        if process.inbox.flags() & FS_MON_MSGQ_LEN_LOW != 0 {
            erts_consolidate_all_msgq_low_sessions(process);
        }
        *process.inbox.flags_mut() |= FS_MON_MSGQ_LEN_HIGH;
    }
}

/// `ErtsSysMonMsgqLow`, the `ERTS_PSD_SYSMON_MSGQ_LEN_LOW` data: the trace sessions (by key,
/// `None` for session 0) for which the process reached the upper limit and is on its way
/// down to the lower one, newest first.
// Port of erts/emulator/beam/erl_trace.c:1763-1772 (ErtsSysMonMsgqLow), OTP-29.1.1.
pub(crate) struct ErtsSysMonMsgqLow {
    session_weak_ids: Vec<Option<u64>>,
}

// Port of erts/emulator/beam/erl_trace.c:1774-1789 (get_msgq_low_session), OTP-29.1.1.
fn get_msgq_low_session(process: &Process, session: Option<u64>) -> bool {
    let that: Option<&ErtsSysMonMsgqLow> = crate::proc_create::raw::erts_psd_get(
        &process.psd,
        crate::proc_create::raw::ERTS_PSD_SYSMON_MSGQ_LEN_LOW,
    );
    debug_assert_eq!(
        that.is_some(),
        process.inbox.flags() & FS_MON_MSGQ_LEN_LOW != 0
    );
    that.is_some_and(|that| that.session_weak_ids.contains(&session))
}

// Port of erts/emulator/beam/erl_trace.c:1791-1809 (add_msgq_low_session), OTP-29.1.1.
fn add_msgq_low_session(process: &mut Process, session: Option<u64>) {
    match crate::proc_create::raw::erts_psd_get_mut::<ErtsSysMonMsgqLow>(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_SYSMON_MSGQ_LEN_LOW,
    ) {
        Some(that) => that.session_weak_ids.insert(0, session),
        None => {
            crate::proc_create::raw::erts_psd_set(
                &mut process.psd,
                crate::proc_create::raw::ERTS_PSD_SYSMON_MSGQ_LEN_LOW,
                Some(Box::new(ErtsSysMonMsgqLow {
                    session_weak_ids: vec![session],
                })),
            );
        }
    }
    *process.inbox.flags_mut() |= FS_MON_MSGQ_LEN_LOW;
}

// Port of erts/emulator/beam/erl_trace.c:1811-1835 (remove_msgq_low_session), OTP-29.1.1.
fn remove_msgq_low_session(process: &mut Process, session: Option<u64>) {
    let that = crate::proc_create::raw::erts_psd_get_mut::<ErtsSysMonMsgqLow>(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_SYSMON_MSGQ_LEN_LOW,
    )
    .expect("a low session is in the list");
    that.session_weak_ids.retain(|id| *id != session);
    if that.session_weak_ids.is_empty() {
        erts_clear_all_msgq_low_sessions(process);
    }
}

/// `erts_clear_all_msgq_low_sessions`.
// Port of erts/emulator/beam/erl_trace.c:1837-1848 (erts_clear_all_msgq_low_sessions),
// OTP-29.1.1.
fn erts_clear_all_msgq_low_sessions(process: &mut Process) {
    drop(crate::proc_create::raw::erts_psd_set::<ErtsSysMonMsgqLow>(
        &mut process.psd,
        crate::proc_create::raw::ERTS_PSD_SYSMON_MSGQ_LEN_LOW,
        None,
    ));
    *process.inbox.flags_mut() &= !FS_MON_MSGQ_LEN_LOW;
}

/// Drop the low sessions whose session is gone or no longer monitors long message queues.
// Port of erts/emulator/beam/erl_trace.c:1850-1876 (erts_consolidate_all_msgq_low_sessions),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn erts_consolidate_all_msgq_low_sessions(process: &mut Process) {
    let Some(that) = crate::proc_create::raw::erts_psd_get::<ErtsSysMonMsgqLow>(
        &process.psd,
        crate::proc_create::raw::ERTS_PSD_SYSMON_MSGQ_LEN_LOW,
    ) else {
        return;
    };
    let sessions = that.session_weak_ids.clone();
    let states = monitor_states(process.runtime);
    for session in sessions {
        let enabled = states.iter().any(|state| {
            state.key == session
                && matches!(
                    state.options.get("long_message_queue"),
                    Some(MonitorOption::Queue(_, _))
                )
        });
        if !enabled {
            remove_msgq_low_session(process, session);
        }
    }
}

/// `monitor_long_msgq_on`: the queue grew past the lowest upper limit; report it to every
/// session whose upper limit is reached and that is not yet waiting for the lower one.
// Port of erts/emulator/beam/erl_trace.c:1878-1902 (monitor_long_msgq_on), OTP-29.1.1.
#[cold]
#[inline(never)]
fn monitor_long_msgq_on(process: &mut Process) {
    *process.inbox.flags_mut() &= !FS_MON_MSGQ_LEN_HIGH;
    for state in monitor_states(process.runtime) {
        let Some(&MonitorOption::Queue(_, on)) = state.options.get("long_message_queue") else {
            continue;
        };
        if get_msgq_low_session(process, state.key) {
            // The upper limit of this session is already reached.
            continue;
        }
        if process.inbox.len() as u64 >= on {
            monitor_long_msgq_event(process, &state, true);
            add_msgq_low_session(process, state.key);
        } else {
            // Still a session with a limit not reached.
            *process.inbox.flags_mut() |= FS_MON_MSGQ_LEN_HIGH;
        }
    }
}

/// `monitor_long_msgq_off`: the queue shrank to the highest lower limit; report it to every
/// session waiting for its lower limit that is reached.
// Port of erts/emulator/beam/erl_trace.c:1904-1928 (monitor_long_msgq_off), OTP-29.1.1.
#[cold]
#[inline(never)]
fn monitor_long_msgq_off(process: &mut Process) {
    for state in monitor_states(process.runtime) {
        if !get_msgq_low_session(process, state.key) {
            // The upper limit of this session is not reached.
            continue;
        }
        match state.options.get("long_message_queue") {
            Some(&MonitorOption::Queue(off, _)) => {
                if process.inbox.len() as u64 <= off {
                    monitor_long_msgq_event(process, &state, false);
                    remove_msgq_low_session(process, state.key);
                    *process.inbox.flags_mut() |= FS_MON_MSGQ_LEN_HIGH;
                }
            }
            // Disabled.
            _ => remove_msgq_low_session(process, state.key),
        }
    }
}

/// `monitor_generic(p, am_long_message_queue, value, session)`.
// Port of erts/emulator/beam/erl_trace.c (monitor_generic), OTP-29.1.1.
fn monitor_long_msgq_event(process: &mut Process, state: &SystemMonitorState, value: bool) {
    let runtime = process.runtime;
    let Some(pid) = process.self_pid() else {
        return;
    };
    let OwnedTerm::Pid {
        node,
        id: receiver_id,
        serial: receiver_generation,
        creation: 0,
    } = &state.receiver
    else {
        return;
    };
    if node != "nonode@nohost" {
        return;
    }
    let receiver = arinsal_sched::Pid::new(*receiver_id, *receiver_generation);
    let event = OwnedTerm::Tuple(vec![
        OwnedTerm::atom("monitor"),
        OwnedTerm::Pid {
            node: "nonode@nohost".into(),
            id: pid.number(),
            serial: pid.serial(),
            creation: 0,
        },
        OwnedTerm::atom("long_message_queue"),
        OwnedTerm::atom(if value { "true" } else { "false" }),
    ]);
    if let Ok(term) = from_owned(
        &event,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    ) && let Ok(message) = Message::copy_from(term)
    {
        enqueue_sysmon(runtime, pid, receiver, message);
    }
}

/// Emit the event when a sender is suspended on a busy local port.
// Port of erts/emulator/beam/erl_process.c:9396-9397 and erl_trace.c:1928-1937, OTP-29.1.1.
pub(crate) fn notify_busy_port(process: &Process, sender: arinsal_sched::Pid, port_id: u64) {
    let runtime = process.runtime;
    for state in monitor_states(runtime) {
        notify_busy_port_one(process, sender, port_id, &state);
    }
}

fn notify_busy_port_one(
    process: &Process,
    sender: arinsal_sched::Pid,
    port_id: u64,
    state: &SystemMonitorState,
) {
    let runtime = process.runtime;
    if runtime.system_monitor_flags.load(Ordering::Relaxed) & MONITOR_BUSY_PORT == 0 {
        return;
    }
    if !matches!(
        state.options.get("busy_port"),
        Some(MonitorOption::Bool(true))
    ) {
        return;
    }
    let OwnedTerm::Pid {
        node,
        id: receiver_id,
        serial: receiver_generation,
        creation: 0,
    } = &state.receiver
    else {
        return;
    };
    if node != "nonode@nohost" {
        return;
    }
    let receiver = arinsal_sched::Pid::new(*receiver_id, *receiver_generation);
    let Some(port) = Term::port(port_id) else {
        return;
    };
    let mut heap = arinsal_term::ProcessHeap::with_words(16);
    let Ok(event) = TermBuilder::new(&mut heap).tuple(&[
        Term::atom(arinsal_term::atoms::MONITOR),
        sender.to_term().unwrap_or(Term::NIL),
        Term::atom(arinsal_term::atoms::BUSY_PORT),
        port,
    ]) else {
        return;
    };
    if let Ok(message) = Message::copy_from(event) {
        enqueue_sysmon(runtime, sender, receiver, message);
    }
}

/// The controller of a busy distribution entry, the `spec` of a `busy_dist_port` event: a port
/// or, for a process controller, its pid (`dep->cid`).
#[derive(Clone, Copy, Debug)]
pub(crate) enum DistCid {
    Port(u64),
    Pid(arinsal_sched::Pid),
}

/// Emit the event when a sender is suspended on a busy distribution entry.
// Port of erts/emulator/beam/erl_trace.c:1942-1948 (monitor_busy_dist_port), OTP-29.1.1.
pub(crate) fn monitor_busy_dist_port(process: &Process, sender: arinsal_sched::Pid, spec: DistCid) {
    let runtime = process.runtime;
    for state in monitor_states(runtime) {
        monitor_busy_dist_port_one(process, sender, spec, &state);
    }
}

fn monitor_busy_dist_port_one(
    process: &Process,
    sender: arinsal_sched::Pid,
    spec: DistCid,
    state: &SystemMonitorState,
) {
    let runtime = process.runtime;
    if runtime.system_monitor_flags.load(Ordering::Relaxed) & MONITOR_BUSY_DIST_PORT == 0 {
        return;
    }
    if !matches!(
        state.options.get("busy_dist_port"),
        Some(MonitorOption::Bool(true))
    ) {
        return;
    }
    let OwnedTerm::Pid {
        node,
        id: receiver_id,
        serial: receiver_generation,
        creation: 0,
    } = &state.receiver
    else {
        return;
    };
    if node != "nonode@nohost" {
        return;
    }
    let receiver = arinsal_sched::Pid::new(*receiver_id, *receiver_generation);
    let mut heap = arinsal_term::ProcessHeap::with_words(16);
    let event = OwnedTerm::Tuple(vec![
        OwnedTerm::atom("monitor"),
        OwnedTerm::Pid {
            node: "nonode@nohost".into(),
            id: sender.number(),
            serial: sender.serial(),
            creation: 0,
        },
        OwnedTerm::atom("busy_dist_port"),
        match spec {
            DistCid::Port(port_id) => OwnedTerm::Port {
                node: "nonode@nohost".into(),
                id: port_id,
                creation: 0,
            },
            DistCid::Pid(cid) => OwnedTerm::Pid {
                node: "nonode@nohost".into(),
                id: cid.number(),
                serial: cid.serial(),
                creation: 0,
            },
        },
    ]);
    if let Ok(term) = from_owned(&event, &mut arinsal_term::ProcessHeapHandle(&mut heap))
        && let Ok(message) = Message::copy_from(term)
    {
        enqueue_sysmon(runtime, sender, receiver, message);
    }
}

fn badarg() -> VmError {
    // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1,
    // erts_debug_set_internal_state_2), OTP-29.1.1: BIF_ERROR(p, BADARG).
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
}

fn undef() -> VmError {
    // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1,
    // erts_debug_set_internal_state_2), OTP-29.1.1: BIF_ERROR(p, EXC_UNDEF).
    VmError::Freason(arinsal_term::exc::EXC_UNDEF)
}

fn arg_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|text| text.to_string())
}

fn int(process: &mut Process, value: usize) -> Term {
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .int_from_i128(value as i128)
}

fn list(process: &mut Process, values: &[Term]) -> Result<Term, VmError> {
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .list_from_iter(values.iter().copied())
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
}

fn tuple(process: &mut Process, values: &[Term]) -> Result<Term, VmError> {
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .tuple(values)
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
}

fn scheduler_type_atom(kind: SchedulerType) -> Term {
    Term::atom(match kind {
        SchedulerType::Normal => arinsal_term::atoms::NORMAL,
        SchedulerType::DirtyCpu => arinsal_term::atoms::DIRTY_CPU,
        SchedulerType::DirtyIo => arinsal_term::atoms::DIRTY_IO,
    })
}

/// Port of erts/emulator/beam/beam_debug.c:1474 (ms_wait), OTP-29.1.1.
fn ms_wait(milliseconds: i64, busy: bool) {
    let deadline = Instant::now() + Duration::from_millis(milliseconds.max(0) as u64);
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if busy {
            std::thread::yield_now();
        } else {
            std::thread::sleep(deadline - now);
        }
    }
}

/// What `dirty_test` needs from the real process; on a dirty scheduler it runs as a
/// dirty job, like erts runs it on a shadow process.
struct DirtyTestEnv {
    pid: Pid,
    scheduler: Option<std::sync::Arc<arinsal_sched::Scheduler<Process>>>,
}

/// Port of erts/emulator/beam/beam_debug.c:1431 (dirty_send_message), OTP-29.1.1.
fn dirty_send_message(env: &DirtyTestEnv, heap: &mut ProcessHeap, to: Term, tag: Term) {
    let (Some(to), Some(scheduler), Some(me)) = (
        Pid::from_term(to),
        env.scheduler.as_ref(),
        env.pid.to_term(),
    ) else {
        return;
    };
    let Ok(message) =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(heap)).tuple(&[tag, me])
    else {
        return;
    };
    if let Ok(message) = Message::copy_from(message) {
        let _ = scheduler.send(env.pid, to, message);
    }
}

/// Port of erts/emulator/beam/beam_debug.c:1248-1428 (dirty_test), OTP-29.1.1.
fn dirty_test_body(
    env: &DirtyTestEnv,
    heap: &mut ProcessHeap,
    busy: bool,
    operation: Term,
    value: Term,
) -> Result<Term, &'static str> {
    let system_limit = |_| "system_limit";
    match arg_name(operation).as_deref() {
        Some("scheduler") if value == Term::atom(arinsal_term::atoms::TYPE) => {
            Ok(scheduler_type_atom(arinsal_sched::current_scheduler_type()))
        }
        Some("error") => match arg_name(value).as_deref() {
            Some("notsup") => Err("notsup"),
            Some("undef") => Err("undef"),
            Some("badarith") => Err("badarith"),
            Some("noproc") => Err("noproc"),
            Some("system_limit") => Err("system_limit"),
            _ => Err("badarg"),
        },
        Some("copy") => {
            let mut copies = Vec::with_capacity(1000);
            for _ in 0..1000 {
                copies.push(
                    copy_term(value, &mut arinsal_term::ProcessHeapHandle(heap))
                        .map_err(system_limit)?,
                );
            }
            TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(heap))
                .list_from_iter(copies.iter().copied())
                .map_err(system_limit)
        }
        Some("send") => {
            dirty_send_message(env, heap, value, Term::atom(arinsal_term::atoms::OK));
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        Some("wait") => {
            let milliseconds = value.as_small().ok_or("badarg")?;
            ms_wait(milliseconds, busy);
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        Some("reschedule") => {
            let rounds = value
                .as_small()
                .filter(|rounds| *rounds >= 0)
                .ok_or("badarg")?;
            if rounds % 2 != 0 {
                return Err("badarg");
            }
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        Some("ready_wait6_done") => {
            dirty_send_message(env, heap, value, crate::atom_cache::put("ready"));
            ms_wait(6_000, false);
            dirty_send_message(env, heap, value, crate::atom_cache::put("done"));
            Ok(Term::atom(arinsal_term::atoms::OK))
        }
        Some(op @ ("alive_waitexiting" | "alive_waitexitingonly")) => {
            let dirty_io = arinsal_sched::current_scheduler_type() == SchedulerType::DirtyIo;
            if crate::dirty::current_process_exiting() {
                return Err("badarg");
            }
            dirty_send_message(env, heap, value, Term::atom(arinsal_term::atoms::ALIVE));
            // Wait until dead.
            while !crate::dirty::current_process_exiting() {
                if dirty_io {
                    ms_wait(100, false);
                } else {
                    std::thread::yield_now();
                }
            }
            if op == "alive_waitexitingonly" {
                return Ok(Term::atom(arinsal_term::atoms::OK));
            }
            ms_wait(1000, false);
            // Should still be able to allocate memory: a 9999-digit bignum of 4711 digits.
            let big = BigInt::from_digits(vec![4711; 9_999], false);
            let big = from_owned(
                &OwnedTerm::BigInt(big),
                &mut arinsal_term::ProcessHeapHandle(heap),
            )
            .map_err(system_limit)?;
            TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(heap))
                .tuple(&[Term::atom(arinsal_term::atoms::OK), big])
                .map_err(system_limit)
        }
        _ => Err("badarg"),
    }
}

/// `BIF_TRAP_EXPORT(bif)->info.mfa`.
fn trap_export_mfa(function: &str, arity: u32) -> &'static arinsal_term::ErtsCodeMfa {
    let arity = u8::try_from(arity).expect("erts_debug trap BIF arity fits bif.tab");
    let bif = arinsal_spec::bif_lookup("erts_debug", function, arity)
        .expect("erts_debug dirty BIF in bif.tab");
    crate::bif_table::trap_export(usize::from(bif.index)).mfa()
}

/// `BIF_ERROR(c_p, freason)` for the reason a `dirty_test` body failed with.
fn dirty_test_error(c_p: *mut ProcessHeader, reason: &'static str) -> u64 {
    use arinsal_term::exc;
    let freason = match reason {
        "notsup" => exc::EXC_NOTSUP,
        "undef" => exc::EXC_UNDEF,
        "badarith" => exc::EXC_BADARITH,
        // error.h: EXC_NOPROC = (13 << EXC_OFFSET) | EXC_ERROR.
        "noproc" => (13 << exc::EXC_OFFSET) | exc::EXC_ERROR,
        "system_limit" => exc::EXC_SYSTEM_LIMIT,
        _ => exc::EXC_BADARG,
    };
    crate::natives::bif::bif_error(c_p, freason)
}

/// erts_debug:dirty/3 executes on a normal scheduler.
// Port of erts/emulator/beam/beam_debug.c:1190 (erts_debug_dirty_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dirty_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let [kind, arg1, arg2] = crate::bif_table::bif_args::<3>(reg);
    let mfa = trap_export_mfa("dirty", 3);
    let (sched_type, bif, function): (_, crate::bif_table::Bif, _) = match arg_name(kind).as_deref()
    {
        Some("normal") => return dirty_test(c_p, reg, "normal", arg1, arg2, i),
        Some("dirty_cpu") => (SchedulerType::DirtyCpu, erts_debug_dirty_cpu_2, "dirty_cpu"),
        Some("dirty_io") => (SchedulerType::DirtyIo, erts_debug_dirty_io_2, "dirty_io"),
        _ => return crate::natives::bif::bif_badarg(c_p),
    };
    let argv = [arg1, arg2];
    crate::natives::bif::erts_schedule_bif(
        c_p,
        reg,
        argv.as_ptr(),
        argv.len(),
        i,
        mfa,
        bif,
        sched_type,
        (
            crate::atom_cache::put("erts_debug"),
            crate::atom_cache::put(function),
        ),
        2,
    )
}

/// `erts_debug:dirty_cpu/2`.
// Port of erts/emulator/beam/beam_debug.c:1371 (erts_debug_dirty_cpu_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dirty_cpu_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    dirty_test(c_p, reg, "dirty_cpu", arg1, arg2, i)
}

/// `erts_debug:dirty_io/2`.
// Port of erts/emulator/beam/beam_debug.c:1377 (erts_debug_dirty_io_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dirty_io_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    dirty_test(c_p, reg, "dirty_io", arg1, arg2, i)
}

/// Port of erts/emulator/beam/beam_debug.c:1230 (dirty_test), OTP-29.1.1. `c_p` is the process
/// on a normal scheduler, the dirty shadow process on a dirty one.
fn dirty_test(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    kind: &'static str,
    arg1: Term,
    arg2: Term,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    if arg_name(arg1).as_deref() == Some("reschedule") {
        // Reschedule operation after decrement of two until we reach zero. Switch between
        // dirty scheduler types when 'n' is evenly divided by 4. If the initial value wasn't
        // evenly dividable by 2, throw badarg exception.
        let Some(n) = arg2.as_small().filter(|n| *n >= 0) else {
            return crate::natives::bif::bif_badarg(c_p);
        };
        if n == 0 {
            return crate::native_hooks::raw(Term::atom(arinsal_term::atoms::OK));
        }
        let eint = Term::small(n - 2).expect("reschedule count stays a small integer");
        let next_type = if n % 4 != 0 {
            kind
        } else {
            match kind {
                "dirty_cpu" => "dirty_io",
                "dirty_io" => "normal",
                _ => "dirty_cpu",
            }
        };
        let (argv, function, arity, bif, sched_type): (Vec<Term>, _, _, crate::bif_table::Bif, _) =
            match next_type {
                "dirty_io" => (
                    vec![arg1, eint],
                    "dirty_io",
                    2,
                    erts_debug_dirty_io_2,
                    SchedulerType::DirtyIo,
                ),
                "dirty_cpu" => (
                    vec![arg1, eint],
                    "dirty_cpu",
                    2,
                    erts_debug_dirty_cpu_2,
                    SchedulerType::DirtyCpu,
                ),
                _ => (
                    vec![Term::atom(arinsal_term::atoms::NORMAL), arg1, eint],
                    "dirty",
                    3,
                    erts_debug_dirty_3,
                    SchedulerType::Normal,
                ),
            };
        return crate::natives::bif::erts_schedule_bif(
            c_p,
            reg,
            argv.as_ptr(),
            argv.len(),
            i,
            trap_export_mfa(function, arity),
            bif,
            sched_type,
            (
                crate::atom_cache::put("erts_debug"),
                crate::atom_cache::put(function),
            ),
            arity as i32,
        );
    }
    let scheduler = process.runtime.scheduler_arc().ok();
    // `sproc->next` is the real process (`erts_debug_dirty` calls execution_state).
    let pid = crate::erl_nfunc_sched::shadow_next(process)
        .and_then(crate::raw::dirty_shadow::ProcessLink::pid)
        .or_else(|| process.self_pid());
    let Some(pid) = pid else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let env = DirtyTestEnv { pid, scheduler };
    match dirty_test_body(&env, &mut process.heap, kind == "dirty_cpu", arg1, arg2) {
        Ok(value) => crate::native_hooks::raw(value),
        Err(reason) => dirty_test_error(c_p, reason),
    }
}

/// `erts_debug:flat_size/1`.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_flat_size_1), OTP-29.1.1.
pub(crate) extern "C" fn flat_size_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::raw(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .int_from_u64(arinsal_term::flat_size(term) as u64),
    )
}

/// `erts_debug:same/2`.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_same_2), OTP-29.1.1.
pub(crate) extern "C" fn same_2(_c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [left, right] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::raw(Term::atom(if left == right {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    }))
}

/// Port of erts/emulator/beam/erl_bif_info.c:5678-5728, OTP-29.1.1.
pub(crate) fn gather_allocator_info(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    arg: Term,
    carrier: bool,
) -> Result<Term, VmError> {
    const ALLOCATORS: [&str; 10] = [
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
    ];
    let owned_arg = to_owned(arg).map_err(|_| badarg())?;
    let OwnedTerm::Tuple(fields) = &owned_arg else {
        return Err(badarg());
    };
    if fields.len() != 6 {
        return Err(badarg());
    }
    let OwnedTerm::Atom(allocator) = &fields[0] else {
        return Err(badarg());
    };
    if !ALLOCATORS.contains(&allocator.as_str()) {
        return Err(badarg());
    }
    let (Some(aux_id), Some(width), Some(start), Some(_flags)) = (
        owned_signed(&fields[1]),
        owned_signed(&fields[2]),
        owned_signed(&fields[3]),
        owned_signed(&fields[4]),
    ) else {
        return Err(badarg());
    };
    if !(0..11).contains(&aux_id) || !(1..=32).contains(&width) || start < 1 {
        return Err(badarg());
    }
    let OwnedTerm::Ref { .. } = &fields[5] else {
        return Err(badarg());
    };
    let reference = from_owned(
        &fields[5],
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
    let message = if carrier {
        // OTP's default ETS allocator has no carrier records on this host.
        tuple(process, &[reference, Term::NIL])?
    } else {
        tuple(process, &[reference, Term::small(0).unwrap(), Term::NIL])?
    };
    if let Some(receiver) = ctx.pid().to_term() {
        let _ = process.send_message(receiver, message);
    }
    Ok(Term::small(1).unwrap())
}

fn owned_signed(value: &OwnedTerm) -> Option<i64> {
    match value {
        OwnedTerm::Int(value) => Some(*value),
        OwnedTerm::BigInt(value) => value.to_i64(),
        _ => None,
    }
}

fn internal_state_tuple_get(
    _vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    selector: Term,
) -> Result<Option<Term>, VmError> {
    if let Some(fields) = term_sequence(selector)
        && let [name, value] = fields.as_slice()
        && name.as_atom().and_then(|name| global_atoms().text(name)) == Some("atom")
    {
        // Port of erts/emulator/beam/erl_bif_info.c:4842-4855
        // (erts_debug_get_internal_state_1, {atom, Ix}), OTP-29.1.1.
        let Some(index) = crate::natives::raw::integer(*value)
            .and_then(|value| value.to_u64())
            .and_then(|value| usize::try_from(value).ok())
        else {
            return Err(badarg());
        };
        let table = global_atoms();
        while index >= table.len() {
            let size = table.len();
            let name = format!("am{size:x}");
            table
                .intern(&name)
                .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
        }
        let index = u32::try_from(index).map_err(|_| badarg())?;
        return Ok(Some(Term::atom(arinsal_term::Atom(index))));
    }
    if let Some(fields) = term_sequence(selector)
        && let [name, value] = fields.as_slice()
        && name.as_atom().and_then(|name| global_atoms().text(name)) == Some("internal_hash")
    {
        // Port of erts/emulator/beam/erl_bif_info.c:4834-4835, OTP-29.1.1.
        let hash = OwnedTerm::BigInt(BigInt::from(arinsal_term::internal_hash(*value)));
        return from_owned(
            &hash,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map(Some)
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT));
    }
    if let Some(fields) = term_sequence(selector)
        && let [name, term, opts] = fields.as_slice()
        && name.as_atom().and_then(|name| global_atoms().text(name)) == Some("term_to_binary")
    {
        // Port of erts/emulator/beam/erl_bif_info.c:4920-4921, OTP-29.1.1.
        return crate::natives::external::erts_debug_term_to_binary(process, *term, *opts)
            .map(Some);
    }
    let Ok(owned) = to_owned(selector) else {
        return Ok(None);
    };
    let OwnedTerm::Tuple(fields) = &owned else {
        return Ok(None);
    };
    if let [
        OwnedTerm::Atom(name),
        OwnedTerm::Atom(correction),
        OwnedTerm::Atom(mode),
    ] = fields.as_slice()
        && name == "check_time_config"
    {
        let valid_correction = matches!(correction.as_str(), "true" | "false");
        let valid_mode = matches!(
            mode.as_str(),
            "no_time_warp" | "single_time_warp" | "multi_time_warp"
        );
        return Ok((valid_correction && valid_mode).then(|| Term::atom(arinsal_term::atoms::TRUE)));
    }
    if let [OwnedTerm::Atom(name), first, second] = fields.as_slice()
        && name == "make_unique_integer"
    {
        let (Some(first), Some(second)) = (owned_uint(first), owned_uint(second)) else {
            return Err(badarg());
        };
        let value = BigInt::from(arinsal_sched::unique::debug_make_unique_integer(
            first, second,
        ));
        return from_owned(
            &OwnedTerm::BigInt(value),
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map(Some)
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT));
    }
    if let [OwnedTerm::Atom(name), OwnedTerm::Atom(node)] = fields.as_slice()
        && name == "connection_id"
    {
        let Some(dep) = crate::node_tables::find_dist_entry(node) else {
            return Err(badarg());
        };
        let entry = dep.lock();
        if !entry.connected {
            return Err(badarg());
        }
        return Ok(Some(int(process, entry.connection_id as usize)));
    }
    if let [OwnedTerm::Atom(name), _] = fields.as_slice()
        && name == "native_record_def"
    {
        return Ok(arinsal_term::term_sequence(selector)
            .and_then(|parts| parts.get(1).copied())
            .and_then(Term::record_snapshot)
            .map(|record| record.definition));
    }
    if let [OwnedTerm::Atom(name), OwnedTerm::Atom(mode)] = fields.as_slice()
        && name == "node_and_dist_references"
        && mode == "blocked"
    {
        if !crate::natives::sys::multi_scheduling_blocked(process) {
            return Err(badarg());
        }
        return node_and_dist_references(process).map(Some);
    }
    let [OwnedTerm::Atom(name), value] = fields.as_slice() else {
        return Ok(None);
    };
    let selector_value =
        arinsal_term::term_sequence(selector).and_then(|parts| parts.get(1).copied());
    match (name.as_str(), value) {
        ("internal_hash", value) => {
            let value = from_owned(
                value,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
            let hash = arinsal_term::internal_hash(value);
            let result = OwnedTerm::BigInt(hash.into());
            from_owned(
                &result,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map(Some)
            .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
        }
        ("atom", index) => {
            let Some(index) = owned_uint(index).and_then(|index| usize::try_from(index).ok())
            else {
                return Err(badarg());
            };
            if index >= 1_048_576 {
                return Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT));
            }
            while global_atoms().len() <= index {
                let name = format!("am{:x}", global_atoms().len());
                if global_atoms().intern(&name).is_err() {
                    return Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT));
                }
            }
            let Some(name) = u32::try_from(index)
                .ok()
                .and_then(|index| global_atoms().text(arinsal_term::Atom(index)))
            else {
                return Ok(None);
            };
            Ok(global_atoms().intern(name).ok().map(Term::atom))
        }
        (
            "process_status",
            OwnedTerm::Pid {
                id,
                serial,
                creation: 0,
                node,
            },
        ) if node == "nonode@nohost" => {
            let pid = arinsal_sched::Pid::new(*id, *serial);
            if pid == ctx.pid() {
                return Ok(Some(Term::atom(arinsal_term::atoms::RUNNING)));
            }
            // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_status), OTP-29.1.1.
            let status = if process.runtime.process_alive(pid) {
                crate::atom_cache::put(process.runtime.remote_status(pid))
            } else {
                Term::atom(arinsal_term::atoms::UNDEFINED)
            };
            Ok(Some(status))
        }
        (
            "link_list",
            OwnedTerm::Pid {
                id,
                serial,
                creation: 0,
                node,
            },
        ) if node == "nonode@nohost" => {
            let pid = arinsal_sched::Pid::new(*id, *serial);
            if pid != ctx.pid() {
                return match remote_relations(ctx, pid)? {
                    Some(relations) => internal_link_list_from(process, &relations.links).map(Some),
                    None => Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED))),
                };
            }
            match current_relations(process, ctx)? {
                Some(relations) => internal_link_list_from(process, &relations.links).map(Some),
                None => Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED))),
            }
        }
        (
            "monitor_list",
            OwnedTerm::Pid {
                id,
                serial,
                creation: 0,
                node,
            },
        ) if node == "nonode@nohost" => {
            let pid = arinsal_sched::Pid::new(*id, *serial);
            if pid != ctx.pid() {
                return match remote_relations(ctx, pid)? {
                    Some(relations) => internal_monitor_list_from(
                        process,
                        &relations.monitors,
                        &relations.monitored_by,
                    )
                    .map(Some),
                    None => Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED))),
                };
            }
            match current_relations(process, ctx)? {
                Some(relations) => internal_monitor_list_from(
                    process,
                    &relations.monitors,
                    &relations.monitored_by,
                )
                .map(Some),
                None => Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED))),
            }
        }
        ("channel_number", OwnedTerm::Atom(node)) if node == "nonode@nohost" => {
            Ok(Some(Term::small(0).unwrap()))
        }
        ("channel_number", OwnedTerm::Atom(node)) => {
            let channel = crate::node_tables::find_dist_entry(node).and_then(|dep| {
                let entry = dep.lock();
                entry.connected.then_some(entry.connection_id)
            });
            match channel {
                Some(channel) => Ok(Some(int(process, channel as usize))),
                None => Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED))),
            }
        }
        ("channel_number", _) => Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED))),
        ("dist_ctrl", OwnedTerm::Atom(node)) => {
            let controller = crate::node_tables::find_dist_entry(node).and_then(|dep| {
                let entry = dep.lock();
                entry.connected.then(|| {
                    entry.dist.as_ref().and_then(|state| {
                        state
                            .port_id
                            .and_then(Term::port)
                            .or_else(|| state.owner.to_term())
                    })
                })?
            });
            Ok(Some(controller.unwrap_or_else(|| {
                Term::atom(arinsal_term::atoms::UNDEFINED)
            })))
        }
        ("dist_ctrl", _) => Ok(Some(Term::atom(arinsal_term::atoms::UNDEFINED))),
        ("reader_groups_map", OwnedTerm::Int(groups))
            if *groups > 0 && Term::small(*groups).is_some() =>
        {
            crate::natives::sys::reader_groups_map(process, *groups).map(Some)
        }
        ("fake_scheduler_bindings", OwnedTerm::Atom(mode)) => {
            crate::natives::sys::fake_scheduler_bindings(process, mode).map(Some)
        }
        ("atom_out_cache_index", OwnedTerm::Atom(name)) => {
            let Some(index) = global_atoms().get(name).map(|atom| atom.0) else {
                return Ok(None);
            };
            Ok(Some(int(process, index as usize % 2039)))
        }
        ("binary_info", OwnedTerm::Binary(bytes))
            if selector_value.is_some_and(|term| {
                term.classify() == arinsal_term::TermKind::Bitstring && bytes.len() > 64
            }) =>
        {
            let size = int(process, bytes.len());
            let binary_info = tuple(process, &[Term::atom(arinsal_term::atoms::BINARY), size])?;
            tuple(
                process,
                &[
                    crate::atom_cache::put("refc_binary"),
                    size,
                    binary_info,
                    Term::small(0).unwrap(),
                ],
            )
            .map(Some)
        }
        ("binary_info", OwnedTerm::Binary(_) | OwnedTerm::BitString { .. }) => {
            Ok(Some(crate::atom_cache::put("heap_binary")))
        }
        ("magic_ref", _) => {
            let Some(reference) = selector_value.filter(|term| term.is_magic_ref()) else {
                return Ok(Some(Term::atom(arinsal_term::atoms::FALSE)));
            };
            let Some(owner) = reference.magic_owner() else {
                return Ok(Some(Term::atom(arinsal_term::atoms::FALSE)));
            };
            let address = arinsal_term::MagicBin::as_ptr(&owner) as usize;
            let references = owner.refc().saturating_sub(1);
            let address = int(process, address);
            let references = int(process, references);
            tuple(
                process,
                &[address, references, Term::atom(arinsal_term::atoms::TRUE)],
            )
            .map(Some)
        }
        _ => Ok(None),
    }
}

/// Port of erts/emulator/beam/erl_db.c:5765-5784 (`erts_ets_colliding_names`), OTP-29.1.1.
fn colliding_names(process: &mut Process, name: &str, count: u64) -> Result<Term, VmError> {
    const META_NAME_TAB_MASK: u64 = 8191;
    let Some(atom_index) = global_atoms().get(name).map(|atom| atom.0 as u64) else {
        return Err(badarg());
    };
    let count = usize::try_from(count)
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
    let mut terms = Vec::new();
    terms
        .try_reserve_exact(count)
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
    let mut index = atom_index & META_NAME_TAB_MASK;
    while terms.len() < count {
        if index != atom_index {
            while global_atoms().len() as u64 <= index {
                let next = global_atoms().len();
                let text = format!("am{next:x}");
                global_atoms()
                    .intern(&text)
                    .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
            }
            let atom = u32::try_from(index)
                .ok()
                .map(arinsal_term::Atom)
                .and_then(|atom| Term::atom(atom).as_atom().map(Term::atom))
                .ok_or_else(badarg)?;
            terms.push(atom);
        }
        index = index
            .checked_add(META_NAME_TAB_MASK + 1)
            .ok_or_else(|| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
    }
    terms.reverse();
    list(process, &terms)
}

/// Port of erts_get_node_and_dist_references called by erl_bif_info.c:4354, OTP-29.1.1.
fn node_and_dist_references(process: &mut Process) -> Result<Term, VmError> {
    let local_node = Term::atom(arinsal_term::atoms::NONAME);
    let system = Term::atom(arinsal_term::atoms::SYSTEM);
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let system_reference = tuple(process, &[system, Term::small(1).unwrap()])?;
    let system_owner = tuple(process, &[system, undefined])?;
    let system_references = list(process, &[system_reference])?;
    let system_entry = tuple(process, &[system_owner, system_references])?;
    let local_reference = tuple(process, &[local_node, Term::small(0).unwrap()])?;
    let local_owners = list(process, &[system_entry])?;
    let node_ref_entry = tuple(
        process,
        &[local_reference, Term::small(1).unwrap(), local_owners],
    )?;
    let mut node_reference_entries = vec![node_ref_entry];
    let (ets_identity_counts, timer_identity_counts) = {
        let runtime = process.runtime;
        // erl_node_tables.c (setup_reference_table) visits BIF timers with thread progress
        // blocked so a remote cancel cannot free a message while it is being inspected.
        let mut ets_counts = HashMap::new();
        let mut timer_counts = HashMap::new();
        if let Ok(scheduler) = runtime.scheduler() {
            scheduler.erts_db_foreach_scheduler(|data| {
                data.ets_tables
                    .foreach_table(|table| table.count_external_identities(&mut ets_counts));
            });
            for message in scheduler
                .erts_debug_bif_timer_foreach(|message| arinsal_term::to_owned(message.term()).ok())
                .into_iter()
                .flatten()
            {
                count_owned_external_identities(&message, &mut timer_counts);
            }
        }
        (ets_counts, timer_counts)
    };
    let mut counts = HashMap::new();
    for (key, count) in ets_identity_counts {
        counts.entry(key).or_insert([0, 0, 0])[0] = count;
    }
    for (key, count) in timer_identity_counts {
        counts.entry(key).or_insert([0, 0, 0])[2] = count;
    }
    for ((node, creation), [ets_count, binary_count, timer_count]) in counts {
        if ets_count == 0 && binary_count == 0 && timer_count == 0
            || node == arinsal_term::atoms::NONAME
        {
            continue;
        }
        let node_id = tuple(
            process,
            &[Term::atom(node), Term::small(i64::from(creation)).unwrap()],
        )?;
        let mut categories = Vec::new();
        if ets_count > 0 {
            let count_term = int(process, ets_count);
            categories.push(tuple(
                process,
                &[Term::atom(arinsal_term::atoms::ETS), count_term],
            )?);
        }
        if binary_count > 0 {
            let count_term = int(process, binary_count);
            categories.push(tuple(
                process,
                &[Term::atom(arinsal_term::atoms::BINARY), count_term],
            )?);
        }
        if timer_count > 0 {
            let count_term = int(process, timer_count);
            categories.push(tuple(
                process,
                &[crate::atom_cache::put("timer"), count_term],
            )?);
        }
        let count = ets_count + binary_count + timer_count;
        let count_term = int(process, count);
        let categories = list(process, &categories)?;
        let owner_id = tuple(
            process,
            &[Term::atom(arinsal_term::atoms::SYSTEM), undefined],
        )?;
        let owner = tuple(process, &[owner_id, categories])?;
        let owners = list(process, &[owner])?;
        node_reference_entries.push(tuple(process, &[node_id, count_term, owners])?);
    }
    let node_references = list(process, &node_reference_entries)?;
    let node_owner = tuple(
        process,
        &[Term::atom(arinsal_term::atoms::NODE), local_reference],
    )?;
    let node_reference = tuple(
        process,
        &[
            Term::atom(arinsal_term::atoms::NODE),
            Term::small(1).unwrap(),
        ],
    )?;
    let node_owners = list(process, &[node_reference])?;
    let node_entry = tuple(process, &[node_owner, node_owners])?;
    let dist_references = list(process, &[system_entry, node_entry])?;
    let dist_entry = tuple(
        process,
        &[local_node, Term::small(2).unwrap(), dist_references],
    )?;
    let dist_entries = list(process, &[dist_entry])?;
    let node_pair = tuple(
        process,
        &[crate::atom_cache::put("node_references"), node_references],
    )?;
    let dist_pair = tuple(
        process,
        &[crate::atom_cache::put("dist_references"), dist_entries],
    )?;
    tuple(process, &[node_pair, dist_pair])
}

fn count_owned_external_identities(
    term: &OwnedTerm,
    counts: &mut HashMap<(arinsal_term::Atom, u32), usize>,
) {
    let mut pending = vec![term];
    while let Some(term) = pending.pop() {
        match term {
            OwnedTerm::Pid { node, creation, .. }
            | OwnedTerm::Port { node, creation, .. }
            | OwnedTerm::Ref { node, creation, .. }
                if node != "nonode@nohost" =>
            {
                if let Ok(node) = global_atoms().intern(node) {
                    *counts.entry((node, *creation)).or_default() += 1;
                }
            }
            OwnedTerm::Tuple(items) => pending.extend(items),
            OwnedTerm::List { elems, tail } => {
                pending.extend(elems);
                pending.push(tail);
            }
            OwnedTerm::Map(pairs) => {
                pending.extend(pairs.iter().flat_map(|(key, value)| [key, value]));
            }
            _ => {}
        }
    }
}

fn internal_link_list_from(
    process: &mut Process,
    links: &[(arinsal_sched::Pid, bool)],
) -> Result<Term, VmError> {
    let mut records = Vec::with_capacity(links.len());
    for &(pid, unlinking) in links {
        let Some(pid_term) = pid.to_term() else {
            continue;
        };
        let id = int(process, pid.number() as usize);
        let state = if unlinking {
            crate::atom_cache::put("unlinking")
        } else {
            crate::atom_cache::put("linked")
        };
        records.push(tuple(
            process,
            &[
                crate::atom_cache::put("erl_link"),
                Term::atom(arinsal_term::atoms::PROCESS),
                pid_term,
                state,
                id,
            ],
        )?);
    }
    list(process, &records)
}

/// The links and monitors of one process, copied out under its main lock.
struct Relations {
    links: Vec<(arinsal_sched::Pid, bool)>,
    monitors: Vec<(u64, arinsal_sched::Pid, Option<OwnedTerm>)>,
    monitored_by: Vec<(u64, arinsal_sched::Pid, Option<OwnedTerm>)>,
}

impl Relations {
    fn of(process: &Process) -> Self {
        Self {
            links: process
                .links
                .iter()
                .map(|node| {
                    (
                        arinsal_sched::Pid::from_internal(node.other()),
                        node.unlinking() != 0,
                    )
                })
                .collect(),
            monitors: process
                .monitors
                .iter()
                .filter_map(|monitor| {
                    let crate::proc_create::OriginMonitor::Process(_) = monitor.origin_state()?
                    else {
                        return None;
                    };
                    // The name wins over the tag, as make_monitor_list shows a registered name.
                    Some((
                        monitor.reference(),
                        arinsal_sched::Pid::from_internal(monitor.other()),
                        monitor_extra(monitor.info()),
                    ))
                })
                .collect(),
            monitored_by: process
                .lt_monitors
                .iter()
                .chain(
                    process
                        .monitors
                        .iter()
                        .filter(|monitor| monitor.is_target()),
                )
                .map(|monitor| {
                    (
                        monitor.reference(),
                        arinsal_sched::Pid::from_internal(monitor.other()),
                        monitor_extra(monitor.info()),
                    )
                })
                .collect(),
        }
    }
}

/// The relations of another process after its incoming signals were handled by the caller.
///
/// Port of erts/emulator/beam/erl_bif_info.c:4626-4700 (`link_list`, `monitor_list`): erts takes
/// the target's main lock, fetches its signals and runs `erts_proc_sig_handle_incoming` on it
/// until all are handled or it is exiting, then reads the relations. A running target holds
/// the lock for its slice; erts_pid2proc waits for it.
fn remote_relations(
    ctx: &mut RunCtx<'_, crate::Process>,
    pid: arinsal_sched::Pid,
) -> Result<Option<Relations>, VmError> {
    let mut relations = None;
    let mut signal_error = None;
    let locked = ctx.erts_pid2proc_opt(
        arinsal_sched::ERTS_PROC_LOCK_MAIN,
        pid,
        arinsal_sched::ERTS_PROC_LOCK_MAIN,
        0,
        |task, target_ctx| {
            let Some(target) = task else {
                return;
            };
            let exiting = |target: &Process| target.dirty_exiting() || target.has_exit_cont();
            // A handled exit signal makes the target exiting (ERTS_PROC_IS_EXITING):
            // it has no relations to report, and its exit is not the caller's failure.
            if !exiting(target) {
                target.fetch_signals(target_ctx);
                loop {
                    let mut reds = crate::process::CONTEXT_REDS;
                    let done = target.handle_incoming(
                        target_ctx,
                        &mut reds,
                        crate::process::CONTEXT_REDS,
                        true,
                    );
                    if let Err(error) = Process::erts_bif_chk_exited(target) {
                        if !Process::erts_proc_is_exiting(target_ctx) {
                            signal_error = Some(error);
                        }
                        break;
                    }
                    if done || exiting(target) || Process::erts_proc_is_exiting(target_ctx) {
                        break;
                    }
                }
            }
            if signal_error.is_none()
                && !exiting(target)
                && !Process::erts_proc_is_exiting(target_ctx)
            {
                relations = Some(Relations::of(target));
            }
        },
    );
    match locked {
        Ok(()) => {}
        Err(arinsal_sched::Pid2ProcError::NoProcess) => return Ok(None),
        Err(arinsal_sched::Pid2ProcError::Busy) => unreachable!("no ERTS_P2P_FLG_TRY_LOCK"),
    }
    match signal_error {
        Some(error) => Err(error),
        None => Ok(relations),
    }
}

/// Fetch and handle the current process's incoming signals before reading its link tree.
///
/// Port of erts/emulator/beam/erl_bif_info.c:4650-4668 (`link_list` and `monitor_list`),
/// OTP-29.1.1: the debug introspection path handles pending signals even for the caller itself.
fn current_relations(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) -> Result<Option<Relations>, VmError> {
    let exiting = |target: &Process| target.dirty_exiting() || target.has_exit_cont();
    if !exiting(process) {
        process.fetch_signals(ctx);
        loop {
            let mut reds = crate::process::CONTEXT_REDS;
            let done = process.handle_incoming(ctx, &mut reds, crate::process::CONTEXT_REDS, true);
            Process::erts_bif_chk_exited(process)?;
            if done || exiting(process) || Process::erts_proc_is_exiting(ctx) {
                break;
            }
        }
    }
    Ok((!exiting(process)).then(|| Relations::of(process)))
}

fn internal_monitor_list_from(
    process: &mut Process,
    origins: &[(u64, arinsal_sched::Pid, Option<OwnedTerm>)],
    targets: &[(u64, arinsal_sched::Pid, Option<OwnedTerm>)],
) -> Result<Term, VmError> {
    let mut records = Vec::with_capacity(origins.len() + targets.len());
    for &(id, pid, ref tag) in origins {
        let Some(pid) = pid.to_term() else {
            continue;
        };
        let reference = crate::signals::reference(process, id);
        let tag = monitor_extra_term(process, tag.as_ref())?;
        records.push(tuple(
            process,
            &[
                crate::atom_cache::put("erl_monitor"),
                Term::atom(arinsal_term::atoms::PROCESS),
                crate::atom_cache::put("origin"),
                reference,
                pid,
                tag,
            ],
        )?);
    }
    for (id, pid, extra) in targets {
        let Some(pid) = pid.to_term() else {
            continue;
        };
        let reference = crate::signals::reference(process, *id);
        let extra = monitor_extra_term(process, extra.as_ref())?;
        records.push(tuple(
            process,
            &[
                crate::atom_cache::put("erl_monitor"),
                Term::atom(arinsal_term::atoms::PROCESS),
                crate::atom_cache::put("target"),
                reference,
                pid,
                extra,
            ],
        )?);
    }
    list(process, &records)
}

fn monitor_extra(data: &crate::proc_create::MonitorInfo) -> Option<OwnedTerm> {
    data.name()
        .map(|name| OwnedTerm::Atom(name.to_owned()))
        .or_else(|| data.tag().and_then(|tag| arinsal_term::to_owned(tag).ok()))
}

fn monitor_extra_term(process: &mut Process, extra: Option<&OwnedTerm>) -> Result<Term, VmError> {
    extra
        .map(|extra| {
            from_owned(
                extra,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
        })
        .transpose()
        .map(|extra| extra.unwrap_or(Term::NIL))
}

/// Port of erts/emulator/beam/erl_bif_info.c:4339-4947, OTP-29.1.1.
pub(crate) fn internal_state_get(
    vm: &mut Vm,
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    selector: Term,
) -> Result<Term, VmError> {
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return Err(undef());
    }
    if let Some(result) = internal_state_tuple_get(vm, process, ctx, selector)? {
        return Ok(result);
    }
    match arg_name(selector).as_deref() {
        Some("reds_left") => Ok(int(process, process.heap.abi.fcalls.max(0) as usize)),
        Some("available_internal_state") => Ok(Term::atom(arinsal_term::atoms::TRUE)),
        Some("force_heap_frags" | "hashmap_collision_bonanza") => {
            Ok(Term::atom(arinsal_term::atoms::FALSE))
        }
        // Port of erl_bif_info.c:4503 (`ERTS_HAVE_TRY_CATCH && ERTS_SYS_SUSPEND_SIGNAL`).
        Some("scheduler_dump") => Ok(Term::atom(if cfg!(unix) {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        })),
        Some("debugger_support") => Ok(Term::atom(if crate::trace_bp::debugger_supported() {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        })),
        Some("lc_graph" | "flxctr_memory_usage") => Ok(Term::atom(arinsal_term::atoms::NOTSUP)),
        Some("re_yield_coverage") => Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        Some("dirty_gc_limit") => Ok(Term::small(131_072).unwrap()),
        Some("max_atom_out_cache_index") => Ok(Term::small(2038).unwrap()),
        Some("process_info_args") => {
            let names = [
                "registered_name",
                "current_function",
                "initial_call",
                "status",
                "messages",
                "message_queue_len",
                "links",
                "monitors",
                "monitored_by",
                "dictionary",
                "trap_exit",
                "error_handler",
                "heap_size",
                "stack_size",
                "memory",
                "garbage_collection",
                "group_leader",
                "reductions",
                "priority",
                "trace",
                "binary",
                "sequential_trace_token",
                "catchlevel",
                "backtrace",
                "last_calls",
                "total_heap_size",
                "suspending",
                "min_heap_size",
                "min_bin_vheap_size",
                "max_heap_size",
                "current_location",
                "current_stacktrace",
                "message_queue_data",
                "garbage_collection_info",
                "magic_ref",
                "fullsweep_after",
                "parent",
                "async_dist",
                "dictionary",
                "label",
                "priority_messages",
            ];
            let names = names
                .iter()
                .map(|name| crate::atom_cache::put(name))
                .collect::<Vec<_>>();
            list(process, &names)
        }
        Some("DbTable_words") => tuple(
            process,
            &[Term::small(56).unwrap(), Term::small(7).unwrap()],
        ),
        Some("check_io_debug") => {
            let stats = crate::check_io::debug_info();
            tuple(
                process,
                &[
                    Term::small(0).unwrap(),
                    Term::small(stats.used_fds as i64).unwrap(),
                    Term::small(stats.driver_selects as i64).unwrap(),
                    Term::small(stats.nif_selects as i64).unwrap(),
                ],
            )
        }
        Some("mmap") => Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1,
        // stack_check), OTP-29.1.1.
        Some("stack_check") => {
            use arinsal_alloc::ethr::stack_marker;
            let c = stack_marker();
            let size = if erts_is_above_stack_limit(c) {
                erts_check_stack_recursion_downwards(c, c)
            } else {
                erts_check_stack_recursion_upwards(c, c)
            };
            Ok(
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                    .int_from_i128(size as i128),
            )
        }
        Some("unique_monotonic_integer_state") => Ok(TermBuilder::new(
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .int_from_i128(UNIQUE_MONOTONIC_INTEGER_STATE.load(Ordering::Relaxed) as i128)),
        Some("persistent_term") => {
            let map = OwnedTerm::Map(vec![(OwnedTerm::atom("table"), OwnedTerm::Int(64))]);
            from_owned(
                &map,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
        }
        Some("min_unique_monotonic_integer" | "min_unique_integer") => Ok(TermBuilder::new(
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .int_from_i128(-576_460_752_303_423_488)),
        // Port of erts/emulator/beam/erl_process.c:5538 (erts_debug_nbalance),
        // OTP-29.1.1.
        Some("nbalance") => {
            let checks = process
                .runtime
                .scheduler()
                .ok()
                .map_or(0, |scheduler| scheduler.balance_checks());
            Ok(
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                    .int_from_i128(i128::from(checks)),
            )
        }
        Some("monitoring_nodes") => {
            let runtime = process.runtime;
            let pids = runtime.process_pids();
            let mut by_pid = pids
                .into_iter()
                .map(|pid| (pid, Vec::<Term>::new()))
                .collect::<std::collections::BTreeMap<_, _>>();
            let tables = crate::node_tables::lock();
            for monitor in &tables.monitors {
                if let Some(nodes) = by_pid.get_mut(&monitor.pid)
                    && let Ok(node) = global_atoms().intern(&monitor.node)
                {
                    let node = Term::atom(node);
                    if !nodes.contains(&node) {
                        nodes.push(node);
                    }
                }
            }
            let mut entries = Vec::with_capacity(by_pid.len());
            for (pid, nodes) in by_pid {
                let Some(pid) = pid.to_term() else { continue };
                let nodes = list(process, &nodes)?;
                entries.push(tuple(process, &[pid, nodes])?);
            }
            list(process, &entries)
        }
        Some("node_and_dist_references") => node_and_dist_references(process),
        Some("memory") => {
            ctx.block_thread_progress(std::time::Duration::ZERO);
            let values = crate::natives::sys::memory_values(process);
            let mut entries = Vec::with_capacity(values.len());
            for (name, value) in values {
                let value = int(process, value as usize);
                entries.push(tuple(process, &[crate::atom_cache::put(name), value])?);
            }
            list(process, &entries)
        }
        Some("processes") => {
            let processes = // Port of erts/emulator/beam/erl_ptab.c (erts_debug_ptab_list), OTP-29.1.1:
                // every element of the process table.
                process
                    .runtime
                    .process_pids()
                    .iter()
                    .filter_map(|pid| pid.to_term())
                    .collect::<Vec<_>>();
            list(process, &processes)
        }
        Some("processes_bif_info") => tuple(
            process,
            &[
                crate::atom_cache::put("ptab_list_bif_info"),
                Term::small(40).unwrap(),
                Term::small(1049).unwrap(),
                Term::small(1000).unwrap(),
                Term::small(25).unwrap(),
                Term::small(1).unwrap(),
                Term::small(10).unwrap(),
                Term::small(40).unwrap(),
                Term::small(75).unwrap(),
                Term::small(0).unwrap(),
            ],
        ),
        Some("next_pid") => {
            let next = process
                .runtime
                .scheduler()
                .ok()
                .map(|scheduler| scheduler.test_next_process_id(false, 0));
            match next {
                Some(next) => Ok(TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(
                    &mut process.heap,
                ))
                .int_from_i128(i128::from(next))),
                None => Ok(Term::atom(arinsal_term::atoms::FALSE)),
            }
        }
        Some("next_port") => {
            let next = crate::port::test_next_port_id(process.runtime, false, 0);
            match next {
                Some(next) => Ok(TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(
                    &mut process.heap,
                ))
                .int_from_i128(next as i128)),
                None => Ok(Term::atom(arinsal_term::atoms::FALSE)),
            }
        }
        _ => Err(badarg()),
    }
}

/// Port of erts/emulator/beam/erl_bif_info.c:5036-5500, OTP-29.1.1.
pub(crate) fn internal_state_set(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    selector: Term,
    value: Term,
) -> Result<Term, VmError> {
    if selector == crate::atom_cache::put("available_internal_state") {
        if value != Term::atom(arinsal_term::atoms::TRUE)
            && value != Term::atom(arinsal_term::atoms::FALSE)
        {
            return Err(badarg());
        }
        let previous = INTERNAL_STATE.swap(
            value == Term::atom(arinsal_term::atoms::TRUE),
            Ordering::Relaxed,
        );
        if value == Term::atom(arinsal_term::atoms::TRUE)
            && let Some(pid) = ctx.pid().to_term()
        {
            let runtime = process.runtime;
            // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_set_internal_state_2,
            // available_internal_state), OTP-29.1.1: "Process %T [on node %T ]enabled ...".
            let mut text = b"Process ".to_vec();
            arinsal_term::printf_term::erts_printf_t(&mut text, pid, -1);
            text.push(b' ');
            if crate::node_tables::is_alive() {
                let (sysname, _) = crate::node_tables::this_node();
                text.extend_from_slice(b"on node ");
                arinsal_term::printf_term::erts_printf_t(
                    &mut text,
                    crate::atom_cache::put(sysname),
                    -1,
                );
                text.push(b' ');
            }
            text.extend_from_slice(
            b"enabled access to the emulator internal state.\nNOTE: This is an erts internal test feature and should *only* be used by OTP test-suites.\n",
        );
            let text = String::from_utf8_lossy(&text);
            let group_leader = process
                .group_leader_pid(ctx.pid())
                .to_term()
                .unwrap_or(Term::NIL);
            crate::utils::send_warning_to_logger_str(runtime, ctx.pid(), group_leader, &text);
        }
        return Ok(Term::atom(if previous {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }));
    }
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return Err(undef());
    }
    // Port of erts/emulator/beam/erl_bif_info.c:5385-5400 (erts_debug_set_internal_state_2,
    // code_mod_permission), OTP-29.1.1: a busy permission suspends the caller in
    // `erts_try_seize_code_mod_permission` and the BIF yields to its own export
    // (ERTS_BIF_YIELD2), retried once the holder hands the permission over.
    if arg_name(selector).as_deref() == Some("code_mod_permission") {
        let runtime = process.runtime;
        if value == Term::atom(arinsal_term::atoms::FALSE) {
            crate::natives::code::release_code_mod_permission(runtime);
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        if value != Term::atom(arinsal_term::atoms::TRUE) {
            return Err(badarg());
        }
        if crate::natives::code::try_seize_code_mod_permission(runtime, process, ctx.pid()) {
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        crate::bif_traps::vbump_all_reds(process);
        let trap = crate::ExportTrap::new(
            crate::bif_table::trap_export(crate::bif_table::BIF_ERTS_DEBUG_SET_INTERNAL_STATE_2),
            vec![selector, value],
        );
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
        crate::natives::bif::erts_bif_prep_trap(process, reg, &trap);
        return Err(VmError::Freason(arinsal_term::exc::TRAP));
    }
    if arg_name(selector).as_deref() == Some("wait") {
        let kind = arg_name(value).ok_or_else(badarg)?;
        if !matches!(
            kind.as_str(),
            "deallocations" | "timer_cancellations" | "aux_work" | "thread_progress"
        ) {
            return Err(badarg());
        }
        // Port of erts/emulator/beam/erl_process.c:2103 (handle_delayed_dealloc), OTP-29.1.1.
        // Refc binaries released with a literal area are queued on the allocating
        // scheduler; this wait is what code_SUITE uses before erlang:memory(binary).
        let drain_owned = kind == "deallocations";
        if drain_owned {
            arinsal_alloc::typed::drain_shared_deallocations();
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5260 and erl_process.c:2499
        // (erts_debug_wait_completed), OTP-29.1.1: only one process at a time can wait; the
        // caller is suspended and the last thread to finish its wait resumes it, so `ok` is
        // returned to a process that schedule_out_process leaves out of the run queue.
        let flags = match kind.as_str() {
            "deallocations" => {
                arinsal_sched::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_DEALLOCATIONS
            }
            "timer_cancellations" => {
                arinsal_sched::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_TIMER_CANCELLATIONS
            }
            "aux_work" => arinsal_sched::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_AUX_WORK,
            _ => arinsal_sched::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_THREAD_PROGRESS,
        };
        if !ctx.erts_debug_wait_completed(process, flags) {
            return Err(VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT));
        }
        // erl_bif_info.c:5260-5261: ERTS_BIF_YIELD_RETURN (ERTS_VBUMP_ALL_REDS).
        crate::bif_traps::vbump_all_reds(process);
        return Ok(Term::atom(arinsal_term::atoms::OK));
    }
    match arg_name(selector).as_deref() {
        Some("reds_left") => {
            let Some(reductions) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Err(badarg());
            };
            if (0..=4000).contains(&reductions) {
                process.heap.abi.fcalls = reductions as i32;
            }
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("block" | "sleep" | "block_scheduler") => {
            let Some(milliseconds) = to_owned(value).ok().and_then(|term| owned_signed(&term))
            else {
                return Err(badarg());
            };
            if milliseconds > 0 {
                let duration = std::time::Duration::from_millis(milliseconds as u64);
                if arg_name(selector).as_deref() == Some("block") {
                    ctx.block_thread_progress(duration);
                } else {
                    std::thread::sleep(duration);
                }
            }
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("test_long_gc_sleep") => {
            let Some(milliseconds) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                return Err(badarg());
            };
            TEST_LONG_GC_SLEEP.store(milliseconds, Ordering::Relaxed);
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("multizero_timeout_in_timeout") => {
            let Some(timeout) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Err(badarg());
            };
            // Port of erts/emulator/beam/erl_bif_info.c:4976-4996,5402-5412, OTP-29.1.1: a
            // timer callback that starts a zero timer callback from within a timer callback.
            // erts passes the refc'd `Process *`; the pid reaches the same process or none.
            crate::natives::erl_hl_timer::raw::erts_start_timer_callback(
                timeout.max(0) as u64,
                test_multizero_timeout_in_timeout,
                ctx.pid().data() as usize,
            );
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("next_pid") | Some("next_port") => {
            let Some(next) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                return Err(badarg());
            };
            let result = match arg_name(selector).as_deref() {
                Some("next_pid") => process
                    .runtime
                    .scheduler()
                    .ok()
                    .map(|scheduler| i128::from(scheduler.test_next_process_id(true, next))),
                _ => crate::port::test_next_port_id(process.runtime, true, next).map(i128::from),
            };
            return match result {
                Some(result) => Ok(TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(
                    &mut process.heap,
                ))
                .int_from_i128(result)),
                None => Ok(Term::atom(arinsal_term::atoms::FALSE)),
            };
        }
        Some("force_gc") => {
            let Some(pid) = arinsal_sched::Pid::from_term(value) else {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            };
            let found = process.runtime.process_alive(pid);
            if !found {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5124-5133 and
            // erts/emulator/beam/erl_gc.h:146-153, OTP-29.1.1. The target PID is only
            // checked for existence; ERTS_FORCE_GC sets F_FORCE_GC and gives up the rest of
            // the slice, the collection is the BIF epilogue's (erts_gc_after_bif_call_lhf).
            process.heap.set_force_gc(true);
            crate::bif_traps::vbump_all_reds(process);
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("unique_monotonic_integer_state") => {
            let Some(state) = to_owned(value).ok().and_then(|term| {
                owned_signed(&term)
                    .map(|value| value as u64)
                    .or_else(|| owned_uint(&term))
            }) else {
                return Err(badarg());
            };
            UNIQUE_MONOTONIC_INTEGER_STATE.store(state, Ordering::Relaxed);
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("re_loop_limit") => {
            let next = if value == Term::atom(arinsal_term::atoms::DEFAULT) {
                0
            } else {
                let Some(value) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                    return Err(badarg());
                };
                value
            };
            // Port of erts_debug_set_internal_state_2 in erts/emulator/beam/erl_bif_info.c:
            // `erts_re_set_loop_limit` owns the process-wide limit used by re_run/re_exec_trap.
            let previous = arinsal_re::set_max_loop_limit(next);
            return Ok(int(process, previous as usize));
        }
        Some("binary_loop_limit" | "unicode_loop_limit") => {
            let (limit, default) = if arg_name(selector).as_deref() == Some("binary_loop_limit") {
                (&BINARY_LOOP_LIMIT, 0)
            } else {
                (&UNICODE_LOOP_LIMIT, 40_000)
            };
            let next = if value == Term::atom(arinsal_term::atoms::DEFAULT) {
                default
            } else {
                let Some(value) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                    return Err(badarg());
                };
                value
            };
            let previous = limit.swap(next, Ordering::Relaxed);
            return Ok(int(process, previous as usize));
        }
        Some("gc_state")
            if value == Term::atom(arinsal_term::atoms::TRUE)
                || value == Term::atom(arinsal_term::atoms::FALSE) =>
        {
            let previous = process.set_gc_enabled(value == Term::atom(arinsal_term::atoms::TRUE));
            return Ok(Term::atom(if previous {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            }));
        }
        Some("inconsistent_heap") if value == Term::atom(arinsal_term::atoms::START) => {
            process.set_gc_enabled(false);
            let index = process.heap.used_words();
            let broken = tuple(process, &[Term::atom(arinsal_term::atoms::OK)])?;
            let base = process.heap.heap_bounds().0 as usize;
            let address = broken.tagged_word() & !7;
            let Some(word_index) = address
                .checked_sub(base as u64)
                .and_then(|offset| usize::try_from(offset / 8).ok())
            else {
                return Err(badarg());
            };
            if word_index != index
                || !process.heap.debug_write_heap_word(word_index, 1234 << 6)
                || !process.heap.debug_write_heap_word(word_index + 1, u64::MAX)
            {
                return Err(badarg());
            }
            return Ok(broken);
        }
        Some("inconsistent_heap") => {
            let address = value.tagged_word() & !7;
            let base = process.heap.heap_bounds().0 as usize;
            let Some(word_index) = address
                .checked_sub(base as u64)
                .and_then(|offset| usize::try_from(offset / 8).ok())
            else {
                return Err(badarg());
            };
            if !process.heap.debug_write_heap_word(word_index, 1 << 6)
                || !process.heap.debug_write_heap_word(
                    word_index + 1,
                    Term::atom(arinsal_term::atoms::OK).tagged_word(),
                )
            {
                return Err(badarg());
            }
            process.set_gc_enabled(true);
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("debugger_support") if value == Term::atom(arinsal_term::atoms::TRUE) => {
            crate::trace_bp::enable_debugger_support();
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("debugger_support") => return Ok(Term::atom(arinsal_term::atoms::BADARG)),
        Some("jit_asm_dump")
            if value == Term::atom(arinsal_term::atoms::TRUE)
                || value == Term::atom(arinsal_term::atoms::FALSE) =>
        {
            let previous = JIT_ASM_DUMP.swap(
                value == Term::atom(arinsal_term::atoms::TRUE),
                Ordering::Relaxed,
            );
            return Ok(Term::atom(if previous {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            }));
        }
        Some("ets_force_split" | "ets_debug_random_split_join") => {
            let Some([table, on]) = super::ets::tuple_items(value)
                .as_deref()
                .and_then(|items| <&[Term; 2]>::try_from(items).ok().copied())
            else {
                return Err(badarg());
            };
            let Some(tid) = arinsal_ets::Tid::from_term(table) else {
                return Err(badarg());
            };
            let random = arg_name(selector).as_deref() == Some("ets_debug_random_split_join");
            let enabled = on == Term::atom(arinsal_term::atoms::TRUE);
            let changed = process
                .runtime
                .ets
                .read()
                .unwrap()
                .debug_set_catree_mode(&tid, random, enabled);
            return if changed {
                Ok(Term::atom(arinsal_term::atoms::OK))
            } else {
                Err(badarg())
            };
        }
        Some("ets_force_trap") => return Ok(Term::atom(arinsal_term::atoms::NOTSUP)),
        Some("proc_sig_buffers") if value == Term::atom(arinsal_term::atoms::TRUE) => {
            return Ok(Term::atom(
                if process.message_queue_data() == crate::process::MessageQueueData::OffHeap
                    && ctx.force_parallel_signal_buffers()
                {
                    arinsal_term::atoms::TRUE
                } else {
                    arinsal_term::atoms::FALSE
                },
            ));
        }
        Some("proc_sig_buffers") => return Ok(Term::atom(arinsal_term::atoms::NOTSUP)),
        Some("abort") => {
            let reason = to_owned(value).map_err(|_| badarg())?;
            eprintln!("{reason}");
            std::process::abort();
        }
        Some("broken_halt") => {
            let reason = to_owned(value).map_err(|_| badarg())?;
            eprintln!("{reason}");
            std::process::exit(1);
        }
        // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_set_internal_state_2,
        // "kill_dist_connection") and dist.c (erts_kill_dist_connection), OTP-29.1.1.
        Some("kill_dist_connection") => {
            let Some(node) = arg_name(value) else {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            };
            let runtime = process.runtime;
            let connection_id = {
                let Some(dep) = crate::node_tables::find_dist_entry(&node) else {
                    return Ok(Term::atom(arinsal_term::atoms::FALSE));
                };
                let entry = dep.lock();
                if !entry.connected {
                    return Ok(Term::atom(arinsal_term::atoms::FALSE));
                }
                entry.connection_id
            };
            crate::dist::kill_connection(runtime, &node, connection_id)?;
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("wait")
            if [
                "deallocations",
                "timer_cancellations",
                "aux_work",
                "thread_progress",
            ]
            .iter()
            .any(|name| value == crate::atom_cache::put(name)) =>
        {
            if value == crate::atom_cache::put("thread_progress") {
                ctx.block_thread_progress(std::time::Duration::ZERO);
            }
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("colliding_names") => {
            let Ok(owned) = to_owned(value) else {
                return Err(badarg());
            };
            let OwnedTerm::Tuple(parts) = &owned else {
                return Err(badarg());
            };
            let [OwnedTerm::Atom(name), count] = parts.as_slice() else {
                return Err(badarg());
            };
            let Some(count) = owned_uint(count) else {
                return Err(badarg());
            };
            return colliding_names(process, name, count);
        }
        Some("fill_heap") => {
            let Some(fill_fullsweep) = to_owned(value).ok().and_then(|term| match &term {
                OwnedTerm::Atom(name) if name == "true" => Some(true),
                OwnedTerm::Atom(name) if name == "false" => Some(false),
                _ => None,
            }) else {
                return Err(badarg());
            };
            // Port of erts/emulator/beam/erl_bif_info.c (fill_heap): HeapWordsLeft is bounded
            // by HEAP_LIMIT, which leaves the redzone free.
            let left = process.heap.words_left();
            if left > 1 {
                let mut digits = vec![0; left - 1];
                digits[left - 2] = 1;
                let filler = BigInt::from_digits(digits, false);
                from_owned(&OwnedTerm::BigInt(filler), &mut process.heap)
                    .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?;
            }
            if fill_fullsweep {
                process.heap.set_fullsweep_after(0);
            }
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("mbuf") => {
            return arinsal_term::copy_term(
                value,
                &mut arinsal_term::FragmentAlloc::new(&mut process.heap),
            )
            .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT));
        }
        Some("make") if value == Term::atom(arinsal_term::atoms::MAGIC_REF) => {
            // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state):
            // this probe creates a zero-payload magic binary.
            let owner = arinsal_term::MagicBin::with_erts_payload_size_and_refn(
                EmptyMagicRef,
                0,
                arinsal_sched::unique::ordinary_ref_words(process.next_ref()),
            );
            let address = arinsal_term::MagicBin::as_ptr(&owner) as usize;
            let reference = TermBuilder::new(&mut process.heap).magic_ref(owner);
            let address = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                .int_from_i128(address as i128);
            return tuple(process, &[reference, address]);
        }
        Some("binary") => {
            let Some(size) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Err(badarg());
            };
            let Ok(size) = usize::try_from(size) else {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            };
            let mut bytes = Vec::new();
            if bytes.try_reserve_exact(size).is_err() {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            }
            bytes.resize(size, 0);
            return TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                .binary(&bytes)
                .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT));
        }
        Some("node_tab_delayed_delete") => {
            let Some(timeout) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Err(badarg());
            };
            ctx.block_thread_progress(std::time::Duration::ZERO);
            crate::node_tables::test_node_tab_delayed_delete(timeout);
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("remove_dflags") => {
            let Some(flags) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                return Err(badarg());
            };
            if flags & crate::node_tables::DFLAG_DIST_MANDATORY != 0 {
                return Err(badarg());
            }
            crate::node_tables::test_remove_dflags(Some(flags));
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("code_mod_permission") => {
            let acquire = match arg_name(value).as_deref() {
                Some("true") => true,
                Some("false") => false,
                _ => return Err(badarg()),
            };
            // Port of erts/emulator/beam/erl_bif_info.c:5385-5400, OTP-29.1.1: a failed seize
            // yields through the BIF continuation (bif_traps.rs), so only a release gets here.
            if acquire {
                return Err(VmError::Unsupported(
                    "code_mod_permission must resume through its BIF continuation".into(),
                ));
            }
            let runtime = process.runtime;
            crate::natives::code::release_code_mod_permission(runtime);
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("process_uniq_counter") => {
            let Some(counter) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Err(badarg());
            };
            process.uniq_counter = counter;
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("proc_sig_block") => {
            let Ok(owned) = to_owned(value) else {
                return Err(badarg());
            };
            let OwnedTerm::Tuple(parts) = &owned else {
                return Err(badarg());
            };
            let [
                OwnedTerm::Pid {
                    node,
                    id,
                    serial,
                    creation: 0,
                },
                time,
            ] = parts.as_slice()
            else {
                return Err(badarg());
            };
            let Some(milliseconds) = owned_signed(time) else {
                return Err(badarg());
            };
            if node != "nonode@nohost" {
                return Err(badarg());
            }
            let pid = arinsal_sched::Pid::new(*id, *serial);
            let runtime = process.runtime;
            if !runtime.process_alive(pid) {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            }
            return Ok(Term::atom(
                if ctx
                    .signal(pid, arinsal_sched::Signal::ProcSigBlock(milliseconds))
                    .is_ok()
                {
                    arinsal_term::atoms::TRUE
                } else {
                    arinsal_term::atoms::FALSE
                },
            ));
        }
        _ => {}
    }
    Err(badarg())
}

/// Port of erts/emulator/beam/erl_bif_trace.c:3276-3388, OTP-29.1.1.
pub(crate) fn system_monitor_get(process: &mut Process, session: Term) -> Result<Term, VmError> {
    let runtime = process.runtime;
    let state = if session == Term::atom(arinsal_term::atoms::LEGACY) {
        runtime.system_monitor.lock().unwrap().clone()
    } else {
        let key = crate::natives::proc::trace_session_id(process, session).ok_or_else(badarg)?;
        runtime
            .session_monitors
            .lock()
            .unwrap()
            .iter()
            .find(|(owner, _)| *owner == key)
            .map(|(_, state)| state.clone())
    };
    let Some(state) = state else {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    };
    let owned = OwnedTerm::Tuple(vec![
        state.receiver,
        OwnedTerm::list(monitor_options_for_trace_info(&state.options)),
    ]);
    from_owned(
        &owned,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
}

pub(crate) fn monitor_options_for_trace_info(
    options: &HashMap<&'static str, MonitorOption>,
) -> Vec<OwnedTerm> {
    let mut result = Vec::new();
    for name in ["busy_dist_port", "busy_port"] {
        if matches!(options.get(name), Some(MonitorOption::Bool(true))) {
            result.push(OwnedTerm::atom(name));
        }
    }
    for name in ["large_heap", "long_schedule", "long_gc"] {
        if let Some(MonitorOption::Limit(value)) = options.get(name) {
            result.push(OwnedTerm::tuple(vec![
                OwnedTerm::atom(name),
                OwnedTerm::Int(*value as i64),
            ]));
        }
    }
    if let Some(MonitorOption::Queue(off, on)) = options.get("long_message_queue") {
        result.push(OwnedTerm::tuple(vec![
            OwnedTerm::atom("long_message_queue"),
            OwnedTerm::tuple(vec![
                OwnedTerm::Int(*off as i64),
                OwnedTerm::Int(*on as i64),
            ]),
        ]));
    }
    result
}

fn owned_uint(value: &OwnedTerm) -> Option<u64> {
    match value {
        OwnedTerm::Int(value) => u64::try_from(*value).ok(),
        OwnedTerm::BigInt(value) => value.to_u64(),
        _ => None,
    }
}

/// Apply one `system_monitor` option to `options`.
// Port of erts/emulator/beam/erl_bif_trace.c:3587-3668 (system_monitor option switch,
// term_to_limit, term_to_boolean), OTP-29.1.1.
fn apply_monitor_option(
    options: &mut HashMap<&'static str, MonitorOption>,
    entry: &OwnedTerm,
) -> Option<()> {
    let (name, value) = match entry {
        OwnedTerm::Atom(name) => (name.as_str(), OwnedTerm::Atom("true".into())),
        OwnedTerm::Tuple(pair) if pair.len() == 2 => {
            let OwnedTerm::Atom(name) = &pair[0] else {
                return None;
            };
            (name.as_str(), pair[1].clone())
        }
        _ => return None,
    };
    let is_false = matches!(&value, OwnedTerm::Atom(value) if value == "false");
    match name {
        "busy_port" | "busy_dist_port" => {
            let enabled = match &value {
                OwnedTerm::Atom(value) if value == "true" => true,
                OwnedTerm::Atom(value) if value == "false" => false,
                _ => return None,
            };
            let key = if name == "busy_port" {
                "busy_port"
            } else {
                "busy_dist_port"
            };
            options.insert(key, MonitorOption::Bool(enabled));
        }
        "long_gc" | "long_schedule" | "large_heap" => {
            let key = match name {
                "long_gc" => "long_gc",
                "long_schedule" => "long_schedule",
                _ => "large_heap",
            };
            if is_false {
                options.remove(key);
            } else {
                // 16 Kword is not an unnatural heap size.
                let minimum = if name == "large_heap" { 16_384 } else { 1 };
                options.insert(key, MonitorOption::Limit(owned_uint(&value)?.max(minimum)));
            }
        }
        "long_message_queue" => {
            if is_false {
                options.remove("long_message_queue");
            } else if let OwnedTerm::Tuple(pair) = &value
                && pair.len() == 2
            {
                let off = owned_uint(&pair[0])?;
                let on = if matches!(&pair[1], OwnedTerm::Atom(value) if value == "false") {
                    0
                } else {
                    owned_uint(&pair[1])?
                };
                if on == 0 || off >= on {
                    return None;
                }
                options.insert("long_message_queue", MonitorOption::Queue(off, on));
            } else {
                return None;
            }
        }
        _ => return None,
    }
    Some(())
}

/// Port of erts/emulator/beam/erl_bif_trace.c:3560-3715 (system_monitor), OTP-29.1.1.
pub(crate) fn system_monitor_set(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let runtime = process.runtime;
    // `None` is the legacy (global) monitor, `Some` the monitor of a dynamic trace session.
    let key = if args[0] == Term::atom(arinsal_term::atoms::LEGACY) {
        None
    } else {
        Some(crate::natives::proc::trace_session_id(process, args[0]).ok_or_else(badarg)?)
    };
    // `ERTS_TRACER_IS_NIL(session->tracer)` selects the old erlang:system_monitor API.
    let session_tracer = match key {
        None => crate::trace::Tracer::Default,
        Some(key) => crate::trace::session_tracer(process, key).ok_or_else(badarg)?,
    };
    // erl_bif_trace.c:3584: a list that is neither a list nor nil.
    let list = to_owned(args[2]).map_err(|_| badarg())?;
    let entries = match &list {
        OwnedTerm::Nil => Vec::new(),
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems.clone(),
        _ => return Err(badarg()),
    };
    let store = |state: Option<SystemMonitorState>| {
        match &key {
            None => *runtime.system_monitor.lock().unwrap() = state,
            Some(key) => {
                let mut sessions = runtime.session_monitors.lock().unwrap();
                sessions.retain(|(owner, _)| owner != key);
                if let Some(state) = state {
                    sessions.push((*key, state));
                }
            }
        }
        refresh_system_monitor_flags(runtime);
    };
    let prev = match &key {
        None => runtime.system_monitor.lock().unwrap().clone(),
        Some(key) => runtime
            .session_monitors
            .lock()
            .unwrap()
            .iter()
            .find(|(owner, _)| owner == key)
            .map(|(_, state)| state.clone()),
    };
    let (receiver, mut options, return_term) = match session_tracer {
        crate::trace::Tracer::Default => {
            // Old API: `args[1]` is the monitor and the list is the whole new state.
            let return_term = match prev.clone() {
                Some(state) => from_owned(
                    &OwnedTerm::Tuple(vec![
                        state.receiver,
                        OwnedTerm::list(monitor_options_for_trace_info(&state.options)),
                    ]),
                    &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
                )
                .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))?,
                None => Term::atom(arinsal_term::atoms::UNDEFINED),
            };
            if args[1] == Term::atom(arinsal_term::atoms::UNDEFINED) || entries.is_empty() {
                store(None);
                return Ok(return_term);
            }
            (
                to_owned(args[1]).map_err(|_| badarg())?,
                HashMap::new(),
                return_term,
            )
        }
        crate::trace::Tracer::Pid(pid) => {
            // New API: the session tracer receives, `args[1]` must be `session` and the
            // list is a diff.
            if args[1] != Term::atom(arinsal_term::atoms::SESSION) {
                return Err(badarg());
            }
            (
                to_owned(pid.to_term().ok_or_else(badarg)?).map_err(|_| badarg())?,
                prev.map(|state| state.options).unwrap_or_default(),
                Term::atom(arinsal_term::atoms::OK),
            )
        }
        // ToDo in erts: ports and NIFs are not supported for system_monitor.
        _ => return Err(badarg()),
    };
    for entry in &entries {
        apply_monitor_option(&mut options, entry).ok_or_else(badarg)?;
    }
    let OwnedTerm::Pid {
        node, creation: 0, ..
    } = &receiver
    else {
        return Err(badarg());
    };
    if node != "nonode@nohost" {
        return Err(badarg());
    }
    let matches_live_pid = process
        .runtime
        .process_pids()
        .into_iter()
        .filter_map(|pid| pid.to_term())
        .filter_map(|pid| to_owned(pid).ok())
        .any(|pid| pid == receiver)
        || process
            .self_pid()
            .and_then(|pid| pid.to_term())
            .and_then(|pid| to_owned(pid).ok())
            .as_ref()
            == Some(&receiver);
    if !matches_live_pid {
        return Err(badarg());
    }
    let monitor_pid = match &receiver {
        OwnedTerm::Pid { id, serial, .. } => Some(Pid::new(*id, *serial)),
        _ => None,
    };
    store(Some(SystemMonitorState {
        receiver,
        options,
        key,
    }));
    // erl_process.c:14200 (erts_trace_check_exiting) only matters for the receiver.
    if let Some(pid) = monitor_pid {
        let _ = runtime.publish_proc_flag(pid, arinsal_sched::proc_flags::SYS_MON);
    }
    Ok(return_term)
}

#[allow(dead_code)]
fn _keep_helpers_visible() {
    let _ = arg_name as fn(Term) -> Option<String>;
}

// Port of erts/emulator/beam/beam_debug.c (erts_check_stack_recursion_downwards), OTP-29.1.1:
// body recursive on purpose, to measure how deep the native stack reaches before the limit.
#[inline(never)]
fn erts_check_stack_recursion_downwards(start_c: usize, prev_c: usize) -> usize {
    use arinsal_alloc::ethr;
    let limit = ethr::erts_get_stacklimit();
    let c = ethr::stack_marker();
    if prev_c == c {
        return 0;
    }
    if ethr::erts_check_below_limit(c, limit.wrapping_add(1024)) {
        return start_c - c;
    }
    let res = erts_check_stack_recursion_downwards(start_c, c);
    std::hint::black_box(c);
    res
}

// Port of erts/emulator/beam/beam_debug.c (erts_check_stack_recursion_upwards), OTP-29.1.1.
#[inline(never)]
fn erts_check_stack_recursion_upwards(start_c: usize, prev_c: usize) -> usize {
    use arinsal_alloc::ethr;
    let limit = ethr::erts_get_stacklimit();
    let c = ethr::stack_marker();
    if prev_c == c {
        return 0;
    }
    if ethr::erts_check_above_limit(c, limit.wrapping_sub(1024)) {
        return c - start_c;
    }
    let res = erts_check_stack_recursion_upwards(start_c, c);
    std::hint::black_box(c);
    res
}

// Port of erts/emulator/beam/beam_debug.c (erts_is_above_stack_limit), OTP-29.1.1.
fn erts_is_above_stack_limit(ptr: usize) -> bool {
    ptr > arinsal_alloc::ethr::erts_get_stacklimit()
}

// `enqueue_sys_msg(SYS_MSG_TYPE_SYSMON, from, receiver, ...)` of the monitor senders.
fn enqueue_sysmon(
    runtime: &'static crate::process::Runtime,
    from: arinsal_sched::Pid,
    receiver: arinsal_sched::Pid,
    message: Message,
) {
    if runtime.scheduler().is_ok()
        && let Some(to) = receiver.to_term()
    {
        crate::erl_trace::enqueue_sys_msg(
            crate::erl_trace::SysMsgType::Sysmon,
            Some(from),
            to,
            message,
        );
    }
}

#[cfg(test)]
mod check_io_tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn check_io_debug_counts_live_nif_selection() {
        let _node = crate::boot::test_node();
        let initial = crate::check_io::debug_info();
        let previous = INTERNAL_STATE.swap(true, Ordering::Relaxed);
        let (reader, _writer) = UnixStream::pair().unwrap();
        let registration = crate::check_io::register(
            reader.as_raw_fd(),
            crate::check_io::InterestSet {
                readable: true,
                writable: false,
            },
            |_, _| {},
        )
        .unwrap();
        // Same counters the `check_io_debug` selector reports as {0, UsedFds, DriverSelects, NifSelects}.
        let stats = crate::check_io::debug_info();
        similar_asserts::assert_eq!(
            (stats.used_fds, stats.driver_selects, stats.nif_selects),
            (
                initial.used_fds + 1,
                initial.driver_selects,
                initial.nif_selects + 1
            )
        );
        crate::check_io::deregister(registration);
        INTERNAL_STATE.store(previous, Ordering::Relaxed);
    }
}

/// The zero-size data of the probe magic binary.
struct EmptyMagicRef;
// erl_bif_info.c: empty_magic_ref_destructor.
arinsal_term::magic_payload!(EmptyMagicRef => empty_magic_ref_destructor);

// Port of erts/emulator/beam/erl_bif_info.c:4976-4996 (test_multizero_timeout_in_timeout,
// test_multizero_timeout_in_timeout2, test_multizero_timeout_in_timeout3), OTP-29.1.1.
fn test_multizero_timeout_in_timeout(vproc: usize) {
    crate::natives::erl_hl_timer::raw::erts_start_timer_callback(
        0,
        test_multizero_timeout_in_timeout2,
        vproc,
    );
}

fn test_multizero_timeout_in_timeout2(vproc: usize) {
    crate::natives::erl_hl_timer::raw::erts_start_timer_callback(
        0,
        test_multizero_timeout_in_timeout3,
        vproc,
    );
}

fn test_multizero_timeout_in_timeout3(vproc: usize) {
    let pid = arinsal_sched::Pid::from_data(vproc as u64);
    let Ok(done) = Message::copy_from(crate::atom_cache::put("multizero_timeout_in_timeout_done"))
    else {
        return;
    };
    // erts_queue_message(proc, 0, mp, AM_multizero_timeout_in_timeout_done, am_system): the
    // timer callback runs on the scheduler whose wheel fired it.
    let _ = arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        arinsal_sched::erts_send_message(esdp, Term::atom(arinsal_term::atoms::SYSTEM), pid, done)
    });
}
