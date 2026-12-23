//! Port exit and connection: `kill_port`, `terminate_port`, `erts_deliver_port_exit`, link
//! and monitor notification, `set_port_connected`, unlink and `driver_report_exit`.
// Port of erts/emulator/beam/io.c, OTP-29.1.1.

use super::*;
use crate::erl_process::ptab::{RELEASE_UNUSED_DELAY, RELEASE_UNUSED_STEP};
use crate::erl_process::timer::erts_start_timer_callback;

// Port of erts/emulator/beam/io.c:3304 (deliver_result), OTP-29.1.1.
pub(in crate::port) fn deliver_result(
    port: Term,
    to: Pid,
    result: arinsal_term::Atom,
    trace_scope: Option<Port>,
) {
    let result = Term::atom(result);
    let deliver = |receiver: Option<&crate::ProcRef>| {
        if let Some(scope) = trace_scope
            && crate::trace::is_port_handle_traced_fl(&scope, crate::trace::SEND)
        {
            let mut hp = [0; 3];
            let message = arinsal_term::raw::Uninit::from(&mut hp[..]).tuple2_at(port, result);
            trace_port_send(scope, to, message, receiver.is_some());
        }
        if let Some(receiver) = receiver {
            let mut rp_locks = 0;
            let (mut mp, mut hp) = crate::erts_alloc_message_heap(receiver, &mut rp_locks, 3);
            let msg = hp.build(&mut mp, 3, |heap| {
                TermBuilder::new(heap).tuple2(port, result)
            });
            crate::erts_queue_message(receiver, rp_locks, mp, msg, port, None);
            drop(hp);
        }
    };
    let mut refc = None;
    let scheduler = arinsal_erts_process::erts_get_scheduler_id() != 0;
    let rp = io::erts_port_receiver(scheduler, to, &mut refc);
    deliver(rp.as_deref());
}

// Port of erts/emulator/beam/io.c:2324 (set_port_connected), OTP-29.1.1.
pub(in crate::port) fn connected_message(handle: Port, to: Pid, deliver: bool) {
    let connected = arinsal_term::atoms::CONNECTED;
    if deliver {
        deliver_result(handle.id(), to, connected, Some(handle));
    } else if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::SEND) {
        let mut hp = [0; 3];
        let message = arinsal_term::raw::Uninit::from(&mut hp[..])
            .tuple2_at(handle.id(), Term::atom(connected));
        trace_port_send(handle, to, message, true);
    }
}

pub(in crate::port) fn notify_links_monitors(
    handle: Port,
    reason: Term,
    links: impl Iterator<Item = crate::monitor_link::Link>,
    origins: impl Iterator<Item = crate::proc_create::ProcessMonitor>,
    targets: impl Iterator<Item = crate::proc_create::ProcessMonitor>,
) {
    let id = handle.id();
    // Port of erts/emulator/beam/io.c:3804 (`link_port_exit`), OTP-29.1.1.
    for link in links {
        if link.view().unlinking() != 0 {
            continue;
        }
        crate::process::erts_proc_sig_send_link_exit(None, id, link, reason, Term::NIL);
    }
    // Port of io.c (monitor_port_exit): origin halves are demonitor signals; target halves
    // are DOWNs. The tree's drain follows erts' postorder foreach-delete traversal. Both walks
    // run under DRV_MONITOR_LOCK_PDL.
    let mut origins = origins.peekable();
    let mut targets = targets.peekable();
    if origins.peek().is_none() && targets.peek().is_none() {
        return;
    }
    handle.with_drv_monitor_pdl(|| {
        for origin in origins {
            crate::erl_proc_sig_queue::erts_proc_sig_send_demonitor(None, id, false, origin);
        }
        for target in targets {
            crate::process::erts_proc_sig_send_monitor_down(None, id, target, reason);
        }
    });
}

// Port of erts/emulator/beam/io.c:1247-1254 (send_badsig), OTP-29.1.1.
pub(in crate::port) fn send_badsig(handle: Port, id: Term) {
    let connected = handle.owner_pid();
    crate::process::erts_proc_sig_send_exit(
        None,
        id,
        connected.into(),
        Term::atom(arinsal_term::atoms::BADSIG),
        Term::NIL,
        false,
        false,
    );
}

/// Start a release pass of `erts_port` when the return of `id` calls for one.
// Beyond erts (docs/runtime/resident-memory.md).
fn schedule_release_unused_ports(id: Term) {
    if erts_port().release_due(id) {
        erts_start_timer_callback(
            RELEASE_UNUSED_DELAY,
            release_unused_ports,
            std::ptr::null_mut(),
        );
    }
}

/// The step of a release pass at table index `first`, on a scheduler.
fn release_unused_ports(first: *mut std::ffi::c_void) {
    if let Some(next) = erts_port().release_unused(first.addr() as u32) {
        erts_start_timer_callback(
            RELEASE_UNUSED_STEP,
            release_unused_ports,
            std::ptr::without_provenance_mut(next as usize),
        );
    }
}

