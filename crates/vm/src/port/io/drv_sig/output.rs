//! Output signals: `erts_port_output` with its immediate and scheduled driver calls.
// Port of erts/emulator/beam/io.c (erts_port_output, port_sig_output, port_sig_outputv), OTP-29.1.1.

use super::*;
use std::sync::atomic::AtomicUsize;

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

/// Beyond erts (docs/runtime/inet-send.md): the reductions of `prim_inet:send/3` from its first
/// call to its return when the port is free and answers at once: the port operations of
/// `monitor/2`, `port_command/3` and `demonitor/2`, and eight for the calls and returns between.
const REDS_INET_SEND: i32 = REDS_MONITOR + REDS_CMD_OUTPUTV + REDS_DEMONITOR + 8;

/// Beyond erts (docs/runtime/inet-send.md): `erlang:port_command/3` and the address of its preloaded
/// code, which [`inet_send`] does the work of. The other functions a send calls are BIFs, which no
/// loaded `erlang` replaces.
static PORT_COMMAND: crate::export::ExportPtr = crate::export::ExportPtr::new();
static PRELOADED_PORT_COMMAND: AtomicUsize = AtomicUsize::new(0);

/// Remembers the preloaded `erlang:port_command/3`, before any process runs.
pub(crate) fn keep_preloaded_port_command() {
    let name = |text| {
        arinsal_term::global_atoms()
            .intern(text)
            .expect("an atom of erlang")
    };
    // Looked up and not made before the modules load: that would change the order of the exports.
    let export = crate::export::active_export_entry((name("erlang"), name("port_command"), 3))
        .expect("erlang is preloaded");
    PORT_COMMAND.set(export);
    PRELOADED_PORT_COMMAND.store(port_command_code(), Ordering::Relaxed);
}

/// The code a call of `erlang:port_command/3` enters now.
#[inline(always)]
fn port_command_code() -> usize {
    PORT_COMMAND
        .get()
        .dispatch
        .address(crate::code_ix::erts_active_code_ix())
}

/// The size of the header `send/3` puts in front of the data: a 16-bit length and the caller's
/// reference in the external format.
const INET_SEND_HEADER: usize = 2 + crate::natives::external::LOCAL_REF_ETF_LEN;

/// Beyond erts (docs/runtime/inet-send.md): `prim_inet:send(Port, Data, [])` as one operation: the
/// port signal of `port_command/3`, whose driver callback answers the caller directly. The
/// monitor, the reference in front of the data and the reply message, which only serve to wait
/// for that answer, are left out.
///
/// `None` when somebody could see that, when the port cannot take the command now, or when its
/// answer would come later: nothing has happened, and the Erlang code does the send.
///
/// `NON_VALUE` is a trap that returns the answer once the caller has handled its signals.
#[inline(always)]
pub(crate) fn inet_send(p: &mut crate::CP<'_>, port: Term, data: Term) -> Option<Term> {
    let signals = crate::psflg::SIG_Q | crate::psflg::NMSG_SIG_IN_Q;
    // A trace, a counter, a sequential trace or `last_calls` reports the calls or the messages; a
    // signal that waits is handled in the calls. A limit on the message queue reports the reply
    // that reaches it, or the messages the receive fetches with the reply. An `erlang` loaded later
    // has its own `port_command/3`.
    if p.process().erts_trace_flags() != 0
        || crate::trace_bp::any_breakpoint()
        || port_command_code() != PRELOADED_PORT_COMMAND.load(Ordering::Relaxed)
        || crate::seq_trace::has_token(p.process())
        || crate::trace::saves_calls(p.process().psd())
        || p.process().proc_state().read_nob().intersects(signals)
        || (p.heap().abi.sig_qs.flags & crate::receive::FS_MON_MSGQ_LEN_HIGH != 0
            && (p
                .process()
                .proc_state()
                .read_nob()
                .intersects(crate::psflg::MSG_SIG_IN_Q)
                || !crate::natives::erts_debug::long_msgq_ignores_next(&p.heap().abi.sig_qs)))
    {
        std::hint::cold_path();
        return None;
    }
    let _delay = crate::erts_thr_progress_unmanaged_delay();
    let handle = port
        .is_port()
        .then(|| crate::port::port_tab_lookup_in_interval(port))
        .flatten()?;
    if !std::ptr::eq(
        handle.driver().entry(),
        &crate::inet_drv::TCP_INET_DRIVER_ENTRY,
    ) {
        return None;
    }
    let mut small = SmallWriteVec::new();
    let mut buf = OutputvBuf::build(data, &mut small, true)?;
    let imm = handle.try_unseen_call(p, crate::inet_drv::tcp_inet_answers_at_once, "command")?;
    let caller = p.process().self_pid().expect("a port caller has a pid");
    let answer = handle.inet_send(buf.ev_mut(), caller, INET_SEND_HEADER);
    imm.finalize(Some(p));
    drop(buf);
    crate::natives::bif::bump_reds(p, REDS_INET_SEND);
    // The reference of the monitor: later ones have the same numbers as with it.
    crate::unique::erts_make_ref_in_array(&mut [0; 3]);
    let result = if answer == Term::atom(atoms::OK) {
        answer
    } else {
        std::hint::cold_path();
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        arinsal_term::TermBuilder::new(&mut heap).tuple2(Term::atom(atoms::ERROR), answer)
    };
    // As after `port_command/3`: an exit signal the port sent before its answer comes first.
    if p.process().proc_state().read_acqb().intersects(signals) {
        std::hint::cold_path();
        return Some(crate::natives::bif::handle_signals_from_return(
            p, port, result,
        ));
    }
    Some(result)
}
