//! Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use arinsal_term::message::sigtag;

/// Port of erts/emulator/beam/erl_proc_sig_queue.c:52 (ERTS_SIG_REDS_CNT_FACTOR), OTP-29.1.1.
pub(super) const SIG_REDS_CNT_FACTOR: i32 = 4;

/// Port of erts/emulator/beam/erl_proc_sig_queue.h:284 (ERTS_SIG_HANDLE_REDS_MAX_PREFERED),
/// OTP-29.1.1.
pub(crate) const SIG_HANDLE_REDS_MAX_PREFERED: i32 = CONTEXT_REDS / 40;

/// `ERTS_PROC_SIG_FLUSH_FLG_FROM_ALL`.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1345, OTP-29.1.1.
pub(crate) const ERTS_PROC_SIG_FLUSH_FLG_FROM_ALL: i32 = 1 << 1;
/// `ERTS_PROC_SIG_FLUSH_FLG_FROM_ID`.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1350, OTP-29.1.1.
pub(crate) const ERTS_PROC_SIG_FLUSH_FLG_FROM_ID: i32 = 1 << 2;

/// Result of `pi_maybe_flush_signals`.
// Port of erts/emulator/beam/erl_bif_info.c:1198-1271, OTP-29.1.1.
pub(crate) enum FlushSignals {
    /// All relevant signals handled (or none needed flushing).
    Done,
    /// Out of reductions: yield and retry the BIF.
    Yield,
    /// An exit signal made the process exiting.
    Exiting,
}

/// Clear the token slot of a queued message or a signal that carries one.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (clear_seq_trace_token), OTP-29.1.1.
pub(crate) fn clear_seq_trace_token(event: &mut Event<Message>) {
    let message = match &mut event.payload {
        Payload::Message(message, _) => message,
        Payload::Signal(Signal::Exit { reason, .. } | Signal::MonitorDown { reason, .. }) => {
            reason.as_mut()
        }
        Payload::Signal(Signal::DistExit(exit)) => &mut exit.reason,
        Payload::Signal(Signal::DistSpawnReply(_, token)) => {
            *token = None;
            return;
        }
        Payload::Signal(_) => return,
    };
    message.take_seq_token();
    message.seq_nil = true;
}

impl Process {
    /// Clear tokens in `sig_qs.first` and `sig_qs.cont` under MAIN and MSGQ.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_clear_seq_trace_tokens),
    // OTP-29.1.1.
    pub(crate) fn erts_proc_sig_clear_seq_trace_tokens(&mut self) {
        self.inbox
            .entries
            .iter_mut()
            .for_each(clear_seq_trace_token);
        for (_, event) in self.sig_cont_mut().into_iter_mut() {
            clear_seq_trace_token(event);
        }
    }

    /// Insert a flush signal and set `FS_FLUSHING_SIGS`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3520-3560
    // (`erts_proc_sig_init_flush_signals`), OTP-29.1.1.
    pub(crate) fn erts_proc_sig_init_flush_signals(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        flags: i32,
        from: Term,
    ) {
        debug_assert!(
            *self.inbox.flags_mut()
                & (crate::receive::FS_FLUSHING_SIGS | crate::receive::FS_FLUSHED_SIGS)
                == 0
        );
        // `proc_queue_signal(NULL, id, ..)`: the flush is queued as sent by `id` (a pid or a
        // port), which selects the outer-queue buffer slot.
        let (from_id, force_flush, slot) = match flags {
            ERTS_PROC_SIG_FLUSH_FLG_FROM_ALL => (Term::from(ctx.pid()), true, None),
            ERTS_PROC_SIG_FLUSH_FLG_FROM_ID => (from, false, None),
            _ => {
                self.set_gc_enabled(false);
                self.fetch_signals(ctx);
                *self.inbox.flags_mut() |= crate::receive::FS_FLUSHING_SIGS;
                return;
            }
        };
        ctx.queue_self_flush(from_id, force_flush, slot)
            .expect("Failed to send flush signal to ourselves");
        self.set_gc_enabled(false);
        self.fetch_signals(ctx);
        *self.inbox.flags_mut() |= crate::receive::FS_FLUSHING_SIGS;
    }

    /// Flush signals the caller may have sent to itself before gathering `process_info`.
    // Port of erts/emulator/beam/erl_bif_info.c:1198-1271 (`pi_maybe_flush_signals`),
    // OTP-29.1.1.
    pub(crate) fn pi_maybe_flush_signals(c_p: &mut Process) -> Result<FlushSignals, VmError> {
        use crate::receive::{FS_FLUSHED_SIGS, FS_FLUSHING_SIGS};
        let flags = c_p.heap.abi.sig_qs.flags;
        if flags & FS_FLUSHED_SIGS != 0 {
            debug_assert!(flags & FS_FLUSHING_SIGS != 0);
            c_p.heap.abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
            c_p.set_gc_enabled(true);
            return Ok(FlushSignals::Done);
        }
        let state = c_p.heap.abi.state.load(Ordering::Relaxed);
        let probe = c_p
            .signal_probe()
            .copied()
            .expect("a running process has its signal probe");
        let start_flush = flags & FS_FLUSHING_SIGS == 0;
        if start_flush && !probe.maybe_self_sigs() {
            if state & arinsal_sched::psflg::MSG_SIG_IN_Q != 0 {
                c_p.probe_fetch_signals();
            }
            return Ok(FlushSignals::Done);
        }
        arinsal_sched::erts_proc_sched_data(c_p, |c_p, esdp| {
            esdp.with_c_p(&probe, c_p, |c_p, ctx| {
                c_p.pi_maybe_flush_signals_with_ctx(ctx, start_flush, state)
            })
        })
        .expect("a running process has scheduler data")
    }

    fn pi_maybe_flush_signals_with_ctx(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        start_flush: bool,
        mut state: u32,
    ) -> Result<FlushSignals, VmError> {
        use crate::receive::{FS_FLUSHED_SIGS, FS_FLUSHING_SIGS};
        if start_flush {
            self.erts_proc_sig_init_flush_signals(
                ctx,
                ERTS_PROC_SIG_FLUSH_FLG_FROM_ID,
                Term::from(ctx.pid()),
            );
            if self.heap.abi.sig_qs.flags & FS_FLUSHED_SIGS != 0 {
                self.heap.abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return Ok(FlushSignals::Done);
            }
        }
        debug_assert!(self.heap.abi.sig_qs.flags & FS_FLUSHING_SIGS != 0);
        let mut reds_left = self.heap.abi.fcalls;
        loop {
            let mut sreds = reds_left;
            let max = sreds;
            self.handle_incoming(ctx, &mut state, &mut sreds, max, true);
            super::executor::bump_fcalls(self, sreds);
            if state & arinsal_sched::psflg::EXITING != 0 {
                return Ok(FlushSignals::Exiting);
            }
            if self.heap.abi.sig_qs.flags & FS_FLUSHED_SIGS != 0 {
                self.heap.abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return Ok(FlushSignals::Done);
            }
            reds_left -= sreds;
            if reds_left <= 0 {
                return Ok(FlushSignals::Yield);
            }
        }
    }

