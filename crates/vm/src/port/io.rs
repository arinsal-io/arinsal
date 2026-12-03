//! Port operations the driver code calls directly: message delivery, exit, links and
//! monitors, timers, busy state and scheduling of a port (`Port` side of io.c and
//! erl_port_task.c).
// Port of erts/emulator/beam/io.c and erl_port_task.c, OTP-29.1.1.
use super::*;

// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_execute), OTP-29.1.1.
pub(crate) fn dist_command(port: &crate::drv::Port, initial_reds: i32) -> i32 {
    crate::dist::dist_cmd(port.runtime(), port, initial_reds)
}

// Port of erts/emulator/beam/erl_trace.c:2299-2324 (trace_sched_ports_where), OTP-29.1.1.
pub(crate) fn trace_sched_port(port: &crate::drv::Port, scheduled_in: bool, where_: Option<&str>) {
    let runtime = port.runtime();
    if !crate::trace::port_trace_enabled(runtime, port.id(), crate::trace::RUNNING_PORTS) {
        return;
    }
    let where_term = where_.map_or_else(|| Term::small(0).unwrap(), crate::atom_cache::put);
    crate::trace::emit_port_event(
        runtime,
        port.id(),
        crate::trace::RUNNING_PORTS,
        if scheduled_in { "in" } else { "out" },
        &[where_term],
    );
}

pub(crate) fn task_done(port: &crate::drv::Port, op: &str, elapsed_ns: u64) {
    let runtime = port.runtime();
    if !crate::natives::erts_debug::runtime_long_schedule_monitored(runtime) {
        return;
    }
    let handle = port;
    crate::natives::erts_debug::after_port_task(
        runtime,
        port.id(),
        handle.owner_pid(),
        op,
        elapsed_ns,
    );
}

// Port of erts/emulator/beam/io.c:3357 (deliver_read_message), OTP-29.1.1.
pub(crate) fn deliver_data(
    port: &crate::drv::Port,
    header: &[u8],
    data: Option<&[u8]>,
    binary: bool,
    line: Option<bool>,
) {
    let handle = port;
    let port_term = port.id();
    let owner = handle.owner_pid();
    let len = data.map_or(0, <[u8]>::len) + header.len();
    let mut heap = ProcessHeap::with_words(output_heap_words(len, false, 32));
    let build = |heap: &mut ProcessHeap| -> Result<Term, arinsal_term::TermError> {
        let mut list = match data {
            Some(bytes) if binary => TermBuilder::new(heap).binary(bytes)?,
            Some(bytes) => TermBuilder::new(heap)
                .list_from_iter(bytes.iter().map(|b| Term::small(*b as i64).unwrap()))?,
            None => Term::NIL,
        };
        for byte in header.iter().rev() {
            list = TermBuilder::new(heap).cons(Term::small(*byte as i64).unwrap(), list);
        }
        if let Some(eol) = line {
            list = TermBuilder::new(heap).tuple(&[
                Term::atom(if eol {
                    arinsal_term::atoms::EOL
                } else {
                    arinsal_term::atoms::NOEOL
                }),
                list,
            ])?;
        }
        let data = TermBuilder::new(heap).tuple(&[Term::atom(arinsal_term::atoms::DATA), list])?;
        TermBuilder::new(heap).tuple(&[port_term, data])
    };
    if let Ok(message) = build(&mut heap) {
        trace_port_send(handle.scheduler(), handle, owner, message, true);
        publish(handle.scheduler(), owner, port_term, message);
    }
}

