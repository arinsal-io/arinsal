//! Port operations the driver code calls directly: message delivery, exit, links and
//! monitors, driver timers, busy state and scheduling of a port (`Port` side of io.c and
//! erl_port_task.c).
// Port of erts/emulator/beam/io.c and erl_port_task.c, OTP-29.1.1.
use super::*;
use crate::drv::{ErlDrvMonitor, mem, termspec};
use arinsal_erts_process::MsaccState;
use arinsal_erts_process::msacc::{erts_msacc_push_state, erts_msacc_set_state};
use arinsal_term::raw::{ERTS_REF_THING_SIZE, erts_make_ref_in_buffer};
use std::mem::MaybeUninit;

// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_execute), OTP-29.1.1.
pub(crate) fn dist_command(port: &crate::drv::Port, initial_reds: i32) -> i32 {
    crate::dist::dist_cmd(port, initial_reds)
}

// Port of erts/emulator/beam/erl_trace.c:2299-2324 (trace_sched_ports_where), OTP-29.1.1.
#[inline]
pub(crate) fn trace_sched_port(port: &crate::drv::Port, scheduled_in: bool, where_: Option<&str>) {
    if !crate::trace::is_port_handle_traced_fl(port, crate::trace::RUNNING_PORTS) {
        return;
    }
    trace_sched_port_slow(port, scheduled_in, where_);
}

#[cold]
#[inline(never)]
fn trace_sched_port_slow(port: &crate::drv::Port, scheduled_in: bool, where_: Option<&str>) {
    let where_term = where_.map_or_else(|| Term::small(0).unwrap(), crate::atom_cache::put);
    crate::trace::emit_port_event_scoped(
        port,
        crate::trace::RUNNING_PORTS,
        if scheduled_in {
            arinsal_term::atoms::IN
        } else {
            arinsal_term::atoms::OUT
        },
        &[where_term],
    );
}

pub(crate) fn task_done(port: &crate::drv::Port, op: &str, elapsed_ns: u64) {
    crate::natives::erts_debug::after_port_task(port.id(), op, elapsed_ns);
}

// Port of erts/emulator/beam/io.c:3388,3522,5878 (receiver lookup in deliver_read_message,
// deliver_vec_message and driver_deliver_term), OTP-29.1.1.
fn with_port_receiver<R>(
    scheduler: &Scheduler,
    to: Pid,
    deliver: impl FnOnce(&crate::ProcRef) -> R,
) -> Option<R> {
    let live = |receiver: &crate::ProcRef| {
        (!receiver
            .proc_state()
            .read_acqb()
            .intersects(crate::psflg::EXITING))
        .then(|| deliver(receiver))
    };
    if arinsal_erts_process::erts_get_scheduler_id() != 0 {
        scheduler.with_proc_lookup_raw(to, live).flatten()
    } else {
        live(&scheduler.erts_proc_lookup_ref(to)?)
    }
}

// Port of erts/emulator/beam/io.c:3357 (deliver_read_message), OTP-29.1.1.
pub(crate) fn deliver_data(
    port: &crate::drv::Port,
    header: &[u8],
    data: Option<&[u8]>,
    binary: bool,
    line: Option<bool>,
) {
    let port_term = port.id();
    let owner = port.owner_pid();
    let scheduler = port.scheduler();
    let trace_send = crate::trace::is_port_handle_traced_fl(port, crate::trace::SEND);

    let mut need = 3 + 3 + 2 * header.len() + 3 * usize::from(line.is_some());
    if let Some(bytes) = data {
        need += if binary {
            drv_term::binary_need(bytes.len())
        } else {
            2 * bytes.len()
        };
    }

    with_port_receiver(scheduler, owner, |receiver| {
        let build = |heap: &mut MessageHeapBuilder<'_>| {
            let mut builder = TermBuilder::new(heap);
            let mut list = match data {
                Some(bytes) if binary => builder.new_binary_from_data(bytes),
                Some(bytes) => builder.bytes_to_list(bytes),
                None => Term::NIL,
            };
            list = builder.bytes_to_list_with_tail(header, list);
            if let Some(eol) = line {
                list = builder.tuple2(
                    Term::atom(if eol {
                        arinsal_term::atoms::EOL
                    } else {
                        arinsal_term::atoms::NOEOL
                    }),
                    list,
                );
            }
            let data = builder.tuple2(Term::atom(arinsal_term::atoms::DATA), list);
            builder.tuple2(port_term, data)
        };
        // `erts_alloc_message_heap(trace_send ? NULL : rp, &rp_locks, need, ..)`: no receiver
        // selects a message buffer.
        let mut rp_locks = 0;
        let (mut mp, mut hp) = if trace_send {
            (
                crate::erl_message::in_message_fragment(need, false),
                crate::MessageHp::InMessage,
            )
        } else {
            crate::erts_alloc_message_heap(receiver, &mut rp_locks, need)
        };
        let msg = hp.build(&mut mp, need, build);
        if trace_send {
            trace_port_send(*port, owner, msg, true);
        }
        crate::erts_queue_message(receiver, rp_locks, mp, msg, port_term, None);
        drop(hp);
    });
}