    /// `bif_handle_signals_return/2`: flush signals from `from` then return `value`.
    // Port of erts/emulator/beam/bif.c:5452-5498 (`bif_handle_signals_return`), OTP-29.1.1.
    pub(crate) fn bif_handle_signals_return(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        from: Term,
        value: Term,
    ) -> Result<Term, VmError> {
        use crate::receive::{FS_FLUSHED_SIGS, FS_FLUSHING_SIGS};
        if *self.inbox.flags_mut() & FS_FLUSHED_SIGS != 0 {
            debug_assert!(*self.inbox.flags_mut() & FS_FLUSHING_SIGS != 0);
            *self.inbox.flags_mut() &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
            self.set_gc_enabled(true);
            return Ok(value);
        }
        if *self.inbox.flags_mut() & FS_FLUSHING_SIGS == 0 {
            let flags = if from.is_pid() || from.is_port() {
                ERTS_PROC_SIG_FLUSH_FLG_FROM_ID
            } else {
                ERTS_PROC_SIG_FLUSH_FLG_FROM_ALL
            };
            self.erts_proc_sig_init_flush_signals(ctx, flags, from);
            if *self.inbox.flags_mut() & FS_FLUSHED_SIGS != 0 {
                *self.inbox.flags_mut() &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return Ok(value);
            }
        }
        debug_assert!(*self.inbox.flags_mut() & FS_FLUSHING_SIGS != 0);
        let mut reds_left = self.heap.abi.fcalls;
        let mut state = ctx.proc_state().load(Ordering::Acquire);
        while reds_left > 0 {
            let mut sreds = reds_left;
            let max = sreds;
            self.handle_incoming(ctx, &mut state, &mut sreds, max, true);
            super::executor::bump_fcalls(self, sreds);
            Self::erts_bif_chk_exited(self)?;
            if *self.inbox.flags_mut() & FS_FLUSHED_SIGS != 0 {
                *self.inbox.flags_mut() &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return Ok(value);
            }
            reds_left -= sreds;
        }
        crate::bif_traps::vbump_all_reds(self);
        Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::natives::sys::bif_handle_signals_return_export(),
            vec![from, value],
        )))
    }

    /// `ERTS_BIF_CHK_EXITED(c_p)` of a BIF that handled its own signals: a process an exit
    /// signal made exiting fails with its catches killed and `freason = EXTAG_EXIT |
    /// EXF_PANIC`, `fvalue` the reason erts_set_self_exiting stored.
    // Port of erts/emulator/beam/bif.h (ERTS_BIF_CHK_EXITED, ERTS_BIF_EXITED), OTP-29.1.1.
    pub(crate) fn erts_bif_chk_exited(c_p: &mut Process) -> Result<(), VmError> {
        let exiting = c_p.signal_probe().is_some_and(|probe| {
            probe.proc_state().load(Ordering::Acquire)
                & (arinsal_sched::psflg::EXITING | arinsal_sched::psflg::FREE)
                != 0
        });
        if !exiting {
            return Ok(());
        }
        c_p.heap.abi.catches = 0;
        let reason = crate::native_hooks::from_raw(c_p.heap.abi.exc.fvalue);
        Err(VmError::Trap(crate::exceptions::Trap::untrappable_exit(
            reason,
        )))
    }

    /// Keep a converted ordinary message at its signal position, or put a priority message
    /// at the priority queue's end marker and trace it there.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3804-3890 (convert_to_msg) and
    // insert_prepared_prio_msg_attached, OTP-29.1.1.
    pub(super) fn convert_prepared_signal(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        mut node: MessageNode,
        priority: bool,
        traced: bool,
    ) -> (SaveField, i32) {
        node.set_tag(sigtag::msg_tag(false));
        if priority {
            let from = node.message_from();
            let (field, term, cnt) = self.insert_prio_message(node);
            if traced {
                crate::trace::receive_event(None, self, ctx, term, from);
            }
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(self);
            (field, cnt)
        } else {
            self.sig_cont_mut()
                .insert_converted_message(next, node, traced);
            if !traced {
                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(self);
            }
            (next, 0)
        }
    }

    /// Restore the prepared message at its queue position or insert it in the priority queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_prepared_sig_to_msg,
    // insert_prepared_prio_msg), OTP-29.1.1.
    pub(super) fn convert_prepared_exit_signal(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        signal: MessageNodePtr,
        priority: bool,
        traced: bool,
    ) -> (SaveField, i32) {
        if priority {
            let node = self.sig_cont_mut().remove_nm_sig(signal, None);
            self.convert_prepared_signal(ctx, next, node, true, traced)
        } else {
            self.sig_cont_mut()
                .convert_prepared_sig_to_msg(signal, traced);
            if !traced {
                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(self);
            }
            (next, 0)
        }
    }

    /// Trace the ordinary messages up to the next non-message signal. `true` means this
    /// batch exhausted the receive tracing budget.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8634 (handle_msg_tracing), OTP-29.1.1.
    fn handle_msg_tracing(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        cursor: &mut SaveField,
    ) -> bool {
        if self.sig_cont_mut().handled_marker_at(*cursor) {
            *cursor = self.inbox.entries.next_of(*cursor).expect("queued marker");
        }
        let mut cnt = 0;
        while let Some(tag) = self.inbox.entries.tag_at(*cursor) {
            if sigtag::is_signal(tag) {
                break;
            }
            if cnt > 200 {
                return true;
            }
            self.sig_cont_mut().change_mlenoffs(-1);
            let runtime = self.runtime;
            let term = self.inbox.entries.with_signal_at(*cursor, |event, _| {
                let from = event.message_from();
                let message = queued_mut(event);
                if message.is_external() {
                    cnt += 50;
                    if !super::message::erts_proc_sig_decode_dist(Some(runtime), message, false) {
                        return None;
                    }
                }
                Some((message.term, from))
            });
            if let Some((term, from)) = term {
                self.sig_cont_mut().account_traced_message();
                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(self);
                crate::trace::receive_event(None, self, ctx, term, from);
                *cursor = self.inbox.entries.next_of(*cursor).expect("queued message");
                cnt += 1;
            } else {
                self.sig_cont_mut().remove_message(*cursor);
            }
        }
        false
    }

    /// `erts_proc_notify_new_message(c_p, ERTS_PROC_LOCK_MAIN)` on the running process after a
    /// signal became a message: ERTS_PSFLG_ACTIVE is set (erts_schedule_process of a running
    /// process enqueues nothing), so a process scheduled for its signals alone
    /// (ERTS_PSFLG_RUNNING_SYS) goes on to run the receive that takes the message.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message),
    // OTP-29.1.1.
    pub(super) fn erts_proc_notify_new_message(ctx: &RunCtx<'_, crate::Process>) {
        let state = ctx.proc_state();
        if state.load(Ordering::Relaxed) & arinsal_sched::psflg::ACTIVE == 0 {
            state.fetch_or(arinsal_sched::psflg::ACTIVE, Ordering::AcqRel);
        }
    }

    /// Handle the signals of the middle queue (`sig_cont`) for at most `*reds` reductions
    /// (and `max_reds` when the limit is stretched), after fetching the outer queue unless
    /// `local_only`. Messages before the next unhandled signal move to the message queue; the
    /// rest stays in the middle queue. `*reds` returns the reductions used. Returns whether
    /// every signal was handled. An exit signal that terminates the process makes it exiting
    /// (erts_set_self_exiting) and stops the handling; callers read ERTS_PROC_IS_EXITING.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6229-7178
    // (erts_proc_sig_handle_incoming), OTP-29.1.1.
    pub(crate) fn handle_incoming(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        statep: &mut u32,
        reds: &mut i32,
        max_reds: i32,
        local_only: bool,
    ) -> bool {
        use arinsal_sched::psflg;

        let state = *statep;
        if !local_only
            && self.inbox.flags() & crate::receive::FS_FLUSHING_SIGS == 0
            && state & psflg::SIG_IN_Q != 0
        {
            self.fetch_signals(ctx);
        }
        let limit_in = *reds;
        *reds = 0;
        if self.sig_cont_empty() {
            return true;
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:6275-6283 (erts_proc_sig_handle_incoming:
        // `if (state & ERTS_PSFLG_EXITING) return 0`), OTP-29.1.1: an exiting process handles
        // nothing here; its remaining signals, an `is alive` request included, are answered by
        // erts_proc_exit_handle_signal while it terminates.
        if state & psflg::EXITING != 0 {
            return false;
        }
        let mut limit = limit_in * SIG_REDS_CNT_FACTOR;
        let mut abs_lim = SIG_REDS_CNT_FACTOR * max_reds;
        if limit > abs_lim {
            limit = abs_lim;
        }
        let cont = self.sig_cont_mut().first_field();
        let mut tracing =
            crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::RECEIVE)
                .then_some(cont);
        let mut cnt = 0_i32;
        let mut yield_ = false;
        let mut save_in_msgq = true;
        let mut delayed = arinsal_sched::SavedNMSignals::default();
        loop {
            if let Some(cursor) = &mut tracing
                && self.handle_msg_tracing(ctx, cursor)
            {
                yield_ = true;
                break;
            }
            let Some((mut next, signal, tag)) = self.sig_cont_mut().account_next_nm_sig() else {
                break;
            };
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(self);
            let op = sigtag::op(tag);
            let cost = match op {
                sigtag::OP_ADJ_MSGQ => {
                    let min_adj_limit = SIG_REDS_CNT_FACTOR * crate::process::CONTEXT_REDS / 6;
                    let adj_limit = if self
                        .inbox
                        .entries
                        .next_of(next)
                        .and_then(|field| self.inbox.entries.tag_at(field))
                        .is_some()
                    {
                        min_adj_limit
                    } else {
                        (limit - cnt).max(min_adj_limit)
                    };
                    let adj_cnt = match sigtag::ty(tag) {
                        sigtag::TYPE_CLA => crate::natives::sys::handle_cla(
                            self,
                            ctx,
                            next,
                            signal,
                            adj_limit,
                            &mut delayed,
                        ),
                        sigtag::TYPE_OFF_HEAP => crate::natives::sys::handle_move_msgq_off_heap(
                            self,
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
                    save_in_msgq &= !self.handle_recv_marker(next, signal);
                    0
                }
                sigtag::OP_PROCESS_INFO => {
                    let event = self
                        .inbox
                        .entries
                        .at(next)
                        .flatten()
                        .expect("queued process info");
                    let Payload::Signal(Signal::ProcessInfo(request)) = &event.payload else {
                        unreachable!("process info signal");
                    };
                    if request.flags & crate::natives::proc::ERTS_PI_FLAG_NEED_MSGQ != 0 {
                        self.sig_cont_mut().splice_to_inner(None);
                        if tracing == Some(next) {
                            tracing = Some(cont);
                        }
                        next = cont;
                    }
                    if MessageNode::specific_of(signal).is_null() {
                        ctx.set_sig_q(false);
                    }
                    let event = self.sig_cont_mut().remove_nm_sig(signal, None).into_value();
                    // The dispatch at erl_proc_sig_queue.c:6796 charges the base iteration.
                    self.handle_signal(ctx, event.payload, &mut false, next, tracing.is_some());
                    0
                }
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK if sigtag::is_host(tag) => {
                    let node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    let (unlink_op, from, id, ack) =
                        crate::monitor_link::UnlinkOp::take_signal(node, tag)
                            .expect("host unlink node has an unlink operation");
                    if ack {
                        // erl_proc_sig_queue.c:6733 (ERTS_SIG_Q_OP_UNLINK_ACK): release the
                        // matching link before destroying the unlink operation.
                        let cost = self.handle_unlink_ack_signal(from, id);
                        drop(unlink_op);
                        cost
                    } else {
                        self.handle_unlink_signal(ctx, from, unlink_op)
                    }
                }
                sigtag::OP_LINK if sigtag::is_host(tag) => {
                    // ERTS_SIG_Q_OP_LINK: the receiver inserts the same ErtsLink allocation
                    // that arrived as the signal node.
                    let node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    let link =
                        crate::monitor_link::Link::from_signal_header(node.into_raw().cast());
                    let from = Pid::from_internal(link.view().other());
                    if let Err(duplicate) = self.links.lookup_insert(link) {
                        drop(duplicate);
                    } else {
                        self.trace_getting_linked(ctx, from);
                    }
                    0
                }
                // erl_proc_sig_queue.c:6544-6631: the selected ErtsMonitor is the signal.
                sigtag::OP_MONITOR if sigtag::is_host(tag) => {
                    let node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    let target = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    if sigtag::ty(tag) == sigtag::TYPE_MON_SUSPEND {
                        let monitor = target.suspend_monitor();
                        self.lt_monitors.insert(target);
                        self.handle_suspend(ctx, monitor, &mut yield_);
                        if yield_ {
                            cnt += 3;
                            break;
                        }
                    } else {
                        self.insert_target_process_monitor_half(target);
                    }
                    2
                }
                sigtag::OP_DEMONITOR if sigtag::is_host(tag) => {
                    let kind = sigtag::ty(tag);
                    let node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    let origin = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    if kind == sigtag::TYPE_MON_SUSPEND {
                        if let Some(target) = self.lt_monitors.remove_target_of(&origin) {
                            crate::suspend::release(self, ctx.pid(), target.view().suspend_state());
                            crate::proc_create::ProcessMonitor::release_both(origin, target);
                            2
                        } else {
                            1
                        }
                    } else {
                        1 + i32::from(self.remove_demonitored_target_half(origin, kind))
                    }
                }
                sigtag::OP_MONITOR_DOWN
                    if sigtag::is_host(tag) && sigtag::ty(tag) == sigtag::TYPE_MON_SUSPEND =>
                {
                    let node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    let target = crate::proc_create::ProcessMonitorData::take_signal_half(node);
                    crate::suspend::suspendee_down(self, target);
                    2
                }
                sigtag::OP_SYNC_SUSPEND
                    if matches!(
                        MessageNode::value_of(signal).map(|event| &event.payload),
                        Some(Payload::Signal(Signal::SyncSuspend))
                    ) =>
                {
                    let node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    if let Some(pending) = crate::proc_create::raw::pending_suspend(&mut self.psd) {
                        node.push_pending(&mut pending.sync);
                    } else {
                        crate::suspend::sync_reply(ctx, node);
                    }
                    2
                }
                sigtag::OP_DEMONITOR if sigtag::ty(tag) == sigtag::TYPE_DIST_PROC_DEMONITOR => {
                    let node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    let Payload::Signal(Signal::DistDemonitor(reference)) = &node.payload else {
                        unreachable!("distributed demonitor signal");
                    };
                    1 + 2 * i32::from(crate::dist::handle_dist_demonitor(self, *reference))
                }
                sigtag::OP_FLUSH => {
                    // erl_proc_sig_queue.c:6853-6865: set FS_FLUSHED_SIGS and go to stop.
                    drop(self.sig_cont_mut().remove_nm_sig(signal, None));
                    debug_assert!(self.inbox.flags() & crate::receive::FS_FLUSHING_SIGS != 0);
                    *self.inbox.flags_mut() |= crate::receive::FS_FLUSHED_SIGS;
                    break;
                }
                sigtag::OP_ALTACT_MSG => {
                    self.handle_altact_msg(ctx, signal, next, tracing.is_some())
                }
                sigtag::OP_MONITOR_DOWN if sigtag::ty(tag) == sigtag::TYPE_GEN_EXIT => {
                    self.convert_prepared_down_message(ctx, next, signal, tracing.is_some())
                }
                sigtag::OP_EXIT_LINKED if sigtag::ty(tag) == sigtag::TYPE_GEN_EXIT => {
                    let (cost, exited) =
                        self.handle_link_exit_signal(ctx, next, signal, tracing.is_some());
                    if exited {
                        cnt += cost + 1;
                        break;
                    }
                    cost
                }
                sigtag::OP_NIF_SELECT => {
                    // erl_proc_sig_queue.c:6949-6968 (OP_NIF_SELECT).
                    let mut node = self.sig_cont_mut().remove_nm_sig(signal, None);
                    let (term, fd) = nif_select_signal_data(&node);
                    crate::check_io::erts_io_handle_nif_select(fd);
                    node.payload = Payload::Message(
                        Message::combined_message(term),
                        Term::atom(arinsal_term::atoms::SYSTEM),
                    );
                    self.convert_prepared_signal(ctx, next, node, false, tracing.is_some());
                    Self::erts_proc_notify_new_message(ctx);
                    4
                }
                _ => {
                    let event = self.sig_cont_mut().remove_nm_sig(signal, None).into_value();
                    let mut exited = false;
                    let cost = match event.payload {
                        Payload::Signal(Signal::Rpc(rpc)) => {
                            self.handle_rpc(ctx, *rpc, cnt, limit, &mut yield_)
                        }
                        payload => {
                            self.handle_signal(ctx, payload, &mut exited, next, tracing.is_some())
                        }
                    };
                    if op == sigtag::OP_TRACE_CHANGE_STATE {
                        if crate::trace::is_traced_word(
                            ctx.erts_trace_flags(),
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
            if cnt > limit && !self.stretch_limit(abs_lim, &mut limit, cont, tracing, save_in_msgq)
            {
                break;
            }
        }
        if let Some(cursor) = &mut tracing {
            if self.sig_cont_mut().handled_marker_at(*cursor) {
                *cursor = self.inbox.entries.next_of(*cursor).expect("queued marker");
            }
        } else {
            self.sig_cont_mut().account_message_run();
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(self);
        }
        let no_non_messages = self.sig_cont_mut().finish_non_messages();
        self.sig_cont_mut().splice_to_inner(tracing);
        let done = self.sig_cont_empty();
        // Port of erl_proc_sig_queue.c:7013-7112: only clear SIG_Q at the end of the chain.
        let mut state = if !no_non_messages {
            ctx.proc_state().load(Ordering::Relaxed)
        } else {
            ctx.proc_state().fetch_and(!psflg::SIG_Q, Ordering::Relaxed) & !psflg::SIG_Q
        };
        // Port of erl_proc_sig_queue.c:7114-7122: no outstanding signals from ourselves.
        if state & (psflg::SIG_Q | psflg::SIG_IN_Q) == 0 {
            ctx.clear_maybe_self_sigs();
        }
        if self.sig_cont_mut().restore_delayed_nm_signals(&mut delayed) {
            state = ctx.proc_state().fetch_or(psflg::SIG_Q, Ordering::Relaxed) | psflg::SIG_Q;
        }
        *statep = state;
        // Port of erl_proc_sig_queue.c:7146-7150: the save pointer does not stay at a marker.
        self.pass_markers_at_save();
        // Port of erl_proc_sig_queue.c:7151-7153: a hibernated process with messages is
        // made active.
        if !self.inbox.is_empty() && self.hibernated() {
            Self::erts_proc_notify_new_message(ctx);
        }
        // Port of erl_proc_sig_queue.c:7160-7172: report consumed reductions.
        *reds = cnt / SIG_REDS_CNT_FACTOR + 1;
        if yield_ {
            let remaining = max_reds - *reds;
            if remaining > 0 {
                ctx.add_virtual_reds(remaining as u32);
            }
            *reds = max_reds;
        }
        done
    }

    /// Handle one non-message signal; returns its reduction count (`cnt`) in units of
    /// 1/`ERTS_SIG_REDS_CNT_FACTOR` reduction, without the `cnt++` every signal costs.
    /// `*exited` is set when an exit signal made the process exiting (handle_exit_signal's
    /// `*exited`).
    // Port of the signal cases of erts/emulator/beam/erl_proc_sig_queue.c:6336-6968
    // (erts_proc_sig_handle_incoming), OTP-29.1.1.
    fn handle_signal(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        payload: Payload<Message>,
        exited: &mut bool,
        next: SaveField,
        traced: bool,
    ) -> i32 {
        let Payload::Signal(signal) = payload else {
            unreachable!("message signals are moved to the message queue before this");
        };
        match signal {
            arinsal_sched::Signal::TraceChangeState(shared) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:8524-8565
                // (handle_trace_change_state), OTP-29.1.1.
                let change = shared
                    .0
                    .downcast_ref::<crate::trace::LinkedTraceChange>()
                    .expect("trace-change signal carries its trace state");
                crate::trace::apply_linked_trace_change(self, ctx, ctx.pid(), change);
                0
            }
            // Port of erts/emulator/beam/erl_proc_sig_queue.c:6636-6646 (ERTS_SIG_Q_OP_LINK) for a
            // link whose origin is a port.
            arinsal_sched::Signal::PortLink(id) => {
                if let Err(duplicate) = self.links.lookup_insert(crate::proc_create::port_link(id))
                {
                    drop(duplicate);
                } else if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::PROCS)
                {
                    crate::trace::emit(
                        None,
                        self,
                        ctx,
                        ctx.pid(),
                        crate::trace::PROCS,
                        "getting_linked",
                        &[id],
                    );
                }
                0
            }
            // Port of erl_bif_info.c:4998-5022 (proc_sig_block), OTP-29.1.1.
            arinsal_sched::Signal::ProcSigBlock(milliseconds) => {
                if milliseconds > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(milliseconds as u64));
                }
                0
            }
            arinsal_sched::Signal::SuspendResume => {
                crate::suspend::resume_self(self);
                2
            }
            arinsal_sched::Signal::SuspendInternal => {
                crate::suspend::suspend_self(self);
                2
            }
            arinsal_sched::Signal::SyncSuspend => {
                unreachable!("sync suspend is handled with its owning fragment")
            }
            arinsal_sched::Signal::Monitor { half } => {
                self.insert_target_process_monitor_half(half);
                2
            }
            arinsal_sched::Signal::MonitorOpaque { reference, shared } => {
                let target = Self::take_resource_monitor(*shared);
                self.resource_monitors.insert(reference, target);
                2
            }
            // ERTS_SIG_Q_OP_DEMONITOR of an ERTS_MON_TYPE_RESOURCE monitor: 1, plus 2
            // (erts_nif_demonitored and erts_monitor_release_both) when the target half was
            // still in the table.
            arinsal_sched::Signal::Demonitor(reference) => {
                1 + 2 * i32::from(self.remove_target_monitor(reference))
            }
            arinsal_sched::Signal::DistDemonitor(_) => {
                unreachable!("distributed demonitor is handled with its owning fragment")
            }
            arinsal_sched::Signal::DemonitorOrigin(origin) => {
                let kind = origin.view().kind();
                1 + i32::from(self.remove_demonitored_target_half(origin, kind))
            }
            arinsal_sched::Signal::Exit {
                from: from_term,
                reason: mut message,
            } => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:4632-4815
                // (handle_exit_signal), OTP-29.1.1: an exit through an alias checks active state
                // without consuming a reply-once alias.
                let mut priority = false;
                if message.alias != Term::NIL {
                    let Some(alias_priority) = self.alias_exit_accepted(message.alias) else {
                        return 2;
                    };
                    priority = alias_priority && message.is_priority();
                }
                // erl_proc_sig_queue.c:4724-4736 (handle_exit_signal): an exit reason received
                // from another node is decoded now; one that does not decode removes the signal.
                if message.is_external()
                    && !super::message::erts_proc_sig_decode_dist(
                        Some(self.runtime),
                        &mut message,
                        true,
                    )
                {
                    return 2;
                }
                'exit: {
                    let normal_kills = message.normal_kills;
                    let seq_token = message.take_seq_token();
                    let reason = message.into_receiver(self);
                    if reason == Term::atom(arinsal_term::atoms::KILL) {
                        // Port of erts/emulator/beam/erl_proc_sig_queue.c:4766-4782
                        // (handle_exit_signal), OTP-29.1.1: an untrappable `kill` terminates
                        // with `killed` through erts_set_self_exiting; `cnt++`.
                        self.erts_set_self_exiting(ctx, Term::atom(arinsal_term::atoms::KILLED));
                        *exited = true;
                        break 'exit 1;
                    }
                    if self.trap_exit() {
                        let tuple = self.trapped_exit_tuple(4, |_| from_term, reason);
                        let mut message = Message::immediate(tuple);
                        message.seq_nil = seq_token.is_none();
                        if let Some(token) = seq_token {
                            message.attach_seq_token(token);
                        }
                        self.push_converted_message(
                            ctx, next, from_term, message, priority, traced,
                        );
                        // handle_exit_signal (erl_proc_sig_queue.c:4633-4800): converted, `cnt = 1`.
                        break 'exit 1;
                    }
                    if reason != Term::atom(arinsal_term::atoms::NORMAL) || normal_kills {
                        // Port of erts/emulator/beam/erl_proc_sig_queue.c:4781-4800
                        // (handle_exit_signal): ERTS_SIG_LNK_X_FLAG_NORMAL_KILLS makes a normal
                        // exit terminate through erts_set_self_exiting; `cnt++`.
                        self.erts_set_self_exiting(ctx, reason);
                        *exited = true;
                        break 'exit 1;
                    }
                    // Ignored: `cnt = 1` plus one for destroying the signal.
                    2
                }
            }
            arinsal_sched::Signal::MonitorNoproc(reference) => {
                let reference = crate::monitor_link::InlineReference::ordinary(reference);
                self.deliver_monitor_down(
                    ctx,
                    next,
                    None,
                    reference.term(),
                    Term::atom(arinsal_term::atoms::NOPROC),
                    traced,
                );
                // convert_to_down_message (erl_proc_sig_queue.c:4838-5056).
                8
            }
            arinsal_sched::Signal::MonitorDown {
                from,
                reference,
                mut reason,
            } => {
                // erl_proc_sig_queue.c:6381-6386 (ERTS_SIG_Q_TYPE_GEN_EXIT of a monitor-down):
                // a reason received from another node is decoded before the monitor lookup; a
                // failed decode just removes the signal.
                let control = if reason.is_external() {
                    let control = reason
                        .fragment_mut()
                        .and_then(|fragment| fragment.heap.take());
                    if !super::message::erts_proc_sig_decode_dist(
                        Some(self.runtime),
                        &mut reason,
                        true,
                    ) {
                        return 8;
                    }
                    control
                } else {
                    None
                };
                let reason = reason.into_receiver(self);
                self.deliver_monitor_down(ctx, next, Some(from), reference, reason, traced);
                drop(control);
                8
            }
            arinsal_sched::Signal::MonitorDownHalf { half, .. } => {
                self.handle_monitor_down_half(ctx, next, half, traced)
            }
            arinsal_sched::Signal::ProcessInfo(request) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:6794
                // (ERTS_SIG_Q_OP_PROCESS_INFO, handle_process_info at :5312, which costs at
                // least 8), OTP-29.1.1.
                let arinsal_sched::ProcessInfoRequest {
                    requester,
                    id,
                    items,
                    ..
                } = *request;
                crate::signals::reply_request(
                    self,
                    ctx,
                    crate::signals::Pending {
                        id,
                        from: requester,
                        op: crate::signals::RemoteOp::Info { items },
                    },
                )
            }
            arinsal_sched::Signal::GroupLeader(request) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_GROUP_LEADER:
                // erts_set_group_leader, then `{Ref, true | badarg}` to the sender), OTP-29.1.1.
                let arinsal_sched::GroupLeaderRequest {
                    requester,
                    id,
                    leader,
                } = *request;
                crate::signals::reply_request(
                    self,
                    ctx,
                    crate::signals::Pending {
                        id,
                        from: requester,
                        op: crate::signals::RemoteOp::GroupLeader { leader },
                    },
                );
                1
            }
            arinsal_sched::Signal::Rpc(_) => {
                unreachable!("rpc signals are handled with the loop's cnt and limit")
            }
            arinsal_sched::Signal::IsAlive { requester, id } => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:6787 (ERTS_SIG_Q_OP_IS_ALIVE)
                // and is_alive_response (:3625), OTP-29.1.1.
                crate::signals::alive_response(ctx, requester, id, true);
                1
            }
            arinsal_sched::Signal::DistLink(shared) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_LINK,
                // ERTS_LNK_TYPE_DIST_PROC), OTP-29.1.1: a duplicate takes its dist half out of
                // the connection.
                if let Some(link) = crate::dist::DistLinkHalf::take(&shared) {
                    let remote = link.view().external_pid();
                    match self.links.lookup_insert(link) {
                        Ok(()) => {
                            if let Some(remote) = remote {
                                self.trace_getting_linked_external(ctx, remote);
                            }
                        }
                        Err(duplicate) => {
                            let deleted = duplicate.dist_delete_other();
                            duplicate.release_external(deleted);
                        }
                    }
                }
                0
            }
            arinsal_sched::Signal::DistUnlink(op) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK,
                // ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
                let mut cnt = 0;
                let remote = op.remote.term();
                let active = self
                    .links
                    .get_external(remote)
                    .is_some_and(|link| link.unlinking() == 0);
                if active && let Some(link) = self.links.remove_external(remote) {
                    // erl_proc_sig_queue.c:6680-6684: a priority link is a priority item.
                    if link.view().is_priority() {
                        self.prio_item_deleted(crate::receive::PrioItemType::Link);
                    }
                    let deleted = link.dist_delete_other();
                    link.release_external(deleted);
                    cnt += 8;
                    self.trace_getting_unlinked(ctx, remote);
                }
                let runtime = self.runtime;
                crate::dist::reply_dist_unlink_ack(runtime, &op);
                cnt + 1
            }
            arinsal_sched::Signal::DistUnlinkAck(op) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK_ACK,
                // ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
                let remote = op.remote.term();
                if self
                    .links
                    .get_external(remote)
                    .is_some_and(|link| link.unlinking() == op.id)
                    && let Some(link) = self.links.remove_external(remote)
                {
                    let deleted = link.dist_delete_other();
                    link.release_external(deleted);
                    8
                } else {
                    0
                }
            }
            arinsal_sched::Signal::DistExit(exit) => {
                self.handle_dist_exit_signal(ctx, *exit, exited, next, traced)
            }
            arinsal_sched::Signal::Unlink { .. }
            | arinsal_sched::Signal::UnlinkAckSignal { .. } => {
                unreachable!("a local unlink operation is handled from its signal node")
            }
            // Port of erl_proc_sig_queue.c:6879 (ERTS_SIG_Q_OP_DIST_SPAWN_REPLY): the handler
            // counts the signal itself, so the caller's `cnt++` is taken back.
            arinsal_sched::Signal::DistSpawnReply(shared, token) => {
                self.handle_dist_spawn_reply(ctx, &shared, token, next, traced) - 1
            }
            arinsal_sched::Signal::Link => {
                unreachable!("a local link signal is its ErtsLink node, handled by its tag")
            }
            arinsal_sched::Signal::LiteralAreaCopy(_)
            | arinsal_sched::Signal::MoveMsgqOffHeap(_) => {
                unreachable!("queue adjustments are handled from their signal nodes")
            }
            arinsal_sched::Signal::NifSelect => {
                unreachable!("NIF select signals are converted with their inline fragment")
            }
            arinsal_sched::Signal::Flush => {
                unreachable!("FLUSH is handled in handle_incoming before handle_signal")
            }
        }
    }

    /// Create the link and monitor of a distributed spawn and queue its reply message, as one
    /// signal. Returns the reduction count including the signal itself.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:5690 (handle_dist_spawn_reply), OTP-29.1.1.
    fn handle_dist_spawn_reply(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        shared: &arinsal_sched::SharedPayload,
        token: Option<Box<crate::seq_trace::Token>>,
        next: SaveField,
        traced: bool,
    ) -> i32 {
        use crate::monitor_link::node_flag;
        let data = shared
            .0
            .downcast_ref::<crate::dist::DistSpawnReplyData>()
            .expect("dist spawn reply signal carries its reply data");
        let mut cnt = 1;
        let id = data.reference();
        let omon = self
            .monitors
            .get(id)
            .filter(|omon| !omon.is_target() && omon.spawn_pending());
        let Some(omon) = omon else {
            // Stale reply; the link that was set up is released with the reply data.
            return cnt + 1;
        };
        let flags = omon.flags();
        // The tag to patch into the resulting message (`mdep->u.name`). The message is built in
        // a fragment of its own, as erts converts the signal and its fragment into it.
        let tag = crate::dist::spawn_reply_tag_of(omon.info());
        let (tag, heap) = crate::dist::spawn_reply_fragment(tag, data, token.as_deref());
        let mut convert_to_message = true;
        let adjust_monitor;
        if !data.is_success() {
            // Spawn error; the distribution code created no link. Delete the monitor.
            adjust_monitor = false;
            if flags & (node_flag::SPAWN_ABANDONED | node_flag::SPAWN_NO_EMSG) != 0 {
                convert_to_message = false;
            }
            if flags & node_flag::PRIO_ML != 0 {
                self.prio_item_deleted(crate::receive::PrioItemType::Monitor);
            }
        } else if flags & node_flag::SPAWN_ABANDONED != 0 {
            debug_assert_eq!(flags & node_flag::PRIO_ML, 0);
            // Spawn operation has been abandoned and link option was passed: send exit
            // signal with exit reason `abandoned`, delete the monitor and drop the message.
            if let Some(link) = data.link() {
                crate::dist::proc_exit_handle_link(
                    self.runtime,
                    ctx.pid(),
                    link,
                    Term::atom(arinsal_term::atoms::ABANDONED),
                );
            }
            adjust_monitor = false;
            convert_to_message = false;
        } else {
            if flags & node_flag::SPAWN_NO_SMSG != 0 {
                convert_to_message = false;
            }
            if let Some(link) = data.link() {
                cnt += 1;
                let link_priority = flags & node_flag::SPAWN_LINK_PRIO != 0;
                let mut link = link;
                link.view_mut().set_priority(link_priority);
                if let Err(duplicate) = self.links.lookup_insert(link) {
                    let deleted = duplicate.dist_delete_other();
                    duplicate.release_external(deleted);
                } else {
                    if link_priority {
                        self.prio_item_added(crate::receive::PrioItemType::Link);
                    }
                    if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::PROCS) {
                        // linking(c_p, result)
                        crate::trace::emit(
                            None,
                            self,
                            ctx,
                            ctx.pid(),
                            crate::trace::PROCS,
                            "link",
                            &[data.result()],
                        );
                    }
                }
            }
            adjust_monitor = flags & node_flag::SPAWN_MONITOR != 0;
            if adjust_monitor {
                // Port of erl_proc_sig_queue.c:5848-5875 (handle_dist_spawn_reply),
                // OTP-29.1.1. DOWN reads the child pid from the origin half after
                // the pending monitor becomes an ordinary monitor.
                if let Some(mut omon) = self.monitors.get_mut(id) {
                    if let Some(target) = omon.info().dist_target() {
                        target.set_item(data.result());
                    }
                    omon.update_flags(0, node_flag::SPAWNS);
                }
                cnt += 2;
            }
        }
        if !adjust_monitor {
            // Delete monitor; either spawn error or no monitor requested.
            if let Some(omon) = self.monitors.remove(id) {
                crate::dist::release_origin(omon);
            }
            cnt += 2;
        }
        if convert_to_message {
            let message = crate::dist::spawn_reply_message(heap, tag, data, token);
            self.push_converted_message(
                ctx,
                next,
                Term::atom(arinsal_term::atoms::SYSTEM),
                message,
                false,
                traced,
            );
        }
        cnt
    }

    fn handle_unlink_signal(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        from: Term,
        operation: crate::monitor_link::UnlinkOp,
    ) -> i32 {
        // Port of erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK), OTP-29.1.1: delete the link only
        // when no unlink is pending, then send the operation's acknowledgement.
        let mut removed = false;
        if let Some(mut link) = self.links.get_mut(from)
            && link.view().unlinking() == 0
        {
            if link.view().is_priority() {
                link.set_priority(false);
                self.prio_item_deleted(crate::receive::PrioItemType::Link);
            }
            self.trace_getting_unlinked(ctx, from);
            self.links.remove(from);
            removed = true;
        }
        self.reply_unlink(ctx, from, operation);
        if removed { 4 } else { 0 }
    }

    /// Send the received unlink operation back from a running or exiting process.
    // Port of erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK), OTP-29.1.1.
    pub(super) fn reply_unlink(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        from: Term,
        operation: crate::monitor_link::UnlinkOp,
    ) {
        if from.is_pid() {
            let ack = operation.into_ack_signal::<
                crate::proc_create::MonitorInfo,
                crate::proc_create::OriginMonitor,
                Event<Message>,
            >(ctx.pid().into());
            let _ = ctx.signal_node(Pid::from_internal(from), ack, sigtag::OP_UNLINK_ACK);
        } else {
            crate::port::unlink_ack(self, ctx.pid(), operation);
        }
    }

    fn handle_unlink_ack_signal(&mut self, from: Term, id: u64) -> i32 {
        // Port of erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK_ACK), OTP-29.1.1.
        if self
            .links
            .delete_if(from, |node| node.unlinking() == id)
            .is_some()
        {
            4
        } else {
            0
        }
    }
}

