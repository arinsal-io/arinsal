//! Exit, connect, bad signal, link, unlink and monitor signals of a port.
// Port of erts/emulator/beam/io.c (erts_port_exit, erts_port_connect, erts_port_link,
// erts_port_unlink, erts_port_monitor, erts_port_demonitor), OTP-29.1.1.

use super::*;

/// Port of erts/emulator/beam/io.c:2164 (call_deliver_port_exit) for `port_close/1`,
/// `Port ! {Pid, close}` and `exit(Port, Reason)`: terminate the port with links and
/// monitors notified. `bang` checks the connected process.
pub(super) fn deliver_exit(
    handle: Port,
    bang: bool,
    from: Pid,
    reason: Term,
    broken_link: bool,
) -> bool {
    let id = handle.id();
    if !handle.is_alive() {
        return false;
    }
    if bang && from != handle.owner_pid() {
        send_badsig(handle, id);
        return true;
    }
    if broken_link
        && handle
            .links()
            .with(handle, |links| links.remove(from.into()))
            .is_none()
    {
        return false;
    }
    if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::RECEIVE) {
        trace_port_receive(handle, from.into(), PortReceive::Close);
    }
    // io.c:3841 (erts_deliver_port_exit): links and monitors first, then
    // terminate_port runs `stop`, whose output still reaches the connected process.
    erts_deliver_port_exit(handle, from.into(), reason, bang, broken_link)
}

/// Port of erts/emulator/beam/io.c:2241 (erts_port_exit) for a loaded driver.
/// `want_ref` is `port_close/1`: its result goes to the returned reference id when
/// scheduled. `Err` is `badarg`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exit(
    p: &mut crate::CP<'_>,
    caller: Pid,
    handle: Port,
    drv: Port,
    bang: bool,
    from: Pid,
    reason: Term,
    want_ref: bool,
) -> PortOp {
    // The node cannot start a program without its forker port.
    if drv.drv_ptr() == crate::drv::io::forker_driver() {
        return PortOp::Dropped;
    }
    match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, !want_ref, true, "close") {
        Ok(imm) => {
            let done = deliver_exit(handle, bang, from, reason, false);
            imm.finalize(Some(p));
            if done {
                crate::natives::bif::bump_reds(p, REDS_EXIT);
            }
            return if done { PortOp::Done } else { PortOp::Badarg };
        }
        Err(ImmFail::InvalidPort) => return PortOp::Dropped,
        Err(_) => {}
    }
    let reference = want_ref.then(|| prepare_port_reply(p));
    schedule(
        drv,
        caller,
        if bang { SIG_BANG } else { 0 },
        reference,
        exit_signal_payload(from, reason),
        port_sig_exit,
    );
    PortOp::Scheduled(reference)
}

// Port of erts/emulator/beam/io.c (erts_port_exit), OTP-29.1.1.
pub(super) fn exit_signal_payload(from: Pid, reason: Term) -> ProcSigPayload {
    let (reason, fragment) = if reason.is_immed() {
        (reason, None)
    } else {
        let words = arinsal_term::size_object(reason);
        let mut fragment = NodeFragment::new_message_buffer(words);
        let reason = fragment
            .fragment_mut()
            .build_message_heap(|heap| arinsal_term::copy_struct(reason, heap, words));
        (reason, Some(fragment))
    };
    ProcSigPayload::Exit {
        from,
        reason,
        fragment: Cell::new(fragment),
    }
}

// Port of erts/emulator/beam/io.c (port_sig_exit), OTP-29.1.1.
pub(super) fn port_sig_exit(port: Option<Port>, _state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Exit {
        from,
        reason,
        fragment,
    } = &data.payload
    else {
        unreachable!("exit signal payload")
    };
    let mut result = atoms::BADARG;
    if op == SigOp::Exec {
        let port = port.expect("executing exit signal has a port");
        let broken_link = data.flags & SIG_BROKEN_LINK != 0;
        if deliver_exit(
            port,
            data.flags & SIG_BANG != 0,
            *from,
            *reason,
            broken_link,
        ) {
            result = atoms::TRUE;
        }
    }
    drop(fragment.take());
    data.reply_atom(port, result);
    REDS_EXIT
}

/// Queue the forced port exit used when a process exits while linked to a driver port.
/// Port of erts/emulator/beam/erl_process.c:14068 (`erts_proc_exit_handle_link`) and
/// erts/emulator/beam/io.c:2212 (`port_sig_exit`), OTP-29.1.1.
pub(crate) fn exit_for_process_termination(drv: Port, from: Pid, reason: Term) {
    if drv.drv_ptr() == crate::drv::io::forker_driver() {
        return;
    }
    schedule(
        drv,
        from,
        SIG_BROKEN_LINK,
        None,
        exit_signal_payload(from, reason),
        port_sig_exit,
    );
}

