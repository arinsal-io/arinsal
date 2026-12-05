//! Introspection natives implemented by the emulator debug modules.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_dirty_3, erts_debug_dirty_cpu_2,
// erts_debug_dirty_io_2, erts_debug_flat_size_1, erts_debug_same_2), erl_bif_info.c
// (erts_debug_get_internal_state_1, erts_debug_set_internal_state_2), and erl_trace.c
// (system monitor event producers), OTP-29.1.1.

use crate::Process;
use crate::erl_trace::enqueue_sysmon;
use crate::erl_trace::system_monitor::{
    ERTS_SYSTEM_MONITOR_BUSY_DIST_PORT_CNT, ERTS_SYSTEM_MONITOR_BUSY_PORT_CNT,
    ERTS_SYSTEM_MONITOR_LARGE_HEAP, LARGE_HEAP, LONG_GC, LONG_MSGQ, LONG_SCHEDULE,
};
use crate::natives::bif::erts_bif_prep_error;
use crate::proc_create::raw::{ErtsPSD, msgq_low};
use crate::process::{Message, MessageQueue};
use crate::receive::{FS_MON_MSGQ_LEN_HIGH, FS_MON_MSGQ_LEN_LOW};
use crate::trace::{ErtsTraceSession, walk_sessions};
use crate::{Pid, SchedulerType};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::{BigInt, OwnedTerm};
use arinsal_term::{
    ProcessHeap, Term, TermBuilder, atoms, copy_term,
    exc::{EXC_BADARG, EXC_SYSTEM_LIMIT, EXC_UNDEF},
    from_owned, global_atoms, term_sequence, to_owned,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant};

static INTERNAL_STATE: AtomicBool = AtomicBool::new(false);

static JIT_ASM_DUMP: AtomicBool = AtomicBool::new(false);
static TEST_LONG_GC_SLEEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UNIQUE_MONOTONIC_INTEGER_STATE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);
static BINARY_LOOP_LIMIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The `binary_loop_limit` debug state: zero means no limit.
pub(crate) fn binary_loop_limit() -> u64 {
    BINARY_LOOP_LIMIT.load(Ordering::Relaxed)
}

/// Observe the collection at the `garbage_collect` system-monitor boundary.
// Port of erts/emulator/beam/erl_gc.c (garbage_collect) and erl_trace.c
// (monitor_long_gc, monitor_large_heap), OTP-29.1.1.
pub(crate) fn after_collection(process: &mut Process, elapsed_nanoseconds: u64) {
    let long_gc = arinsal_term::erts_system_monitor_long_gc.load(Ordering::Relaxed);
    let large_heap = ERTS_SYSTEM_MONITOR_LARGE_HEAP.load(Ordering::Relaxed);
    if long_gc == 0 && large_heap == 0 {
        return;
    }
    let Some(pid) = process.self_pid() else {
        return;
    };
    if long_gc != 0 {
        let delay = TEST_LONG_GC_SLEEP.load(Ordering::Relaxed);
        if delay != 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        let elapsed_ms = elapsed_nanoseconds / 1_000_000 + delay;
        if elapsed_ms > long_gc {
            monitor_collection(process, pid, LONG_GC, elapsed_ms);
        }
    }
    if large_heap != 0 {
        let size = crate::natives::proc::monitor_heap_sizes(process);
        let words = (size[0].1 + size[1].1) as u64;
        if words >= large_heap {
            monitor_collection(process, pid, LARGE_HEAP, words);
        }
    }
}

// Port of erl_trace.c (monitor_long_gc_session, monitor_large_heap_session), OTP-29.1.1.
fn monitor_collection(process: &Process, pid: Pid, kind: usize, value: u64) {
    walk_sessions(|session| {
        if value.wrapping_sub(1) > session.system_monitor.limit(kind).wrapping_sub(1) {
            let sizes = crate::natives::proc::monitor_heap_sizes(process);
            let timeout = (kind == LONG_GC).then_some(("timeout", value as usize));
            let fields = || timeout.into_iter().chain(sizes);
            let words = 5 + fields()
                .map(|(_, value)| 5 + 2 * usize::from(value > arinsal_term::MAX_SMALL as usize))
                .sum::<usize>();
            let mut heap = arinsal_term::message::MessageHeapBlock::with_words(words);
            let mut builder = TermBuilder::new(&mut heap);
            let mut list = Term::NIL;
            for (name, value) in fields().rev() {
                let size = builder.int_from_u64(value as u64);
                let entry = builder.tuple2(crate::atom_cache::put(name), size);
                list = builder.cons(entry, list);
            }
            let tag = if kind == LONG_GC {
                atoms::LONG_GC
            } else {
                atoms::LARGE_HEAP
            };
            let pid = Term::from(pid);
            let term = builder
                .tuple(&[Term::atom(atoms::MONITOR), pid, Term::atom(tag), list])
                .expect("system monitor message heap size");
            enqueue_sysmon(
                pid,
                session,
                (term, Some(arinsal_term::message::MessageHeap::Heap(heap))),
            );
        }
        true
    });
}
/// The `{in, MFA}` / `{out, MFA}` of a long_schedule event: `undefined` without a function.
type ScheduleMfas = [Option<(&'static str, &'static str, u8)>; 2];

/// `erts_timestamp_millis()`: milliseconds of the OS monotonic clock, without time correction.
// Port of erts/emulator/beam/utils.c:3372 (erts_timestamp_millis with
// ERTS_HAVE_OS_MONOTONIC_TIME_SUPPORT: ERTS_MONOTONIC_TO_MSEC(erts_os_monotonic_time())),
// OTP-29.1.1.
pub(crate) fn erts_timestamp_millis() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (now.tv_sec as u64) * 1000 + (now.tv_nsec as u64) / 1_000_000
}

/// Report a slice to each monitor session whose limit it exceeded.
// Port of erts/emulator/beam/erl_trace.c:1528-1538 (monitor_long_schedule_proc), OTP-29.1.1.
pub(crate) fn monitor_long_schedule_proc(pid: Pid, elapsed_ms: u64, pcs: [usize; 2]) {
    walk_sessions(|session| {
        if elapsed_ms.wrapping_sub(1) > session.system_monitor.limit(LONG_SCHEDULE).wrapping_sub(1)
        {
            let mfas = pcs.map(|pc| {
                crate::beam_ranges::erts_find_function_from_pc(pc).map(|mfa| {
                    let (module, function, arity) = crate::native_bridge::mfa_names(mfa);
                    (module, function, arity as u8)
                })
            });
            if let Some(message) = long_schedule_message(pid, elapsed_ms, mfas) {
                enqueue_sysmon(pid.into(), session, message);
            }
        }
        true
    });
}