pub(crate) fn deliver_eof(port: &crate::drv::Port) {
    {
        let handle = port;
        deliver_result(
            handle.scheduler(),
            port.id(),
            handle.owner_pid(),
            arinsal_term::atoms::EOF,
            Some(handle),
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
    erts_deliver_port_exit(handle, handle.id(), reason, false, false);
}

// Port of erts/emulator/beam/io.c:3792 (erts_terminate_port), OTP-29.1.1.
pub(crate) fn terminate_port(port: &crate::drv::Port) {
    super::terminate_port(port);
}

pub(crate) fn unlink_connected(port: &crate::drv::Port) {
    {
        let handle = port;
        unlink_proc(handle, handle.owner_pid());
    }
}

// Port of erts/emulator/beam/utils.c (erts_send_error_to_logger_nogl), OTP-29.1.1.
pub(crate) fn log_error(port: &crate::drv::Port, text: &str) {
    crate::utils::send_error_to_logger_nogl(port.runtime(), None, text);
}

pub(crate) fn ddll_reference(port: &crate::drv::Port) {
    crate::ddll::reference_referenced(port.driver());
}

pub(crate) fn ddll_dereference(port: &crate::drv::Port) {
    if let Ok(scheduler) = port.runtime().scheduler() {
        crate::ddll::dereference_referenced(scheduler, port.driver());
    }
}

// Port of erts/emulator/beam/io.c:3496 (deliver_vec_message), OTP-29.1.1.
// Port of erts/emulator/beam/io.c:3496 (deliver_vec_message), OTP-29.1.1.
pub(crate) fn deliver_vec(
    port: &crate::drv::Port,
    header: &[u8],
    parts: &[crate::drv::VecPart<'_>],
    size: usize,
    binary: bool,
) {
    let handle = port;
    let port_term = port.id();
    // The exact number of heap words, as erts computes `need`.
    let mut need = 3 + 3;
    if binary {
        for part in parts {
            need += if part.bytes.len() <= crate::drv::ERL_ONHEAP_BINARY_LIMIT {
                arinsal_term::heap_bits_size(part.bytes.len() * 8)
            } else {
                crate::dist::ERL_REFC_BITS_SIZE
            };
        }
        need += parts.len().saturating_sub(1) * 2 + header.len() * 2;
    } else {
        need += (header.len() + size) * 2;
    }
    let mut heap = ProcessHeap::with_words(need);
    let build = |heap: &mut ProcessHeap| -> Result<Term, arinsal_term::TermError> {
        let mut list = Term::NIL;
        if binary {
            for (at, part) in parts.iter().enumerate().rev() {
                let bin = drv_term::part_term(heap, part)?;
                // erts conses every binary but the last onto it, so the tail of the
                // list is the last binary itself and a single binary is not a list.
                list = if at + 1 == parts.len() {
                    bin
                } else {
                    TermBuilder::new(heap).cons(bin, list)
                };
            }
        } else {
            for byte in parts.iter().rev().flat_map(|part| part.bytes.iter().rev()) {
                list = TermBuilder::new(heap).cons(Term::small(i64::from(*byte)).unwrap(), list);
            }
        }
        for byte in header.iter().rev() {
            list = TermBuilder::new(heap).cons(Term::small(i64::from(*byte)).unwrap(), list);
        }
        let data = TermBuilder::new(heap).tuple(&[Term::atom(arinsal_term::atoms::DATA), list])?;
        TermBuilder::new(heap).tuple(&[port_term, data])
    };
    if let Ok(message) = build(&mut heap) {
        let owner = handle.owner_pid();
        trace_port_send(handle.scheduler(), handle, owner, message, true);
        publish(handle.scheduler(), owner, port_term, message);
    }
}

// Port of erts/emulator/beam/io.c:5658 (driver_deliver_term), OTP-29.1.1.
pub(crate) fn deliver_term(
    port: &crate::drv::Port,
    to: Option<usize>,
    spec: &[usize],
    trace: bool,
) -> std::ffi::c_int {
    // The term is checked before the port and the process.
    let Some(checked) = drv_term::check(spec) else {
        return -1;
    };
    let handle = port;
    let target = match to {
        None => handle.owner_pid(),
        Some(word) => match crate::drv::termspec::pid_data(word) {
            Some(data) => Pid::from_data(data),
            None => return 0,
        },
    };
    let exists = handle.scheduler().lookup(target);
    if !exists && !trace {
        return 0;
    }
    let mut heap = ProcessHeap::with_words(checked.need);
    let Ok(built) = drv_term::build(spec, checked, &mut heap) else {
        return -1;
    };
    if trace && let Some(receiver) = target.to_term() {
        crate::trace::emit_port_event_scoped(
            handle,
            handle.scheduler(),
            crate::trace::SEND,
            if exists {
                "send"
            } else {
                "send_to_non_existing_process"
            },
            &[built, receiver],
        );
    }
    if !exists {
        return 0;
    }
    let Ok(message) = Message::copy_from(built) else {
        return 0;
    };
    std::ffi::c_int::from(handle.scheduler().send(target, target, message).is_ok())
}

pub(crate) fn trace_timeout(port: &crate::drv::Port) {
    let runtime = port.runtime();
    // Port of erts/emulator/beam/erl_port_task.c:1770, OTP-29.1.1.
    crate::trace::emit_port_event(
        runtime,
        port.id(),
        crate::trace::RECEIVE,
        "receive",
        &[Term::atom(arinsal_term::atoms::TIMEOUT)],
    );
}

// Port of erts/emulator/beam/io.c:5203 (set_busy_port), OTP-29.1.1.
pub(crate) fn set_busy(port: &crate::drv::Port, on: bool) {
    let handle = port;
    // Processes suspended on distribution ports are normally queued on the dist entry.
    if !on && handle.dist_entry().is_some() {
        crate::dist::erts_dist_port_not_busy(port.runtime(), port.id());
    }
}

// Port of erts/emulator/beam/erl_port_task.c:107 (profile_runnable_port), OTP-29.1.1.
pub(crate) fn profile_runnable_port(port: &crate::drv::Port, active: bool) {
    if !crate::natives::misc::profile_ports_enabled() {
        return;
    }
    crate::natives::misc::profile_port_event(port.id(), active);
}

// Port of erts/emulator/beam/erl_hl_timer.c:3031 (erts_set_port_timer), OTP-29.1.1.
pub(crate) fn start_port_timer(ms: i64, port: crate::drv::PortRef) -> u64 {
    raw::start_port_timer(port.runtime(), ms, port)
}

// Port of erts/emulator/beam/erl_hl_timer.c:3063 (erts_cancel_port_timer), OTP-29.1.1.
pub(crate) fn cancel_port_timer(port: &crate::drv::Port, handle: u64) {
    port.runtime()
        .scheduler()
        .expect("VM ports are created after scheduler startup")
        .cancel_port_timer(handle);
}

// Port of erts/emulator/beam/erl_hl_timer.c (erts_read_port_timer), OTP-29.1.1.
pub(crate) fn read_port_timer(port: &crate::drv::Port, handle: u64) -> i64 {
    raw::read_port_timer(port.runtime(), handle)
}

pub(crate) fn enqueue_port(port: &crate::drv::Port) {
    raw::enqueue_port(port.scheduler(), port);
}

pub(crate) fn release_port(port: &crate::drv::Port) {
    raw::schedule_release_port(port);
}

// Port of erts/emulator/beam/io.c:7006 (do_driver_monitor_process), OTP-29.1.1.
pub(crate) fn monitor_process(port: &crate::drv::Port, pid: u64, monitor: u64) -> bool {
    let target = Pid::from_data(pid);
    if !port.scheduler().lookup(target) {
        return false;
    }
    // erts_monitor_create(ERTS_MON_TYPE_PORT): the port keeps the origin half in
    // ERTS_P_MONITORS, the target process gets the other one in a monitor signal.
    let reference = crate::monitor_link::InlineReference::ordinary(monitor);
    let (origin, target_half) = crate::proc_create::create_monitor(
        reference.term(),
        port.id(),
        target.into(),
        crate::proc_create::MonitorInfo::default(),
        crate::proc_create::OriginMonitor::PortOrigin,
    );
    // The caller's prt->lock orders a racing erts_fire_port_monitor after the insert.
    let sent = port.scheduler().signal(
        port.owner_pid(),
        target,
        arinsal_sched::Signal::Monitor { half: target_half },
    );
    if sent.is_err() {
        // erts_monitor_release_both
        return false;
    }
    port.monitors.with(port, |monitors| monitors.insert(origin));
    true
}

// Port of erts/emulator/beam/io.c:7059 (do_driver_demonitor_process), OTP-29.1.1.
pub(crate) fn demonitor_process(port: &crate::drv::Port, monitor: u64) -> bool {
    let reference = crate::monitor_link::InlineReference::ordinary(monitor);
    // erts_monitor_tree_lookup + erts_monitor_tree_delete, then
    // erts_proc_sig_send_demonitor: the origin half goes to the target, which drops its half.
    let Some(origin) = port
        .monitors
        .with(port, |monitors| monitors.remove(reference.term()))
    else {
        return false;
    };
    let pid = Pid::from_internal(origin.view().other());
    let _ = port.scheduler().signal(
        port.owner_pid(),
        pid,
        arinsal_sched::Signal::DemonitorOrigin(origin),
    );
    true
}

// Port of erts/emulator/beam/io.c:7098 (do_driver_get_monitored_process), OTP-29.1.1:
// `mon->other.item` of the origin half in ERTS_P_MONITORS.
pub(crate) fn monitored_process(port: &crate::drv::Port, monitor: u64) -> Option<Term> {
    let reference = crate::monitor_link::InlineReference::ordinary(monitor);
    port.monitors.with(port, |monitors| {
        monitors.get(reference.term()).map(|origin| origin.other())
    })
}

// Port of erts/emulator/beam/io.c:7143 (erts_fire_port_monitor: erts_monitor_tree_delete
// after the callback), OTP-29.1.1.
pub(crate) fn remove_monitor(port: &crate::drv::Port, monitor: u64) {
    let reference = crate::monitor_link::InlineReference::ordinary(monitor);
    drop(
        port.monitors
            .with(port, |monitors| monitors.remove(reference.term())),
    );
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
    send_open_reply(handle, result);
}

/// `driver_create_port(creator, owner, name, drv_data)`: a port of the creator's driver owned
/// by and linked to `owner`, locked by this thread until the creator's callback returns
/// (`erts_port_handle_xports`). `install_drv_data` sets `prt->drv_data`.
// Port of erts/emulator/beam/io.c:781 (driver_create_port), OTP-29.1.1.
pub(crate) fn create_port(
    creator: &crate::drv::Port,
    owner: u64,
    name: &str,
    install_drv_data: impl FnOnce(&crate::drv::PortRef),
) -> Option<crate::drv::PortRef> {
    if arinsal_erts_process::erts_get_scheduler_id() == 0 {
        return None;
    }
    let runtime = creator.runtime();
    let scheduler = runtime.scheduler().ok()?;
    let owner = Pid::from_data(owner);
    if !scheduler.lookup(owner) {
        return None;
    }
    let driver = Arc::clone(creator.driver());
    let list = crate::drv::io::driver_list_read();
    if !list.driver_ok(&driver) {
        return None;
    }
    if let Some(handle) = driver.handle() {
        handle.increment_port_count();
        handle.reference_referenced();
    }
    drop(list);
    let reservation = reserve_port_id(runtime)
        .inspect_err(|_| {
            crate::ddll::port_closed(&driver);
            crate::ddll::port_freed(scheduler, &driver);
        })
        .ok()?;
    let port_id = reservation.id();
    let parallelism = creator.sched_flags() & crate::drv::port_task::PTS_FLG_PARALLELISM != 0;
    let handle = make_driver_handle(
        port_id,
        owner,
        true,
        name.to_owned(),
        runtime,
        Arc::clone(&driver),
    )
    .inspect_err(|_| {
        crate::ddll::port_closed(&driver);
        crate::ddll::port_freed(scheduler, &driver);
    })
    .ok()?;
    let drv_port = handle.arc();
    raw::publish_created_port(creator, &drv_port, || {
        drv_port.init_run_queue(scheduler.current_run_queue());
        drv_port.set_parallelism(parallelism);
        runtime.ports.insert(handle.clone());
        reservation.commit();
        install_drv_data(&handle);
        // io.c (driver_create_port): a failed link still releases the port's
        // driver reference through the normal erts_port_free path.
        if scheduler
            .signal(owner, owner, arinsal_sched::Signal::PortLink(port_id))
            .is_err()
        {
            crate::ddll::port_closed(&driver);
            kill_port(&handle);
            return None;
        }
        crate::trace::port_opened(runtime, &drv_port);
        Some(drv_port.arc())
    })
}