/// Port of erts/emulator/beam/io.c (erts_port_connect, set_port_connected), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn connect(
    p: &mut crate::CP<'_>,
    handle: Port,
    drv: Port,
    bang: bool,
    from: Pid,
    to: Option<Pid>,
    want_ref: bool,
) -> PortOp {
    let caller = p.process().self_pid().expect("a port caller has a pid");
    match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, !want_ref, true, "connect") {
        Ok(imm) => {
            let done = set_port_connected(handle, bang, from, to);
            imm.finalize(Some(p));
            if done {
                crate::natives::bif::bump_reds(p, REDS_CONNECT);
                return PortOp::Done;
            }
            return PortOp::Dropped;
        }
        Err(ImmFail::InvalidPort) => return PortOp::Dropped,
        Err(_) => {}
    }
    let reference = want_ref.then(|| prepare_port_reply(p));
    schedule(
        drv,
        caller,
        if bang { SIG_BANG } else { 0 },
        reference,
        ProcSigPayload::Connect {
            from,
            connected: to,
        },
        port_sig_connect,
    );
    PortOp::Scheduled(reference)
}

// Port of erts/emulator/beam/io.c (port_sig_connect), OTP-29.1.1.
pub(super) fn port_sig_connect(
    port: Option<Port>,
    _state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::Connect { from, connected } = data.payload else {
        unreachable!("connect signal payload")
    };
    let done = op == SigOp::Exec
        && set_port_connected(
            port.expect("executing connect signal has a port"),
            data.flags & SIG_BANG != 0,
            from,
            connected,
        );
    data.reply_atom(port, if done { atoms::TRUE } else { atoms::BADARG });
    REDS_CONNECT
}

/// Queue `badsig` in port-operation order when the port lock is unavailable.
// Port of erts/emulator/beam/io.c (bad_port_signal, port_badsig), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(in crate::port) fn bad_port_signal(
    p: &mut crate::CP<'_>,
    handle: Port,
    drv: Port,
    bang: bool,
    bad_output: bool,
    want_ref: bool,
) -> PortOp {
    let caller = p.process().self_pid().expect("port operation has a caller");
    let flags = (if bang { SIG_BANG } else { 0 }) | (if bad_output { SIG_BAD_OUTPUT } else { 0 });
    match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, !want_ref, true, "command") {
        Ok(imm) => {
            badsig_received(handle, flags);
            imm.finalize(Some(p));
            crate::natives::bif::bump_reds(p, REDS_BADSIG);
            return PortOp::Badarg;
        }
        Err(ImmFail::InvalidPort) => return PortOp::Dropped,
        Err(_) => {}
    }
    let reference = want_ref.then(|| prepare_port_reply(p));
    schedule(
        drv,
        caller,
        flags,
        reference,
        ProcSigPayload::Badsig,
        port_badsig,
    );
    PortOp::Scheduled(reference)
}

// Port of erts/emulator/beam/io.c (badsig_received), OTP-29.1.1.
pub(super) fn badsig_received(port: Port, flags: u32) {
    if flags & SIG_BAD_OUTPUT != 0 {
        crate::utils::erts_send_error_to_logger_nogl(&format!(
            "Bad value on output port '{}'\n",
            port.port_name()
        ));
    }
    if flags & SIG_BANG != 0 {
        send_badsig(port, port.id());
    }
}

// Port of erts/emulator/beam/io.c (port_badsig), OTP-29.1.1.
pub(super) fn port_badsig(port: Option<Port>, state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    if op == SigOp::Exec && state & SFLGS_INVALID_LOOKUP == 0 {
        badsig_received(port.expect("executing bad signal has a port"), data.flags);
    }
    data.reply_atom(port, atoms::BADARG);
    REDS_BADSIG
}

/// Port of erts/emulator/beam/io.c (erts_port_link), OTP-29.1.1.
/// Returns `false` when the port is gone (`ERTS_PORT_OP_BADARG`).
pub(crate) fn link(p: &mut crate::CP<'_>, port: Port, pid: Pid) -> bool {
    // bif.c (link_opt): `rlnk = erts_link_internal_create(ERTS_LNK_TYPE_PROC, c_p->common.id)`.
    let link = crate::proc_create::process_link(pid, false);
    if let Some(_guard) = port.try_lock_lists(p) {
        port_link_signal(port, pid, link);
        crate::natives::bif::bump_reds(p, REDS_LINK);
        return true;
    }
    match port.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, true, true, "link") {
        Ok(imm) => {
            port_link_signal(port, pid, link);
            imm.finalize(Some(p));
            // io.c:2713: `BUMP_REDS(c_p, ERTS_PORT_REDS_LINK)`.
            crate::natives::bif::bump_reds(p, REDS_LINK);
        }
        Err(ImmFail::InvalidPort) => return false,
        Err(_) => schedule(
            port,
            pid,
            0,
            None,
            ProcSigPayload::Link {
                port_id: port.id(),
                link: Cell::new(Some(link)),
            },
            port_sig_link,
        ),
    }
    true
}