pub(crate) fn deliver_eof(port: &crate::drv::Port) {
    {
        let handle = port;
        deliver_result(
            handle.scheduler(),
            port.id(),
            handle.owner_pid(),
            arinsal_term::atoms::EOF,
            Some(*handle),
        );
    }
}

// Port of erts/emulator/beam/io.c:7191 (driver_failure_term), OTP-29.1.1.
pub(crate) fn exit(port: &crate::drv::Port, reason: crate::drv::ExitReason) {
    let reason = match reason {
        crate::drv::ExitReason::Normal => Term::atom(arinsal_term::atoms::NORMAL),
        crate::drv::ExitReason::Code(code) => {
            Term::small(i64::from(code)).unwrap_or_else(|| Term::atom(arinsal_term::atoms::NORMAL))
        }
        crate::drv::ExitReason::Atom(name) => atom_dyn(&name),
    };
    let handle = port;
    erts_deliver_port_exit(*handle, handle.id(), reason, false, false);
}

// Port of erts/emulator/beam/io.c:3792 (erts_terminate_port), OTP-29.1.1.
pub(crate) fn terminate_port(port: &crate::drv::Port) {
    super::terminate_port(*port);
}

pub(crate) fn unlink_connected(port: &crate::drv::Port) {
    {
        let handle = port;
        unlink_proc(*handle, handle.owner_pid());
    }
}

// Port of erts/emulator/beam/io.c:3496 (deliver_vec_message), OTP-29.1.1.
pub(crate) fn deliver_vec(
    port: &crate::drv::Port,
    header: &[u8],
    parts: &[crate::drv::VecPart<'_>],
    size: usize,
    binary: bool,
) {
    let port_term = port.id();
    let owner = port.owner_pid();
    let scheduler = port.scheduler();
    let trace_send = crate::trace::is_port_handle_traced_fl(port, crate::trace::SEND);
    with_port_receiver(scheduler, owner, |receiver| {
        let mut need = 3 + 3 + 2 * header.len();
        if binary {
            for part in parts {
                need += drv_term::binary_need(part.bytes.len());
            }
            need += 2 * parts.len().saturating_sub(1);
        } else {
            need += 2 * size;
        }
        let build = |heap: &mut MessageHeapBuilder<'_>| {
            let mut list = Term::NIL;
            if binary {
                for part in parts.iter().rev() {
                    let bin = drv_term::part_term(heap, part);
                    // The last binary is the tail; a single binary stands alone.
                    list = if list == Term::NIL {
                        bin
                    } else {
                        TermBuilder::new(heap).cons(bin, list)
                    };
                }
            } else {
                for part in parts.iter().rev() {
                    list = TermBuilder::new(heap).bytes_to_list_with_tail(part.bytes, list);
                }
            }
            let mut builder = TermBuilder::new(heap);
            list = builder.bytes_to_list_with_tail(header, list);
            let data = builder.tuple2(Term::atom(arinsal_term::atoms::DATA), list);
            builder.tuple2(port_term, data)
        };
        // `erts_alloc_message_heap(trace_send ? NULL : rp, &rp_locks, need, ..)`: no receiver
        // selects a message buffer.
        let mut rp_locks = 0;
        let (mut mp, mut hp) = if trace_send {
            (
                crate::erl_message::in_message_fragment(need, false),
                crate::MessageHp::InMessage,
            )
        } else {
            crate::erts_alloc_message_heap(receiver, &mut rp_locks, need)
        };
        let msg = hp.build(&mut mp, need, build);
        if trace_send {
            trace_port_send(*port, owner, msg, true);
        }
        crate::erts_queue_message(receiver, rp_locks, mp, msg, port_term, None);
        drop(hp);
    });
}