/// `ErtsProcSigPendingSuspend` in the process-specific data while a dirty job runs.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_suspend), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct PendingSuspend {
    mon: Option<std::ptr::NonNull<crate::monitor_link::ProcessSuspendMonitor>>,
    sync: Option<arinsal_sched::OwnedSignal<Event<Message>>>,
}

impl Drop for PendingSuspend {
    fn drop(&mut self) {
        while crate::monitor_link::raw::pop_pending_suspend(&mut self.mon).is_some() {}
        while arinsal_sched::OwnedSignal::pop_pending(&mut self.sync).is_some() {}
    }
}

impl Process {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_suspend), OTP-29.1.1.
    fn handle_suspend(
        &mut self,
        ctx: &mut RunCtx<'_, Process>,
        monitor: std::ptr::NonNull<crate::monitor_link::ProcessSuspendMonitor>,
        yield_: &mut bool,
    ) {
        use crate::monitor_link::raw;
        use crate::proc_create::raw::{init_pending_suspend, pending_suspend};
        if ctx.proc_state().load(Ordering::Relaxed) & arinsal_sched::psflg::DIRTY_RUNNING == 0 {
            crate::suspend::activate(self, ctx.pid(), raw::suspend_state(monitor));
            *yield_ = true;
        } else {
            if pending_suspend(&mut self.psd).is_none() {
                init_pending_suspend(&mut self.psd);
            }
            let pending = pending_suspend(&mut self.psd).expect("pending dirty suspend");
            raw::push_pending_suspend(&mut pending.mon, monitor);
        }
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_pending_suspend),
    // OTP-29.1.1. Runs under MAIN before the dirty scheduler gives up the process.
    pub(crate) fn erts_proc_sig_handle_pending_suspend(&mut self) {
        use crate::monitor_link::raw::pop_pending_suspend;
        use crate::proc_create::raw::{free_pending_suspend, pending_suspend};
        if pending_suspend(&mut self.psd).is_none() {
            return;
        }
        let pid = self.self_pid().expect("dirty process has a PID");
        let exiting =
            self.heap.abi.state.load(Ordering::Relaxed) & arinsal_sched::psflg::EXITING != 0;
        while let Some(monitor) =
            pending_suspend(&mut self.psd).and_then(|pending| pop_pending_suspend(&mut pending.mon))
        {
            if !exiting && monitor.in_table() {
                crate::suspend::activate(self, pid, monitor.view().suspend_state());
            }
        }
        let state = self.heap.abi.state.load(Ordering::Relaxed);
        while let Some(node) = pending_suspend(&mut self.psd)
            .and_then(|pending| arinsal_sched::OwnedSignal::pop_pending(&mut pending.sync))
        {
            if let Ok(scheduler) = self.runtime.scheduler() {
                let (requester, reply) = crate::suspend::sync_reply_node(node, state);
                let _ = scheduler.send_node(requester, reply);
            }
        }
        free_pending_suspend(&mut self.psd);
    }
}

