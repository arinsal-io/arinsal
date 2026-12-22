//! Output signals: `erts_port_output` with its immediate and scheduled driver calls.
// Port of erts/emulator/beam/io.c (erts_port_output, port_sig_output, port_sig_outputv), OTP-29.1.1.

use super::*;

/// Port of erts/emulator/beam/io.c:1468 (call_driver_output): the bang form checks the
/// connected process first.
pub(super) fn call_driver_output(
    handle: Port,
    drv: Port,
    bang: bool,
    caller: Option<Pid>,
    from: Pid,
    bytes: &mut [u8],
) {
    if bang && from != handle.owner_pid() {
        send_badsig(handle, handle.id());
        return;
    }
    // io.c:1507: trace_port_receive under prt->lock, before the driver callback.
    if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::RECEIVE) {
        let tracer = if bang { from } else { caller.unwrap_or(from) };
        trace_port_receive(handle, tracer.into(), PortReceive::Command(bytes));
    }
    let caller = caller.unwrap_or(crate::erl_process::UNDEFINED_PID);
    drv.output(bytes, caller.into());
}

/// Port of erts/emulator/beam/io.c:1354 (call_driver_outputv): the bang form checks the
/// connected process first.
#[inline(always)]
pub(super) fn call_driver_outputv(
    handle: Port,
    drv: Port,
    bang: bool,
    caller: Option<Pid>,
    from: Pid,
    ev: &mut ErlIOVec,
) {
    if bang && from != handle.owner_pid() {
        send_badsig(handle, handle.id());
        return;
    }
    // io.c:1379: trace_port_receive under prt->lock, before the driver callback.
    if crate::trace::is_port_handle_traced_fl(&handle, crate::trace::RECEIVE) {
        let tracer = if bang { from } else { caller.unwrap_or(from) };
        trace_port_receive(handle, tracer.into(), PortReceive::Commandv(ev));
    }
    let caller = caller.unwrap_or(crate::erl_process::UNDEFINED_PID);
    drv.outputv(ev, caller.into());
}

/// Queue a NIF port command as a port task, including when the port is currently idle.
// Port of erts/emulator/beam/io.c:1578-1690 (erts_port_output_async), OTP-29.1.1.
pub(crate) fn output_async(from: Pid, drv: Port, data: Term) -> Option<()> {
    if drv.driver().has_outputv() {
        drv.schedule_outputv_async(
            data,
            |size, vector| {
                ProcSigData::new(
                    INVALID_CALLER,
                    0,
                    None,
                    ProcSigPayload::Outputv { from, size, vector },
                )
            },
            port_sig_outputv,
        )?;
    } else {
        let buf = ScheduledOutput::build(data)?;
        let size = buf.size();
        let payload = ProcSigPayload::Output { from, size, buf };
        drv.schedule_signal(
            ProcSigData::new(INVALID_CALLER, 0, None, payload),
            port_sig_output,
            0,
            None,
        );
    }
    Some(())
}

// Port of erts/emulator/beam/io.c:1530 (port_sig_output), OTP-29.1.1.
pub(super) fn port_sig_output(
    port: Option<Port>,
    state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::Output { from, buf, .. } = &data.payload else {
        unreachable!("output signal payload")
    };
    let result = match op {
        SigOp::Exec if state & SFLGS_INVALID_LOOKUP == 0 => {
            let port = port.expect("executing output signal has a port");
            let caller = (data.caller != INVALID_CALLER).then(|| Pid::from_data(data.caller));
            buf.with_slice_mut(|bytes| {
                call_driver_output(port, port, data.flags & SIG_BANG != 0, caller, *from, bytes);
            });
            atoms::TRUE
        }
        SigOp::AbortNosuspend => atoms::FALSE,
        _ => atoms::BADARG,
    };
    data.reply_atom(port, result);
    buf.cleanup();
    REDS_CMD_OUTPUT
}