// Port of erts/emulator/beam/io.c:5658 (driver_deliver_term), OTP-29.1.1.
pub(crate) fn deliver_term(
    port: &crate::drv::Port,
    to: Option<usize>,
    spec: &[usize],
    have_port: bool,
) -> std::ffi::c_int {
    // The term is checked before the port and the process.
    let Some(checked) = drv_term::check(spec) else {
        return -1;
    };
    let target = match to {
        None => port.owner_pid(),
        Some(word) => match crate::drv::termspec::pid_data(word) {
            Some(data) => Pid::from_data(data),
            None => return 0,
        },
    };
    let scheduler = port.scheduler();
    let trace_send = have_port && crate::trace::is_port_handle_traced_fl(port, crate::trace::SEND);
    let from = if have_port {
        port.id()
    } else {
        Term::atom(arinsal_term::atoms::UNDEFINED)
    };
    let mut checked = Some(checked);
    if let Some(result) = with_port_receiver(scheduler, target, |receiver| {
        let checked = checked.take().expect("one receiver lookup");
        let mut rp_locks = 0;
        let Some((mp, msg, hp)) = Message::erts_factory_message_create(
            (!trace_send).then_some(receiver),
            &mut rp_locks,
            checked.need,
            |heap| drv_term::build(spec, checked, heap).ok(),
        ) else {
            return -1;
        };
        if trace_send {
            trace_port_send(*port, target, msg, true);
        }
        crate::erts_queue_message(receiver, rp_locks, mp, msg, from, None);
        drop(hp);
        1
    }) {
        return result;
    }
    if trace_send && crate::trace::is_port_tracer_ref_enabled_send(port) {
        let checked = checked.expect("missing receiver leaves the checked specification");
        let mut factory = arinsal_term::TemporaryHeapFactory::with_alloc_block(
            checked.need,
            arinsal_alloc::typed::ErtsAlcType::DRIVER,
        );
        let Ok(term) = drv_term::build(spec, checked, &mut factory) else {
            return -1;
        };
        trace_port_send(*port, target, term, false);
    }
    0
}

pub(crate) fn trace_timeout(port: &crate::drv::Port) {
    // Port of erts/emulator/beam/erl_port_task.c:1770, OTP-29.1.1.
    if !crate::trace::is_port_handle_traced_fl(port, crate::trace::RECEIVE) {
        return;
    }
    crate::trace::emit_port_event_scoped(
        port,
        crate::trace::RECEIVE,
        arinsal_term::atoms::RECEIVE,
        &[Term::atom(arinsal_term::atoms::TIMEOUT)],
    );
}

// Port of erts/emulator/beam/io.c:5203 (set_busy_port), OTP-29.1.1.
pub(crate) fn set_busy(port: &crate::drv::Port, on: bool) {
    let handle = port;
    // Processes suspended on distribution ports are normally queued on the dist entry.
    if !on && handle.dist_entry().is_some() {
        crate::dist::erts_dist_port_not_busy(port);
    }
}

// Port of erts/emulator/beam/erl_port_task.c:107 (profile_runnable_port), OTP-29.1.1.
pub(crate) fn profile_runnable_port(port: &crate::drv::Port, active: bool) {
    if !crate::natives::misc::profile_ports_enabled() {
        return;
    }
    crate::natives::misc::profile_port_event(port.id(), active);
}

/// `driver_set_timer`: `time` in milliseconds. Every driver has a `timeout` callback in erts
/// (`no_timeout_callback` by default), so a valid port never fails.
// Port of erts/emulator/beam/io.c (driver_set_timer), OTP-29.1.1.
pub(crate) fn driver_set_timer(prt: &crate::drv::Port, time: u64) {
    crate::erl_process::timer::erts_set_port_timer(*prt, time as i64);
}

// Port of erts/emulator/beam/io.c (driver_cancel_timer), OTP-29.1.1.
pub(crate) fn driver_cancel_timer(prt: &crate::drv::Port) {
    crate::erl_process::timer::erts_cancel_port_timer(*prt);
}

/// `driver_read_timer`: the milliseconds left, 0 without a timer.
// Port of erts/emulator/beam/io.c (driver_read_timer), OTP-29.1.1.
pub(crate) fn driver_read_timer(prt: &crate::drv::Port) -> u64 {
    crate::erl_process::timer::erts_read_port_timer(*prt).max(0) as u64
}

pub(crate) fn release_port(port: &crate::drv::Port) {
    raw::schedule_release_port(*port);
}