impl Process {
    /// Handle a linked EXIT whose tuple and reason are in the queued message's fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_exit_signal), OTP-29.1.1.
    fn handle_link_exit_signal(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        signal: MessageNodePtr,
        traced: bool,
    ) -> (i32, bool) {
        let data = self.inbox.entries.with_signal_at(next, |_, fragment| {
            super::message::exit_signal_data(fragment)
        });
        let link = if data.from.is_pointer() {
            if let Some(id) = data.connection_id()
                && self.links.get_external(data.from).is_some_and(|link| {
                    link.external_dist()
                        .expect("external link connection")
                        .connection_id
                        != id
                })
            {
                drop(self.sig_cont_mut().remove_nm_sig(signal, None));
                return (2, false);
            }
            self.links.remove_external(data.from)
        } else {
            self.links.remove(data.from)
        };
        let Some(link) = link else {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return (2, false);
        };
        let view = link.view();
        let linked = view.unlinking() == 0;
        let prio_link_removed = view.is_priority();
        if view.is_external() {
            let deleted = link.dist_delete_other();
            link.release_external(deleted);
        } else {
            drop(link);
        }

        let mut cnt = 1;
        let mut exited = false;
        if linked {
            if self.trap_exit() {
                self.inbox.entries.with_signal_at(next, |event, _| {
                    let message = queued_mut(event);
                    message.term = data.message;
                    message.seq_nil = message
                        .fragment()
                        .is_none_or(|fragment| fragment.seq_token.is_none());
                });
                let (_, cost) =
                    self.convert_prepared_exit_signal(ctx, next, signal, prio_link_removed, traced);
                cnt += cost;
                Self::erts_proc_notify_new_message(ctx);
            } else if data.reason != Term::atom(arinsal_term::atoms::NORMAL) {
                let mut node = self.sig_cont_mut().remove_nm_sig(signal, None);
                queued_mut(&mut node).term = data.message;
                self.erts_save_message_in_proc(node);
                self.erts_set_self_exiting(ctx, data.reason);
                cnt += 1;
                exited = true;
            }
            if !exited {
                self.trace_getting_unlinked(ctx, data.from);
            }
        }
        if !linked || !exited && !self.trap_exit() {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            cnt += 1;
        }
        if prio_link_removed {
            self.prio_item_deleted(crate::receive::PrioItemType::Link);
        }
        (cnt, exited)
    }