/// Build a long-schedule event in the system-message heap fragment.
// Port of erts/emulator/beam/erl_trace.c:1477-1528 (monitor_long_schedule_proc_session), OTP-29.1.1.
fn long_schedule_message(
    pid: crate::Pid,
    elapsed_ms: u64,
    [mfa_in, mfa_out]: ScheduleMfas,
) -> Option<crate::erl_trace::SysMsg> {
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
    Some((
        message,
        Some(arinsal_term::message::MessageHeap::Heap(heap)),
    ))
}

/// Emit a long-schedule event for a port task that exceeded the monitor limit.
// Port of erts/emulator/beam/erl_trace.c (monitor_long_schedule_port), OTP-29.1.1.
pub(crate) fn after_port_task(port: Term, operation: &str, elapsed_nanoseconds: u64) {
    let limit =
        crate::raw::erl_process_ffi::erts_system_monitor_long_schedule.load(Ordering::Relaxed);
    let elapsed_ms = elapsed_nanoseconds / 1_000_000;
    if limit == 0 || elapsed_ms <= limit {
        return;
    }
    walk_sessions(|session| {
        if elapsed_ms.wrapping_sub(1) > session.system_monitor.limit(LONG_SCHEDULE).wrapping_sub(1)
        {
            let words = 15 + 2 * usize::from(elapsed_ms > arinsal_term::MAX_SMALL as u64);
            let mut heap = arinsal_term::message::MessageHeapBlock::with_words(words);
            let mut builder = TermBuilder::new(&mut heap);
            let time = builder.int_from_u64(elapsed_ms);
            let timeout = builder.tuple2(Term::atom(atoms::TIMEOUT), time);
            let op = builder.tuple2(
                crate::atom_cache::put("port_op"),
                crate::atom_cache::put(operation),
            );
            let list = builder.cons(op, Term::NIL);
            let list = builder.cons(timeout, list);
            let term = builder
                .tuple(&[
                    Term::atom(atoms::MONITOR),
                    port,
                    Term::atom(atoms::LONG_SCHEDULE),
                    list,
                ])
                .expect("long schedule message heap size");
            enqueue_sysmon(
                port,
                session,
                (term, Some(arinsal_term::message::MessageHeap::Heap(heap))),
            );
        }
        true
    });
}

/// `erts_chk_sys_mon_long_msgq_on`: after messages joined the message queue.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1978-1985 (erts_chk_sys_mon_long_msgq_on),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_chk_sys_mon_long_msgq_on(
    psd: &mut AtomicPtr<ErtsPSD>,
    inbox: &mut MessageQueue,
    id: u64,
) {
    if inbox.flags() & FS_MON_MSGQ_LEN_HIGH != 0
        && inbox.len() as u64
            >= crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed)
    {
        monitor_long_msgq_on(psd, inbox, id);
    }
}

/// `erts_chk_sys_mon_long_msgq_off`: after messages left the message queue.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1987-1994 (erts_chk_sys_mon_long_msgq_off),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_chk_sys_mon_long_msgq_off(process: &mut Process) {
    let qs = &process.heap.abi.sig_qs;
    if qs.flags & FS_MON_MSGQ_LEN_LOW != 0
        && qs.mq_len as i64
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
pub(crate) fn schedule_in_long_msgq(psd: &mut AtomicPtr<ErtsPSD>, flags: &mut u32) {
    if crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed) == 0 {
        msgq_low::clear(psd);
        *flags &= !(FS_MON_MSGQ_LEN_LOW | FS_MON_MSGQ_LEN_HIGH);
    } else {
        if *flags & FS_MON_MSGQ_LEN_LOW != 0 {
            msgq_low::consolidate(psd, flags, |weak_id| {
                let mut enabled = false;
                walk_sessions(|session| {
                    if session.weak_id() == weak_id {
                        enabled = session.system_monitor.long_msgq_off() >= 0;
                        false
                    } else {
                        true
                    }
                });
                enabled
            });
        }
        *flags |= FS_MON_MSGQ_LEN_HIGH;
    }
}

/// `monitor_long_msgq_on`: the queue grew past the lowest upper limit; report it to every
/// session whose upper limit is reached and that is not yet waiting for the lower one.
// Port of erts/emulator/beam/erl_trace.c:1878-1902 (monitor_long_msgq_on), OTP-29.1.1.
#[cold]
#[inline(never)]
fn monitor_long_msgq_on(psd: &mut AtomicPtr<ErtsPSD>, inbox: &mut MessageQueue, id: u64) {
    let len = inbox.len() as u64;
    let flags = inbox.flags_mut();
    *flags &= !FS_MON_MSGQ_LEN_HIGH;
    walk_sessions(|session| {
        let on = session.system_monitor.limit(LONG_MSGQ);
        let weak_id = session.weak_id();
        if on != 0 && msgq_low::find(psd, *flags, weak_id).is_none() {
            if len >= on {
                monitor_generic(
                    crate::native_hooks::from_raw(id),
                    atoms::LONG_MESSAGE_QUEUE,
                    Term::atom(atoms::TRUE),
                    session,
                );
                msgq_low::add(psd, flags, weak_id);
            } else {
                *flags |= FS_MON_MSGQ_LEN_HIGH;
            }
        }
        true
    });
}

/// `monitor_long_msgq_off`: the queue shrank to the highest lower limit; report it to every
/// session waiting for its lower limit that is reached.
// Port of erts/emulator/beam/erl_trace.c:1904-1928 (monitor_long_msgq_off), OTP-29.1.1.
#[cold]
#[inline(never)]
fn monitor_long_msgq_off(process: &mut Process) {
    let psd = &mut process.psd;
    let id = process.heap.abi.self_pid;
    let qs = &mut process.heap.abi.sig_qs;
    let len = qs.mq_len as i64;
    let flags = &mut qs.flags;
    walk_sessions(|session| {
        if let Some(low) = msgq_low::find(psd, *flags, session.weak_id()) {
            let off = session.system_monitor.long_msgq_off();
            if len <= off {
                monitor_generic(
                    crate::native_hooks::from_raw(id),
                    atoms::LONG_MESSAGE_QUEUE,
                    Term::atom(atoms::FALSE),
                    session,
                );
                low.remove(flags);
                *flags |= FS_MON_MSGQ_LEN_HIGH;
            } else if off < 0 {
                low.remove(flags);
            }
        }
        true
    });
}

/// `monitor_generic(p, am_long_message_queue, value, session)`.
// Port of erts/emulator/beam/erl_trace.c (monitor_generic), OTP-29.1.1.
fn monitor_generic(id: Term, kind: arinsal_term::Atom, spec: Term, session: &ErtsTraceSession) {
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(5);
    let term = TermBuilder::new(&mut heap)
        .tuple(&[Term::atom(atoms::MONITOR), id, Term::atom(kind), spec])
        .expect("monitor_generic allocated the four-tuple");
    enqueue_sysmon(
        id,
        session,
        (term, Some(arinsal_term::message::MessageHeap::Heap(heap))),
    );
}