// `driver_monitor_process`, `driver_demonitor_process` and `driver_get_monitored_process` run
// between DRV_MONITOR_LOOKUP_PORT_LOCK_PDL and DRV_MONITOR_UNLOCK_PDL: a driver thread holds
// only the port data lock.

// Port of erts/emulator/beam/io.c:7006 (do_driver_monitor_process), OTP-29.1.1.
pub(crate) fn do_driver_monitor_process(
    port: &crate::drv::Port,
    process: usize,
    monitor: &mut ErlDrvMonitor,
) -> i32 {
    if port.f_driver().callbacks.process_exit.is_none() {
        return -1;
    }
    let Some(pid) = termspec::pid_data(process) else {
        return 1;
    };
    let target = Pid::from_data(pid);
    let mut buffer = [MaybeUninit::uninit(); ERTS_REF_THING_SIZE];
    let reference = erts_make_ref_in_buffer(&mut buffer);
    port.drv_monitors(|monitors| {
        // erts_monitor_create(ERTS_MON_TYPE_PORT): the port keeps the origin half in
        // ERTS_P_MONITORS, the target process gets the other one in a monitor signal.
        let (origin, target_half) = crate::proc_create::ProcessMonitor::create(
            crate::monitor_link::node_type::MONITOR_PORT,
            reference,
            port.id(),
            target.into(),
            arinsal_term::Term::NIL,
            None,
        );
        // DRV_MONITOR_LOCK_PDL orders a racing erts_fire_port_monitor after the insert.
        if let Err(target_half) =
            crate::erts_proc_sig_send_monitor(None, port.id(), target, target_half)
        {
            crate::proc_create::ProcessMonitor::release_both(origin, target_half);
            return 1;
        }
        monitors.insert(origin);
        mem::erts_ref_to_driver_monitor(reference, monitor);
        0
    })
}

// Port of erts/emulator/beam/io.c:7059 (do_driver_demonitor_process), OTP-29.1.1.
pub(crate) fn do_driver_demonitor_process(port: &crate::drv::Port, monitor: &ErlDrvMonitor) -> i32 {
    let mut heap = [MaybeUninit::uninit(); ERTS_REF_THING_SIZE];
    let reference = mem::erts_driver_monitor_to_ref(&mut heap, monitor);
    port.drv_monitors(|monitors| {
        // erts_monitor_tree_lookup + erts_monitor_tree_delete, then
        // erts_proc_sig_send_demonitor: the origin half goes to the target, which drops its
        // half.
        let Ok(Some(origin)) = monitors.remove_if(reference, |flags| {
            flags & crate::monitor_link::node_flag::TARGET == 0
        }) else {
            return 1;
        };
        crate::erl_proc_sig_queue::erts_proc_sig_send_demonitor(None, port.id(), false, origin);
        0
    })
}

// Port of erts/emulator/beam/io.c:7098 (do_driver_get_monitored_process), OTP-29.1.1:
// `mon->other.item` of the origin half in ERTS_P_MONITORS.
pub(crate) fn do_driver_get_monitored_process(
    port: &crate::drv::Port,
    monitor: &ErlDrvMonitor,
) -> usize {
    let mut heap = [MaybeUninit::uninit(); ERTS_REF_THING_SIZE];
    let reference = mem::erts_driver_monitor_to_ref(&mut heap, monitor);
    port.drv_monitors(|monitors| {
        let Some(origin) = monitors.get(reference).filter(|mon| !mon.is_target()) else {
            return termspec::NIL;
        };
        termspec::mk_pid(Pid::from_internal(origin.other()).data())
    })
}

/// The process behind `tmon`, which a driver port monitors, exited: the port runs its
/// `process_exit` callback, then both halves go. Nothing runs when the origin half has already
/// left `ERTS_P_MONITORS`. The caller holds the port lock.
// Port of erts/emulator/beam/io.c:7143 (erts_fire_port_monitor), OTP-29.1.1.
pub(crate) fn erts_fire_port_monitor(
    prt: &crate::drv::Port,
    tmon: crate::proc_create::ProcessMonitor,
) {
    let msacc = erts_msacc_push_state();
    debug_assert!(prt.lock().is_locked());
    debug_assert!(tmon.view().is_target());
    let mut drv_monitor = ErlDrvMonitor::uninit();
    let Some(callback) = prt.with_drv_monitor_pdl(|| {
        tmon.down_origin()?;
        let callback = prt
            .f_driver()
            .callbacks
            .process_exit
            .expect("a monitoring driver has process_exit");
        mem::erts_ref_to_driver_monitor(tmon.view().reference_term(), &mut drv_monitor);
        erts_msacc_set_state(MsaccState::Port);
        Some(callback)
    }) else {
        // The target half is released on return.
        return;
    };
    callback(prt.data(), &mut drv_monitor);
    // Remove the monitor *after* the callback.
    let origin = prt.with_drv_monitor_pdl(|| {
        drop(msacc);
        prt.drv_monitors(|monitors| monitors.remove_down_origin(&tmon))
    });
    crate::proc_create::ProcessMonitor::release_both(origin, tmon);
}