// Port of erts/emulator/beam/io.c:1423 (port_sig_outputv), OTP-29.1.1.
pub(super) fn port_sig_outputv(
    port: Option<Port>,
    state: u32,
    op: SigOp,
    data: &ProcSigData,
) -> i32 {
    let ProcSigPayload::Outputv { from, vector, .. } = &data.payload else {
        unreachable!("outputv signal payload")
    };
    let result = match op {
        SigOp::Exec if state & SFLGS_INVALID_LOOKUP == 0 => {
            let port = port.expect("executing outputv signal has a port");
            let caller = (data.caller != INVALID_CALLER).then(|| Pid::from_data(data.caller));
            vector.with_ev_mut(|ev| {
                call_driver_outputv(port, port, data.flags & SIG_BANG != 0, caller, *from, ev);
            });
            atoms::TRUE
        }
        SigOp::AbortNosuspend => atoms::FALSE,
        _ => atoms::BADARG,
    };
    data.reply_atom(port, result);
    vector.cleanup();
    REDS_CMD_OUTPUT
}

// Port of erts/emulator/beam/io.c:2138-2155 (post-schedule busy/nosuspend check), OTP-29.1.1.
pub(super) fn finish_scheduled_output(
    drv: Port,
    force: bool,
    ns_pthp: Option<&ErtsPortTaskHandle>,
    reference: Option<[u32; 3]>,
) -> PortOp {
    if !force {
        let sched_flags = drv.sched_flags();
        if sched_flags & PTS_FLG_BUSY_PORT == 0 {
            if let Some(ns_pthp) = ns_pthp {
                erts_port_task_tmp_handle_detach(ns_pthp);
            }
        } else if let Some(ns_pthp) = ns_pthp {
            if drv.abort_task(ns_pthp) {
                return PortOp::Busy;
            }
            erts_port_task_tmp_handle_detach(ns_pthp);
        } else {
            return PortOp::BusyScheduled(reference);
        }
    }
    PortOp::Scheduled(reference)
}

