//! Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use arinsal_sched::{SigCont, SigContRef, psflg};

/// Handle incoming signals for a dirty process with the signal handler's reductions.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8947-8953
// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1.
pub(crate) fn handle_dirty_signals(target: &mut CP<'_>, mut state: u32, reds: &mut i32) -> bool {
    let c_p = target.as_ptr();
    let max_reds = *reds;
    // SAFETY: target holds MAIN. The temporary GC borrows end before dispatch and are
    // recovered from the original address only after dispatch returns with MAIN.
    unsafe {
        let gc = (*c_p).set_gc_enabled(false);
        let done = crate::proc_create::raw::handle_incoming(c_p, &mut state, reds, max_reds, false);
        (*c_p).set_gc_enabled(gc);
        done || state & psflg::EXITING != 0
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (accesses to p->sig_qs.cont), OTP-29.1.1.
#[inline(always)]
unsafe fn sig_cont<'a>(c_p: *mut Process) -> SigCont<'a, Event<Message>> {
    // SAFETY: the caller holds MAIN and uses the projection only until the next process access.
    unsafe {
        SigCont::from_raw(
            &raw mut (*c_p).heap.abi.sig_qs,
            &mut (*c_p).inbox.cont_token,
        )
    }
}

/// Dispatch the non-message middle queue of an exiting process under MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:7259-7473 (erts_proc_sig_handle_exit), OTP-29.1.1.
pub(crate) unsafe fn erts_proc_sig_handle_exit(
    c_p: *mut Process,
    ctx: &mut RunCtx<'_, Process>,
    reds: &mut i32,
    exit: &mut crate::proc_create::ExitCont,
) -> bool {
    use crate::monitor_link::node_type;
    use arinsal_term::atoms::NOPROC;

    // SAFETY: the exit continuation holds MAIN. Each field projection ends before a callback
    // that can release MAIN, and the signal has already been unlinked at that point.
    unsafe {
        Process::destroy_prio_q_info_terminating(
            &mut (*c_p).inbox,
            &mut (*c_p).psd,
            &mut (*c_p).heap.abi.sig_qs.recv_mrk_blk,
        );
        let runtime = (*c_p).runtime;
        let noproc = Term::atom(NOPROC);
        let limit = *reds * SIG_REDS_CNT_FACTOR;
        let mut cnt = 0;
        let mut yield_ = false;
        while cnt <= limit && !yield_ {
            let Some((_, signal)) = sig_cont(c_p).next_nm_sig() else {
                break;
            };
            let tag = MessageNode::tag_of(signal);
            let signal = sig_cont(c_p).remove_nm_sig(signal, None);
            cnt += 1;

            match sigtag::op(tag) {
                sigtag::OP_ADJ_MSGQ => {
                    match sigtag::ty(tag) {
                        sigtag::TYPE_CLA => crate::natives::sys::handle_cla_exiting(
                            &mut (*c_p).inbox.entries,
                            runtime,
                            ctx.pid(),
                            signal,
                        ),
                        sigtag::TYPE_OFF_HEAP => {
                            crate::natives::sys::handle_move_msgq_off_heap_exiting(
                                &mut (*c_p).inbox.entries,
                                signal,
                            )
                        }
                        _ => unreachable!("invalid adjust-message-queue signal type"),
                    }
                    continue;
                }
                sigtag::OP_RECV_MARK => {
                    Process::recv_marker_exit(&mut (*c_p).heap.abi.sig_qs.recv_mrk_blk, signal);
                    continue;
                }
                sigtag::OP_SYNC_SUSPEND
                    if matches!(signal.payload, Payload::Signal(Signal::SyncSuspend)) =>
                {
                    sync_suspend_reply(c_p, signal, (*c_p).heap.abi.state.load(Ordering::Relaxed));
                    continue;
                }
                sigtag::OP_LINK if sigtag::is_host(tag) => {
                    let link =
                        crate::monitor_link::Link::from_signal_header(signal.into_raw().cast());
                    (*c_p).erts_proc_exit_handle_link(ctx, link, noproc);
                    continue;
                }
                // The in-flight unlink node becomes the acknowledgement, or is freed as-is.
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => {
                    let (op, from, _, ack) =
                        crate::monitor_link::UnlinkOp::take_signal(signal, tag)
                            .expect("host unlink node has an unlink operation");
                    if !ack {
                        Process::reply_unlink(
                            runtime,
                            &(*c_p).psd,
                            &mut (*c_p).heap.abi.fcalls,
                            ctx.pid(),
                            from,
                            op,
                        );
                    }
                    continue;
                }
                sigtag::OP_DEMONITOR if sigtag::is_host(tag) => {
                    drop(crate::proc_create::ProcessMonitorData::take_signal_half(
                        signal,
                    ));
                    continue;
                }
                _ => {}
            }

            match signal.into_value().payload {
                Payload::Signal(Signal::Monitor { half }) => {
                    // The exit callback runs with noproc as its reason (erl_proc_sig_queue.c:7351).
                    cnt += 4;
                    let monitor = half.view();
                    match monitor.kind() {
                        node_type::MONITOR_RESOURCE => {
                            Process::erts_proc_exit_resource_monitor(ctx, half)
                        }
                        node_type::MONITOR_SUSPEND => crate::suspend::send_suspend_down(ctx, half),
                        node_type::MONITOR_PORT => crate::port::fire_port_monitor(
                            runtime,
                            ctx,
                            monitor.other(),
                            monitor.reference_term(),
                        ),
                        _ if monitor.info().external_origin().is_some() => {
                            crate::dist::proc_exit_handle_target(runtime, ctx.pid(), half, noproc);
                        }
                        _ => {
                            let origin = Pid::from_internal(monitor.other());
                            let _ = ctx.signal(
                                origin,
                                Signal::MonitorDownHalf {
                                    half,
                                    reason: noproc,
                                },
                            );
                        }
                    }
                }
                Payload::Signal(Signal::DistLink(shared)) => {
                    if let Some(link) = crate::dist::DistLinkHalf::take(&shared) {
                        crate::dist::proc_exit_handle_link(runtime, ctx.pid(), link, noproc);
                    }
                }
                Payload::Signal(Signal::DistUnlink(op)) => {
                    crate::dist::reply_dist_unlink_ack(runtime, &op)
                }
                Payload::Signal(Signal::PortLink(port)) => {
                    crate::port::owner_exit(runtime, ctx.pid(), noproc, &[port])
                }
                Payload::Signal(Signal::ProcessInfo(request)) => {
                    crate::signals::reply_request_failure(ctx.esdp(), ctx.pid(), &request);
                }
                Payload::Signal(Signal::GroupLeader(request)) => {
                    crate::signals::handle_group_leader(&mut *c_p, ctx, request);
                }
                Payload::Signal(Signal::Rpc(request)) => {
                    cnt += (*c_p).handle_rpc(ctx, *request, cnt, limit, &mut yield_);
                }
                Payload::Signal(Signal::IsAlive { requester, id }) => {
                    crate::signals::alive_response(ctx, requester, id, false);
                }
                Payload::Signal(Signal::DistSpawnReply(shared, _)) => {
                    cnt += crate::dist::handle_dist_spawn_reply_exiting(
                        runtime,
                        ctx.pid(),
                        exit.reason,
                        &shared,
                        &mut exit.pend_spawn_monitors,
                    );
                }
                Payload::Signal(Signal::Flush) => {
                    let flags = (*c_p).inbox.flags_mut();
                    debug_assert!(*flags & crate::receive::FS_FLUSHING_SIGS != 0);
                    *flags |= crate::receive::FS_FLUSHED_SIGS;
                }
                _ => {}
            }
        }
        *reds = 1 + cnt / SIG_REDS_CNT_FACTOR;
        let done = sig_cont(c_p).finish_non_messages();
        if done {
            ctx.set_sig_q(false);
        }
        done
    }
}

/// Move the outer signal queue into the private queues under MAIN and MSGQ.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1998 (erts_proc_sig_fetch),
// OTP-29.1.1.
#[inline(always)]
pub(crate) unsafe fn erts_proc_sig_fetch(
    c_p: *mut Process,
    input: &arinsal_sched::Incoming<Event<Message>>,
    trace_flags: &std::sync::atomic::AtomicU32,
    queue: &mut arinsal_sched::ProcLockGuard<'_, arinsal_sched::SignalQueue<Event<Message>>>,
) {
    let buffers = input.has_buffers();
    if buffers || !queue.is_empty() {
        // SAFETY: the caller holds this process's MAIN and MSGQ throughout the fetch.
        unsafe { erts_proc_sig_fetch__(c_p, input, trace_flags, queue, buffers) };
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:1332-1518 (erts_proc_sig_fetch__),
// OTP-29.1.1.
#[inline(never)]
unsafe fn erts_proc_sig_fetch__(
    c_p: *mut Process,
    input: &arinsal_sched::Incoming<Event<Message>>,
    trace_flags: &std::sync::atomic::AtomicU32,
    queue: &mut arinsal_sched::ProcLockGuard<'_, arinsal_sched::SignalQueue<Event<Message>>>,
    buffers: bool,
) {
    // SAFETY: the caller holds both MAIN and MSGQ for this process. The monitor sees the
    // new private length before the in-queue state bits are published.
    unsafe {
        if buffers && let Some(args) = input.flush_buffers_locked(queue) {
            (*c_p)
                .runtime
                .scheduler()
                .expect("a running process has a scheduler")
                .schedule_later_op_args(args);
        }
        let (spliced, set) = if queue.is_empty() {
            if input.state().load(Ordering::Relaxed) & psflg::SIG_IN_Q == 0 {
                return;
            }
            (false, 0)
        } else {
            let inbox = &mut (*c_p).inbox;
            let mut cont =
                SigCont::from_raw(&raw mut (*c_p).heap.abi.sig_qs, &mut inbox.cont_token);
            inbox.entries.splice_fetched(queue, &mut cont, trace_flags)
        };
        if spliced {
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                &mut (*c_p).psd,
                &mut (*c_p).inbox,
                (*c_p).runtime,
                (*c_p).heap.abi.self_pid,
            );
        }
        let notify = input.publish_fetch(queue, buffers, set);
        arinsal_sched::erts_schedule_sched_sig_notify::<Process>(
            || Pid::from_internal(crate::native_hooks::from_raw((*c_p).heap.abi.self_pid)),
            notify,
        );
    }
}

/// Complete deferred suspend monitors before dirty schedule-out relinquishes MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5649-5687 (erts_proc_sig_handle_pending_suspend),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_handle_pending_suspend(current: &mut CP<'_>) {
    use crate::monitor_link::raw::pop_pending_suspend;
    use crate::proc_create::raw::{free_pending_suspend, pending_suspend};

    let c_p = current.as_ptr();
    // SAFETY: dirty schedule-out holds MAIN. Detach each list node before activating its
    // monitor or sending its reply so no borrow of the PSD survives either operation.
    unsafe {
        let Some(pending) = pending_suspend(&mut (*c_p).psd).map(std::ptr::from_mut) else {
            return;
        };
        let state = (*c_p).heap.abi.state.load(Ordering::Relaxed);
        while let Some(monitor) = pop_pending_suspend(&mut (*pending).mon) {
            if state & psflg::EXITING == 0 && monitor.in_table() {
                crate::suspend::activate(&mut *c_p, monitor.view().suspend_state());
            }
        }
        let state = (*c_p).heap.abi.state.load(Ordering::Relaxed);
        while let Some(node) = arinsal_sched::OwnedSignal::pop_pending(&mut (*pending).sync) {
            sync_suspend_reply(c_p, node, state);
        }
        free_pending_suspend(&mut (*c_p).psd);
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:5480 (sync_suspend_reply), OTP-29.1.1.
unsafe fn sync_suspend_reply(c_p: *mut Process, node: MessageNode, state: u32) {
    // SAFETY: the live target holds MAIN for the pending request; runtime has node lifetime.
    let (runtime, sender) = unsafe { ((*c_p).runtime, (*c_p).heap.abi.self_pid) };
    let (requester, reply) =
        crate::suspend::sync_reply_node(node, crate::native_hooks::from_raw(sender), state);
    let scheduler = runtime
        .scheduler()
        .expect("a running process has a scheduler");
    match scheduler.send_node(requester, reply) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
        Err(error) => panic!("a suspend reply has no send error except NoProcess: {error}"),
    }
}

/// Dispatch the nonempty middle queue of a live process under MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:6229-7178 (erts_proc_sig_handle_incoming),
// OTP-29.1.1. Kept in the prologue's frame.
#[inline(always)]
pub(crate) unsafe fn handle_cont_signals(
    c_p: *mut Process,
    statep: &mut u32,
    reds: &mut i32,
    limit_in: i32,
    max_reds: i32,
) -> bool {
    // SAFETY: the caller holds MAIN and owns all projected fields. Each queue projection
    // ends before running any signal handler, which can read or change those fields itself.
    unsafe {
        let probe = crate::proc_create::raw::signal_probe(c_p);
        let mut limit = limit_in * SIG_REDS_CNT_FACTOR;
        let mut abs_lim = SIG_REDS_CNT_FACTOR * max_reds;
        if limit > abs_lim {
            limit = abs_lim;
        }
        let cont = sig_cont(c_p).first_field();
        let mut tracing =
            crate::trace::is_traced_word(probe.erts_trace_flags(), crate::trace::RECEIVE)
                .then_some(cont);
        let mut cnt = 0_i32;
        let mut yield_ = false;
        let mut save_in_msgq = true;
        let mut delayed = arinsal_sched::SavedNMSignals::default();
        loop {
            if let Some(cursor) = &mut tracing
                && arinsal_sched::erts_get_scheduler_data(|esdp| {
                    esdp.with_c_p(&probe, c_p, |c_p, ctx| {
                        (*c_p).handle_msg_tracing(ctx, cursor)
                    })
                })
                .expect("receive tracing runs on a scheduler")
            {
                yield_ = true;
                break;
            }
            let Some((mut next, signal, tag)) = sig_cont(c_p).account_next_nm_sig() else {
                break;
            };
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                &mut (*c_p).psd,
                &mut (*c_p).inbox,
                (*c_p).runtime,
                (*c_p).heap.abi.self_pid,
            );
            let op = sigtag::op(tag);
            let cost = match op {
                sigtag::OP_ADJ_MSGQ => {
                    let min_adj_limit = SIG_REDS_CNT_FACTOR * crate::process::CONTEXT_REDS / 6;
                    let entries = &(*c_p).inbox.entries;
                    let adj_limit = if entries
                        .next_of(next)
                        .and_then(|field| entries.tag_at(field))
                        .is_some()
                    {
                        min_adj_limit
                    } else {
                        (limit - cnt).max(min_adj_limit)
                    };
                    let adj_cnt = match sigtag::ty(tag) {
                        sigtag::TYPE_CLA => crate::natives::sys::handle_cla(
                            &mut *c_p,
                            next,
                            signal,
                            adj_limit,
                            &mut delayed,
                        ),
                        sigtag::TYPE_OFF_HEAP => crate::natives::sys::handle_move_msgq_off_heap(
                            &mut (*c_p).inbox.entries,
                            sig_cont(c_p),
                            &(*c_p).heap.abi.state,
                            next,
                            signal,
                            adj_limit,
                            &mut delayed,
                        ),
                        _ => unreachable!("invalid adjust-message-queue signal type"),
                    };
                    limit += adj_cnt;
                    abs_lim = abs_lim.max(limit);
                    adj_cnt
                }
                sigtag::OP_RECV_MARK => {
                    save_in_msgq &= !Process::handle_recv_marker(
                        &mut (*c_p).heap.abi.sig_qs.recv_mrk_blk,
                        &mut (*c_p).inbox,
                        next,
                        signal,
                    );
                    0
                }
                sigtag::OP_PROCESS_INFO => {
                    // SAFETY: this live node is the ErtsProcessInfoSig selected by its tag.
                    let flags = arinsal_sched::ProcessInfoRequest::queued_flags(signal);
                    if flags & crate::natives::proc::ERTS_PI_FLAG_NEED_MSGQ != 0 {
                        sig_cont(c_p).splice_to_inner(None);
                        if tracing == Some(next) {
                            tracing = Some(cont);
                        }
                        next = cont;
                    }
                    if MessageNode::specific_of(signal).is_null() {
                        probe.set_sig_q(false);
                    }
                    let event = sig_cont(c_p).remove_nm_sig(signal, None).into_value();
                    // The dispatch at erl_proc_sig_queue.c:6796 charges the base iteration.
                    arinsal_sched::erts_get_scheduler_data(|esdp| {
                        esdp.with_c_p(&probe, c_p, |c_p, ctx| {
                            (*c_p).handle_signal(
                                ctx,
                                event.payload,
                                &mut false,
                                next,
                                tracing.is_some(),
                            );
                        })
                    })
                    .expect("process info signal handling runs on a scheduler");
                    0
                }
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let (unlink_op, from, id, ack) =
                        crate::monitor_link::UnlinkOp::take_signal(node, tag)
                            .expect("host unlink node has an unlink operation");
                    if ack {
                        // erl_proc_sig_queue.c:6733 (ERTS_SIG_Q_OP_UNLINK_ACK): release the
                        // matching link before destroying the unlink operation.
                        let cost = Process::handle_unlink_ack_signal(&mut (*c_p).links, from, id);
                        drop(unlink_op);
                        cost
                    } else {
                        // erl_proc_sig_queue.c:6697-6724 (ERTS_SIG_Q_OP_UNLINK).
                        let removed = (*c_p).links.delete_if(from, |mut link| {
                            if link.view().unlinking() != 0 {
                                return false;
                            }
                            if link.view().is_priority() {
                                link.set_priority(false);
                                Process::prio_item_deleted(
                                    &mut (*c_p).inbox,
                                    &mut (*c_p).psd,
                                    &mut (*c_p).heap.abi.sig_qs.recv_mrk_blk,
                                    crate::receive::PrioItemType::Link,
                                );
                            }
                            if crate::trace::is_traced_word(
                                probe.erts_trace_flags(),
                                crate::trace::PROCS,
                            ) {
                                crate::trace::trace_proc(probe, "getting_unlinked", &[from]);
                            }
                            true
                        });
                        let cost = if removed.is_some() { 4 } else { 0 };
                        drop(removed);
                        Process::reply_unlink(
                            (*c_p).runtime,
                            &(*c_p).psd,
                            &mut (*c_p).heap.abi.fcalls,
                            probe.process::<Process>().pid(),
                            from,
                            unlink_op,
                        );
                        cost
                    }
                }
                sigtag::OP_LINK if sigtag::is_host(tag) => {
                    // ERTS_SIG_Q_OP_LINK: insert the same allocation that arrived as the signal.
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let link =
                        crate::monitor_link::Link::from_signal_header(node.into_raw().cast());
                    let from = Pid::from_internal(link.view().other());
                    if let Err(duplicate) = (*c_p).links.lookup_insert(link) {
                        drop(duplicate);
                    } else if crate::trace::is_traced_word(
                        probe.erts_trace_flags(),
                        crate::trace::PROCS,
                    ) && let Some(from) = from.to_term()
                    {
                        crate::trace::trace_proc(probe, "getting_linked", &[from]);
                    }
                    0
                }
                // erl_proc_sig_queue.c:6544-6631: the selected ErtsMonitor is the signal.
                sigtag::OP_MONITOR if sigtag::is_host(tag) => {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let target = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    if sigtag::ty(tag) == sigtag::TYPE_MON_SUSPEND {
                        let monitor = target.suspend_monitor();
                        (*c_p).lt_monitors.insert(target);
                        (*c_p).handle_suspend(monitor, &mut yield_);
                        if yield_ {
                            cnt += 3;
                            break;
                        }
                    } else {
                        Process::insert_target_process_monitor_half(
                            &mut (*c_p).monitors,
                            &mut (*c_p).lt_monitors,
                            target,
                        );
                    }
                    2
                }
                sigtag::OP_DEMONITOR if sigtag::is_host(tag) => {
                    let kind = sigtag::ty(tag);
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let origin = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    if kind == sigtag::TYPE_MON_SUSPEND {
                        if let Some(target) = (*c_p).lt_monitors.remove_target_of(&origin) {
                            crate::suspend::release(&mut *c_p, target.view().suspend_state());
                            crate::proc_create::ProcessMonitor::release_both(origin, target);
                            2
                        } else {
                            1
                        }
                    } else {
                        Process::remove_demonitored_target_half(
                            &mut (*c_p).monitors,
                            &mut (*c_p).lt_monitors,
                            origin,
                            kind,
                        )
                    }
                }
                sigtag::OP_MONITOR_DOWN
                    if sigtag::is_host(tag) && sigtag::ty(tag) == sigtag::TYPE_MON_SUSPEND =>
                {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let target = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    crate::suspend::suspendee_down(&mut (*c_p).monitors, target);
                    2
                }
                sigtag::OP_SYNC_SUSPEND
                    if matches!(
                        MessageNode::value_of(signal).map(|event| &event.payload),
                        Some(Payload::Signal(Signal::SyncSuspend))
                    ) =>
                {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    if let Some(pending) = crate::proc_create::raw::pending_suspend(&mut (*c_p).psd)
                    {
                        node.push_pending(&mut pending.sync);
                    } else {
                        sync_suspend_reply(
                            c_p,
                            node,
                            (*c_p).heap.abi.state.load(Ordering::Relaxed),
                        );
                    }
                    2
                }
                sigtag::OP_DEMONITOR if sigtag::ty(tag) == sigtag::TYPE_DIST_PROC_DEMONITOR => {
                    let node = sig_cont(c_p).remove_nm_sig(signal, None);
                    let Payload::Signal(Signal::DistDemonitor(reference)) = &node.payload else {
                        unreachable!("distributed demonitor signal");
                    };
                    1 + 2 * i32::from(crate::dist::handle_dist_demonitor(
                        &mut (*c_p).monitors,
                        *reference,
                    ))
                }
                sigtag::OP_FLUSH => {
                    // erl_proc_sig_queue.c:6853-6865: set FS_FLUSHED_SIGS and go to stop.
                    drop(sig_cont(c_p).remove_nm_sig(signal, None));
                    let inbox = &mut (*c_p).inbox;
                    debug_assert!(inbox.flags() & crate::receive::FS_FLUSHING_SIGS != 0);
                    *inbox.flags_mut() |= crate::receive::FS_FLUSHED_SIGS;
                    break;
                }
                sigtag::OP_ALTACT_MSG => (*c_p).handle_altact_msg(signal, next, tracing.is_some()),
                sigtag::OP_MONITOR_DOWN if sigtag::ty(tag) == sigtag::TYPE_GEN_EXIT => {
                    (*c_p).convert_prepared_down_message(next, signal, tracing.is_some())
                }
                sigtag::OP_EXIT_LINKED if sigtag::ty(tag) == sigtag::TYPE_GEN_EXIT => {
                    let (cost, exited) = arinsal_sched::erts_get_scheduler_data(|esdp| {
                        esdp.with_c_p(&probe, c_p, |c_p, ctx| {
                            (*c_p).handle_link_exit_signal(ctx, next, signal, tracing.is_some())
                        })
                    })
                    .expect("linked exit signal handling runs on a scheduler");
                    if exited {
                        cnt += cost + 1;
                        break;
                    }
                    cost
                }
                sigtag::OP_PERSISTENT_MON_MSG => {
                    // Port of erts/emulator/beam/erl_proc_sig_queue.c:5170,6516
                    // (handle_persistent_mon_msg, ERTS_SIG_Q_OP_PERSISTENT_MON_MSG).
                    let (term, count) = (*c_p).inbox.entries.with_signal_at(next, |event, _| {
                        let Payload::Signal(Signal::PersistentMonitorMessage { key, message }) =
                            event.payload
                        else {
                            unreachable!("persistent monitor message");
                        };
                        let count = (*c_p)
                            .monitors
                            .get(key)
                            .map_or(0, |mon| mon.nodes_monitor_count());
                        if count != 0 {
                            event.payload = Payload::Message(Message::combined_message(message));
                        }
                        (message, count)
                    });
                    if count == 0 {
                        drop(sig_cont(c_p).remove_nm_sig(signal, None));
                        2
                    } else {
                        let traced = tracing.is_some();
                        let event = MessageNode::value_mut_of(signal).expect("prepared message");
                        let message_words = prepared_mut(event).take_prepared_words();
                        sig_cont(c_p).convert_prepared_sig_to_msg(signal, message_words, traced);
                        let field = (*c_p)
                            .inbox
                            .entries
                            .next_of(next)
                            .expect("converted message");
                        let words = arinsal_term::size_object(term);
                        let state = (*c_p).heap.abi.state.load(Ordering::Relaxed);
                        let from = Term::atom(arinsal_term::atoms::SYSTEM);
                        for _ in 1..count {
                            let copy = |heap: &mut arinsal_term::message::FragmentMut<'_>| {
                                arinsal_term::copy_struct(term, heap, words)
                                    .expect("monitor message size")
                            };
                            let node = if super::super::erts_try_alloc_message_on_heap(
                                &*c_p, state, words,
                            ) {
                                let mut heap = arinsal_term::ProcessHeapHandle(&mut (*c_p).heap);
                                let message = arinsal_term::copy_struct(term, &mut heap, words)
                                    .expect("monitor message size");
                                arinsal_sched::plain_message_node(from, Message::immediate(message))
                            } else {
                                Message::alloc_message_fragment(
                                    from,
                                    words,
                                    state & psflg::OFF_HEAP_MSGQ != 0,
                                    copy,
                                )
                            };
                            sig_cont(c_p).insert_converted_message(field, node, traced);
                        }
                        if !traced {
                            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                                &mut (*c_p).psd,
                                &mut (*c_p).inbox,
                                (*c_p).runtime,
                                (*c_p).heap.abi.self_pid,
                            );
                        }
                        Process::erts_proc_notify_new_message(&(*c_p).heap.abi.state);
                        1
                    }
                }
                sigtag::OP_NIF_SELECT => {
                    // erl_proc_sig_queue.c:6949-6968 (OP_NIF_SELECT).
                    (*c_p)
                        .inbox
                        .entries
                        .with_signal_at(next, |event, fragment| {
                            let (term, fd) = fragment
                                .expect("prepared NIF select fragment")
                                .nif_select_data();
                            crate::check_io::erts_io_handle_nif_select(fd);
                            event.payload = Payload::Message(Message::combined_message(term));
                        });
                    let event = MessageNode::value_mut_of(signal).expect("prepared message");
                    let message_words = prepared_mut(event).take_prepared_words();
                    sig_cont(c_p).convert_prepared_sig_to_msg(
                        signal,
                        message_words,
                        tracing.is_some(),
                    );
                    if tracing.is_none() {
                        crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                            &mut (*c_p).psd,
                            &mut (*c_p).inbox,
                            (*c_p).runtime,
                            (*c_p).heap.abi.self_pid,
                        );
                    }
                    Process::erts_proc_notify_new_message(&(*c_p).heap.abi.state);
                    4
                }
                _ => {
                    let event = sig_cont(c_p).remove_nm_sig(signal, None).into_value();
                    let mut exited = false;
                    let cost = arinsal_sched::erts_get_scheduler_data(|esdp| {
                        esdp.with_c_p(&probe, c_p, |c_p, ctx| match event.payload {
                            Payload::Signal(Signal::Rpc(rpc)) => {
                                (*c_p).handle_rpc(ctx, *rpc, cnt, limit, &mut yield_)
                            }
                            payload => (*c_p).handle_signal(
                                ctx,
                                payload,
                                &mut exited,
                                next,
                                tracing.is_some(),
                            ),
                        })
                    })
                    .expect("signal handling runs on a scheduler");
                    if op == sigtag::OP_TRACE_CHANGE_STATE {
                        if crate::trace::is_traced_word(
                            probe.erts_trace_flags(),
                            crate::trace::RECEIVE,
                        ) {
                            tracing.get_or_insert(next);
                        } else {
                            tracing = None;
                        }
                    }
                    if exited {
                        // erl_proc_sig_queue.c:6349: go to stop on a terminating signal.
                        cnt += cost + 1;
                        break;
                    }
                    cost
                }
            };
            cnt += cost + 1;
            if cnt > limit
                && !Process::stretch_limit(
                    &(*c_p).inbox,
                    abs_lim,
                    &mut limit,
                    cont,
                    tracing,
                    save_in_msgq,
                )
            {
                break;
            }
        }
        if let Some(cursor) = &mut tracing {
            if sig_cont(c_p).handled_marker_at(*cursor) {
                *cursor = (*c_p)
                    .inbox
                    .entries
                    .next_of(*cursor)
                    .expect("queued marker");
            }
        } else {
            sig_cont(c_p).account_message_run();
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                &mut (*c_p).psd,
                &mut (*c_p).inbox,
                (*c_p).runtime,
                (*c_p).heap.abi.self_pid,
            );
        }
        let no_non_messages = sig_cont(c_p).finish_non_messages();
        sig_cont(c_p).splice_to_inner(tracing);
        let done = SigContRef::<Event<Message>>::new(&(*c_p).heap.abi.sig_qs).is_empty();
        // Port of erl_proc_sig_queue.c:7013-7112: only clear SIG_Q at the end of the chain.
        let mut state = if !no_non_messages {
            (*c_p).heap.abi.state.load(Ordering::Relaxed)
        } else {
            (*c_p)
                .heap
                .abi
                .state
                .fetch_and(!psflg::SIG_Q, Ordering::Relaxed)
                & !psflg::SIG_Q
        };
        // Port of erl_proc_sig_queue.c:7114-7122: no outstanding signals from ourselves.
        if state & (psflg::SIG_Q | psflg::SIG_IN_Q) == 0 {
            probe.clear_maybe_self_sigs();
        }
        if sig_cont(c_p).restore_delayed_nm_signals(&mut delayed) {
            state = (*c_p)
                .heap
                .abi
                .state
                .fetch_or(psflg::SIG_Q, Ordering::Relaxed)
                | psflg::SIG_Q;
        }
        *statep = state;
        // Port of erl_proc_sig_queue.c:7146-7150: the save pointer does not stay at a marker.
        (*c_p)
            .inbox
            .pass_markers_at_save(&mut (*c_p).psd, &mut (*c_p).heap.abi.sig_qs.recv_mrk_blk);
        // Port of erl_proc_sig_queue.c:7151-7153: a hibernated process with messages is made active.
        if !(*c_p).inbox.is_empty()
            && (*c_p).heap.abi.flags & arinsal_term::pflags::F_HIBERNATED != 0
        {
            Process::erts_proc_notify_new_message(&(*c_p).heap.abi.state);
        }
        // Port of erl_proc_sig_queue.c:7160-7172: report consumed reductions.
        *reds = cnt / SIG_REDS_CNT_FACTOR + 1;
        if yield_ {
            let remaining = max_reds - *reds;
            if remaining > 0 {
                arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
                    esdp.add_virtual_reds(remaining as u32);
                })
                .expect("signal handling runs on a scheduler");
            }
            *reds = max_reds;
        }
        done
    }
}