// Port of erts/emulator/beam/io.c:7318 (driver_lock_driver), OTP-29.1.1.
pub(crate) fn lock_driver(port: &crate::drv::Port) -> bool {
    crate::ddll::lock_driver(port.scheduler(), port.driver())
}

// Port of erts/emulator/beam/io.c:2912 (init_ack_send_reply), OTP-29.1.1.
pub(crate) fn init_ack(port: &crate::drv::Port, reply: crate::drv::InitAck) {
    let handle = port;
    let result = match reply {
        crate::drv::InitAck::Opened => Ok(()),
        crate::drv::InitAck::Failed(error) => Err(atom_dyn(&match error {
            crate::drv::StartError::General => "einval".to_owned(),
            crate::drv::StartError::Errno(errno) => arinsal_drv::errno_id(errno),
            crate::drv::StartError::Badarg => "badarg".to_owned(),
        })),
    };
    send_open_reply(*handle, result);
}

/// `driver_create_port(creator, owner, name, drv_data)`: a port of the creator's driver owned
/// by and linked to `owner`, locked by this thread until the creator's callback returns
/// (`erts_port_handle_xports`).
// Port of erts/emulator/beam/io.c:781 (driver_create_port), OTP-29.1.1.
pub(crate) fn driver_create_port(
    creator: &crate::drv::Port,
    owner: u64,
    name: &str,
    drv_data: usize,
) -> Option<crate::drv::PortRef> {
    if arinsal_erts_process::erts_get_scheduler_id() == 0 {
        return None;
    }
    let scheduler = crate::erl_process::erts_scheduler();
    let owner = Pid::from_data(owner);
    let driver = creator.drv_ptr();
    let list = crate::drv::io::driver_list_read();
    if !list.driver_ok(&driver) {
        return None;
    }
    if let Some(handle) = driver.handle() {
        handle.increment_port_count();
        handle.reference_referenced();
    }
    drop(list);
    let parallelism = creator.sched_flags() & crate::drv::port_task::PTS_FLG_PARALLELISM != 0;
    let Some(handle) = make_driver_handle(owner, name.as_bytes(), driver) else {
        crate::ddll::port_closed(&driver);
        crate::ddll::dereference_referenced(scheduler, &driver);
        return None;
    };
    let drv_port: Port = *handle;
    let Some((port_id, guard)) = create_port(&handle, parallelism) else {
        handle.free_unpublished();
        crate::ddll::port_closed(&driver);
        crate::ddll::dereference_referenced(scheduler, &driver);
        return None;
    };
    // io.c:838 (driver_create_port): the port's half of the owner link, inserted once the
    // port is in the table.
    drv_port.links().with(drv_port, |links| {
        links.insert(crate::proc_create::port_peer_link(owner));
    });
    // A failed link releases the port's driver reference through erts_port_free.
    let proc_lnk =
        crate::proc_create::ProcessMonitorData::link_signal(crate::proc_create::port_link(port_id));
    if crate::erts_proc_sig_send_link(None, port_id, owner, proc_lnk).is_err() {
        drv_port
            .links()
            .with(drv_port, |links| links.remove(owner.into()));
        crate::ddll::port_closed(&driver);
        kill_port(drv_port);
        return None;
    }
    if let Some(guard) = guard {
        creator.add_xport(drv_port, guard);
    }
    drv_port.adopt(drv_data);
    Some(drv_port.arc())
}

mod io_bytes_raw;

