//! The event producers of `erlang:system_monitor/2`: long_gc, large_heap, long_schedule,
//! long_message_queue, busy_port and busy_dist_port.
//!
//! Port of erts/emulator/beam/erl_trace.c (system monitor event producers), erl_gc.c
//! (garbage_collect), erl_process.c (erts_schedule) and erl_proc_sig_queue.h
//! (erts_chk_sys_mon_long_msgq_on/off), OTP-29.1.1.

use super::TEST_LONG_GC_SLEEP;
use crate::Pid;
use crate::Process;
use crate::erl_trace::enqueue_sysmon;
use crate::erl_trace::system_monitor::{
    ERTS_SYSTEM_MONITOR_BUSY_DIST_PORT_CNT, ERTS_SYSTEM_MONITOR_BUSY_PORT_CNT,
    ERTS_SYSTEM_MONITOR_LARGE_HEAP, LARGE_HEAP, LONG_GC, LONG_MSGQ, LONG_SCHEDULE,
};
use crate::proc_create::raw::{ErtsPSD, msgq_low};
use crate::receive::{FS_MON_MSGQ_LEN_HIGH, FS_MON_MSGQ_LEN_LOW};
use crate::trace::{ErtsTraceSession, walk_sessions};
use arinsal_term::{Term, TermBuilder, atoms, global_atoms};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Duration;

/// Observe the collection at the `garbage_collect` system-monitor boundary.
// Port of erts/emulator/beam/erl_gc.c (garbage_collect) and erl_trace.c
// (monitor_long_gc, monitor_large_heap), OTP-29.1.1.
pub(crate) fn after_collection(process: &Process, elapsed_nanoseconds: u64) {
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
            let term = builder.tuple4(Term::atom(atoms::MONITOR), pid, Term::atom(tag), list);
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
    (crate::erl_time_sup::erts_os_monotonic_time() / 1_000_000) as u64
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
    let message = builder.tuple(&[
        Term::atom(arinsal_term::atoms::MONITOR),
        pid,
        Term::atom(arinsal_term::atoms::LONG_SCHEDULE),
        list,
    ]);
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
            let term = builder.tuple(&[
                Term::atom(atoms::MONITOR),
                port,
                Term::atom(atoms::LONG_SCHEDULE),
                list,
            ]);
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
pub(crate) fn erts_chk_sys_mon_long_msgq_on(p: &mut crate::CP<'_>) {
    let qs = &p.heap().abi.sig_qs;
    if qs.flags & FS_MON_MSGQ_LEN_HIGH != 0
        && qs.mq_len as u64
            >= crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed)
    {
        monitor_long_msgq_on(p);
    }
}

/// Beyond erts (docs/runtime/inet-send.md): whether one more message in the queue goes
/// unreported, so that no fetch has to count it: there is no long_message_queue limit, or the
/// queue stays below the lowest upper one and waits for no lower one.
#[inline(always)]
pub(crate) fn long_msgq_ignores_next(qs: &arinsal_term::message::ErtsSignalPrivQueues) -> bool {
    let on = crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed);
    on == 0 || (qs.flags & FS_MON_MSGQ_LEN_LOW == 0 && qs.mq_len as u64 + 1 < on)
}

/// `erts_chk_sys_mon_long_msgq_off`: after messages left the message queue.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1987-1994 (erts_chk_sys_mon_long_msgq_off),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_chk_sys_mon_long_msgq_off(p: &mut crate::CP<'_>) {
    let qs = &p.heap().abi.sig_qs;
    if qs.flags & FS_MON_MSGQ_LEN_LOW != 0
        && qs.mq_len as i64
            <= crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_off
                .load(Ordering::Relaxed)
    {
        std::hint::cold_path();
        monitor_long_msgq_off(p);
    }
}

/// The long_message_queue part of the schedule-in: without any limit drop every low session
/// and `FS_MON_MSGQ_LEN_HIGH`; with one, forget the low sessions whose limit is gone and
/// check the upper limits again at the next growth of the queue. Returns whether there is one.
// Port of erts/emulator/beam/erl_process.c:10195-10204 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn schedule_in_long_msgq(psd: &mut AtomicPtr<ErtsPSD>, flags: &mut u32) -> bool {
    if crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed) == 0 {
        msgq_low::clear(psd);
        *flags &= !(FS_MON_MSGQ_LEN_LOW | FS_MON_MSGQ_LEN_HIGH);
        false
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
        true
    }
}

/// `monitor_long_msgq_on`: the queue grew past the lowest upper limit; report it to every
/// session whose upper limit is reached and that is not yet waiting for the lower one.
// Port of erts/emulator/beam/erl_trace.c:1878-1902 (monitor_long_msgq_on), OTP-29.1.1.
#[cold]
#[inline(never)]
fn monitor_long_msgq_on(p: &mut crate::CP<'_>) {
    let id = p.process().id();
    let (heap, _, psd) = p.rootset_mut();
    let qs = &mut heap.abi.sig_qs;
    let len = qs.mq_len as u64;
    let flags = &mut qs.flags;
    *flags &= !FS_MON_MSGQ_LEN_HIGH;
    walk_sessions(|session| {
        let on = session.system_monitor.limit(LONG_MSGQ);
        let weak_id = session.weak_id();
        if on != 0 && msgq_low::find(psd, *flags, weak_id).is_none() {
            if len >= on {
                monitor_generic(
                    id,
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
fn monitor_long_msgq_off(p: &mut crate::CP<'_>) {
    let id = p.process().id();
    let (heap, _, psd) = p.rootset_mut();
    let qs = &mut heap.abi.sig_qs;
    let len = qs.mq_len as i64;
    let flags = &mut qs.flags;
    walk_sessions(|session| {
        if let Some(low) = msgq_low::find(psd, *flags, session.weak_id()) {
            let off = session.system_monitor.long_msgq_off();
            if len <= off {
                monitor_generic(
                    id,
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
    let term =
        TermBuilder::new(&mut heap).tuple4(Term::atom(atoms::MONITOR), id, Term::atom(kind), spec);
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

/// Emit the event when a sender is suspended on a busy distribution entry.
// Port of erts/emulator/beam/erl_trace.c:1942-1948 (monitor_busy_dist_port), OTP-29.1.1.
pub(crate) fn monitor_busy_dist_port(sender: Pid, cid: Term) {
    if ERTS_SYSTEM_MONITOR_BUSY_DIST_PORT_CNT.load(Ordering::Relaxed) != 0 {
        walk_sessions(|session| {
            if session.system_monitor.busy_dist_port() {
                monitor_generic(sender.into(), atoms::BUSY_DIST_PORT, cid, session);
            }
            true
        });
    }
}