// Port of erts/emulator/beam/io.c (port_link), OTP-29.1.1.
pub(super) fn port_link_signal(port: Port, pid: Pid, link: crate::monitor_link::Link) {
    if port
        .links()
        .with(port, |links| links.lookup_insert(link))
        .is_ok()
    {
        trace_link(port.id(), pid, arinsal_term::atoms::GETTING_LINKED);
    }
}

// Port of erts/emulator/beam/io.c (port_sig_link, port_link_failure), OTP-29.1.1.
pub(super) fn port_sig_link(port: Option<Port>, state: u32, op: SigOp, data: &ProcSigData) -> i32 {
    let ProcSigPayload::Link { port_id, link } = &data.payload else {
        unreachable!("link signal payload")
    };
    let link = link.take().expect("unconsumed port link");
    let pid = Pid::from_data(data.caller);
    if op == SigOp::Exec && state & SFLGS_INVALID_LOOKUP == 0 {
        port_link_signal(port.expect("executing link signal has a port"), pid, link);
    } else {
        crate::process::erts_proc_sig_send_link_exit(
            None,
            *port_id,
            link,
            Term::atom(atoms::NOPROC),
            Term::NIL,
        );
    }
    REDS_LINK
}

/// Execute or schedule a process-to-port unlink with ownership of the operation.
// Port of erts/emulator/beam/io.c (erts_port_unlink, port_sig_unlink), OTP-29.1.1.
pub(in crate::port) fn unlink(
    p: &mut crate::CP<'_>,
    handle: Port,
    drv: Port,
    operation: UnlinkOp,
) -> Option<Term> {
    let synchronous = crate::port::ERTS_PORT_SYNCHRONOUS_OPS.load(Ordering::Relaxed);
    match drv.try_imm_call(Some(p), SFLGS_DEAD, 0, !synchronous, true, "unlink") {
        Ok(imm) => {
            port_unlink(handle, operation);
            imm.finalize(Some(p));
            crate::natives::bif::bump_reds(p, REDS_UNLINK);
            return None;
        }
        Err(ImmFail::InvalidPort) => {
            send_unlink_ack(handle.id(), operation);
            return None;
        }
        Err(_) => {}
    }
    let (caller, _) = operation.fields();
    let caller = Pid::from_internal(caller);
    let reference = synchronous.then(|| prepare_port_reply(p));
    let retval = reference.map(|reference| reference_term(p, reference));
    schedule(
        drv,
        caller,
        0,
        reference,
        ProcSigPayload::Unlink {
            port_id: handle.id(),
            operation: Cell::new(Some(operation)),
        },
        port_sig_unlink,
    );
    retval
}

// Port of erts/emulator/beam/io.c (port_sig_unlink), OTP-29.1.1.
pub(super) fn port_sig_unlink(
    port: Option<Port>,
    _state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::Unlink { port_id, operation } = &data.payload else {
        unreachable!("unlink signal payload")
    };
    let operation = operation.take().expect("unconsumed unlink operation");
    if op == SigOp::Exec {
        port_unlink(port.expect("executing unlink signal has a port"), operation);
    } else {
        send_unlink_ack(*port_id, operation);
    }
    data.reply_atom(port, atoms::TRUE);
    REDS_UNLINK
}

/// Complete a port-originated unlink, immediately or from the port task queue.
// Port of erts/emulator/beam/io.c (erts_port_unlink_ack, port_sig_unlink_ack), OTP-29.1.1.
pub(in crate::port) fn unlink_ack(
    p: &mut crate::CP<'_>,
    handle: Port,
    drv: Port,
    operation: UnlinkOp,
) {
    match drv.try_imm_call(Some(p), SFLGS_DEAD, 0, true, true, "unlink") {
        Ok(imm) => {
            port_unlink_ack(handle, operation);
            imm.finalize(Some(p));
            crate::natives::bif::bump_reds(p, REDS_UNLINK_ACK);
        }
        Err(ImmFail::InvalidPort) => drop(operation),
        Err(_) => {
            let (caller, _) = operation.fields();
            schedule(
                drv,
                Pid::from_internal(caller),
                0,
                None,
                ProcSigPayload::UnlinkAck {
                    operation: Cell::new(Some(operation)),
                },
                port_sig_unlink_ack,
            );
        }
    }
}

// Port of erts/emulator/beam/io.c (port_sig_unlink_ack), OTP-29.1.1.
pub(super) fn port_sig_unlink_ack(
    port: Option<Port>,
    _state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::UnlinkAck { operation } = &data.payload else {
        unreachable!("unlink ack signal payload")
    };
    let operation = operation.take().expect("unconsumed unlink acknowledgement");
    if op == SigOp::Exec {
        port_unlink_ack(port.expect("executing unlink ack has a port"), operation);
    }
    REDS_UNLINK_ACK
}