/// Emit the event when a sender is suspended on a busy local port.
// Port of erts/emulator/beam/erl_process.c:9396-9397 and erl_trace.c:1928-1937, OTP-29.1.1.
pub(crate) fn notify_busy_port(sender: Pid, port: Term) {
    if ERTS_SYSTEM_MONITOR_BUSY_PORT_CNT.load(Ordering::Relaxed) != 0 {
        walk_sessions(|session| {
            if session.system_monitor.busy_port() {
                monitor_generic(sender.into(), atoms::BUSY_PORT, port, session);
            }
            true
        });
    }
}

/// The controller of a busy distribution entry, the `spec` of a `busy_dist_port` event: a port
/// or, for a process controller, its pid (`dep->cid`).
#[derive(Clone, Copy, Debug)]
pub(crate) enum DistCid {
    Port(Term),
    Pid(crate::Pid),
}

/// Emit the event when a sender is suspended on a busy distribution entry.
// Port of erts/emulator/beam/erl_trace.c:1942-1948 (monitor_busy_dist_port), OTP-29.1.1.
pub(crate) fn monitor_busy_dist_port(sender: Pid, spec: DistCid) {
    if ERTS_SYSTEM_MONITOR_BUSY_DIST_PORT_CNT.load(Ordering::Relaxed) != 0 {
        let cid = match spec {
            DistCid::Port(port) => port,
            DistCid::Pid(pid) => pid.into(),
        };
        walk_sessions(|session| {
            if session.system_monitor.busy_dist_port() {
                monitor_generic(sender.into(), atoms::BUSY_DIST_PORT, cid, session);
            }
            true
        });
    }
}

fn badarg() -> u64 {
    // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1,
    // erts_debug_set_internal_state_2), OTP-29.1.1: BIF_ERROR(p, BADARG).
    arinsal_term::exc::EXC_BADARG
}

fn arg_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|text| text.to_string())
}

fn owned_uint(value: &OwnedTerm) -> Option<u64> {
    match value {
        OwnedTerm::Int(value) => u64::try_from(*value).ok(),
        OwnedTerm::BigInt(value) => value.to_u64(),
        _ => None,
    }
}

fn int(process: &mut Process, value: usize) -> Term {
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .int_from_i128(value as i128)
}

fn list(process: &mut Process, values: &[Term]) -> Term {
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .list_from_slice(values)
        .expect("a term slice length fits the list heap word count")
}