    /// `handle_exit_signal` for an exit received over distribution.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_exit_signal), OTP-29.1.1.
    fn handle_dist_exit_signal(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        exit: arinsal_sched::DistExitSignal<Message>,
        exited: &mut bool,
        next: SaveField,
        traced: bool,
    ) -> i32 {
        let arinsal_sched::DistExitSignal {
            from,
            linked,
            reason,
        } = exit;
        let from_term = from.term();
        let sender = Term::atom(from.node_name());
        let mut prio = false;
        let mut was_linked = false;
        let mut prio_link_removed = false;
        if reason.alias != Term::NIL {
            let Some(alias_priority) = self.alias_exit_accepted(reason.alias) else {
                return 2;
            };
            prio = alias_priority && reason.is_priority();
        } else if linked {
            let Some(link) = self.links.remove_external(from_term) else {
                // No longer active.
                return 2;
            };
            let unlinking = link.view().unlinking() != 0;
            prio_link_removed = link.view().is_priority();
            let deleted = link.dist_delete_other();
            link.release_external(deleted);
            if unlinking {
                if prio_link_removed {
                    self.prio_item_deleted(crate::receive::PrioItemType::Link);
                }
                return 2;
            }
            was_linked = true;
            prio = prio_link_removed;
        }
        let result = self.convert_dist_exit_signal(
            ctx, sender, from_term, linked, was_linked, prio, reason, exited, next, traced,
        );
        // handle_exit_signal: deleted after the message is inserted, so the prio queue is
        // still installed for it.
        if prio_link_removed {
            self.prio_item_deleted(crate::receive::PrioItemType::Link);
        }
        result
    }