/// `bytes_in`: driver input bytes counted on threads without scheduler data; the requesting
/// scheduler's reply adds it.
// Port of erts/emulator/beam/io.c:92 (static erts_atomic64_t bytes_in), OTP-29.1.1.
static BYTES_IN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `bytes_out`: driver output bytes counted on threads without scheduler data.
// Port of erts/emulator/beam/io.c:93 (static erts_atomic64_t bytes_out), OTP-29.1.1.
static BYTES_OUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `if (esdp) esdp->io.in += size; else erts_atomic64_add_nob(&bytes_in, size);` with
/// `esdp = erts_get_scheduler_data()`.
// Port of erts/emulator/beam/io.c (driver_output2, driver_output_binary, driver_outputv,
// driver_deliver_term), OTP-29.1.1.
#[inline]
pub(crate) fn erts_io_bytes_in(size: usize) {
    if crate::erts_get_scheduler_data(|esdp| esdp.io.add_in(size as u64)).is_none() {
        BYTES_IN.fetch_add(size as u64, Ordering::Relaxed);
    }
}

/// `if (esdp) esdp->io.out += size; else erts_atomic64_add_nob(&bytes_out, size);` with
/// `esdp = erts_get_scheduler_data()`.
// Port of erts/emulator/beam/io.c:1402-1406, 1514-1518 (call_driver_outputv,
// call_driver_output), OTP-29.1.1.
#[inline]
pub(crate) fn erts_io_bytes_out(size: usize) {
    if crate::erts_get_scheduler_data(|esdp| esdp.io.add_out(size as u64)).is_none() {
        BYTES_OUT.fetch_add(size as u64, Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/io.c:4932-4937 (ErtsIOBytesReq), OTP-29.1.1.
struct ErtsIOBytesReq {
    sched_id: usize,
    pid: Pid,
    refn: [u32; 3],
    refc: std::sync::atomic::AtomicUsize,
}

/// `erts_request_io_bytes(c_p)`: a reference, and a request to every normal scheduler to send
/// `{Ref, SchedId, In, Out}` with its `esdp->io` totals to `c_p`; the calling scheduler
/// answers at once.
// Port of erts/emulator/beam/io.c:4992-5024 (erts_request_io_bytes), OTP-29.1.1.
pub(crate) fn erts_request_io_bytes(
    c_p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
) -> Term {
    let reference = crate::natives::erl_bif_unique::erts_make_ref(c_p);
    let refn = reference
        .local_ref_numbers()
        .expect("erts_make_ref returns an ordinary local reference");
    let req = ErtsIOBytesReq {
        sched_id: esdp.no(),
        pid: c_p.pid(),
        refn,
        refc: std::sync::atomic::AtomicUsize::new(esdp.scheduler_count()),
    };
    io_bytes_raw::request_replies(esdp, req, c_p);
    reference
}

// Port of erts/emulator/beam/io.c:4938-4990 (reply_io_bytes), OTP-29.1.1.
fn reply_io_bytes(
    esdp: &crate::ErtsSchedulerData,
    req: &ErtsIOBytesReq,
    requester: Option<*mut Process>,
) {
    crate::erts_proc_lookup(esdp, req.pid, |rp| {
        let sched_id = esdp.no();
        let (mut input, mut output) = esdp.io.read();
        // Only the requester's own scheduler holds its main lock (`rp_locks`) and adds the
        // counts of threads without scheduler data.
        let mut rp_locks = 0;
        if req.sched_id == sched_id {
            input = input.wrapping_add(BYTES_IN.load(Ordering::Relaxed));
            output = output.wrapping_add(BYTES_OUT.load(Ordering::Relaxed));
            if requester.is_some() {
                rp_locks = crate::ERTS_PROC_LOCK_MAIN;
            }
        }
        // hsz = 5 /* 4-tuple */ + ERTS_REF_THING_SIZE (3 words) + erts_bld_uint64(NULL, &hsz,
        // ..): a one-digit bignum (2 words) above MAX_SMALL.
        let big = |value: u64| 2 * usize::from(value > arinsal_term::MAX_SMALL as u64);
        let words = 5 + 3 + big(input) + big(output);
        let receiver = rp.proc_ref();
        let (mut mp, mut hp) = crate::erts_alloc_message_heap(receiver, &mut rp_locks, words);
        let msg = hp.build(&mut mp, words, |heap| {
            let reference = Term::local_ref(heap, req.refn);
            let mut builder = TermBuilder::new(heap);
            let ein = builder.int_from_u64(input);
            let eout = builder.int_from_u64(output);
            let sched = Term::small(sched_id as i64).expect("scheduler id is a small integer");
            builder.tuple4(reference, sched, ein, eout)
        });
        crate::erts_queue_message(
            receiver,
            rp_locks,
            mp,
            msg,
            Term::atom(arinsal_term::atoms::SYSTEM),
            None,
        );
        drop(hp);
    });
}