/// Port of erts/emulator/beam/io.c:1715 (erts_port_output). `want_ref` is a synchronous
/// `port_command` (`refp`); bang sends are asynchronous.
#[allow(clippy::too_many_arguments)]
#[inline(always)] // see `Port::outputv`
pub(crate) fn output(
    p: &mut crate::CP<'_>,
    caller: Pid,
    handle: Port,
    drv: Port,
    from: Pid,
    data: Term,
    flags: OutputFlags,
    want_ref: bool,
) -> PortOp {
    let asynchronous = !want_ref;
    let busy_flgs = if flags.force { 0 } else { PTS_FLGS_BUSY };
    let mut invalid_flags = busy_flgs;
    if !want_ref {
        invalid_flags |= PTS_FLG_PARALLELISM;
    }
    let sched_flags = drv.sched_flags();
    if sched_flags & (busy_flgs | PTS_FLG_EXIT) != 0 {
        std::hint::cold_path();
        return if sched_flags & PTS_FLG_EXIT != 0 {
            PortOp::Dropped
        } else {
            PortOp::Busy
        };
    }
    let async_nosuspend = asynchronous && flags.nosuspend && !flags.force;
    let try_call = sched_flags & (invalid_flags | PTS_FLGS_FORCE_SCHEDULE_OP) == 0;
    let task_flags = if flags.force {
        0
    } else if async_nosuspend {
        PT_FLG_WAIT_BUSY | PT_FLG_ASYNC_NOSUSPEND
    } else if flags.nosuspend {
        PT_FLG_NOSUSPEND
    } else {
        PT_FLG_WAIT_BUSY
    };
    let sig_flags = if flags.bang { SIG_BANG } else { 0 };
    // `esdp->nosuspend_port_task_handle`: a temporary handle for an asynchronous nosuspend
    // command, aborted or detached below before thread progress.
    let port_task_handle = ErtsPortTaskHandle::new();
    let ns_pthp = async_nosuspend.then_some(&port_task_handle);

    // Port of erts/emulator/beam/io.c:1776 (erts_port_output): a driver with outputv receives
    // the ErlIOVec, any other driver the flattened buffer.
    let driver = drv.driver();
    if driver.has_outputv() {
        if try_call {
            let mut small = SmallWriteVec::new();
            let tcp = std::ptr::eq(driver.entry(), &crate::inet_drv::TCP_INET_DRIVER_ENTRY);
            let Some(mut buf) = OutputvBuf::build(data, &mut small, tcp) else {
                std::hint::cold_path();
                return bad_port_signal(p, handle, drv, flags.bang, true, want_ref);
            };
            match drv.try_imm_call(
                Some(p),
                SFLGS_INVALID_LOOKUP,
                invalid_flags,
                asynchronous,
                false,
                "command",
            ) {
                Ok(imm) => {
                    if tcp && crate::trace::is_port_handle_traced_fl(&handle, crate::trace::RECEIVE)
                    {
                        buf.own_stack_copy();
                    }
                    call_driver_outputv(handle, drv, flags.bang, Some(caller), from, buf.ev_mut());
                    imm.finalize(Some(p));
                    drop(buf);
                    // io.c:1906-1907: `BUMP_REDS(c_p, ERTS_PORT_REDS_CMD_OUTPUTV)`.
                    crate::natives::bif::bump_reds(p, REDS_CMD_OUTPUTV);
                    return PortOp::Done;
                }
                Err(ImmFail::InvalidPort) => return PortOp::Dropped,
                Err(ImmFail::InvalidSchedFlags(sched_flags))
                    if async_nosuspend && sched_flags & (busy_flgs | PTS_FLG_EXIT) != 0 =>
                {
                    return if sched_flags & PTS_FLG_EXIT != 0 {
                        PortOp::Dropped
                    } else {
                        PortOp::Busy
                    };
                }
                Err(_) => {}
            }
            let reference = want_ref.then(|| prepare_port_reply(p));
            drv.schedule_outputv_buf(
                buf,
                |size, vector| {
                    ProcSigData::new(
                        caller_data(caller),
                        sig_flags,
                        reference,
                        ProcSigPayload::Outputv { from, size, vector },
                    )
                },
                port_sig_outputv,
                task_flags,
                ns_pthp,
            );
            return finish_scheduled_output(drv, flags.force, ns_pthp, reference);
        }
        let mut reference = None;
        if drv
            .schedule_outputv_term(
                data,
                |size, vector| {
                    reference = want_ref.then(|| prepare_port_reply(p));
                    ProcSigData::new(
                        caller_data(caller),
                        sig_flags,
                        reference,
                        ProcSigPayload::Outputv { from, size, vector },
                    )
                },
                port_sig_outputv,
                task_flags,
                ns_pthp,
            )
            .is_none()
        {
            return bad_port_signal(p, handle, drv, flags.bang, true, want_ref);
        }
        return finish_scheduled_output(drv, flags.force, ns_pthp, reference);
    }

    let scheduled = if try_call {
        let Some(mut buf) = OutputBuf::build_try_call(data) else {
            return bad_port_signal(p, handle, drv, flags.bang, true, want_ref);
        };
        match drv.try_imm_call(
            Some(p),
            SFLGS_INVALID_LOOKUP,
            invalid_flags,
            asynchronous,
            false,
            "command",
        ) {
            Ok(imm) => {
                call_driver_output(
                    handle,
                    drv,
                    flags.bang,
                    Some(caller),
                    from,
                    buf.as_slice_mut(),
                );
                imm.finalize(Some(p));
                drop(buf);
                // io.c:2070-2071: `BUMP_REDS(c_p, ERTS_PORT_REDS_CMD_OUTPUT)`.
                crate::natives::bif::bump_reds(p, REDS_CMD_OUTPUT);
                return PortOp::Done;
            }
            Err(ImmFail::InvalidPort) => return PortOp::Dropped,
            Err(ImmFail::InvalidSchedFlags(sched_flags))
                if async_nosuspend && sched_flags & (busy_flgs | PTS_FLG_EXIT) != 0 =>
            {
                return if sched_flags & PTS_FLG_EXIT != 0 {
                    PortOp::Dropped
                } else {
                    PortOp::Busy
                };
            }
            Err(_) => buf.into_scheduled(),
        }
    } else {
        let Some(scheduled) = ScheduledOutput::build(data) else {
            return bad_port_signal(p, handle, drv, flags.bang, true, want_ref);
        };
        scheduled
    };

    let reference = want_ref.then(|| prepare_port_reply(p));
    let size = scheduled.size();
    let payload = ProcSigPayload::Output {
        from,
        size,
        buf: scheduled,
    };
    drv.schedule_signal(
        ProcSigData::new(caller_data(caller), sig_flags, reference, payload),
        port_sig_output,
        task_flags,
        ns_pthp,
    );
    finish_scheduled_output(drv, flags.force, ns_pthp, reference)
}