    /// The `'EXIT'` message or the exit of a remote exit signal whose link (if any) is gone.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_exit_signal), OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn convert_dist_exit_signal(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        sender: Term,
        from: Term,
        linked: bool,
        was_linked: bool,
        prio: bool,
        reason: Message,
        exited: &mut bool,
        next: SaveField,
        traced: bool,
    ) -> i32 {
        let mut message = reason;
        // erl_proc_sig_queue.c:4724-4736 (handle_exit_signal): the reason of an exit received
        // from another node is decoded once the link checks passed; a bad one removes the
        // signal.
        if message.is_external()
            && !super::message::erts_proc_sig_decode_dist(Some(self.runtime), &mut message, true)
        {
            return 2;
        }
        let seq_token = message.take_seq_token();
        let reason = message.into_receiver(self);
        if self.trap_exit() && (linked || reason != Term::atom(arinsal_term::atoms::KILL)) {
            let tuple = self.trapped_exit_tuple(
                8,
                |heap| arinsal_term::copy_term_infallible(from, heap),
                reason,
            );
            let mut message = Message::immediate(tuple);
            message.seq_nil = seq_token.is_none();
            if let Some(token) = seq_token {
                message.attach_seq_token(token);
            }
            self.push_converted_message(ctx, next, sender, message, prio, traced);
            if was_linked {
                self.trace_getting_unlinked(ctx, from);
            }
            return 1;
        }
        // handle_exit_signal (erl_proc_sig_queue.c:4763-4784): an untrappable `kill`
        // terminates with `killed`, any other abnormal reason with itself, through
        // erts_set_self_exiting; `cnt++`.
        if !linked && reason == Term::atom(arinsal_term::atoms::KILL) {
            self.erts_set_self_exiting(ctx, Term::atom(arinsal_term::atoms::KILLED));
            *exited = true;
            return 1;
        }
        if reason != Term::atom(arinsal_term::atoms::NORMAL) {
            self.erts_set_self_exiting(ctx, reason);
            *exited = true;
            return 1;
        }
        if was_linked {
            self.trace_getting_unlinked(ctx, from);
        }
        2
    }

    /// `getting_linked` with an external linker.
    fn trace_getting_linked_external(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        linker: Term,
    ) {
        if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::PROCS) {
            crate::trace::emit(
                None,
                self,
                ctx,
                ctx.pid(),
                crate::trace::PROCS,
                "getting_linked",
                &[linker],
            );
        }
    }

    /// Port of erts/emulator/beam/erl_proc_sig_queue.c (getting_unlinked), OTP-29.1.1.
    fn trace_getting_unlinked(&mut self, ctx: &mut RunCtx<'_, crate::Process>, unlinker: Term) {
        if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::PROCS) {
            crate::trace::emit(
                None,
                self,
                ctx,
                ctx.pid(),
                crate::trace::PROCS,
                "getting_unlinked",
                &[unlinker],
            );
        }
    }

    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:8585 (getting_linked), OTP-29.1.1.
    fn trace_getting_linked(&mut self, ctx: &mut RunCtx<'_, crate::Process>, linker: Pid) {
        // `trace_proc` tests the tracing flags before it touches `linker`; here the pid term
        // is built from the pid data, so the flags are tested first.
        if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::PROCS)
            && let Some(linker) = linker.to_term()
        {
            crate::trace::emit(
                None,
                self,
                ctx,
                ctx.pid(),
                crate::trace::PROCS,
                "getting_linked",
                &[linker],
            );
        }
    }
}

