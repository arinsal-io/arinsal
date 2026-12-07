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
use crate::process::Message;
use crate::receive::{FS_MON_MSGQ_LEN_HIGH, FS_MON_MSGQ_LEN_LOW};
use crate::trace::{ErtsTraceSession, walk_sessions};
use crate::{Pid, SchedulerType};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsSignalPrivQueues;
use arinsal_term::{
    HeapReservation, ProcessHeap, ProcessHeapHandle, Term, TermBuilder, atoms, copy_term,
    exc::{EXC_BADARG, EXC_SYSTEM_LIMIT, EXC_UNDEF},
    global_atoms, term_sequence,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant};

static INTERNAL_STATE: AtomicBool = AtomicBool::new(false);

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
    (arinsal_erts_process::erl_time_sup::erts_os_monotonic_time() / 1_000_000) as u64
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
    qs: &mut ErtsSignalPrivQueues,
    id: u64,
) {
    if qs.flags & FS_MON_MSGQ_LEN_HIGH != 0
        && qs.mq_len as u64
            >= crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on.load(Ordering::Relaxed)
    {
        monitor_long_msgq_on(psd, qs, id);
    }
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
        monitor_long_msgq_off(p);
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
fn monitor_long_msgq_on(psd: &mut AtomicPtr<ErtsPSD>, qs: &mut ErtsSignalPrivQueues, id: u64) {
    let len = qs.mq_len as u64;
    let flags = &mut qs.flags;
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
fn monitor_long_msgq_off(p: &mut crate::CP<'_>) {
    let (heap, _, psd) = p.rootset_mut();
    let id = heap.abi.self_pid;
    let qs = &mut heap.abi.sig_qs;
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

fn arg_name(term: Term) -> Option<&'static str> {
    global_atoms().text(term.as_atom()?)
}

/// Heap words required by `erts_bld_uint` / `erts_bld_uword` for an unsigned 64-bit value.
// Port of erts/emulator/beam/utils.c (erts_bld_uint), OTP-29.1.1.
#[inline]
fn uint_words(value: u64) -> usize {
    2 * usize::from(value > arinsal_term::MAX_SMALL as u64)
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
    scheduler: Option<&'static crate::Scheduler>,
}

/// Port of erts/emulator/beam/beam_debug.c:1431 (dirty_send_message), OTP-29.1.1.
fn dirty_send_message(env: &DirtyTestEnv, to: Term, tag: Term) {
    let (Some(to), Some(scheduler), Some(me)) = (
        Pid::from_term(to),
        env.scheduler.as_ref(),
        env.pid.to_term(),
    ) else {
        return;
    };
    let mut frag = arinsal_term::message::NodeFragment::new_message_buffer(3);
    let message = TermBuilder::new(&mut frag.fragment_mut()).tuple2(tag, me);
    let _ = scheduler.send(env.pid, to, Message::from_message_buffer(message, frag));
}

/// Port of erts/emulator/beam/beam_debug.c:1230-1427 (dirty_test), OTP-29.1.1.
fn dirty_test_body(
    env: &DirtyTestEnv,
    heap: &mut ProcessHeap,
    busy: bool,
    operation: Term,
    value: Term,
) -> Result<Term, &'static str> {
    match arg_name(operation) {
        Some("scheduler") if value == Term::atom(atoms::TYPE) => {
            Ok(scheduler_type_atom(crate::current_scheduler_type()))
        }
        Some("error") => match arg_name(value) {
            Some("notsup") => Err("notsup"),
            Some("undef") => Err("undef"),
            Some("badarith") => Err("badarith"),
            Some("noproc") => Err("noproc"),
            Some("system_limit") => Err("system_limit"),
            _ => Err("badarg"),
        },
        // Port of erts/emulator/beam/beam_debug.c:1277-1294 (dirty_test, copy), OTP-29.1.1:
        // copy `value` 1000 times, allocating each copy and cons cell directly via HAlloc.
        Some("copy") => {
            let mut res = Term::NIL;
            let mut alloc = ProcessHeapHandle(heap);
            for _ in 0..1000 {
                let cpy = copy_term(value, &mut alloc);
                res = TermBuilder::new(&mut alloc).cons(cpy, res);
            }
            Ok(res)
        }
        Some("send") => {
            dirty_send_message(env, value, Term::atom(atoms::OK));
            Ok(Term::atom(atoms::OK))
        }
        Some("wait") => {
            let milliseconds = arinsal_arith::big::to_i64(value).ok_or("badarg")?;
            ms_wait(milliseconds, busy);
            Ok(Term::atom(atoms::OK))
        }
        Some("ready_wait6_done") => {
            dirty_send_message(env, value, crate::atom_cache::put("ready"));
            ms_wait(6_000, false);
            dirty_send_message(env, value, crate::atom_cache::put("done"));
            Ok(Term::atom(atoms::OK))
        }
        Some(op @ ("alive_waitexiting" | "alive_waitexitingonly")) => {
            let dirty_io = crate::current_scheduler_type() == SchedulerType::DirtyIo;
            if crate::dirty::current_process_exiting() {
                return Err("badarg");
            }
            dirty_send_message(env, value, Term::atom(atoms::ALIVE));
            // Wait until dead.
            while !crate::dirty::current_process_exiting() {
                if dirty_io {
                    ms_wait(100, false);
                } else {
                    std::thread::yield_now();
                }
            }
            if op == "alive_waitexitingonly" {
                return Ok(Term::atom(atoms::OK));
            }
            ms_wait(1000, false);
            // Port of erts/emulator/beam/beam_debug.c:1412-1420 (dirty_test, alive_waitexiting),
            // OTP-29.1.1: HAlloc a 10_000-word bignum (1 header + 9_999 digits of 4711) and a
            // 3-word {ok, Big} tuple directly on the process heap/fragment.
            let mut alloc = ProcessHeapHandle(heap);
            let mut builder = TermBuilder::new(&mut alloc);
            let big = builder
                .pos_bignum_fill(9_999, |_| 4711)
                .expect("9999 digits fits BIG_ARITY_MAX");
            Ok(builder.tuple2(Term::atom(atoms::OK), big))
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
        "noproc" => exc::EXC_NOPROC,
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
    let (sched_type, bif, function): (_, crate::bif_table::Bif, _) = match arg_name(kind) {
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
    let p = &mut crate::CP::bif_p(c_p);
    if arg_name(arg1) == Some("reschedule") {
        // Reschedule operation after decrement of two until we reach zero. Switch between
        // dirty scheduler types when 'n' is evenly divided by 4. If the initial value wasn't
        // evenly dividable by 2, throw badarg exception.
        let Some(n) = arinsal_arith::big::to_i64(arg2).filter(|n| *n >= 0) else {
            return crate::natives::bif::bif_badarg(c_p);
        };
        if n == 0 {
            return crate::native_hooks::raw(Term::atom(atoms::OK));
        }
        let eint = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i64(n - 2);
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
        let mut argv = [Term::NIL; 3];
        let (argc, bif_number, sched_type) = match next_type {
            "dirty_io" => {
                argv[0] = arg1;
                argv[1] = eint;
                (2, BIF_ERTS_DEBUG_DIRTY_IO_2, SchedulerType::DirtyIo)
            }
            "dirty_cpu" => {
                argv[0] = arg1;
                argv[1] = eint;
                (2, BIF_ERTS_DEBUG_DIRTY_CPU_2, SchedulerType::DirtyCpu)
            }
            _ => {
                argv[0] = Term::atom(atoms::NORMAL);
                argv[1] = arg1;
                argv[2] = eint;
                (3, BIF_ERTS_DEBUG_DIRTY_3, SchedulerType::Normal)
            }
        };
        let bif = &BIF_TABLE[bif_number];
        return crate::natives::bif::erts_schedule_bif(
            c_p,
            reg,
            argv.as_ptr(),
            argc,
            i,
            trap_export(bif_number).mfa(),
            bif.implementation,
            sched_type,
            (bif.module, bif.name),
            bif.arity,
        );
    }
    let scheduler = crate::erl_process::erts_scheduler_if_started();
    // `sproc->next` is the real process (`erts_debug_dirty` calls execution_state).
    let pid = crate::erl_nfunc_sched::shadow_next(p.process())
        .and_then(crate::raw::dirty_shadow::ProcessLink::pid)
        .or_else(|| p.process().self_pid());
    let Some(pid) = pid else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let env = DirtyTestEnv { pid, scheduler };
    match dirty_test_body(&env, p.heap_mut(), kind == "dirty_cpu", arg1, arg2) {
        Ok(value) => crate::native_hooks::raw(value),
        Err(reason) => dirty_test_error(c_p, reason),
    }
}

/// `erts_debug:flat_size/1`.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_flat_size_1), OTP-29.1.1.
pub(crate) extern "C" fn flat_size_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::raw(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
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

/// Schedule a yielding allocation-histogram scan (`erts_alcu_gather_alloc_histograms`).
// Port of erts/emulator/beam/erl_alloc_util.c:7959-7998 (`erts_alcu_gather_alloc_histograms`),
// OTP-29.1.1.
pub(crate) fn erts_alcu_gather_alloc_histograms(
    allocator: &'static str,
    aux_work_tid: usize,
    hist_width: usize,
    hist_start: u64,
    flags: i64,
    iref: crate::natives::sys::alloc_info::ErtsIRefStorage,
) -> i64 {
    let Some(blockscan) = arinsal_alloc::typed::BlockscanState::new(allocator, aux_work_tid) else {
        return 0;
    };
    let proc = crate::erts_get_scheduler_data(crate::erts_current_proc_ref)
        .expect("gather_alloc_histograms runs on a scheduler");
    let scanner = Box::new(BlockscanScanner {
        blockscan,
        iref,
        proc,
        kind: BlockscanKind::Ahist(GatherAhistData {
            histograms: std::collections::HashMap::new(),
            hist_slot_start: hist_start,
            hist_slot_count: hist_width,
            flags,
            unscanned_size: 0,
            finish: None,
        }),
    });
    blockscan_dispatch(scanner, aux_work_tid);
    1
}

/// Schedule a yielding carrier-info scan (`erts_alcu_gather_carrier_info`).
// Port of erts/emulator/beam/erl_alloc_util.c:8289-8328 (`erts_alcu_gather_carrier_info`),
// OTP-29.1.1.
pub(crate) fn erts_alcu_gather_carrier_info(
    allocator: &'static str,
    aux_work_tid: usize,
    hist_width: usize,
    hist_start: u64,
    _flags: i64,
    iref: crate::natives::sys::alloc_info::ErtsIRefStorage,
) -> i64 {
    let Some(blockscan) = arinsal_alloc::typed::BlockscanState::new(allocator, aux_work_tid) else {
        return 0;
    };
    let proc = crate::erts_get_scheduler_data(crate::erts_current_proc_ref)
        .expect("gather_carrier_info runs on a scheduler");
    let allocator_atom = crate::atom_cache::put(allocator);
    let scanner = Box::new(BlockscanScanner {
        blockscan,
        iref,
        proc,
        kind: BlockscanKind::Cinfo(GatherCinfoData {
            allocator_atom,
            info_list: Vec::new(),
            // Port of erl_alloc_util.c:8321 (`gather_state->hist_slot_start = hist_start * 2`).
            hist_slot_start: hist_start.saturating_mul(2),
            hist_slot_count: hist_width,
            finish: None,
        }),
    });
    blockscan_dispatch(scanner, aux_work_tid);
    1
}

const GATHER_AHIST_FLAG_PER_PID: i64 = 1 << 0;
const GATHER_AHIST_FLAG_PER_PORT: i64 = 1 << 1;
const GATHER_AHIST_FLAG_PER_MFA: i64 = 1 << 2;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum HistOrigin {
    Atom(u32),
    Immed(u64),
    Mfa(u64, u64, usize),
}

struct GatherAhistFinishState {
    frag: arinsal_term::message::NodeFragment,
    entries: Vec<(HistOrigin, Term, Vec<u64>)>,
    result_list: Term,
}

// Port of erts/emulator/beam/erl_alloc_util.c:7674-7694 (`gather_ahist_t`), OTP-29.1.1.
struct GatherAhistData {
    // Standard HashMap uses the system allocator, avoiding the scanned erts allocators
    // (erl_alloc_util.c:7730).
    histograms: std::collections::HashMap<(HistOrigin, usize), Vec<u64>>,
    hist_slot_start: u64,
    hist_slot_count: usize,
    flags: i64,
    unscanned_size: usize,
    finish: Option<GatherAhistFinishState>,
}

struct GatherCinfoFinishState {
    frag: arinsal_term::message::NodeFragment,
    alloc_atoms: [Term; arinsal_alloc::ALLOCATOR_COUNT],
    result_list: Term,
}

// Port of erts/emulator/beam/erl_alloc_util.c:8018-8035 (`gather_cinfo_t`), OTP-29.1.1.
struct GatherCinfoData {
    allocator_atom: Term,
    // Standard Vec uses the system allocator, avoiding the scanned erts allocators
    // (erl_alloc_util.c:8048). Push during scan + pop during finish mirrors C's LIFO head list.
    info_list: Vec<arinsal_alloc::CarrierInfoNode>,
    hist_slot_start: u64,
    hist_slot_count: usize,
    finish: Option<GatherCinfoFinishState>,
}

enum BlockscanKind {
    Ahist(GatherAhistData),
    Cinfo(GatherCinfoData),
}

// Port of erts/emulator/beam/erl_alloc_util.c:7093-7126 (`blockscan_t`), OTP-29.1.1.
struct BlockscanScanner {
    blockscan: arinsal_alloc::typed::BlockscanState,
    iref: crate::natives::sys::alloc_info::ErtsIRefStorage,
    proc: crate::ProcRef,
    kind: BlockscanKind,
}

impl BlockscanScanner {
    #[inline]
    fn is_exiting(&self) -> bool {
        self.proc.proc_state().load(Ordering::Acquire) & crate::psflg::EXITING != 0
    }
}

#[derive(Default)]
struct BlockscanYieldQueue {
    current: Option<Box<BlockscanScanner>>,
    pending_next_op: Option<arinsal_alloc::BlockscanOp>,
    waiting: std::collections::VecDeque<Box<BlockscanScanner>>,
}

/// Per-aux-work-thread yielding allocator blockscan queue (`awdp->yield.alcu_blockscan`).
// Port of erts/emulator/beam/erl_alloc_util.h:269-274 (`ErtsAlcuBlockscanYieldData`), OTP-29.1.1.
pub(crate) struct ErtsAlcuBlockscanYieldData {
    later_op: std::cell::UnsafeCell<arinsal_thr_progress::ErtsThrPrgrLaterOp>,
    queue: std::cell::RefCell<BlockscanYieldQueue>,
}

impl ErtsAlcuBlockscanYieldData {
    // Port of erts/emulator/beam/erl_alloc_util.c:7559-7563 (`erts_alcu_blockscan_init`), OTP-29.1.1.
    pub(crate) fn new() -> Self {
        Self {
            later_op: std::cell::UnsafeCell::new(arinsal_thr_progress::ErtsThrPrgrLaterOp::new()),
            queue: std::cell::RefCell::new(BlockscanYieldQueue::default()),
        }
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:7443-7474 (`blockscan_dispatch`), OTP-29.1.1.
fn blockscan_dispatch(scanner: Box<BlockscanScanner>, aux_work_tid: usize) {
    crate::erl_process::erts_scheduler().erts_schedule_misc_aux_work(aux_work_tid, move || {
        blockscan_sched_trampoline(scanner);
    });
}

// Port of erts/emulator/beam/erl_alloc_util.c:7419-7441 (`blockscan_sched_trampoline`), OTP-29.1.1.
fn blockscan_sched_trampoline(scanner: Box<BlockscanScanner>) {
    crate::erl_process::with_current_alcu_blockscan(|aux_work_data, yield_data| {
        let mut queue = yield_data.queue.borrow_mut();
        if queue.current.is_some() {
            queue.waiting.push_back(scanner);
        } else {
            queue.current = Some(scanner);
        }
        drop(queue);
        crate::erl_process::erts_more_yield_aux_work(aux_work_data);
    });
}

// Port of erts/emulator/beam/erl_alloc_util.c:7476-7489 (`continue_scan_after_thr_prgr`), OTP-29.1.1.
fn continue_scan_after_thr_prgr(_arg: *mut ()) {
    crate::erl_process::with_current_alcu_blockscan(|aux_work_data, yield_data| {
        let mut queue = yield_data.queue.borrow_mut();
        let next_op = queue.pending_next_op.take();
        if let Some(scanner) = queue.current.as_mut() {
            scanner.blockscan.set_next_op(next_op);
        }
        drop(queue);
        crate::erl_process::erts_more_yield_aux_work(aux_work_data);
    });
}

// Port of erts/emulator/beam/erl_alloc_util.c:7491-7515 (`next_scanner_after_thr_prgr`), OTP-29.1.1.
fn next_scanner_after_thr_prgr(_arg: *mut ()) {
    crate::erl_process::with_current_alcu_blockscan(|aux_work_data, yield_data| {
        let finished = {
            let mut queue = yield_data.queue.borrow_mut();
            let finished = queue.current.take();
            queue.current = queue.waiting.pop_front();
            finished
        };
        drop(finished);
        crate::erl_process::erts_more_yield_aux_work(aux_work_data);
    });
}

/// Drive one yielded step of the current allocator blockscan job on this aux-work thread.
/// Returns `true` if `ERTS_SSI_AUX_WORK_YIELD` must remain set for the next tick.
// Port of erts/emulator/beam/erl_alloc_util.c:7517-7557 (`erts_handle_yielded_alcu_blockscan`),
// OTP-29.1.1.
pub(crate) fn erts_handle_yielded_alcu_blockscan(
    esdp: Option<&crate::ErtsSchedulerData>,
    _aux_work_data: &arinsal_erts_process::ErtsAuxWorkData,
    yield_data: &ErtsAlcuBlockscanYieldData,
) -> bool {
    let mut queue = yield_data.queue.borrow_mut();
    let Some(scanner) = queue.current.as_mut() else {
        return false;
    };
    let Some(next_op) = scanner.blockscan.next_op() else {
        return false;
    };
    let more = if next_op == arinsal_alloc::BlockscanOp::Finish {
        blockscan_finish(scanner)
    } else {
        let exiting = scanner.is_exiting();
        match &mut scanner.kind {
            BlockscanKind::Ahist(data) => {
                let flags = data.flags;
                let hist_slot_start = data.hist_slot_start;
                let hist_slot_count = data.hist_slot_count;
                let histograms = &mut data.histograms;
                scanner.blockscan.step_sweep(
                    exiting,
                    |tag, block_size| {
                        gather_ahist_update(
                            histograms,
                            flags,
                            hist_slot_start,
                            hist_slot_count,
                            tag,
                            block_size,
                        );
                    },
                    &mut data.unscanned_size,
                )
            }
            BlockscanKind::Cinfo(data) => {
                let hist_slot_start = data.hist_slot_start;
                let hist_slot_count = data.hist_slot_count;
                let info_list = &mut data.info_list;
                scanner.blockscan.step_sweep_carriers(
                    exiting,
                    hist_slot_start,
                    hist_slot_count,
                    |node| info_list.push(node),
                )
            }
        }
    };

    if more {
        let Some(esdp) = esdp else {
            // Regular aux thread; keep going without waiting for thread progress.
            return true;
        };
        // Normal scheduler: wait for thread progress before re-linking dummy carriers or freeing.
        queue.pending_next_op = scanner.blockscan.take_next_op();
        drop(queue);
        crate::erts_schedule_thr_prgr_later_op(
            esdp,
            continue_scan_after_thr_prgr,
            std::ptr::null_mut(),
            yield_data.later_op.get(),
        );
        false
    } else {
        let Some(esdp) = esdp else {
            let finished = queue.current.take();
            queue.current = queue.waiting.pop_front();
            let has_next = queue.current.is_some();
            drop(queue);
            drop(finished);
            return has_next;
        };
        let _ = scanner.blockscan.take_next_op();
        drop(queue);
        crate::erts_schedule_thr_prgr_later_op(
            esdp,
            next_scanner_after_thr_prgr,
            std::ptr::null_mut(),
            yield_data.later_op.get(),
        );
        false
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:7286-7296 (`blockscan_finish`), OTP-29.1.1.
fn blockscan_finish(scanner: &mut BlockscanScanner) -> bool {
    if scanner.is_exiting() {
        match &mut scanner.kind {
            BlockscanKind::Ahist(data) => gather_ahist_abort(data),
            BlockscanKind::Cinfo(data) => gather_cinfo_abort(data),
        }
        return false;
    }
    scanner
        .blockscan
        .set_current_op(arinsal_alloc::BlockscanOp::Finish);
    match &mut scanner.kind {
        BlockscanKind::Ahist(data) => gather_ahist_finish(&scanner.iref, &scanner.proc, data),
        BlockscanKind::Cinfo(data) => gather_cinfo_finish(&scanner.iref, &scanner.proc, data),
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:7696-7745 (`gather_ahist_update`), OTP-29.1.1.
fn gather_ahist_update(
    histograms: &mut std::collections::HashMap<(HistOrigin, usize), Vec<u64>>,
    flags: i64,
    hist_slot_start: u64,
    hist_slot_count: usize,
    tag: arinsal_alloc::AlcuAtag,
    block_size: usize,
) {
    let origin = if tag.term != arinsal_term::THE_NON_VALUE {
        if let Some(immed) = Term::from_immed_word(tag.term) {
            if (immed.is_pid() && (flags & GATHER_AHIST_FLAG_PER_PID) != 0)
                || (immed.is_port() && (flags & GATHER_AHIST_FLAG_PER_PORT) != 0)
            {
                HistOrigin::Immed(tag.term)
            } else {
                HistOrigin::Atom(tag.id_atom_index())
            }
        } else if arinsal_term::is_cp(tag.term) {
            if let Some(mfa) = crate::beam_ranges::erts_find_function_from_pc(tag.term as usize) {
                if (flags & GATHER_AHIST_FLAG_PER_MFA) != 0 {
                    HistOrigin::Mfa(mfa.module, mfa.function, mfa.arity)
                } else {
                    HistOrigin::Immed(mfa.module)
                }
            } else {
                HistOrigin::Atom(tag.id_atom_index())
            }
        } else {
            HistOrigin::Atom(tag.id_atom_index())
        }
    } else {
        HistOrigin::Atom(tag.id_atom_index())
    };
    let v = (block_size as u64) / hist_slot_start;
    let slot = if v == 0 {
        0
    } else {
        (64 - v.leading_zeros() as usize).min(hist_slot_count - 1)
    };
    let counts = histograms
        .entry((origin, tag.type_number()))
        .or_insert_with(|| vec![0u64; hist_slot_count]);
    counts[slot] += 1;
}

// Port of erts/emulator/beam/erl_alloc_util.c:7804-7868 (`gather_ahist_append_result`), OTP-29.1.1.
fn gather_ahist_append_result(
    finish: &mut GatherAhistFinishState,
    origin: HistOrigin,
    type_atom: Term,
    counts: &[u64],
    slot_terms: &mut Vec<Term>,
) {
    slot_terms.clear();
    let mut alloc = finish.frag.fragment_mut();
    let mut builder = TermBuilder::new(&mut alloc);
    for &count in counts {
        slot_terms.push(builder.int_from_u64(count));
    }
    let hist_tuple = builder
        .tuple(slot_terms)
        .expect("histogram tuple fits message buffer");
    let identity = match origin {
        HistOrigin::Atom(idx) => Term::atom(arinsal_term::Atom(idx)),
        HistOrigin::Immed(word) => Term::from_immed_word(word).expect("immediate origin term"),
        HistOrigin::Mfa(module, function, arity) => builder.tuple3(
            Term::from_immed_word(module).expect("mfa module atom"),
            Term::from_immed_word(function).expect("mfa function atom"),
            Term::make_small(arity as i64),
        ),
    };
    let tag_tuple = builder.tuple3(identity, type_atom, hist_tuple);
    finish.result_list = builder.cons(tag_tuple, finish.result_list);
}

// Port of erts/emulator/beam/erl_alloc_util.c:7870-7901 (`gather_ahist_send`), OTP-29.1.1.
fn gather_ahist_send(
    iref: &crate::natives::sys::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherAhistData,
) {
    let mut finish = data
        .finish
        .take()
        .expect("gather_ahist_send called after building_result");
    let result_tuple = {
        let mut alloc = finish.frag.fragment_mut();
        let mut builder = TermBuilder::new(&mut alloc);
        let task_ref = iref.make_ref(&mut builder);
        let unscanned_term = builder.int_from_u64(data.unscanned_size as u64);
        builder.tuple3(task_ref, unscanned_term, finish.result_list)
    };
    let _ = crate::erl_process::erts_scheduler().erts_queue_system_message(
        proc,
        Message::from_message_buffer(result_tuple, finish.frag),
    );
}

// Port of erts/emulator/beam/erl_alloc_util.c:7903-7937 (`gather_ahist_finish`), OTP-29.1.1.
fn gather_ahist_finish(
    iref: &crate::natives::sys::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherAhistData,
) -> bool {
    if data.finish.is_none() {
        let entries: Vec<(HistOrigin, Term, Vec<u64>)> = data
            .histograms
            .drain()
            .map(|((origin, type_num), counts)| {
                let type_atom = arinsal_alloc::typed::ErtsAlcType::description_by_number(type_num)
                    .map(crate::atom_cache::put)
                    .unwrap_or_else(|| Term::atom(atoms::UNDEFINED));
                (origin, type_atom, counts)
            })
            .collect();
        let mut hsz = 4 + iref.heap_size() + uint_words(data.unscanned_size as u64);
        for (origin, _, counts) in &entries {
            hsz += 2 + 4 + (1 + data.hist_slot_count);
            if matches!(origin, HistOrigin::Mfa(_, _, _)) {
                hsz += 4;
            }
            for &count in counts {
                hsz += uint_words(count);
            }
        }
        data.finish = Some(GatherAhistFinishState {
            frag: arinsal_term::message::NodeFragment::new_message_buffer(hsz),
            entries,
            result_list: Term::NIL,
        });
    }

    let finish = data.finish.as_mut().expect("finish state initialized");
    let budget = arinsal_alloc::BLOCKSCAN_REDUCTIONS as usize;
    let mut slot_terms = Vec::with_capacity(data.hist_slot_count);
    let mut processed = 0usize;
    while processed < budget {
        let Some((origin, type_atom, counts)) = finish.entries.pop() else {
            break;
        };
        gather_ahist_append_result(finish, origin, type_atom, &counts, &mut slot_terms);
        processed += 1;
    }
    if !finish.entries.is_empty() {
        return true;
    }

    gather_ahist_send(iref, proc, data);
    false
}

// Port of erts/emulator/beam/erl_alloc_util.c:7946-7957 (`gather_ahist_abort`), OTP-29.1.1.
fn gather_ahist_abort(data: &mut GatherAhistData) {
    // Drops any partially-built message buffer (erts_factory_undo) and remaining histogram entries.
    data.finish = None;
    data.histograms.clear();
}

// Port of erts/emulator/beam/erl_alloc_util.c:8111-8204 (`gather_cinfo_append_result`), OTP-29.1.1.
fn gather_cinfo_append_result(
    finish: &mut GatherCinfoFinishState,
    allocator_atom: Term,
    info: arinsal_alloc::CarrierInfoNode,
    slot_terms: &mut Vec<Term>,
) {
    slot_terms.clear();
    let mut alloc = finish.frag.fragment_mut();
    let mut builder = TermBuilder::new(&mut alloc);

    let mut block_list = Term::NIL;
    for ix in 0..arinsal_alloc::ALLOCATOR_COUNT {
        let count = info.alloc_count[ix];
        let size = info.alloc_size[ix];
        if count > 0 {
            let block_count = builder.int_from_u64(count as u64);
            let block_size = builder.int_from_u64(size as u64);
            let alloc_tuple = builder.tuple3(finish.alloc_atoms[ix], block_count, block_size);
            block_list = builder.cons(alloc_tuple, block_list);
        }
    }

    for &count in &info.free_histogram {
        slot_terms.push(builder.int_from_u64(count as u64));
    }
    let histogram_tuple = builder
        .tuple(slot_terms)
        .expect("carrier free histogram tuple fits message buffer");

    let carrier_size = builder.int_from_u64(info.carrier_size as u64);
    let unscanned_size = builder.int_from_u64(info.unscanned_size as u64);
    let in_pool = if info.in_pool {
        Term::atom(atoms::TRUE)
    } else {
        Term::atom(atoms::FALSE)
    };
    let carrier_tuple = builder
        .tuple(&[
            allocator_atom,
            in_pool,
            carrier_size,
            unscanned_size,
            block_list,
            histogram_tuple,
        ])
        .expect("carrier info tuple fits message buffer");

    finish.result_list = builder.cons(carrier_tuple, finish.result_list);
}

// Port of erts/emulator/beam/erl_alloc_util.c:8206-8232 (`gather_cinfo_send`), OTP-29.1.1.
fn gather_cinfo_send(
    iref: &crate::natives::sys::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherCinfoData,
) {
    let mut finish = data
        .finish
        .take()
        .expect("gather_cinfo_send called after building_result");
    let result_tuple = {
        let mut alloc = finish.frag.fragment_mut();
        let mut builder = TermBuilder::new(&mut alloc);
        let task_ref = iref.make_ref(&mut builder);
        builder.tuple2(task_ref, finish.result_list)
    };
    let _ = crate::erl_process::erts_scheduler().erts_queue_system_message(
        proc,
        Message::from_message_buffer(result_tuple, finish.frag),
    );
}

// Port of erts/emulator/beam/erl_alloc_util.c:8234-8271 (`gather_cinfo_finish`), OTP-29.1.1.
fn gather_cinfo_finish(
    iref: &crate::natives::sys::alloc_info::ErtsIRefStorage,
    proc: &crate::ProcRef,
    data: &mut GatherCinfoData,
) -> bool {
    if data.finish.is_none() {
        let alloc_atoms =
            std::array::from_fn(|ix| crate::atom_cache::put(arinsal_alloc::ALLOCATOR_NAMES[ix]));
        let mut hsz = 3 + iref.heap_size();
        for info in &data.info_list {
            // Free block histogram (empty tuple uses static global_empty_tuple = 0 heap words).
            if data.hist_slot_count > 0 {
                hsz += 1 + data.hist_slot_count;
                for &count in &info.free_histogram {
                    hsz += uint_words(count as u64);
                }
            }
            // Per-type block list: cons (2) + 3-tuple (4) + integer words.
            for ix in 0..arinsal_alloc::ALLOCATOR_COUNT {
                let count = info.alloc_count[ix];
                let size = info.alloc_size[ix];
                if count > 0 {
                    hsz += 2 + 4 + uint_words(count as u64) + uint_words(size as u64);
                }
            }
            // Carrier 6-tuple (7) + carrier_size + unscanned_size + outer cons (2).
            hsz += 7
                + uint_words(info.carrier_size as u64)
                + uint_words(info.unscanned_size as u64)
                + 2;
        }
        data.finish = Some(GatherCinfoFinishState {
            frag: arinsal_term::message::NodeFragment::new_message_buffer(hsz),
            alloc_atoms,
            result_list: Term::NIL,
        });
    }

    let finish = data.finish.as_mut().expect("finish state initialized");
    let budget = arinsal_alloc::BLOCKSCAN_REDUCTIONS as usize;
    let mut slot_terms = Vec::with_capacity(data.hist_slot_count);
    let mut processed = 0usize;
    while processed < budget {
        let Some(current) = data.info_list.pop() else {
            break;
        };
        gather_cinfo_append_result(finish, data.allocator_atom, current, &mut slot_terms);
        processed += 1;
    }
    if !data.info_list.is_empty() {
        return true;
    }

    gather_cinfo_send(iref, proc, data);
    false
}

// Port of erts/emulator/beam/erl_alloc_util.c:8273-8287 (`gather_cinfo_abort`), OTP-29.1.1.
fn gather_cinfo_abort(data: &mut GatherCinfoData) {
    // Drops any partially-built message buffer (erts_factory_undo) and remaining carrier nodes.
    data.finish = None;
    data.info_list.clear();
}

/// Port of erts/emulator/beam/erl_bif_info.c:4591-4928 (`erts_debug_get_internal_state_1`,
/// tuple selectors), OTP-29.1.1.
fn internal_state_tuple_get(
    p: &mut crate::CP<'_>,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
) -> Option<Term> {
    let (arity, fields) = crate::natives::raw::tuple_prefix::<3>(selector)?;
    let name = arg_name(fields[0])?;
    if arity == 3 {
        return match name {
            // Port of erts/emulator/beam/erl_bif_info.c:4920-4922, OTP-29.1.1.
            "term_to_binary" => Some(crate::natives::external::erts_debug_term_to_binary(
                p, fields[1], fields[2],
            )),
            // Port of erts/emulator/beam/erl_bif_info.c:4891-4911, OTP-29.1.1.
            "check_time_config" => {
                let valid_correction =
                    fields[1] == Term::atom(atoms::TRUE) || fields[1] == Term::atom(atoms::FALSE);
                let valid_mode = matches!(
                    arg_name(fields[2]),
                    Some("no_time_warp" | "single_time_warp" | "multi_time_warp")
                );
                (valid_correction && valid_mode).then(|| Term::atom(atoms::TRUE))
            }
            // Port of erts/emulator/beam/erl_bif_info.c:4912-4919, OTP-29.1.1.
            "make_unique_integer" => {
                let (Some(first), Some(second)) = (
                    arinsal_arith::big::term_to_uint(fields[1]),
                    arinsal_arith::big::term_to_uint(fields[2]),
                ) else {
                    return Some(erts_bif_prep_error(p, EXC_BADARG));
                };
                let value = crate::unique::debug_make_unique_integer(first, second);
                Some(TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i128(value))
            }
            _ => None,
        };
    }
    if arity != 2 {
        return None;
    }
    let value = fields[1];
    match name {
        // Port of erts/emulator/beam/erl_bif_info.c:4842-4852 ({atom, Ix}), OTP-29.1.1.
        "atom" => {
            let Some(index) = arinsal_arith::big::term_to_uint(value)
                .and_then(|value| usize::try_from(value).ok())
            else {
                return Some(erts_bif_prep_error(p, EXC_BADARG));
            };
            let table = global_atoms();
            while index >= table.len() {
                let size = table.len();
                let name = format!("am{size:x}");
                if table.intern(&name).is_err() {
                    return Some(erts_bif_prep_error(p, EXC_SYSTEM_LIMIT));
                }
            }
            Some(Term::atom(arinsal_term::Atom(index as u32)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4834-4841 ({internal_hash, Term}), OTP-29.1.1.
        "internal_hash" => {
            let hash = arinsal_term::internal_hash(value);
            Some(TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(hash))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4609-4625 ({connection_id, Node}), OTP-29.1.1.
        "connection_id" => {
            let Some(node) = arg_name(value) else {
                return Some(erts_bif_prep_error(p, EXC_BADARG));
            };
            let Some(dep) = crate::node_tables::find_dist_entry(node) else {
                return Some(erts_bif_prep_error(p, EXC_BADARG));
            };
            let con_id = {
                let entry = dep.lock();
                if !entry.connected {
                    return Some(erts_bif_prep_error(p, EXC_BADARG));
                }
                u64::from(entry.connection_id)
            };
            Some(TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(con_id))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4881-4886 ({native_record_def, Rec}), OTP-29.1.1.
        "native_record_def" => value.record_snapshot().map(|record| record.definition),
        // Port of erts/emulator/beam/erl_bif_info.c:4595-4601, OTP-29.1.1.
        "node_and_dist_references" if arg_name(value) == Some("blocked") => {
            if crate::erts_is_multi_scheduling_blocked() == "enabled" {
                return Some(erts_bif_prep_error(p, EXC_BADARG));
            }
            Some(node_and_dist_references(p))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4602-4608 ({process_status, Pid}), OTP-29.1.1.
        "process_status" => {
            let pid = crate::Pid::from_term(value)?;
            if Some(pid) == p.process().self_pid() {
                return Some(Term::atom(atoms::RUNNING));
            }
            // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_status), OTP-29.1.1.
            let status = if crate::process::process_alive(pid) {
                crate::atom_cache::put(crate::process::remote_status(pid))
            } else {
                Term::atom(atoms::UNDEFINED)
            };
            Some(status)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4626-4664 ({link_list, Pid}), OTP-29.1.1.
        "link_list" => {
            let pid = crate::Pid::from_term(value)?;
            if Some(pid) != p.process().self_pid() {
                return match remote_relations(p, esdp, pid) {
                    Some(relations) => Some(internal_link_list_from(p, &relations.links)),
                    None => Some(Term::atom(atoms::UNDEFINED)),
                };
            }
            match current_relations(p) {
                Some(relations) => Some(internal_link_list_from(p, &relations.links)),
                None => Some(p.erts_bif_exited()),
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4692-4735 ({monitor_list, Pid}), OTP-29.1.1.
        "monitor_list" => {
            let pid = crate::Pid::from_term(value)?;
            if Some(pid) != p.process().self_pid() {
                return match remote_relations(p, esdp, pid) {
                    Some(relations) => Some(internal_monitor_list_from(
                        p,
                        &relations.monitors,
                        &relations.monitored_by,
                    )),
                    None => Some(Term::atom(atoms::UNDEFINED)),
                };
            }
            match current_relations(p) {
                Some(relations) => Some(internal_monitor_list_from(
                    p,
                    &relations.monitors,
                    &relations.monitored_by,
                )),
                None => Some(p.erts_bif_exited()),
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4751-4761 ({channel_number, Node}), OTP-29.1.1.
        "channel_number" => match arg_name(value) {
            Some("nonode@nohost") => Some(Term::make_small(0)),
            Some(node) => {
                let channel = crate::node_tables::find_dist_entry(node).and_then(|dep| {
                    let entry = dep.lock();
                    entry.connected.then_some(u64::from(entry.connection_id))
                });
                match channel {
                    Some(channel) => Some(
                        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                            .int_from_u64(channel),
                    ),
                    None => Some(Term::atom(atoms::UNDEFINED)),
                }
            }
            None => Some(Term::atom(atoms::UNDEFINED)),
        },
        // Port of erts/emulator/beam/erl_bif_info.c:4802-4812 ({dist_ctrl, Node}), OTP-29.1.1.
        "dist_ctrl" => {
            let controller = arg_name(value).and_then(|node| {
                let dep = crate::node_tables::find_dist_entry(node)?;
                let entry = dep.lock();
                entry.connected.then(|| {
                    entry
                        .dist
                        .as_ref()
                        .and_then(|state| state.port_id.or_else(|| state.owner.to_term()))
                })?
            });
            Some(controller.unwrap_or_else(|| Term::atom(atoms::UNDEFINED)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4824-4833 ({reader_groups_map, N}), OTP-29.1.1.
        "reader_groups_map" => {
            let groups = value.as_small()?;
            if !(1..=i64::from(i32::MAX)).contains(&groups) {
                return None;
            }
            Some(crate::natives::erl_cpu_topology::erts_debug_reader_groups_map(p, groups))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4821-4823, OTP-29.1.1.
        "fake_scheduler_bindings" => {
            let mode = arg_name(value)?;
            Some(crate::natives::sys::fake_scheduler_bindings(p, mode))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4813-4820, OTP-29.1.1.
        "atom_out_cache_index" => {
            let atom = value.as_atom()?;
            Some(Term::make_small(i64::from(atom.0 % 2039)))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4762-4801 ({binary_info, Bin}), OTP-29.1.1.
        "binary_info" => {
            let view = arinsal_term::raw::BinRef::try_from(value).ok()?;
            if let Some(owner) = arinsal_term::binary_owner(value) {
                let orig_size = view.referenced_byte_size() as u64;
                let nbytes = view.bit_len().div_ceil(8) as u64;
                let flags = owner.flags().unwrap_or(0) as i64;
                let heap_size = 3 + 5 + uint_words(orig_size) + uint_words(nbytes);
                let mut hp = HeapReservation::new(p.heap_mut(), heap_size);
                let mut builder = TermBuilder::new(&mut hp);
                let orig_term = builder.int_from_u64(orig_size);
                let bin_info = builder.tuple2(Term::atom(atoms::BINARY), orig_term);
                let size_term = builder.int_from_u64(nbytes);
                let res = builder.tuple4(
                    crate::atom_cache::put("refc_binary"),
                    size_term,
                    bin_info,
                    Term::make_small(flags),
                );
                debug_assert_eq!(hp.cursor(), hp.limit());
                Some(res)
            } else {
                Some(crate::atom_cache::put("heap_binary"))
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4853-4880 ({magic_ref, Ref}), OTP-29.1.1.
        "magic_ref" => {
            if !value.is_magic_ref() {
                return Some(Term::atom(atoms::FALSE));
            }
            let Some(owner) = value.magic_owner() else {
                return Some(Term::atom(atoms::FALSE));
            };
            let address = arinsal_term::MagicBin::as_ptr(&owner) as u64;
            let references = owner.refc().saturating_sub(1) as u64;
            let test_type = Term::atom(if owner.downcast_ref::<EmptyMagicRef>().is_some() {
                atoms::TRUE
            } else {
                atoms::FALSE
            });
            let sz = 4 + uint_words(address) + uint_words(references);
            let mut hp = HeapReservation::new(p.heap_mut(), sz);
            let mut builder = TermBuilder::new(&mut hp);
            let address_term = builder.int_from_u64(address);
            let references_term = builder.int_from_u64(references);
            let res = builder.tuple3(address_term, references_term, test_type);
            debug_assert_eq!(hp.cursor(), hp.limit());
            Some(res)
        }
        _ => None,
    }
}

/// Port of erts/emulator/beam/erl_db.c:5765-5785 (`erts_ets_colliding_names`), OTP-29.1.1.
fn colliding_names(p: &mut crate::CP<'_>, name: arinsal_term::Atom, count: u64) -> Term {
    const META_NAME_TAB_MASK: u64 = 8191;
    let Ok(mut remaining) = usize::try_from(count) else {
        return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
    };
    let Some(words) = remaining.checked_mul(2) else {
        return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
    };
    if remaining == 0 {
        return Term::NIL;
    }
    let atom_index = u64::from(name.0);
    let mut hp = HeapReservation::new(p.heap_mut(), words);
    let mut builder = TermBuilder::new(&mut hp);
    let mut list = Term::NIL;
    let mut index = atom_index & META_NAME_TAB_MASK;
    while remaining > 0 {
        if index != atom_index {
            while (global_atoms().len() as u64) <= index {
                let next = global_atoms().len();
                let text = format!("am{next:x}");
                if global_atoms().intern(&text).is_err() {
                    drop(hp);
                    return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
                }
            }
            list = builder.cons(Term::atom(arinsal_term::Atom(index as u32)), list);
            remaining -= 1;
        }
        index += META_NAME_TAB_MASK + 1;
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    list
}

/// Port of erts/emulator/beam/erl_node_tables.c:1282-1351 (`erts_get_node_and_dist_references`),
/// called by erl_bif_info.c:4354, OTP-29.1.1.
fn node_and_dist_references(p: &mut crate::CP<'_>) -> Term {
    let (ets_identity_counts, timer_identity_counts) = {
        // erl_node_tables.c (setup_reference_table) visits BIF timers with thread progress
        // blocked so a remote cancel cannot free a message while it is being inspected.
        let mut ets_counts = HashMap::new();
        let mut timer_counts = HashMap::new();
        if let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() {
            scheduler.erts_db_foreach_scheduler(|data| {
                data.ets_tables
                    .foreach_table(|table| table.count_external_identities(&mut ets_counts));
            });
            for identities in
                scheduler.erts_debug_bif_timer_foreach(collect_term_external_identities)
            {
                for key in identities {
                    *timer_counts.entry(key).or_insert(0) += 1;
                }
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
    let external_entries: Vec<((arinsal_term::Atom, u32), [usize; 3])> = counts
        .into_iter()
        .filter(|&((node, _), [ets, bin, timer])| {
            (ets != 0 || bin != 0 || timer != 0) && node != atoms::NONAME
        })
        .collect();

    // Pass 1: size the entire reference table term (reference_table_term(NULL, NULL, &size)).
    // Fixed structure: 52 words for local node_references + dist_references + outer 2-tuple.
    let mut sz = 52usize;
    for &((_, creation), [ets_count, binary_count, timer_count]) in &external_entries {
        let total = (ets_count + binary_count + timer_count) as u64;
        // {Node, Creation}(3) + {system, undefined}(3) + {OwnerId, Cats}(3) + [Owner](2)
        // + {NodeId, Count, Owners}(4) + CONS(2) = 17 words, plus uints and category pairs.
        sz += 17 + uint_words(u64::from(creation)) + uint_words(total);
        for count in [ets_count, binary_count, timer_count] {
            if count > 0 {
                sz += 5 + uint_words(count as u64);
            }
        }
    }

    // Pass 2: HAlloc once and write all tuples and cons cells.
    let local_node = Term::atom(atoms::NONAME);
    let system = Term::atom(atoms::SYSTEM);
    let undefined = Term::atom(atoms::UNDEFINED);
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);

    let system_reference = builder.tuple2(system, Term::make_small(1));
    let system_owner = builder.tuple2(system, undefined);
    let system_references = builder.cons(system_reference, Term::NIL);
    let system_entry = builder.tuple2(system_owner, system_references);
    let local_reference = builder.tuple2(local_node, Term::make_small(0));
    let local_owners = builder.cons(system_entry, Term::NIL);
    let node_ref_entry = builder.tuple3(local_reference, Term::make_small(1), local_owners);

    let mut node_references = Term::NIL;
    for &((node, creation), [ets_count, binary_count, timer_count]) in external_entries.iter().rev()
    {
        let creation_term = builder.int_from_u64(u64::from(creation));
        let node_id = builder.tuple2(Term::atom(node), creation_term);
        let mut categories = Term::NIL;
        if timer_count > 0 {
            let count_term = builder.int_from_u64(timer_count as u64);
            let pair = builder.tuple2(crate::atom_cache::put("timer"), count_term);
            categories = builder.cons(pair, categories);
        }
        if binary_count > 0 {
            let count_term = builder.int_from_u64(binary_count as u64);
            let pair = builder.tuple2(Term::atom(atoms::BINARY), count_term);
            categories = builder.cons(pair, categories);
        }
        if ets_count > 0 {
            let count_term = builder.int_from_u64(ets_count as u64);
            let pair = builder.tuple2(Term::atom(atoms::ETS), count_term);
            categories = builder.cons(pair, categories);
        }
        let count_term = builder.int_from_u64((ets_count + binary_count + timer_count) as u64);
        let owner_id = builder.tuple2(system, undefined);
        let owner = builder.tuple2(owner_id, categories);
        let owners = builder.cons(owner, Term::NIL);
        let entry = builder.tuple3(node_id, count_term, owners);
        node_references = builder.cons(entry, node_references);
    }
    node_references = builder.cons(node_ref_entry, node_references);

    let node_owner = builder.tuple2(Term::atom(atoms::NODE), local_reference);
    let node_reference = builder.tuple2(Term::atom(atoms::NODE), Term::make_small(1));
    let node_owners = builder.cons(node_reference, Term::NIL);
    let node_entry = builder.tuple2(node_owner, node_owners);
    let dist_references = builder.cons(node_entry, Term::NIL);
    let dist_references = builder.cons(system_entry, dist_references);
    let dist_entry = builder.tuple3(local_node, Term::make_small(2), dist_references);
    let dist_entries = builder.cons(dist_entry, Term::NIL);
    let node_pair = builder.tuple2(crate::atom_cache::put("node_references"), node_references);
    let dist_pair = builder.tuple2(crate::atom_cache::put("dist_references"), dist_entries);
    let res = builder.tuple2(node_pair, dist_pair);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_node_tables.c (insert_term), OTP-29.1.1.
fn collect_term_external_identities(term: Term) -> Vec<(arinsal_term::Atom, u32)> {
    let mut found = Vec::new();
    let mut pending = vec![term];
    while let Some(term) = pending.pop() {
        match term.classify() {
            arinsal_term::TermKind::Pid
            | arinsal_term::TermKind::Port
            | arinsal_term::TermKind::Ref => match term.identity() {
                Some(arinsal_term::Identity::Pid { node, creation, .. })
                | Some(arinsal_term::Identity::Port { node, creation, .. })
                | Some(arinsal_term::Identity::Ref { node, creation, .. })
                    if node != atoms::NONAME =>
                {
                    found.push((node, creation));
                }
                _ => {}
            },
            arinsal_term::TermKind::Tuple
            | arinsal_term::TermKind::Record
            | arinsal_term::TermKind::List => {
                if let Some(elements) = term_sequence(term) {
                    pending.extend(elements);
                }
            }
            arinsal_term::TermKind::Map => {
                if let Some(pairs) = arinsal_term::record_map_pairs(term) {
                    pending.extend(pairs.into_iter().flat_map(|(key, value)| [key, value]));
                }
            }
            _ => {}
        }
    }
    found
}

/// Port of erts/emulator/beam/erl_bif_info.c:381-489 (`make_link_list`, `calc_lnk_size`,
/// `make_one_lnk_element`), OTP-29.1.1.
fn internal_link_list_from(p: &mut crate::CP<'_>, links: &[(crate::Pid, bool)]) -> Term {
    let mut sz = 0usize;
    for &(pid, _) in links {
        if pid.to_term().is_some() {
            sz += 8 + uint_words(u64::from(pid.number()));
        }
    }
    if sz == 0 {
        return Term::NIL;
    }
    let tag = crate::atom_cache::put("erl_link");
    let process_atom = Term::atom(atoms::PROCESS);
    let linked = crate::atom_cache::put("linked");
    let unlinking_atom = crate::atom_cache::put("unlinking");
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for &(pid, unlinking) in links.iter().rev() {
        let Some(pid_term) = pid.to_term() else {
            continue;
        };
        let id = builder.int_from_u64(u64::from(pid.number()));
        let state = if unlinking { unlinking_atom } else { linked };
        let tup = builder.tuple5(tag, process_atom, pid_term, state, id);
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// The links and monitors of one process, copied out under its main lock.
struct Relations {
    links: Vec<(crate::Pid, bool)>,
    monitors: Vec<(u64, crate::Pid, Term)>,
    monitored_by: Vec<(u64, MonitorEntity, Term)>,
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
                .links()
                .iter()
                .map(|node| {
                    (
                        crate::Pid::from_internal(node.other()),
                        node.unlinking() != 0,
                    )
                })
                .collect(),
            monitors: process
                .monitors()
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
                .lt_monitors()
                .iter()
                .chain(
                    process
                        .monitors()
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
    p: &mut crate::CP<'_>,
    esdp: &crate::process::ErtsSchedulerData,
    pid: crate::Pid,
) -> Option<Relations> {
    let mut relations = None;
    let locked = crate::erts_pid2proc_opt(
        esdp,
        p.proc_ptr(),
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
                        target.as_ptr(),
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
                relations = Some(Relations::of(target.process()));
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
fn current_relations(p: &mut crate::CP<'_>) -> Option<Relations> {
    let mut state = p.heap().abi.state.load(Ordering::Acquire);
    if state & crate::psflg::EXITING == 0 {
        crate::proc_create::raw::fetch_signals(p);
        loop {
            let mut reds = crate::process::CONTEXT_REDS;
            let done = crate::proc_create::raw::handle_incoming(
                p.as_ptr(),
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
    (state & crate::psflg::EXITING == 0).then(|| Relations::of(p.process()))
}

/// Port of erts/emulator/beam/erl_bif_info.c:245-368 (`make_monitor_list`, `do_calc_mon_size`,
/// `do_make_one_mon_element`), OTP-29.1.1.
fn internal_monitor_list_from(
    p: &mut crate::CP<'_>,
    origins: &[(u64, crate::Pid, Term)],
    targets: &[(u64, MonitorEntity, Term)],
) -> Term {
    // Pass 1 (do_calc_mon_size): 3 words for ordinary local ref + 9 words (TUPLE6 + CONS),
    // plus 3 words for resource magic ref.
    let mut sz = 0usize;
    for &(_, pid, _) in origins {
        if pid.to_term().is_some() {
            sz += 3 + 9;
        }
    }
    for (_, entity, _) in targets {
        match entity {
            MonitorEntity::Process(pid) => {
                if pid.to_term().is_some() {
                    sz += 3 + 9;
                }
            }
            MonitorEntity::Resource(_) => {
                sz += 3 + 3 + 9;
            }
        }
    }
    if sz == 0 {
        return Term::NIL;
    }

    // Pass 2 (make_monitor_list / do_make_one_mon_element): HAlloc once and cons tail-to-head.
    let tag = crate::atom_cache::put("erl_monitor");
    let process_atom = Term::atom(atoms::PROCESS);
    let resource_atom = crate::atom_cache::put("resource");
    let origin_atom = crate::atom_cache::put("origin");
    let target_atom = crate::atom_cache::put("target");
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for (id, entity, extra) in targets.iter().rev() {
        let (kind, term) = match entity {
            MonitorEntity::Process(pid) => {
                let Some(pid) = pid.to_term() else { continue };
                (process_atom, pid)
            }
            MonitorEntity::Resource(owner) => (resource_atom, builder.magic_ref(owner.clone())),
        };
        let reference = builder.local_ref(crate::unique::ordinary_ref_words(*id));
        let tup = builder
            .tuple(&[tag, kind, target_atom, reference, term, *extra])
            .expect("6-tuple arity fits");
        res = builder.cons(tup, res);
    }
    for &(id, pid, extra) in origins.iter().rev() {
        let Some(pid) = pid.to_term() else {
            continue;
        };
        let reference = builder.local_ref(crate::unique::ordinary_ref_words(id));
        let tup = builder
            .tuple(&[tag, process_atom, origin_atom, reference, pid, extra])
            .expect("6-tuple arity fits");
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

fn monitor_extra(data: crate::proc_create::ProcessMonitorRef<'_>) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:281-289 (do_make_one_mon_element), OTP-29.1.1.
    data.name().map_or(Term::NIL, crate::atom_cache::put)
}

/// Port of erts/emulator/beam/erl_bif_info.c:4339-4947, OTP-29.1.1.
pub(crate) fn internal_state_get(
    p: &mut crate::CP<'_>,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
) -> Term {
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return erts_bif_prep_error(p, EXC_UNDEF);
    }
    if selector.classify() == arinsal_term::TermKind::Tuple
        && let Some(result) = internal_state_tuple_get(p, esdp, selector)
    {
        return result;
    }
    match arg_name(selector) {
        // Port of erts/emulator/beam/erl_bif_info.c:4350-4353 (reds_left), OTP-29.1.1.
        Some("reds_left") => Term::make_small(i64::from(p.heap().abi.fcalls.max(0))),
        Some("available_internal_state") => Term::atom(atoms::TRUE),
        Some("force_heap_frags" | "hashmap_collision_bonanza") => Term::atom(atoms::FALSE),
        // Port of erl_bif_info.c:4503 (`ERTS_HAVE_TRY_CATCH && ERTS_SYS_SUSPEND_SIGNAL`).
        // erl_unix_sys.h defines ERTS_HAVE_TRY_CATCH only `!defined(__APPLE__)`.
        Some("scheduler_dump") => Term::atom(if cfg!(all(unix, not(target_vendor = "apple"))) {
            atoms::TRUE
        } else {
            atoms::FALSE
        }),
        Some("debugger_support") => Term::atom(if crate::trace_bp::debugger_supported() {
            atoms::TRUE
        } else {
            atoms::FALSE
        }),
        Some("lc_graph" | "flxctr_memory_usage") => Term::atom(atoms::NOTSUP),
        Some("re_yield_coverage") => Term::atom(atoms::UNDEFINED),
        Some("dirty_gc_limit") => Term::make_small(131_072),
        Some("max_atom_out_cache_index") => Term::make_small(2038),
        // Port of erts/emulator/beam/erl_bif_info.c:4414-4424 (process_info_args), OTP-29.1.1.
        Some("process_info_args") => {
            const NAMES: [&str; 41] = [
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
            let mut hp = HeapReservation::new(p.heap_mut(), 2 * NAMES.len());
            let mut builder = TermBuilder::new(&mut hp);
            let mut res = Term::NIL;
            for &name in NAMES.iter().rev() {
                res = builder.cons(crate::atom_cache::put(name), res);
            }
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4373-4379 (DbTable_words), OTP-29.1.1.
        Some("DbTable_words") => TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).tuple2(
            Term::make_small(crate::db::DB_TABLE_WORDS as i64),
            Term::make_small(crate::db::raw::erts_ets_hash_sizeof_ext_segtab() as i64),
        ),
        // Port of erts/emulator/beam/erl_bif_info.c:4380-4413 (check_io_debug), OTP-29.1.1.
        Some("check_io_debug") => {
            let stats = crate::check_io::debug_info();
            let used_fds = stats.used_fds as u64;
            let driver_selects = stats.driver_selects as u64;
            let nif_selects = stats.nif_selects as u64;
            let sz =
                5 + uint_words(used_fds) + uint_words(driver_selects) + uint_words(nif_selects);
            let mut hp = HeapReservation::new(p.heap_mut(), sz);
            let mut builder = TermBuilder::new(&mut hp);
            let used_fds = builder.int_from_u64(used_fds);
            let driver_selects = builder.int_from_u64(driver_selects);
            let nif_selects = builder.int_from_u64(nif_selects);
            let res = builder.tuple4(Term::make_small(0), used_fds, driver_selects, nif_selects);
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        Some("mmap") => Term::atom(atoms::UNDEFINED),
        // Port of erts/emulator/beam/erl_bif_info.c:4489-4503 (stack_check), OTP-29.1.1.
        Some("stack_check") => {
            use arinsal_alloc::ethr::stack_marker;
            let c = stack_marker();
            let size = if erts_is_above_stack_limit(c) {
                erts_check_stack_recursion_downwards(c, c)
            } else {
                erts_check_stack_recursion_upwards(c, c)
            };
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(size as u64)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4466-4468, OTP-29.1.1.
        Some("unique_monotonic_integer_state") => {
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .int_from_u64(UNIQUE_MONOTONIC_INTEGER_STATE.load(Ordering::Relaxed))
        }
        // Port of erts/emulator/beam/erl_bif_persistent.c:1549-1561
        // (erts_debug_persistent_term_xtra_info), OTP-29.1.1: HAlloc(MAP_SZ(1)) + MAP1.
        Some("persistent_term") => {
            let hp = p.heap_mut().alloc_halloc(6);
            arinsal_term::map1_at(hp, crate::atom_cache::put("table"), Term::make_small(64))
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4469-4488, OTP-29.1.1.
        Some("min_unique_monotonic_integer" | "min_unique_integer") => {
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .int_from_i64(-576_460_752_303_423_488)
        }
        // Port of erts/emulator/beam/erl_process.c:5538 (erts_debug_nbalance),
        // OTP-29.1.1.
        Some("nbalance") => {
            let checks = crate::erl_process::erts_scheduler_if_started()
                .map_or(0, |scheduler| scheduler.balance_checks());
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(checks)
        }
        Some("monitoring_nodes") => crate::node_tables::erts_processes_monitoring_nodes(p),
        Some("node_and_dist_references") => node_and_dist_references(p),
        // Port of erts/emulator/beam/erl_bif_info.c:4454-4462 (erts_debug_get_internal_state_1,
        // memory) and erts_memory, OTP-29.1.1.
        Some("memory") => {
            let mut result = None;
            crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| {
                let values = crate::natives::sys::memory_values();
                let sz: usize = values.iter().map(|(_, value)| 5 + uint_words(*value)).sum();
                let mut hp = HeapReservation::new(p.heap_mut(), sz);
                let mut builder = TermBuilder::new(&mut hp);
                let mut list = Term::NIL;
                for &(name, value) in values.iter().rev() {
                    let value_term = builder.int_from_u64(value);
                    let pair = builder.tuple2(crate::atom_cache::put(name), value_term);
                    list = builder.cons(pair, list);
                }
                debug_assert_eq!(hp.cursor(), hp.limit());
                result = Some(list);
            });
            result.expect("thread progress block runs the memory request")
        }
        // Port of erts/emulator/beam/erl_ptab.c (erts_debug_ptab_list), OTP-29.1.1:
        // every element of the process table.
        Some("processes") => {
            let pids = crate::process::process_pids();
            let count = pids.iter().filter(|pid| pid.to_term().is_some()).count();
            if count == 0 {
                return Term::NIL;
            }
            let mut hp = HeapReservation::new(p.heap_mut(), 2 * count);
            let mut builder = TermBuilder::new(&mut hp);
            let mut res = Term::NIL;
            for pid in pids.iter().rev() {
                if let Some(pid_term) = pid.to_term() {
                    res = builder.cons(pid_term, res);
                }
            }
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        // Port of erts/emulator/beam/erl_ptab.c (erts_debug_ptab_list_bif_info), OTP-29.1.1.
        Some("processes_bif_info") => {
            let mut hp = HeapReservation::new(p.heap_mut(), 11);
            let res = TermBuilder::new(&mut hp)
                .tuple(&[
                    crate::atom_cache::put("ptab_list_bif_info"),
                    Term::make_small(40),
                    Term::make_small(1049),
                    Term::make_small(1000),
                    Term::make_small(25),
                    Term::make_small(1),
                    Term::make_small(10),
                    Term::make_small(40),
                    Term::make_small(75),
                    Term::make_small(0),
                ])
                .expect("10-tuple arity fits");
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4361-4372 (next_pid, next_port), OTP-29.1.1.
        Some("next_pid") => {
            let next = crate::erl_process::erts_scheduler_if_started()
                .map(|scheduler| scheduler.test_next_process_id(false, 0));
            match next {
                Some(next) => {
                    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(next)
                }
                None => Term::atom(atoms::FALSE),
            }
        }
        Some("next_port") => {
            let next = crate::port::test_next_port_id(false, 0);
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i64(next)
        }
        _ => erts_bif_prep_error(p, EXC_BADARG),
    }
}

/// Port of erts/emulator/beam/erl_bif_info.c:5036-5500, OTP-29.1.1.
pub(crate) fn internal_state_set(
    p: &mut crate::CP<'_>,
    esdp: &crate::process::ErtsSchedulerData,
    selector: Term,
    value: Term,
) -> Term {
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
            && let Some(pid) = p.process().pid().to_term()
        {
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
            let group_leader = p.heap().abi.group_leader;
            crate::utils::send_warning_to_logger_str(p.process().pid(), group_leader, &text);
        }
        return Term::atom(if previous {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        });
    }
    if !INTERNAL_STATE.load(Ordering::Relaxed) {
        return erts_bif_prep_error(p, EXC_UNDEF);
    }
    // Port of erts/emulator/beam/erl_bif_info.c:5385-5400 (erts_debug_set_internal_state_2,
    // code_mod_permission), OTP-29.1.1: a busy permission suspends the caller in
    // `erts_try_seize_code_mod_permission` and the BIF yields to its own export
    // (ERTS_BIF_YIELD2), retried once the holder hands the permission over.
    if arg_name(selector) == Some("code_mod_permission") {
        if value == Term::atom(atoms::FALSE) {
            crate::code_ix::release_code_mod_permission();
            return Term::atom(atoms::TRUE);
        }
        if value != Term::atom(atoms::TRUE) {
            return erts_bif_prep_error(p, EXC_BADARG);
        }
        if crate::code_ix::try_seize_code_mod_permission(p.proc_ptr()) {
            return Term::atom(atoms::TRUE);
        }
        crate::bif_traps::vbump_all_reds(p);
        let trap =
            crate::bif_table::trap_export(crate::bif_table::BIF_ERTS_DEBUG_SET_INTERNAL_STATE_2);
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
        crate::natives::bif::erts_bif_prep_trap(p, reg, trap, &[selector, value]);
        return Term::NON_VALUE;
    }
    if arg_name(selector) == Some("wait") {
        // Port of erts/emulator/beam/erl_bif_info.c:5248-5265 and erl_process.c:2499
        // (erts_debug_wait_completed), OTP-29.1.1: only one process at a time can wait; the
        // caller is suspended and the last thread to finish its wait resumes it, so `ok` is
        // returned to a process that schedule_out_process leaves out of the run queue.
        let flags = match arg_name(value) {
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
            _ => {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
        };
        if !p.proc_ptr().erts_debug_wait_completed(esdp, flags) {
            return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
        }
        // erl_bif_info.c:5260-5261: ERTS_BIF_YIELD_RETURN (ERTS_VBUMP_ALL_REDS).
        return crate::natives::bif::erts_bif_prep_yield_return(p, Term::atom(atoms::OK));
    }
    match arg_name(selector) {
        // Port of erts/emulator/beam/erl_bif_info.c:5066-5078 (reds_left), OTP-29.1.1.
        Some("reds_left") => {
            let Some(reductions) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if (0..=4000).contains(&reductions) {
                p.heap_mut().abi.fcalls = reductions as i32;
            }
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5079-5106 (block, sleep, block_scheduler),
        // OTP-29.1.1.
        Some(op @ ("block" | "sleep" | "block_scheduler")) => {
            let Some(milliseconds) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if milliseconds > 0 {
                let duration = std::time::Duration::from_millis(milliseconds as u64);
                if op == "block" {
                    crate::erts_thr_progress_block_for(esdp, duration);
                } else {
                    std::thread::sleep(duration);
                }
            }
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5228-5231 (test_long_gc_sleep), OTP-29.1.1.
        Some("test_long_gc_sleep") => {
            let Some(milliseconds) = arinsal_arith::big::term_to_uint(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            TEST_LONG_GC_SLEEP.store(milliseconds, Ordering::Relaxed);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4976-4996,5402-5413
        // (multizero_timeout_in_timeout), OTP-29.1.1: a timer callback that starts a zero timer
        // callback from within a timer callback. erts passes the refc'd `Process *`; the pid
        // reaches the same process or none.
        Some("multizero_timeout_in_timeout") => {
            let Some(timeout) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            crate::natives::erl_hl_timer::raw::erts_start_timer_callback(
                timeout.max(0) as u64,
                test_multizero_timeout_in_timeout,
                p.process().pid().data() as usize,
            );
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5107-5123 (next_pid, next_port), OTP-29.1.1.
        Some(op @ ("next_pid" | "next_port")) => {
            let Some(next) = arinsal_arith::big::term_to_uint(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            return match op {
                "next_pid" => match crate::erl_process::erts_scheduler_if_started()
                    .map(|scheduler| scheduler.test_next_process_id(true, next))
                {
                    Some(result) => {
                        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(result)
                    }
                    None => Term::atom(atoms::FALSE),
                },
                _ => TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                    .int_from_i64(crate::port::test_next_port_id(true, next)),
            };
        }
        Some("force_gc") => {
            let Some(pid) = crate::Pid::from_term(value) else {
                return Term::atom(atoms::FALSE);
            };
            let found = crate::process::process_alive(pid);
            if !found {
                return Term::atom(atoms::FALSE);
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5124-5133 and
            // erts/emulator/beam/erl_gc.h:146-153, OTP-29.1.1. The target PID is only
            // checked for existence; ERTS_FORCE_GC sets F_FORCE_GC and gives up the rest of
            // the slice, the collection is the BIF epilogue's (erts_gc_after_bif_call_lhf).
            p.heap_mut().set_force_gc(true);
            crate::bif_traps::vbump_all_reds(p);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5270-5273
        // (unique_monotonic_integer_state), OTP-29.1.1.
        Some("unique_monotonic_integer_state") => {
            let Some(state) = arinsal_arith::big::to_i64(value)
                .map(|value| value as u64)
                .or_else(|| arinsal_arith::big::term_to_uint(value))
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            UNIQUE_MONOTONIC_INTEGER_STATE.store(state, Ordering::Relaxed);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5206-5216 (re_loop_limit), OTP-29.1.1:
        // `erts_re_set_loop_limit` owns the process-wide limit used by re_run/re_exec_trap.
        Some("re_loop_limit") => {
            let next = if value == Term::atom(atoms::DEFAULT) {
                0
            } else {
                let Some(limit) = arinsal_arith::big::term_to_uint(value) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                limit
            };
            let previous = arinsal_re::set_max_loop_limit(next);
            return TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(previous);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5195-5205 (binary_loop_limit), OTP-29.1.1.
        Some("binary_loop_limit") => {
            let next = if value == Term::atom(atoms::DEFAULT) {
                0
            } else {
                let Some(limit) = arinsal_arith::big::term_to_uint(value) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                limit
            };
            let previous = BINARY_LOOP_LIMIT.swap(next, Ordering::Relaxed);
            return TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(previous);
        }
        Some("unicode_loop_limit") => {
            // Port of erts/emulator/beam/erl_bif_info.c:5217-5227
            // (erts_debug_set_internal_state_2), OTP-29.1.1.
            let next = if value == Term::atom(atoms::DEFAULT) {
                -1
            } else {
                let Some(limit) = super::erl_bif_binary::term_to_uint(value) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                limit as i64
            };
            let previous = super::erl_unicode::erts_unicode_set_loop_limit(next);
            return Term::make_small(previous);
        }
        Some("gc_state")
            if value == Term::atom(atoms::TRUE) || value == Term::atom(atoms::FALSE) =>
        {
            let previous = p.set_gc_enabled(value == Term::atom(atoms::TRUE));
            return Term::atom(if previous { atoms::TRUE } else { atoms::FALSE });
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5150-5183 (inconsistent_heap), OTP-29.1.1.
        Some("inconsistent_heap") if value == Term::atom(atoms::START) => {
            p.set_gc_enabled(false);
            let index = p.heap().used_words();
            let broken = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .tuple(&[Term::atom(atoms::OK)])
                .expect("1-tuple arity fits");
            let base = p.heap().heap_bounds().0 as usize;
            let address = broken.tagged_word() & !7;
            let Some(word_index) = address
                .checked_sub(base as u64)
                .and_then(|offset| usize::try_from(offset / 8).ok())
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if word_index != index
                || !p.heap_mut().debug_write_heap_word(word_index, 1234 << 6)
                || !p.heap_mut().debug_write_heap_word(word_index + 1, u64::MAX)
            {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
            return broken;
        }
        Some("inconsistent_heap") => {
            let address = value.tagged_word() & !7;
            let base = p.heap().heap_bounds().0 as usize;
            let Some(word_index) = address
                .checked_sub(base as u64)
                .and_then(|offset| usize::try_from(offset / 8).ok())
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if !p.heap_mut().debug_write_heap_word(word_index, 1 << 6)
                || !p
                    .heap_mut()
                    .debug_write_heap_word(word_index + 1, Term::atom(atoms::OK).tagged_word())
            {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
            p.set_gc_enabled(true);
            return Term::atom(atoms::OK);
        }
        Some("debugger_support") if value == Term::atom(atoms::TRUE) => {
            crate::trace_bp::enable_debugger_support();
            return Term::atom(atoms::OK);
        }
        Some("debugger_support") => return Term::atom(atoms::BADARG),
        Some("jit_asm_dump")
            if value == Term::atom(atoms::TRUE) || value == Term::atom(atoms::FALSE) =>
        {
            // Port of erts/emulator/beam/erl_bif_info.c:5416-5428 (jit_asm_dump), OTP-29.1.1.
            let previous = arinsal_beamops::ERTS_JIT_ASM_DUMP
                .swap(value == Term::atom(atoms::TRUE), Ordering::Relaxed);
            return Term::atom(if previous { atoms::TRUE } else { atoms::FALSE });
        }
        Some(op @ ("ets_force_split" | "ets_debug_random_split_join")) => {
            let Some([table, on]) = super::ets::tuple_items(value)
                .as_deref()
                .and_then(|items| <&[Term; 2]>::try_from(items).ok().copied())
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let Ok(table) = crate::raw::ets::tid2tab(table) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let random = op == "ets_debug_random_split_join";
            let enabled = on == Term::atom(atoms::TRUE);
            // Port of erts/emulator/beam/erl_db.c (erts_ets_force_split,
            // erts_ets_debug_random_split_join), OTP-29.1.1.
            let changed = table.with(|table| {
                if random {
                    crate::db::erts_ets_debug_random_split_join(table, enabled)
                } else {
                    crate::db::erts_ets_force_split(table, enabled)
                }
            });
            return if changed {
                Term::atom(atoms::OK)
            } else {
                erts_bif_prep_error(p, EXC_BADARG)
            };
        }
        Some("ets_force_trap") => return Term::atom(atoms::NOTSUP),
        Some("proc_sig_buffers") if value == Term::atom(atoms::TRUE) => {
            return Term::atom(
                if p.process().message_queue_data() == crate::process::MessageQueueData::OffHeap
                    && p.process().force_parallel_signal_buffers()
                {
                    atoms::TRUE
                } else {
                    atoms::FALSE
                },
            );
        }
        Some("proc_sig_buffers") => return Term::atom(atoms::NOTSUP),
        // Port of erts/emulator/beam/erl_bif_info.c:5232-5234 (abort), OTP-29.1.1:
        // `erts_exit(ERTS_ABORT_EXIT, "%T\n", BIF_ARG_2)`.
        Some("abort") => {
            let mut text = Vec::new();
            arinsal_term::printf_term::erts_printf_t(&mut text, value, -1);
            eprintln!("{}", String::from_utf8_lossy(&text));
            std::process::abort();
        }
        // Port of erts/emulator/beam/erl_bif_info.c:4967-4974,5266-5269 (broken_halt), OTP-29.1.1:
        // `erts_exit(ERTS_DUMP_EXIT, "%T", bif_arg_2)`.
        Some("broken_halt") => {
            let mut text = Vec::new();
            arinsal_term::printf_term::erts_printf_t(&mut text, value, -1);
            eprintln!("{}", String::from_utf8_lossy(&text));
            std::process::exit(1);
        }
        // Port of erts/emulator/beam/erl_bif_info.c (erts_debug_set_internal_state_2,
        // "kill_dist_connection") and dist.c (erts_kill_dist_connection), OTP-29.1.1.
        Some("kill_dist_connection") => {
            let Some(node) = arg_name(value) else {
                return Term::atom(atoms::FALSE);
            };
            let Some(dep) = crate::node_tables::find_dist_entry(node) else {
                return Term::atom(atoms::FALSE);
            };
            let connection_id = {
                let entry = dep.lock();
                if !entry.connected {
                    return Term::atom(atoms::FALSE);
                }
                entry.connection_id
            };
            crate::dist::kill_connection(&dep, connection_id);
            return Term::atom(atoms::TRUE);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5184-5194 (colliding_names), OTP-29.1.1.
        Some("colliding_names") => {
            let Some((2, [name, count])) = crate::natives::raw::tuple_prefix::<2>(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let (Some(name), Some(count)) =
                (name.as_atom(), arinsal_arith::big::term_to_uint(count))
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            return colliding_names(p, name, count);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5285-5295 (fill_heap), OTP-29.1.1:
        // HeapWordsLeft is bounded by HEAP_LIMIT, which leaves the redzone free.
        Some("fill_heap") => {
            let left = p.heap().words_left();
            if left > 1 {
                let hp = p.heap_mut().alloc_halloc(left);
                p.heap_mut().write_filler(hp, left);
            }
            if value == Term::atom(atoms::TRUE) {
                p.heap_mut().set_fullsweep_after(0);
            }
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5358-5367 (mbuf), OTP-29.1.1.
        Some("mbuf") => {
            return arinsal_term::copy_term(
                value,
                &mut arinsal_term::FragmentAlloc::new(p.heap_mut()),
            );
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5296-5310 (make, magic_ref), OTP-29.1.1:
        // HAlloc(ERTS_MAGIC_REF_THING_SIZE + 3 + erts_bld_uword(bin_addr)) once.
        Some("make") if value == Term::atom(atoms::MAGIC_REF) => {
            // Port of erts/emulator/beam/erl_binary.h:416 (erts_create_magic_binary_x ->
            // erts_make_magic_ref_in_array), OTP-29.1.1.
            let mut refn = [0; 3];
            crate::unique::erts_make_magic_ref_in_array(&mut refn);
            let owner =
                arinsal_term::MagicBin::with_erts_payload_size_and_refn(EmptyMagicRef, 0, refn);
            let address = arinsal_term::MagicBin::as_ptr(&owner) as u64;
            let sz = 3 + 3 + uint_words(address);
            let mut hp = HeapReservation::new(p.heap_mut(), sz);
            let mut builder = TermBuilder::new(&mut hp);
            let address_term = builder.int_from_u64(address);
            let reference = builder.magic_ref(owner);
            let res = builder.tuple2(reference, address_term);
            debug_assert_eq!(hp.cursor(), hp.limit());
            return res;
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5311-5334 (binary), OTP-29.1.1:
        // allocate a zero-filled driver refc binary via erts_bin_drv_alloc_fnf and wrap it
        // directly in a refc bitstring on the process heap.
        Some("binary") => {
            let Some(size) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let Ok(size) = usize::try_from(size) else {
                return Term::atom(atoms::FALSE);
            };
            let Some(bit_len) = size.checked_mul(8) else {
                return Term::atom(atoms::FALSE);
            };
            let Some(mut binary) = arinsal_term::RefcBinary::drv_alloc_fnf(size) else {
                return Term::atom(atoms::FALSE);
            };
            if let Some(bytes) = binary.bytes_mut_unique() {
                bytes.fill(0);
            }
            return TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .refc_binary(binary, bit_len)
                .expect("refc_binary bit_len matches allocated byte size");
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5274-5284 (node_tab_delayed_delete),
        // OTP-29.1.1.
        Some("node_tab_delayed_delete") => {
            let Some(timeout) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            crate::erts_thr_progress_block_for(esdp, std::time::Duration::ZERO);
            crate::node_tables::test_node_tab_delayed_delete(timeout);
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5368-5384 (remove_dflags), OTP-29.1.1.
        Some("remove_dflags") => {
            let Some(flags) = arinsal_arith::big::term_to_uint(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if flags & crate::node_tables::DFLAG_DIST_MANDATORY != 0 {
                return erts_bif_prep_error(p, EXC_BADARG);
            }
            crate::node_tables::test_remove_dflags(Some(flags));
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5445-5451 (process_uniq_counter), OTP-29.1.1.
        Some("process_uniq_counter") => {
            let Some(counter) = arinsal_arith::big::to_i64(value) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            p.heap_mut().abi.uniq = counter;
            return Term::atom(atoms::OK);
        }
        // Port of erts/emulator/beam/erl_bif_info.c:5452-5470 (proc_sig_block), OTP-29.1.1.
        Some("proc_sig_block") => {
            let Some((2, [pid_term, time_term])) = crate::natives::raw::tuple_prefix::<2>(value)
            else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            let (Some(pid), Some(milliseconds)) = (
                crate::Pid::from_term(pid_term),
                arinsal_arith::big::to_i64(time_term),
            ) else {
                return erts_bif_prep_error(p, EXC_BADARG);
            };
            if !crate::process::process_alive(pid) {
                return Term::atom(atoms::FALSE);
            }
            return Term::atom(
                if crate::erts_proc_sig_send_signal(
                    p.process(),
                    pid,
                    crate::Signal::ProcSigBlock(milliseconds),
                )
                .is_ok()
                {
                    atoms::TRUE
                } else {
                    atoms::FALSE
                },
            );
        }
        _ => {}
    }
    erts_bif_prep_error(p, EXC_BADARG)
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