fn tuple(process: &mut Process, values: &[Term]) -> Term {
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .tuple(values)
        .expect("the internal-state tuple arity fits a tuple header")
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
    scheduler: Option<std::sync::Arc<crate::Scheduler>>,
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
            Ok(scheduler_type_atom(crate::current_scheduler_type()))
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
            let dirty_io = crate::current_scheduler_type() == SchedulerType::DirtyIo;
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
    let mfa = crate::bif_table::trap_export(crate::bif_table::BIF_ERTS_DEBUG_DIRTY_3).mfa();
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
    let process = crate::proc_create::raw::process_from_header(c_p);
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
        use crate::bif_table::{
            BIF_ERTS_DEBUG_DIRTY_3, BIF_ERTS_DEBUG_DIRTY_CPU_2, BIF_ERTS_DEBUG_DIRTY_IO_2,
            BIF_TABLE, trap_export,
        };
        let (argv, bif_number, sched_type) = match next_type {
            "dirty_io" => (
                vec![arg1, eint],
                BIF_ERTS_DEBUG_DIRTY_IO_2,
                SchedulerType::DirtyIo,
            ),
            "dirty_cpu" => (
                vec![arg1, eint],
                BIF_ERTS_DEBUG_DIRTY_CPU_2,
                SchedulerType::DirtyCpu,
            ),
            _ => (
                vec![Term::atom(arinsal_term::atoms::NORMAL), arg1, eint],
                BIF_ERTS_DEBUG_DIRTY_3,
                SchedulerType::Normal,
            ),
        };
        let bif = &BIF_TABLE[bif_number];
        return crate::natives::bif::erts_schedule_bif(
            c_p,
            reg,
            argv.as_ptr(),
            argv.len(),
            i,
            trap_export(bif_number).mfa(),
            bif.implementation,
            sched_type,
            (bif.module, bif.name),
            bif.arity,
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
    let process = crate::proc_create::raw::process_from_header(c_p);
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
pub(crate) fn gather_allocator_info(process: &mut Process, arg: Term, carrier: bool) -> Term {
    match gather_allocator_info_body(process, arg, carrier) {
        Ok(value) => value,
        Err(freason) => erts_bif_prep_error(process, freason),
    }
}

fn gather_allocator_info_body(
    process: &mut Process,
    arg: Term,
    carrier: bool,
) -> Result<Term, u64> {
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
    .map_err(|_| arinsal_term::exc::EXC_SYSTEM_LIMIT)?;
    let message = if carrier {
        // OTP's default ETS allocator has no carrier records on this host.
        tuple(process, &[reference, Term::NIL])
    } else {
        tuple(process, &[reference, Term::small(0).unwrap(), Term::NIL])
    };
    // erl_alloc_util.c (gather_cinfo_reply and gather_ahist_reply): queue from am_system.
    let _ = process.runtime.scheduler().map_err(|_| EXC_UNDEF)?.send(
        Term::atom(arinsal_term::atoms::SYSTEM),
        process
            .self_pid()
            .expect("allocator info requester has a pid"),
        Message::copy_from(message).map_err(|_| EXC_UNDEF)?,
    );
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
    process: &mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
) -> Option<Term> {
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
            return Some(erts_bif_prep_error(process, EXC_BADARG));
        };
        let table = global_atoms();
        while index >= table.len() {
            let size = table.len();
            let name = format!("am{size:x}");
            if table.intern(&name).is_err() {
                return Some(erts_bif_prep_error(process, EXC_SYSTEM_LIMIT));
            }
        }
        return Some(Term::atom(arinsal_term::Atom(index as u32)));
    }
    if let Some(fields) = term_sequence(selector)
        && let [name, value] = fields.as_slice()
        && name.as_atom().and_then(|name| global_atoms().text(name)) == Some("internal_hash")
    {
        // Port of erts/emulator/beam/erl_bif_info.c:4834-4835, OTP-29.1.1.
        let hash = arinsal_term::internal_hash(*value);
        return Some(
            TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                .int_from_u64(hash),
        );
    }
    if let Some(fields) = term_sequence(selector)
        && let [name, term, opts] = fields.as_slice()
        && name.as_atom().and_then(|name| global_atoms().text(name)) == Some("term_to_binary")
    {
        // Port of erts/emulator/beam/erl_bif_info.c:4920-4921, OTP-29.1.1.
        return Some(crate::natives::external::erts_debug_term_to_binary(
            process, *term, *opts,
        ));
    }
    let owned = to_owned(selector).ok()?;
    let OwnedTerm::Tuple(fields) = &owned else {
        return None;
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
        return (valid_correction && valid_mode).then(|| Term::atom(arinsal_term::atoms::TRUE));
    }
    if let [OwnedTerm::Atom(name), first, second] = fields.as_slice()
        && name == "make_unique_integer"
    {
        let (Some(first), Some(second)) = (owned_uint(first), owned_uint(second)) else {
            return Some(erts_bif_prep_error(process, EXC_BADARG));
        };
        let value = crate::unique::debug_make_unique_integer(first, second);
        return Some(
            TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                .int_from_i128(value),
        );
    }
    if let [OwnedTerm::Atom(name), OwnedTerm::Atom(node)] = fields.as_slice()
        && name == "connection_id"
    {
        let Some(dep) = crate::node_tables::find_dist_entry(node) else {
            return Some(erts_bif_prep_error(process, EXC_BADARG));
        };
        let entry = dep.lock();
        if !entry.connected {
            return Some(erts_bif_prep_error(process, EXC_BADARG));
        }
        return Some(int(process, entry.connection_id as usize));
    }
    if let [OwnedTerm::Atom(name), _] = fields.as_slice()
        && name == "native_record_def"
    {
        return arinsal_term::term_sequence(selector)
            .and_then(|parts| parts.get(1).copied())
            .and_then(Term::record_snapshot)
            .map(|record| record.definition);
    }
    if let [OwnedTerm::Atom(name), OwnedTerm::Atom(mode)] = fields.as_slice()
        && name == "node_and_dist_references"
        && mode == "blocked"
    {
        if crate::erts_is_multi_scheduling_blocked() == "enabled" {
            return Some(erts_bif_prep_error(process, EXC_BADARG));
        }
        return Some(node_and_dist_references(process));
    }
    let [OwnedTerm::Atom(name), value] = fields.as_slice() else {
        return None;
    };
    let selector_value =
        arinsal_term::term_sequence(selector).and_then(|parts| parts.get(1).copied());
    match (name.as_str(), value) {
        (
            "process_status",
            OwnedTerm::Pid {
                id,
                serial,
                creation: 0,
                node,
            },
        ) if node == "nonode@nohost" => {
            let pid = crate::Pid::new(*id, *serial);
            if Some(pid) == process.self_pid() {
                return Some(Term::atom(arinsal_term::atoms::RUNNING));
            }
            // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_status), OTP-29.1.1.
            let status = if process.runtime.process_alive(pid) {
                crate::atom_cache::put(process.runtime.remote_status(pid))
            } else {
                Term::atom(arinsal_term::atoms::UNDEFINED)
            };
            Some(status)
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
            let pid = crate::Pid::new(*id, *serial);
            if Some(pid) != process.self_pid() {
                return match remote_relations(process, esdp, pid) {
                    Some(relations) => Some(internal_link_list_from(process, &relations.links)),
                    None => Some(Term::atom(arinsal_term::atoms::UNDEFINED)),
                };
            }
            match current_relations(process) {
                Some(relations) => Some(internal_link_list_from(process, &relations.links)),
                None => Some(Process::erts_bif_exited(process)),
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
            let pid = crate::Pid::new(*id, *serial);
            if Some(pid) != process.self_pid() {
                return match remote_relations(process, esdp, pid) {
                    Some(relations) => Some(internal_monitor_list_from(
                        process,
                        &relations.monitors,
                        &relations.monitored_by,
                    )),
                    None => Some(Term::atom(arinsal_term::atoms::UNDEFINED)),
                };
            }
            match current_relations(process) {
                Some(relations) => Some(internal_monitor_list_from(
                    process,
                    &relations.monitors,
                    &relations.monitored_by,
                )),
                None => Some(Process::erts_bif_exited(process)),
            }
        }
        ("channel_number", OwnedTerm::Atom(node)) if node == "nonode@nohost" => {
            Some(Term::small(0).unwrap())
        }
        ("channel_number", OwnedTerm::Atom(node)) => {
            let channel = crate::node_tables::find_dist_entry(node).and_then(|dep| {
                let entry = dep.lock();
                entry.connected.then_some(entry.connection_id)
            });
            match channel {
                Some(channel) => Some(int(process, channel as usize)),
                None => Some(Term::atom(arinsal_term::atoms::UNDEFINED)),
            }
        }
        ("channel_number", _) => Some(Term::atom(arinsal_term::atoms::UNDEFINED)),
        ("dist_ctrl", OwnedTerm::Atom(node)) => {
            let controller = crate::node_tables::find_dist_entry(node).and_then(|dep| {
                let entry = dep.lock();
                entry.connected.then(|| {
                    entry
                        .dist
                        .as_ref()
                        .and_then(|state| state.port_id.or_else(|| state.owner.to_term()))
                })?
            });
            Some(controller.unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED)))
        }
        ("dist_ctrl", _) => Some(Term::atom(arinsal_term::atoms::UNDEFINED)),
        ("reader_groups_map", OwnedTerm::Int(groups))
            if (1..=i64::from(i32::MAX)).contains(groups) =>
        {
            Some(crate::natives::sys::reader_groups_map(process, *groups))
        }
        ("fake_scheduler_bindings", OwnedTerm::Atom(mode)) => {
            Some(crate::natives::sys::fake_scheduler_bindings(process, mode))
        }
        ("atom_out_cache_index", OwnedTerm::Atom(name)) => {
            let index = global_atoms().get(name)?.0;
            Some(int(process, index as usize % 2039))
        }
        ("binary_info", OwnedTerm::Binary(bytes))
            if selector_value.is_some_and(|term| {
                term.classify() == arinsal_term::TermKind::Bitstring && bytes.len() > 64
            }) =>
        {
            let size = int(process, bytes.len());
            let binary_info = tuple(process, &[Term::atom(arinsal_term::atoms::BINARY), size]);
            Some(tuple(
                process,
                &[
                    crate::atom_cache::put("refc_binary"),
                    size,
                    binary_info,
                    Term::small(0).unwrap(),
                ],
            ))
        }
        ("binary_info", OwnedTerm::Binary(_) | OwnedTerm::BitString { .. }) => {
            Some(crate::atom_cache::put("heap_binary"))
        }
        ("magic_ref", _) => {
            let Some(reference) = selector_value.filter(|term| term.is_magic_ref()) else {
                return Some(Term::atom(arinsal_term::atoms::FALSE));
            };
            let Some(owner) = reference.magic_owner() else {
                return Some(Term::atom(arinsal_term::atoms::FALSE));
            };
            let address = arinsal_term::MagicBin::as_ptr(&owner) as usize;
            let references = owner.refc().saturating_sub(1);
            let address = int(process, address);
            let references = int(process, references);
            Some(tuple(
                process,
                &[address, references, Term::atom(arinsal_term::atoms::TRUE)],
            ))
        }
        _ => None,
    }
}