impl Process {
    /// Build the `{'EXIT', From, Reason}` message attached to a handled exit signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3856-3879 (convert_prepared_sig_to_msg),
    // OTP-29.1.1: converted signal terms stay in a message heap fragment while the signal is
    // linked into the process queue; this also keeps dirty signal handling off c_p's HAlloc.
    fn trapped_exit_tuple<F>(&mut self, words: usize, make_from: F, reason: Term) -> Term
    where
        F: FnOnce(&mut arinsal_term::message::MessageHeapBlock) -> Term,
    {
        let mut heap = arinsal_term::message::MessageHeapBlock::with_words(words);
        let from = make_from(&mut heap);
        let tuple = TermBuilder::new(&mut heap).tuple3(
            Term::atom(arinsal_term::atoms::EXIT_2),
            from,
            reason,
        );
        self.heap.link_message_buffer(heap.into_fragment());
        tuple
    }

    /// Handle incoming signals while this process is in a dirty state. A dirty signal
    /// handler process calls this with `ctx` acting as this process.
    ///
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
    /// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1. Collections are deferred
    /// until the job returns, and an exit signal makes the process exiting: pending requests
    /// fail now and it terminates on a normal scheduler.
    ///
    /// Signals are handled within the handler's reductions; returns `false` when some are
    /// left (`more`), so the handler calls again.
    pub(crate) fn handle_dirty_signals(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reds: &mut i32,
    ) -> bool {
        let gc = self.set_gc_enabled(false);
        let max_reds = *reds;
        let mut state = ctx.proc_state().load(Ordering::Acquire);
        let done = self.handle_incoming(ctx, &mut state, reds, max_reds, false);
        self.set_gc_enabled(gc);
        done || state & arinsal_sched::psflg::EXITING != 0
    }