// Port of erts/emulator/beam/io.c:209 (kill_port), OTP-29.1.1.
pub(in crate::port) fn kill_port(handle: Port) {
    crate::trace::port_closed(&handle);
    erts_port().erts_ptab_delete_element(handle.id());
    // erl_port_task.c (erts_port_task_free_port): publish EXIT/FREE under the run-queue
    // lock and clean up immediately only if the port has no queue or executor reference.
    let runq = crate::run_queue::erts_port_runq(&handle);
    let cleanup = handle.sched_free();
    drop(runq);
    schedule_release_unused_ports(handle.id());
    if cleanup {
        handle.begin_port_cleanup();
    }
}

// Port of erts/emulator/beam/io.c:3698 (terminate_port), OTP-29.1.1.
pub(crate) fn terminate_port(handle: Port) {
    let drv = handle;
    let send_closed = drv.take_send_closed();
    let connected = handle.owner_pid();
    let closed = Term::atom(arinsal_term::atoms::CLOSED);
    drv.stop();
    if send_closed {
        trace_port_send(handle, connected, closed, true);
    }
    if let Some(dh) = drv.driver().handle() {
        let list = crate::drv::io::driver_list_read();
        dh.decrement_port_count();
        drop(list);
    }
    // Clear queue memory.
    drv.stopq();
    if let Some(linebuf) = drv.locked_linebuf(drv.lock().is_locked(), Option::take) {
        linebuf.free();
    }
    raw::retire_data(handle.f_data().swap(0));
    handle.erts_free_prtsd();
    kill_port(handle);
    if drv.is_halting() && crate::drv::halt::port_finished() {
        raw::release_and_flush_exit(&drv);
    }
    if send_closed {
        deliver_result(handle.id(), connected, arinsal_term::atoms::CLOSED, None);
    }
}

/// Deliver an exit under the port lock. A port with queued output keeps its table entry
/// until its driver finishes flushing. Returns whether the exit was delivered.
// Port of erts/emulator/beam/io.c:3841 (erts_deliver_port_exit), OTP-29.1.1.
pub(crate) fn erts_deliver_port_exit(
    handle: Port,
    from: Term,
    reason: Term,
    send_closed: bool,
    drop_normal: bool,
) -> bool {
    let id = handle.id();
    let modified_reason = if reason == Term::atom(arinsal_term::atoms::KILL) {
        Term::atom(arinsal_term::atoms::KILLED)
    } else {
        reason
    };
    let state = handle.port_state();
    if state & (crate::drv::SFLGS_DEAD | crate::drv::SFLG_EXITING | crate::drv::SFLG_CLOSING) != 0 {
        return false;
    }
    if reason == Term::atom(arinsal_term::atoms::NORMAL)
        && from != Term::from(handle.owner_pid())
        && from != id
        && drop_normal
    {
        return false;
    }
    let drv = handle;
    let mut set_state_flags = crate::drv::SFLG_EXITING;
    if send_closed {
        set_state_flags |= crate::drv::SFLG_SEND_CLOSED;
    }
    drv.erts_port_task_sched_enter_exiting_state();
    drv.port_state_read_bor_mb(set_state_flags);
    crate::trace::emit_port_event_scoped(
        &handle,
        crate::trace::PORTS,
        arinsal_term::atoms::CLOSED,
        &[reason],
    );
    // io.c:3887: set_busy_port(prt, 0) resumes the processes suspended on the busy port before
    // the port is flushed; a port that stays CLOSING with queued data must not keep them.
    drv.set_busy_port(false);
    // io.c:3897-3902: `ERTS_P_LINKS`, `ERTS_P_MONITORS` and `ERTS_P_LT_MONITORS` are detached
    // under the port lock alone; only the walk of the detached trees takes the PDL.
    let links = handle.links().with(handle, |links| links.drain());
    let monitors = handle.monitors().with(handle, |monitors| monitors.drain());
    let lt_monitors = handle
        .lt_monitors()
        .with(handle, |monitors| monitors.drain());
    release_port_name(handle);
    // io.c:3910-3920: a distribution port takes its connection down before its links fire.
    if handle.port_state() & crate::drv::SFLG_DISTRIBUTION != 0 {
        let dep = handle
            .dist_entry()
            .expect("a distribution port has ERTS_PRTSD_DIST_ENTRY");
        crate::dist::erts_do_net_exits_ctrl(dep, modified_reason);
        // `erts_deref_dist_entry(dep)`: the count the slot took over in setnode_3.
        drop(crate::node_tables::raw::dist_entry_from_raw(
            std::ptr::from_ref(dep).cast_mut(),
        ));
        handle.erts_prtsd_set(crate::drv::ERTS_PRTSD_DIST_ENTRY, std::ptr::null_mut());
        handle.set_distribution(false);
    }
    notify_links_monitors(handle, modified_reason, links, monitors, lt_monitors);
    if reason != Term::atom(arinsal_term::atoms::KILL) && drv.queue_size() != 0 {
        // io.c:3941: keep the port invalid to process lookups through the transition.
        handle
            .f_state()
            .update(Ordering::Release, Ordering::Relaxed, |state| {
                (state & !crate::drv::SFLG_EXITING) | crate::drv::SFLG_CLOSING
            });
        drv.flush_port();
    } else {
        terminate_port(handle);
    }
    true
}