/// Port of erts/emulator/beam/erl_db.c:5765-5784 (`erts_ets_colliding_names`), OTP-29.1.1.
fn colliding_names(process: &mut Process, name: &str, count: u64) -> Term {
    const META_NAME_TAB_MASK: u64 = 8191;
    let Some(atom_index) = global_atoms().get(name).map(|atom| atom.0 as u64) else {
        return erts_bif_prep_error(process, EXC_BADARG);
    };
    let Ok(count) = usize::try_from(count) else {
        return erts_bif_prep_error(process, EXC_SYSTEM_LIMIT);
    };
    let mut terms = Vec::new();
    if terms.try_reserve_exact(count).is_err() {
        return erts_bif_prep_error(process, EXC_SYSTEM_LIMIT);
    }
    let mut index = atom_index & META_NAME_TAB_MASK;
    while terms.len() < count {
        if index != atom_index {
            while global_atoms().len() as u64 <= index {
                let next = global_atoms().len();
                let text = format!("am{next:x}");
                if global_atoms().intern(&text).is_err() {
                    return erts_bif_prep_error(process, EXC_SYSTEM_LIMIT);
                }
            }
            terms.push(Term::atom(arinsal_term::Atom(index as u32)));
        }
        index += META_NAME_TAB_MASK + 1;
    }
    terms.reverse();
    list(process, &terms)
}

/// Port of erts_get_node_and_dist_references called by erl_bif_info.c:4354, OTP-29.1.1.
fn node_and_dist_references(process: &mut Process) -> Term {
    let local_node = Term::atom(arinsal_term::atoms::NONAME);
    let system = Term::atom(arinsal_term::atoms::SYSTEM);
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let system_reference = tuple(process, &[system, Term::small(1).unwrap()]);
    let system_owner = tuple(process, &[system, undefined]);
    let system_references = list(process, &[system_reference]);
    let system_entry = tuple(process, &[system_owner, system_references]);
    let local_reference = tuple(process, &[local_node, Term::small(0).unwrap()]);
    let local_owners = list(process, &[system_entry]);
    let node_ref_entry = tuple(
        process,
        &[local_reference, Term::small(1).unwrap(), local_owners],
    );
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
                .erts_debug_bif_timer_foreach(|message| arinsal_term::to_owned(message).ok())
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
        );
        let mut categories = Vec::new();
        if ets_count > 0 {
            let count_term = int(process, ets_count);
            categories.push(tuple(
                process,
                &[Term::atom(arinsal_term::atoms::ETS), count_term],
            ));
        }
        if binary_count > 0 {
            let count_term = int(process, binary_count);
            categories.push(tuple(
                process,
                &[Term::atom(arinsal_term::atoms::BINARY), count_term],
            ));
        }
        if timer_count > 0 {
            let count_term = int(process, timer_count);
            categories.push(tuple(
                process,
                &[crate::atom_cache::put("timer"), count_term],
            ));
        }
        let count = ets_count + binary_count + timer_count;
        let count_term = int(process, count);
        let categories = list(process, &categories);
        let owner_id = tuple(
            process,
            &[Term::atom(arinsal_term::atoms::SYSTEM), undefined],
        );
        let owner = tuple(process, &[owner_id, categories]);
        let owners = list(process, &[owner]);
        node_reference_entries.push(tuple(process, &[node_id, count_term, owners]));
    }
    let node_references = list(process, &node_reference_entries);
    let node_owner = tuple(
        process,
        &[Term::atom(arinsal_term::atoms::NODE), local_reference],
    );
    let node_reference = tuple(
        process,
        &[
            Term::atom(arinsal_term::atoms::NODE),
            Term::small(1).unwrap(),
        ],
    );
    let node_owners = list(process, &[node_reference]);
    let node_entry = tuple(process, &[node_owner, node_owners]);
    let dist_references = list(process, &[system_entry, node_entry]);
    let dist_entry = tuple(
        process,
        &[local_node, Term::small(2).unwrap(), dist_references],
    );
    let dist_entries = list(process, &[dist_entry]);
    let node_pair = tuple(
        process,
        &[crate::atom_cache::put("node_references"), node_references],
    );
    let dist_pair = tuple(
        process,
        &[crate::atom_cache::put("dist_references"), dist_entries],
    );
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

fn internal_link_list_from(process: &mut Process, links: &[(crate::Pid, bool)]) -> Term {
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
        ));
    }
    list(process, &records)
}

/// The links and monitors of one process, copied out under its main lock.
struct Relations {
    links: Vec<(crate::Pid, bool)>,
    monitors: Vec<(u64, crate::Pid, Option<OwnedTerm>)>,
    monitored_by: Vec<(u64, MonitorEntity, Option<OwnedTerm>)>,
}

// Port of erts/emulator/beam/erl_bif_info.c (do_make_one_mon_element), OTP-29.1.1.
enum MonitorEntity {
    Process(crate::Pid),
    Resource(arinsal_term::MagicBin),
}