/// Install the target half of a port monitor or enqueue it in port-signal order.
// Port of erts/emulator/beam/io.c (erts_port_monitor), OTP-29.1.1.
pub(crate) fn monitor(
    p: &mut crate::CP<'_>,
    caller: Pid,
    port: Port,
    target: crate::proc_create::ProcessMonitor,
) -> Result<(), crate::proc_create::ProcessMonitor> {
    if let Some(_guard) = port.try_lock_lists(p) {
        port.lt_monitors()
            .with(port, |monitors| monitors.insert(target));
        crate::natives::bif::bump_reds(p, REDS_MONITOR);
        return Ok(());
    }
    match port.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, true, true, "monitor") {
        Ok(imm) => {
            port.lt_monitors()
                .with(port, |monitors| monitors.insert(target));
            imm.finalize(Some(p));
            crate::natives::bif::bump_reds(p, REDS_MONITOR);
        }
        Err(ImmFail::InvalidPort) => return Err(target),
        Err(_) => schedule(
            port,
            caller,
            0,
            None,
            ProcSigPayload::Monitor {
                port_id: port.id(),
                target: Cell::new(Some(target)),
            },
            port_sig_monitor,
        ),
    }
    Ok(())
}

// Port of erts/emulator/beam/io.c (port_sig_monitor, port_monitor_failure), OTP-29.1.1.
pub(super) fn port_sig_monitor(
    port: Option<Port>,
    state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::Monitor { port_id, target } = &data.payload else {
        unreachable!("monitor signal payload")
    };
    let target = target.take().expect("unconsumed port monitor");
    if op == SigOp::Exec && state & SFLGS_INVALID_LOOKUP == 0 {
        let port = port.expect("executing monitor signal has a port");
        port.lt_monitors()
            .with(port, |monitors| monitors.insert(target));
    } else {
        crate::process::erts_proc_sig_send_monitor_down(
            None,
            *port_id,
            target,
            Term::atom(atoms::NOPROC),
        );
    }
    REDS_MONITOR
}

/// Port of erts/emulator/beam/io.c:2850 (`erts_port_demonitor`) and :2836
/// (`port_sig_demonitor`), OTP-29.1.1. The origin monitor is already gone; this
/// deletes the target half on the port, or drops it when the signal is aborted.
pub(crate) fn demonitor(
    p: &mut crate::CP<'_>,
    handle: Port,
    drv: Port,
    origin: crate::proc_create::ProcessMonitor,
) {
    if let Some(_guard) = drv.try_lock_lists(p) {
        port_demonitor(handle, origin);
        crate::natives::bif::bump_reds(p, REDS_DEMONITOR);
        return;
    }
    match drv.try_imm_call(Some(p), SFLGS_INVALID_LOOKUP, 0, true, true, "demonitor") {
        Ok(imm) => {
            port_demonitor(handle, origin);
            imm.finalize(Some(p));
            crate::natives::bif::bump_reds(p, REDS_DEMONITOR);
            return;
        }
        Err(ImmFail::InvalidPort) => return,
        Err(_) => {}
    }
    let caller = p.pid();
    schedule(
        drv,
        caller,
        0,
        None,
        ProcSigPayload::Demonitor {
            origin: Cell::new(Some(origin)),
        },
        port_sig_demonitor,
    );
}

// Port of erts/emulator/beam/io.c:2825 (port_demonitor), OTP-29.1.1.
fn port_demonitor(port: Port, origin: crate::proc_create::ProcessMonitor) {
    let target = port
        .lt_monitors()
        .with(port, |monitors| monitors.remove_target_of(&origin));
    if let Some(target) = target {
        crate::proc_create::ProcessMonitor::release_both(origin, target);
    }
}

// Port of erts/emulator/beam/io.c (port_sig_demonitor), OTP-29.1.1.
pub(super) fn port_sig_demonitor(
    port: Option<Port>,
    _state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::Demonitor { origin } = &data.payload else {
        unreachable!("demonitor signal payload")
    };
    let origin = origin.take().expect("unconsumed demonitor operation");
    if op == SigOp::Exec {
        port_demonitor(port.expect("executing demonitor signal has a port"), origin);
    }
    REDS_DEMONITOR
}

/// `trace_port(prt, am_getting_linked | am_getting_unlinked, Pid, F_TRACE_PORTS)`.
pub(super) fn trace_link(id: Term, pid: Pid, what: arinsal_term::Atom) {
    if let Some(pid_term) = pid.to_term() {
        crate::trace::emit_port_event(id, crate::trace::PORTS, what, &[pid_term]);
    }
}