    /// Drop the literal-release hold of a process that exited while executing dirty, and wake
    /// the collector when it waited for it.
    // Port of erts/emulator/beam/erl_process.c:13480 (delete_process calls erts_unblock_release_literal_area), OTP-29.1.1.
    pub(super) fn unblock_literal_release(&mut self) {
        let Some(block) = self.rla_block.take() else {
            return;
        };
        if self.persistent_terms().unblock_release(block) {
            let runtime = self.runtime;
            crate::natives::code::wakeup_literal_area_collector(runtime);
        }
    }
}

/// `func` of an `ErtsProcSigRPC`: runs in the receiving process `c_p` with `arg`. `redsp` is
/// `NULL` for a direct call; on entry it holds the reductions left, on return the reductions
/// used (negative to force a yield). A non-immediate result lives in `*bpp`, or on `c_p`'s heap
/// for a direct call (`bpp == NULL`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:213 (ErtsProcSigRPC.func), OTP-29.1.1.
pub(crate) type RpcFunc = fn(
    &mut Process,
    &mut RunCtx<'_, crate::Process>,
    Option<RpcArg>,
    Option<&mut i32>,
    Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term;

/// `void *arg` of an `ErtsProcSigRPC`: the argument struct of the rpc function it is sent with.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:213 (ErtsProcSigRPC.arg), OTP-29.1.1.
pub(crate) enum RpcArg {
    /// `ErtsSetupConnDistCtrl` of `setup_connection_distctrl` (dist.c).
    SetupConnDistCtrl(crate::dist::SetupConnDistCtrl),
    /// `ErtsProcessFlag3Args` of `exec_process_flag_3` (bif.c).
    ProcessFlag3(crate::natives::proc::ProcessFlag3Args),
    /// The `ErtsProcSysTask` of `sched_sig_sys_task` (erl_process.c) and its `st->prio`.
    SysTask(Box<crate::signals::Pending>, arinsal_sched::Priority),
}

/// The `func` and `arg` of an `ErtsProcSigRPC`, carried by [`arinsal_sched::RpcRequest::call`].
// Port of erts/emulator/beam/erl_proc_sig_queue.c:213 (ErtsProcSigRPC), OTP-29.1.1.
pub(crate) struct ProcSigRpc {
    func: RpcFunc,
    arg: Mutex<Option<RpcArg>>,
}

/// Send `func(arg)` to run in process `to`. With `reply` the result is the reference the caller
/// receives `{Ref, Result}` on, else `ok`; `None` (`THE_NON_VALUE`) when `to` is gone.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3368 (erts_proc_sig_send_rpc_request,
// erts_proc_sig_send_rpc_request_prio with prio -1), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_rpc_request(
    c_p: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    to: Pid,
    reply: bool,
    func: RpcFunc,
    arg: Option<RpcArg>,
) -> Result<Option<Term>, VmError> {
    erts_proc_sig_send_rpc_request_prio(c_p, ctx, to, reply, func, arg, None)
}

/// [`erts_proc_sig_send_rpc_request`] elevating the target's signal handling to `prio` (`None`:
/// the caller's user priority, `prio == -1`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3378 (erts_proc_sig_send_rpc_request_prio),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_rpc_request_prio(
    c_p: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    to: Pid,
    reply: bool,
    func: RpcFunc,
    arg: Option<RpcArg>,
    prio: Option<arinsal_sched::Priority>,
) -> Result<Option<Term>, VmError> {
    let (id, res) = if reply {
        let id = c_p.next_ref();
        let res = crate::signals::reference(c_p, id);
        crate::port::set_save_end(c_p, ctx);
        (Some(id), res)
    } else {
        (None, Term::atom(arinsal_term::atoms::OK))
    };
    let call = arinsal_sched::SharedPayload(Arc::new(ProcSigRpc {
        func,
        arg: Mutex::new(arg),
    }));
    let signal = arinsal_sched::Signal::Rpc(Box::new(arinsal_sched::RpcRequest {
        requester: ctx.pid(),
        id,
        call,
    }));
    match ctx.signal(to, signal) {
        Ok(()) => {
            // maybe_elevate_sig_handling_prio(c_p, -1, to)
            crate::signals::elevate_for_signal_request(c_p, ctx, to, prio)
                .expect("elevating a queued RPC signal has no failure path in erts");
            Ok(Some(res))
        }
        Err(error) if error.error() == arinsal_sched::Error::NoProcess => {
            if reply {
                c_p.msgq_set_save_first();
            }
            Ok(None)
        }
        Err(error) => {
            panic!("erts_proc_sig_send_rpc_request has no failure except NoProcess: {error}")
        }
    }
}

impl Process {
    /// Run an rpc request and answer `{Ref, Result}` to its requester; returns the signal's
    /// `cnt`. `yield_` is set when `func` asks for a yield.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3564 (handle_rpc), OTP-29.1.1.
    pub(crate) fn handle_rpc(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        rpc: arinsal_sched::RpcRequest,
        cnt: i32,
        limit: i32,
        yield_: &mut bool,
    ) -> i32 {
        let arinsal_sched::RpcRequest {
            requester,
            id,
            call,
        } = rpc;
        let call = call
            .0
            .downcast_ref::<ProcSigRpc>()
            .expect("rpc signal carries ProcSigRpc");
        let arg = call.arg.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut reds = (limit - cnt) / SIG_REDS_CNT_FACTOR;
        if reds <= 0 {
            reds = 1;
        }
        let mut bp = None;
        let res = (call.func)(self, ctx, arg, Some(&mut reds), Some(&mut bp));
        if reds < 0 {
            // Force yield...
            *yield_ = true;
            reds = -reds;
        }
        let out_cnt = reds * SIG_REDS_CNT_FACTOR;
        // `rp = erts_proc_lookup(rpc->requester)`: the send below drops the reply of a gone
        // requester, and `bp` with it.
        if let Some(id) = id {
            // hsz = 3 + sizeof(ErtsORefThing)/sizeof(Eterm), plus the result copied out of `bp`
            // (Arinsal's message fragment holds one heap, erts chains `bp` as `hfrag.next`).
            let res_words = if bp.is_some() { size_object(res) } else { 0 };
            let mut heap = arinsal_term::message::MessageHeapBlock::with_words(3 + 3 + res_words);
            let res = if bp.is_some() {
                arinsal_term::copy_term_infallible(res, &mut heap)
            } else {
                res
            };
            drop(bp);
            let reference =
                Term::local_ref(&mut heap, arinsal_sched::unique::ordinary_ref_words(id));
            let msg = TermBuilder::new(&mut heap).tuple2(reference, res);
            match ctx.send(requester, Message::from_heap_block(msg, heap)) {
                Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
                Err(error) => panic!("erts_proc_sig_send_rpc_request reply has no error: {error}"),
            }
        }
        out_cnt
    }
}

/// `erts_proc_sig_new_unlink_id` for a process sender: `c_p->uniq++`, skipping 0.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_proc_sig_new_unlink_id), OTP-29.1.1.
#[inline]
pub(crate) fn erts_proc_sig_new_unlink_id(uniq: &mut i64) -> u64 {
    let mut id = *uniq as u64;
    *uniq = uniq.wrapping_add(1);
    if id == 0 {
        id = *uniq as u64;
        *uniq = uniq.wrapping_add(1);
    }
    id
}