// Port of erts/emulator/beam/io.c:2324 (set_port_connected), OTP-29.1.1.
pub(in crate::port) fn set_port_connected(
    handle: Port,
    bang: bool,
    from: Pid,
    to: Option<Pid>,
) -> bool {
    if !handle.is_alive() {
        return false;
    }
    let id = handle.id();
    if bang && (to.is_none() || from != handle.owner_pid()) {
        send_badsig(handle, id);
        return false;
    }
    let Some(to) = to else { return false };
    if !bang {
        let inserted = handle.links().with(handle, |links| {
            links
                .lookup_insert(crate::proc_create::port_peer_link(to))
                .is_ok()
        });
        if inserted {
            let olnk = crate::proc_create::ProcessMonitorData::link_signal(
                crate::proc_create::port_link(id),
            );
            // A rejected half is released with the port's.
            if crate::erts_proc_sig_send_link(None, id, to, olnk).is_err() {
                handle.links().with(handle, |links| links.remove(to.into()));
                return false;
            }
            crate::trace::emit_port_event_scoped(
                &handle,
                crate::trace::PORTS,
                arinsal_term::atoms::GETTING_LINKED,
                &[to.into()],
            );
        }
        handle.set_connected(to);
    }
    if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::RECEIVE) {
        trace_port_receive(handle, from.into(), PortReceive::Connect(to.into()));
    }
    if bang {
        handle.set_connected(to);
    }
    connected_message(handle, from, bang);
    true
}

// Port of erts/emulator/beam/io.c (port_unlink), OTP-29.1.1.
pub(in crate::port) fn port_unlink(handle: Port, operation: UnlinkOp) {
    let (from, _) = operation.fields();
    handle.links().with(handle, |links| {
        if handle.is_alive() && links.get(from).is_some_and(|link| link.unlinking() == 0) {
            crate::trace::emit_port_event(
                handle.id(),
                crate::trace::PORTS,
                arinsal_term::atoms::GETTING_UNLINKED,
                &[from],
            );
            links.remove(from);
        }
    });
    send_unlink_ack(handle.id(), operation);
}

// Port of erts/emulator/beam/io.c (unlink_proc) and erl_proc_sig_queue.c
// (erts_proc_sig_send_unlink, erts_proc_sig_new_unlink_id), OTP-29.1.1.
pub(crate) fn unlink_proc(handle: Port, pid: Pid) {
    handle.links().with(handle, |links| {
        let Some(mut link) = links.get_mut(pid.into()) else {
            return;
        };
        if link.view().unlinking() != 0 {
            return;
        }
        let id = crate::process::erts_proc_sig_send_unlink(None, handle.id(), pid);
        if id != 0 {
            link.set_unlinking(id);
        } else {
            links.remove(pid.into());
        }
    });
}

// Port of erts/emulator/beam/io.c (port_unlink_ack), OTP-29.1.1.
pub(in crate::port) fn port_unlink_ack(handle: Port, operation: UnlinkOp) {
    let (from, id) = operation.fields();
    if handle.is_alive() {
        handle.links().with(handle, |links| {
            links.delete_if(from, |link| link.view().unlinking() == id)
        });
    }
}

/// Port of erts/emulator/beam/io.c:5527 (driver_report_exit): `{Port, {exit_status, Status}}`
/// to the connected process.
pub(crate) fn driver_report_exit(handle: Port, id: Term, status: i64) {
    let to = handle.owner_pid();
    let mut refc = None;
    let scheduler = arinsal_erts_process::erts_get_scheduler_id() != 0;
    let Some(rp) = io::erts_port_receiver(scheduler, to, &mut refc) else {
        return;
    };
    let receiver: &crate::ProcRef = &rp;
    {
        let build = |heap: &mut HeapFactory| {
            let mut builder = TermBuilder::new(heap);
            let event = builder.tuple2(
                Term::atom(arinsal_term::atoms::EXIT_STATUS),
                Term::make_small(status),
            );
            builder.tuple2(id, event)
        };
        // `erts_alloc_message_heap(trace_send ? NULL : rp, &rp_locks, 6, ..)`: no receiver
        // selects a message buffer.
        let trace_send = crate::trace::is_port_handle_traced_fl(&handle, crate::trace::SEND);
        let mut rp_locks = 0;
        let (mut mp, mut hp) = if trace_send {
            crate::erl_message::in_message_fragment(6, false)
        } else {
            crate::erts_alloc_message_heap(receiver, &mut rp_locks, 6)
        };
        let msg = hp.build(&mut mp, 6, build);
        if trace_send {
            trace_port_send(handle, to, msg, true);
        }
        crate::erts_queue_message(receiver, rp_locks, mp, msg, id, None);
        drop(hp);
    }
}