impl Relations {
    fn of(process: &Process) -> Self {
        Self {
            links: process
                .links
                .iter()
                .map(|node| {
                    (
                        crate::Pid::from_internal(node.other()),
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
                    Some((
                        monitor.reference(),
                        crate::Pid::from_internal(monitor.other()),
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
                .filter_map(|monitor| {
                    let entity =
                        if monitor.kind() == crate::monitor_link::node_type::MONITOR_RESOURCE {
                            MonitorEntity::Resource(arinsal_nif::monitored_resource_ref(monitor)?)
                        } else {
                            MonitorEntity::Process(crate::Pid::from_internal(monitor.other()))
                        };
                    Some((monitor.reference(), entity, monitor_extra(monitor.info())))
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
    process: &mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    pid: crate::Pid,
) -> Option<Relations> {
    let mut relations = None;
    let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
    let locked = crate::erts_pid2proc_opt(
        esdp,
        c_p,
        crate::ERTS_PROC_LOCK_MAIN,
        pid,
        crate::ERTS_PROC_LOCK_MAIN,
        0,
        |task, rp, _| {
            let Some(target) = task else {
                return;
            };
            // A handled exit signal makes the target exiting (ERTS_PROC_IS_EXITING):
            // it has no relations to report, and its exit is not the caller's failure.
            let mut state = rp.proc_state().load(Ordering::Acquire);
            if state & crate::psflg::EXITING == 0 {
                crate::proc_create::raw::fetch_signals(target);
                loop {
                    let mut reds = crate::process::CONTEXT_REDS;
                    let done = crate::proc_create::raw::handle_incoming(
                        target,
                        &mut state,
                        &mut reds,
                        crate::process::CONTEXT_REDS,
                        true,
                    );
                    if done || state & crate::psflg::EXITING != 0 {
                        break;
                    }
                }
            }
            if state & crate::psflg::EXITING == 0 {
                relations = Some(Relations::of(target));
            }
        },
    );
    match locked {
        Ok(()) => relations,
        Err(crate::Pid2ProcError::NoProcess) => None,
        Err(crate::Pid2ProcError::Busy) => unreachable!("no ERTS_P2P_FLG_TRY_LOCK"),
    }
}

/// Fetch and handle the current process's incoming signals before reading its link tree.
///
/// Port of erts/emulator/beam/erl_bif_info.c:4650-4668 (`link_list` and `monitor_list`),
/// OTP-29.1.1: the debug introspection path handles pending signals even for the caller itself.
fn current_relations(process: &mut Process) -> Option<Relations> {
    let mut state = process.heap.abi.state.load(Ordering::Acquire);
    if state & crate::psflg::EXITING == 0 {
        crate::proc_create::raw::fetch_signals(process);
        loop {
            let mut reds = crate::process::CONTEXT_REDS;
            let done = crate::proc_create::raw::handle_incoming(
                process,
                &mut state,
                &mut reds,
                crate::process::CONTEXT_REDS,
                true,
            );
            if done || state & crate::psflg::EXITING != 0 {
                break;
            }
        }
    }
    (state & crate::psflg::EXITING == 0).then(|| Relations::of(process))
}

fn internal_monitor_list_from(
    process: &mut Process,
    origins: &[(u64, crate::Pid, Option<OwnedTerm>)],
    targets: &[(u64, MonitorEntity, Option<OwnedTerm>)],
) -> Term {
    let mut records = Vec::with_capacity(origins.len() + targets.len());
    for &(id, pid, ref tag) in origins {
        let Some(pid) = pid.to_term() else {
            continue;
        };
        let reference = crate::signals::reference(process, id);
        let Ok(tag) = monitor_extra_term(process, tag.as_ref()) else {
            return erts_bif_prep_error(process, EXC_SYSTEM_LIMIT);
        };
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
        ));
    }
    for (id, entity, extra) in targets {
        let (kind, term) = match entity {
            MonitorEntity::Process(pid) => {
                let Some(pid) = pid.to_term() else { continue };
                (Term::atom(arinsal_term::atoms::PROCESS), pid)
            }
            MonitorEntity::Resource(owner) => {
                let term =
                    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                        .magic_ref(owner.clone());
                (crate::atom_cache::put("resource"), term)
            }
        };
        let reference = crate::signals::reference(process, *id);
        let Ok(extra) = monitor_extra_term(process, extra.as_ref()) else {
            return erts_bif_prep_error(process, EXC_SYSTEM_LIMIT);
        };
        records.push(tuple(
            process,
            &[
                crate::atom_cache::put("erl_monitor"),
                kind,
                crate::atom_cache::put("target"),
                reference,
                term,
                extra,
            ],
        ));
    }
    list(process, &records)
}

fn monitor_extra(data: crate::proc_create::ProcessMonitorRef<'_>) -> Option<OwnedTerm> {
    // Port of erts/emulator/beam/erl_bif_info.c (do_make_one_mon_element), OTP-29.1.1.
    data.name().map(|name| OwnedTerm::Atom(name.to_owned()))
}

fn monitor_extra_term(
    process: &mut Process,
    extra: Option<&OwnedTerm>,
) -> Result<Term, arinsal_term::TermError> {
    extra
        .map(|extra| {
            from_owned(
                extra,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
        })
        .transpose()
        .map(|extra| extra.unwrap_or(Term::NIL))
}

/// Port of erts/emulator/beam/erl_bif_info.c:4339-4947, OTP-29.1.1.
pub(crate) fn internal_state_get(
    process: &mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
) -> Term {
    match internal_state_get_body(process, esdp, selector) {
        Ok(value) => value,
        Err(freason) => erts_bif_prep_error(process, freason),
    }
}

fn internal_state_get_body(
    process: &mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
) -> Result<Term, u64> {
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return Ok(erts_bif_prep_error(process, EXC_UNDEF));
    }
    if selector.classify() == arinsal_term::TermKind::Tuple
        && let Some(result) = internal_state_tuple_get(process, esdp, selector)
    {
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
            Ok(list(process, &names))
        }
        Some("DbTable_words") => Ok(tuple(
            process,
            &[
                Term::small(crate::db::DB_TABLE_WORDS as i64).unwrap(),
                Term::small(crate::db::raw::erts_ets_hash_sizeof_ext_segtab() as i64).unwrap(),
            ],
        )),
        Some("check_io_debug") => {
            let stats = crate::check_io::debug_info();
            Ok(tuple(
                process,
                &[
                    Term::small(0).unwrap(),
                    Term::small(stats.used_fds as i64).unwrap(),
                    Term::small(stats.driver_selects as i64).unwrap(),
                    Term::small(stats.nif_selects as i64).unwrap(),
                ],
            ))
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
            let result = from_owned(
                &map,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            );
            Ok(result.unwrap_or_else(|_| erts_bif_prep_error(process, EXC_SYSTEM_LIMIT)))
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
            Ok(crate::node_tables::erts_processes_monitoring_nodes(process))
        }
        Some("node_and_dist_references") => Ok(node_and_dist_references(process)),
        Some("memory") => {
            // Port of erts/emulator/beam/erl_bif_info.c (get_internal_state_1), OTP-29.1.1.
            let mut result = None;
            process
                .runtime
                .scheduler()
                .map_err(|_| EXC_UNDEF)?
                .with_thread_progress_blocked(|| {
                    let values = crate::natives::sys::memory_values(process);
                    let mut entries = Vec::with_capacity(values.len());
                    for (name, value) in values {
                        let value = int(process, value as usize);
                        entries.push(tuple(process, &[crate::atom_cache::put(name), value]));
                    }
                    result = Some(list(process, &entries));
                });
            Ok(result.expect("thread progress block runs the memory request"))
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
            Ok(list(process, &processes))
        }
        Some("processes_bif_info") => Ok(tuple(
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
        )),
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
            let next = i128::from(crate::port::test_next_port_id(false, 0));
            Ok(
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                    .int_from_i128(next),
            )
        }
        _ => Ok(erts_bif_prep_error(process, EXC_BADARG)),
    }
}

/// Port of erts/emulator/beam/erl_bif_info.c:5036-5500, OTP-29.1.1.
pub(crate) fn internal_state_set(
    process: &mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
    value: Term,
) -> Term {
    match internal_state_set_body(process, esdp, selector, value) {
        Ok(value) => value,
        Err(freason) => erts_bif_prep_error(process, freason),
    }
}

fn internal_state_set_body(
    process: &mut Process,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
    value: Term,
) -> Result<Term, u64> {
    let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
    if selector == crate::atom_cache::put("available_internal_state")
        && matches!(
            value.as_atom(),
            Some(arinsal_term::atoms::TRUE | arinsal_term::atoms::FALSE)
        )
    {
        let previous = INTERNAL_STATE.swap(
            value == Term::atom(arinsal_term::atoms::TRUE),
            Ordering::Relaxed,
        );
        if value == Term::atom(arinsal_term::atoms::TRUE)
            && let Some(pid) = c_p.pid().to_term()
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
            let group_leader = process.heap.abi.group_leader;
            crate::utils::send_warning_to_logger_str(runtime, c_p.pid(), group_leader, &text);
        }
        return Ok(Term::atom(if previous {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }));
    }
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return Ok(erts_bif_prep_error(process, EXC_UNDEF));
    }
    // Port of erts/emulator/beam/erl_bif_info.c:5385-5400 (erts_debug_set_internal_state_2,
    // code_mod_permission), OTP-29.1.1: a busy permission suspends the caller in
    // `erts_try_seize_code_mod_permission` and the BIF yields to its own export
    // (ERTS_BIF_YIELD2), retried once the holder hands the permission over.
    if arg_name(selector).as_deref() == Some("code_mod_permission") {
        if value == Term::atom(arinsal_term::atoms::FALSE) {
            crate::code_ix::release_code_mod_permission();
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        if value != Term::atom(arinsal_term::atoms::TRUE) {
            return Ok(erts_bif_prep_error(process, EXC_BADARG));
        }
        if crate::code_ix::try_seize_code_mod_permission(process) {
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        crate::bif_traps::vbump_all_reds(process);
        let trap =
            crate::bif_table::trap_export(crate::bif_table::BIF_ERTS_DEBUG_SET_INTERNAL_STATE_2);
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
        crate::natives::bif::erts_bif_prep_trap(process, reg, trap, &[selector, value]);
        return Ok(Term::NON_VALUE);
    }
    if arg_name(selector).as_deref() == Some("wait") {
        // Port of erts/emulator/beam/erl_bif_info.c:5260 and erl_process.c:2499
        // (erts_debug_wait_completed), OTP-29.1.1: only one process at a time can wait; the
        // caller is suspended and the last thread to finish its wait resumes it, so `ok` is
        // returned to a process that schedule_out_process leaves out of the run queue.
        let flags = match arg_name(value).as_deref() {
            Some("deallocations") => {
                crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_DEALLOCATIONS
            }
            Some("timer_cancellations") => {
                crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_TIMER_CANCELLATIONS
            }
            Some("aux_work") => crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_AUX_WORK,
            Some("thread_progress") => {
                crate::debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_THREAD_PROGRESS
            }
            _ => return Ok(erts_bif_prep_error(process, EXC_BADARG)),
        };
        if !c_p.erts_debug_wait_completed(esdp, flags) {
            return Ok(erts_bif_prep_error(process, EXC_SYSTEM_LIMIT));
        }
        // erl_bif_info.c:5260-5261: ERTS_BIF_YIELD_RETURN (ERTS_VBUMP_ALL_REDS).
        return Ok(crate::natives::bif::erts_bif_prep_yield_return(
            process,
            Term::atom(arinsal_term::atoms::OK),
        ));
    }
    match arg_name(selector).as_deref() {
        Some("reds_left") => {
            let Some(reductions) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            if (0..=4000).contains(&reductions) {
                process.heap.abi.fcalls = reductions as i32;
            }
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("block" | "sleep" | "block_scheduler") => {
            let Some(milliseconds) = to_owned(value).ok().and_then(|term| owned_signed(&term))
            else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            if milliseconds > 0 {
                let duration = std::time::Duration::from_millis(milliseconds as u64);
                if arg_name(selector).as_deref() == Some("block") {
                    crate::erts_thr_progress_block_for(esdp, duration);
                } else {
                    std::thread::sleep(duration);
                }
            }
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("test_long_gc_sleep") => {
            let Some(milliseconds) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            TEST_LONG_GC_SLEEP.store(milliseconds, Ordering::Relaxed);
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("multizero_timeout_in_timeout") => {
            let Some(timeout) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            // Port of erts/emulator/beam/erl_bif_info.c:4976-4996,5402-5412, OTP-29.1.1: a
            // timer callback that starts a zero timer callback from within a timer callback.
            // erts passes the refc'd `Process *`; the pid reaches the same process or none.
            crate::natives::erl_hl_timer::raw::erts_start_timer_callback(
                timeout.max(0) as u64,
                test_multizero_timeout_in_timeout,
                c_p.pid().data() as usize,
            );
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("next_pid") | Some("next_port") => {
            let Some(next) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let result = match arg_name(selector).as_deref() {
                Some("next_pid") => process
                    .runtime
                    .scheduler()
                    .ok()
                    .map(|scheduler| i128::from(scheduler.test_next_process_id(true, next))),
                _ => Some(i128::from(crate::port::test_next_port_id(true, next))),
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
            let Some(pid) = crate::Pid::from_term(value) else {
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
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            UNIQUE_MONOTONIC_INTEGER_STATE.store(state, Ordering::Relaxed);
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        Some("re_loop_limit") => {
            let next = if value == Term::atom(arinsal_term::atoms::DEFAULT) {
                0
            } else {
                let Some(value) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                    return Ok(erts_bif_prep_error(process, EXC_BADARG));
                };
                value
            };
            // Port of erts_debug_set_internal_state_2 in erts/emulator/beam/erl_bif_info.c:
            // `erts_re_set_loop_limit` owns the process-wide limit used by re_run/re_exec_trap.
            let previous = arinsal_re::set_max_loop_limit(next);
            return Ok(int(process, previous as usize));
        }
        Some("binary_loop_limit") => {
            let next = if value == Term::atom(arinsal_term::atoms::DEFAULT) {
                0
            } else {
                let Some(value) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                    return Ok(erts_bif_prep_error(process, EXC_BADARG));
                };
                value
            };
            let previous = BINARY_LOOP_LIMIT.swap(next, Ordering::Relaxed);
            return Ok(int(process, previous as usize));
        }
        Some("unicode_loop_limit") => {
            // Port of erts/emulator/beam/erl_bif_info.c:5217-5227
            // (erts_debug_set_internal_state_2), OTP-29.1.1.
            let next = if value == Term::atom(arinsal_term::atoms::DEFAULT) {
                -1
            } else {
                let Some(limit) = super::erl_bif_binary::term_to_uint(value) else {
                    return Ok(erts_bif_prep_error(process, EXC_BADARG));
                };
                limit as i64
            };
            let previous = super::erl_unicode::erts_unicode_set_loop_limit(next);
            return Ok(Term::make_small(previous));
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
            let broken = tuple(process, &[Term::atom(arinsal_term::atoms::OK)]);
            let base = process.heap.heap_bounds().0 as usize;
            let address = broken.tagged_word() & !7;
            let Some(word_index) = address
                .checked_sub(base as u64)
                .and_then(|offset| usize::try_from(offset / 8).ok())
            else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            if word_index != index
                || !process.heap.debug_write_heap_word(word_index, 1234 << 6)
                || !process.heap.debug_write_heap_word(word_index + 1, u64::MAX)
            {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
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
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            if !process.heap.debug_write_heap_word(word_index, 1 << 6)
                || !process.heap.debug_write_heap_word(
                    word_index + 1,
                    Term::atom(arinsal_term::atoms::OK).tagged_word(),
                )
            {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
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
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let Ok(table) = crate::raw::ets::tid2tab(table) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let random = arg_name(selector).as_deref() == Some("ets_debug_random_split_join");
            let enabled = on == Term::atom(arinsal_term::atoms::TRUE);
            // Port of erts/emulator/beam/erl_db.c (erts_ets_force_split,
            // erts_ets_debug_random_split_join), OTP-29.1.1.
            let changed = table.with(|table| {
                let table = table.write();
                if random {
                    table.debug_random_split_join(enabled)
                } else {
                    table.debug_force_split(enabled)
                }
            });
            return Ok(if changed {
                Term::atom(arinsal_term::atoms::OK)
            } else {
                erts_bif_prep_error(process, EXC_BADARG)
            });
        }
        Some("ets_force_trap") => return Ok(Term::atom(arinsal_term::atoms::NOTSUP)),
        Some("proc_sig_buffers") if value == Term::atom(arinsal_term::atoms::TRUE) => {
            return Ok(Term::atom(
                if process.message_queue_data() == crate::process::MessageQueueData::OffHeap
                    && c_p.force_parallel_signal_buffers()
                {
                    arinsal_term::atoms::TRUE
                } else {
                    arinsal_term::atoms::FALSE
                },
            ));
        }
        Some("proc_sig_buffers") => return Ok(Term::atom(arinsal_term::atoms::NOTSUP)),
        Some("abort") => {
            let Ok(reason) = to_owned(value) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            eprintln!("{reason}");
            std::process::abort();
        }
        Some("broken_halt") => {
            let Ok(reason) = to_owned(value) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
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
            let Some(dep) = crate::node_tables::find_dist_entry(&node) else {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            };
            let connection_id = {
                let entry = dep.lock();
                if !entry.connected {
                    return Ok(Term::atom(arinsal_term::atoms::FALSE));
                }
                entry.connection_id
            };
            crate::dist::kill_connection(runtime, &dep, connection_id)?;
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
                crate::erts_thr_progress_block_for(esdp, std::time::Duration::ZERO);
            }
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("colliding_names") => {
            let Ok(owned) = to_owned(value) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let OwnedTerm::Tuple(parts) = &owned else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let [OwnedTerm::Atom(name), count] = parts.as_slice() else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let Some(count) = owned_uint(count) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            return Ok(colliding_names(process, name, count));
        }
        Some("fill_heap") => {
            let Some(fill_fullsweep) = to_owned(value).ok().and_then(|term| match &term {
                OwnedTerm::Atom(name) if name == "true" => Some(true),
                OwnedTerm::Atom(name) if name == "false" => Some(false),
                _ => None,
            }) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            // Port of erts/emulator/beam/erl_bif_info.c (fill_heap): HeapWordsLeft is bounded
            // by HEAP_LIMIT, which leaves the redzone free.
            let left = process.heap.words_left();
            if left > 1 {
                let mut digits = vec![0; left - 1];
                digits[left - 2] = 1;
                let filler = BigInt::from_digits(digits, false);
                if from_owned(&OwnedTerm::BigInt(filler), &mut process.heap).is_err() {
                    return Ok(erts_bif_prep_error(process, EXC_SYSTEM_LIMIT));
                }
            }
            if fill_fullsweep {
                process.heap.set_fullsweep_after(0);
            }
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("mbuf") => {
            let result = arinsal_term::copy_term(
                value,
                &mut arinsal_term::FragmentAlloc::new(&mut process.heap),
            );
            return Ok(result.unwrap_or_else(|_| erts_bif_prep_error(process, EXC_SYSTEM_LIMIT)));
        }
        Some("make") if value == Term::atom(arinsal_term::atoms::MAGIC_REF) => {
            // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state):
            // this probe creates a zero-payload magic binary.
            let owner = arinsal_term::MagicBin::with_erts_payload_size_and_refn(
                EmptyMagicRef,
                0,
                crate::unique::ordinary_ref_words(process.next_ref()),
            );
            let address = arinsal_term::MagicBin::as_ptr(&owner) as usize;
            let reference = TermBuilder::new(&mut process.heap).magic_ref(owner);
            let address = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                .int_from_i128(address as i128);
            return Ok(tuple(process, &[reference, address]));
        }
        Some("binary") => {
            let Some(size) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let Ok(size) = usize::try_from(size) else {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            };
            let mut bytes = Vec::new();
            if bytes.try_reserve_exact(size).is_err() {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            }
            bytes.resize(size, 0);
            let result = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
                .binary(&bytes);
            return Ok(result.unwrap_or_else(|_| erts_bif_prep_error(process, EXC_SYSTEM_LIMIT)));
        }
        Some("node_tab_delayed_delete") => {
            let Some(timeout) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            crate::erts_thr_progress_block_for(esdp, std::time::Duration::ZERO);
            crate::node_tables::test_node_tab_delayed_delete(timeout);
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("remove_dflags") => {
            let Some(flags) = to_owned(value).ok().and_then(|term| owned_uint(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            if flags & crate::node_tables::DFLAG_DIST_MANDATORY != 0 {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            }
            crate::node_tables::test_remove_dflags(Some(flags));
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("process_uniq_counter") => {
            let Some(counter) = to_owned(value).ok().and_then(|term| owned_signed(&term)) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            process.heap.abi.uniq = counter;
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
        Some("proc_sig_block") => {
            let Ok(owned) = to_owned(value) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let OwnedTerm::Tuple(parts) = &owned else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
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
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            let Some(milliseconds) = owned_signed(time) else {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            };
            if node != "nonode@nohost" {
                return Ok(erts_bif_prep_error(process, EXC_BADARG));
            }
            let pid = crate::Pid::new(*id, *serial);
            let runtime = process.runtime;
            if !runtime.process_alive(pid) {
                return Ok(Term::atom(arinsal_term::atoms::FALSE));
            }
            return Ok(Term::atom(
                if crate::erts_proc_sig_send_signal(
                    c_p,
                    pid,
                    crate::Signal::ProcSigBlock(milliseconds),
                )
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
    Ok(erts_bif_prep_error(process, EXC_BADARG))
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
    let pid = crate::Pid::from_data(vproc as u64);
    let Ok(done) = Message::copy_from(crate::atom_cache::put("multizero_timeout_in_timeout_done"))
    else {
        return;
    };
    // erts_queue_message(proc, 0, mp, AM_multizero_timeout_in_timeout_done, am_system): the
    // timer callback runs on the scheduler whose wheel fired it.
    let _ = crate::erts_get_scheduler_data(|esdp| {
        crate::erts_send_message(esdp, Term::atom(arinsal_term::atoms::SYSTEM), pid, done)
    });
}
