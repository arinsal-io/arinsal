//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_message.c, OTP-29.1.1.

use super::*;
use arinsal_sched::psflg;
use arinsal_term::ErtsSignalPrivQueues as SigQs;

/// Allocation policy for messages currently entering a process mailbox.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum MessageQueueData {
    #[default]
    OnHeap,
    OffHeap,
}

impl MessageQueueData {
    pub(crate) fn to_term(self) -> Term {
        Term::atom(match self {
            Self::OnHeap => arinsal_term::atoms::ON_HEAP,
            Self::OffHeap => arinsal_term::atoms::OFF_HEAP,
        })
    }
}

impl Process {
    /// Build the message of a converted signal and link it at the signal position.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3804 (convert_to_msg) and
    // insert_prepared_prio_msg_attached, OTP-29.1.1.
    pub(super) fn push_converted_message(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        next: SaveField,
        from: Term,
        message: Message,
        priority: bool,
        traced: bool,
    ) {
        let node = arinsal_sched::plain_message_node(from, message);
        self.convert_prepared_signal(ctx, next, node, priority, traced);
        Self::erts_proc_notify_new_message(ctx);
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h (FS_OFF_HEAP_MSGQ in sig_qs.flags),
    // OTP-29.1.1: the queue mode is a process flag bit.
    pub(crate) fn message_queue_data(&self) -> MessageQueueData {
        if self.heap.abi.sig_qs.flags & SigQs::FS_OFF_HEAP_MSGQ != 0 {
            MessageQueueData::OffHeap
        } else {
            MessageQueueData::OnHeap
        }
    }

    // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
    pub(crate) fn init_off_heap_msgq(&mut self) {
        self.heap.abi.sig_qs.flags = SigQs::FS_OFF_HEAP_MSGQ;
        self.heap
            .abi
            .state
            .store(psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
    }

    // Port of erts/emulator/beam/erl_message.c (erts_change_message_queue_management),
    // OTP-29.1.1.
    pub(crate) fn erts_change_message_queue_management(
        &mut self,
        new_state: Term,
    ) -> Result<Term, VmError> {
        let old = self.message_queue_data().to_term();
        if old == new_state {
            return Ok(old);
        }
        match new_state.as_atom() {
            Some(arinsal_term::atoms::OFF_HEAP) => {
                let scheduler = self.runtime.scheduler()?;
                let flags = &mut self.heap.abi.sig_qs.flags;
                *flags = (*flags & !SigQs::FS_ON_HEAP_MSGQ) | SigQs::FS_OFF_HEAP_MSGQ;
                if *flags & SigQs::FS_OFF_HEAP_MSGQ_CHNG == 0 {
                    self.heap
                        .abi
                        .state
                        .fetch_or(psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
                    *flags |= SigQs::FS_OFF_HEAP_MSGQ_CHNG;
                    super::message::schedule_msgq_off_heap(
                        scheduler,
                        self.self_pid().expect("process changing its message queue"),
                    );
                }
            }
            Some(arinsal_term::atoms::ON_HEAP) => {
                let scheduler = self.runtime.scheduler()?;
                let probe = *self
                    .signal_probe()
                    .expect("process changing its message queue");
                let flags = &mut self.heap.abi.sig_qs.flags;
                probe.set_on_heap_msgq(scheduler, flags);
                if *flags & SigQs::FS_OFF_HEAP_MSGQ_CHNG == 0 {
                    self.heap
                        .abi
                        .state
                        .fetch_and(!psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
                }
            }
            _ => return Err(crate::natives::sys::badarg()),
        }
        Ok(old)
    }

    pub(super) fn sender_off_heap_msgq(&self) -> bool {
        self.heap.abi.state.load(Ordering::Relaxed) & psflg::OFF_HEAP_MSGQ != 0
    }
}

/// Outcome of [`Process::receive_helper`] (`*msgpp` / `*get_outp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiveHelper {
    /// A message is available at the save pointer.
    Message,
    /// No message in any queue: continue to the wait instruction.
    Wait,
    /// Out of reductions: yield and rerun `loop_rec`.
    Yield,
    /// A handled exit signal made the process exiting: it schedules out to terminate at
    /// `c_p->i = beam_exit`.
    Exiting,
}

impl Process {
    /// Stretch the limit by up to 100 reductions, to at most `abs_lim`, when `receive` has no
    /// message to inspect and handling more signals may make one available.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7181-7250 (stretch_limit), OTP-29.1.1.
    pub(super) fn stretch_limit(
        inbox: &MessageQueue,
        abs_lim: i32,
        limit: &mut i32,
        cont: SaveField,
        tracing: Option<SaveField>,
        mut in_msgq: bool,
    ) -> bool {
        if abs_lim == *limit {
            return false;
        }
        let entries = &inbox.entries;
        let mut field = entries.save_field();
        let last = entries.last_field();
        if field == last {
            field = cont;
            in_msgq = false;
        }
        while let Some(tag) = entries.tag_at(field) {
            if !in_msgq || tracing == Some(field) {
                *limit = (*limit + SIG_REDS_CNT_FACTOR * 100).min(abs_lim);
                return true;
            }
            if !arinsal_term::message::sigtag::is_signal(tag) {
                return false;
            }
            field = entries.next_of(field).expect("a marker node");
            if field == last {
                field = cont;
                in_msgq = false;
            }
        }
        false
    }

    /// The receive helper `loop_rec` runs at the end of the message queue: fetch the outer
    /// queue and handle signals until a message is available at the save pointer, the queues
    /// are empty, or `fcalls` run out. Returns the reductions consumed. An exit signal that
    /// makes the process exiting ends it with `Exiting`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7729-7860
    // (erts_proc_sig_receive_helper), OTP-29.1.1.
    pub(crate) fn receive_helper(&mut self, fcalls: i32) -> (i32, ReceiveHelper) {
        match self.receive_helper_signals(fcalls) {
            Ok(result) => result,
            // erts' signal handling cannot fail; here a handler's failure (a heap term it
            // could not build) is the reason the process exits with, through the one exit
            // path an incoming signal takes: erts_set_self_exiting, then `jmp c_p->i`
            // (beam_exit) once the process schedules out.
            // A dirty system task or a yield asked for by a handler leaves the process
            // runnable: its state bits send it on at schedule-out.
            Err(VmError::Dirty(_) | VmError::Yield) => (0, ReceiveHelper::Yield),
            Err(error) => {
                let reason = super::exit::exit_reason_from(self, &error);
                Self::with_current_ctx(self, |process, ctx| {
                    process.erts_set_self_exiting(ctx, reason);
                });
                self.heap.abi.flags &= !arinsal_term::pflags::F_DELAY_GC;
                self.heap.abi.arity = 0;
                self.heap.abi.current = std::ptr::null();
                (0, ReceiveHelper::Exiting)
            }
        }
    }

    /// `f` on `c_p` and the run context of the scheduler it runs on (`erts_proc_sched_data`),
    /// for the parts of the helper that handle signals.
    #[inline(never)]
    fn with_current_ctx<R>(
        c_p: &mut Self,
        f: impl FnOnce(&mut Self, &mut arinsal_sched::RunCtx<'_, crate::Process>) -> R,
    ) -> R {
        arinsal_sched::erts_proc_sched_data(c_p, |c_p, esdp| {
            arinsal_sched::RunCtx::with_current(esdp, |ctx| f(c_p, ctx))
        })
        .flatten()
        .expect("the helper runs on the scheduler's current process")
    }

    fn receive_helper_signals(&mut self, fcalls: i32) -> Result<(i32, ReceiveHelper), VmError> {
        // `neg_o_reds` is nonzero only while saving calls (`save_calls`).
        let mut left_reds = fcalls;
        let mut consumed_reds = 0;
        loop {
            if self.sig_cont_empty() {
                consumed_reds += 4;
                left_reds -= 4;
                // No signal was queued: the msgq lock stays held for the wait instruction
                // the receive continues at (ERTS_PROC_LOCKS_MSG_RECEIVE).
                if self.probe_fetch_signals_receive() {
                    return Ok((consumed_reds, ReceiveHelper::Wait));
                }
                // Messages may have been moved directly to the message queue.
                if self.inbox.peek().is_some() {
                    return Ok((consumed_reds, ReceiveHelper::Message));
                }
                if left_reds <= 0 {
                    break;
                }
                // The fetched signals all went away while moved (messages to an inactive
                // alias): fetch again, under the lock.
                if self.sig_cont_empty() {
                    continue;
                }
            }
            // At least the preferred amount of reductions.
            let mut reds = SIG_HANDLE_REDS_MAX_PREFERED;
            let max_reds = left_reds.max(reds);
            // The run context the signal handlers take is built only here, where signals are
            // handled (erts passes `c_p` and reads `esdp` through it).
            let exiting = Self::with_current_ctx(self, |process, ctx| {
                let mut state = ctx.proc_state().load(Ordering::Relaxed);
                crate::proc_create::raw::handle_incoming(
                    process, ctx, &mut state, &mut reds, max_reds, true,
                );
                state & arinsal_sched::psflg::EXITING != 0
            });
            consumed_reds += reds;
            left_reds -= reds;
            // erl_proc_sig_queue.c:7826-7846: exited by an incoming signal, the process must
            // schedule out in order to terminate.
            if exiting {
                self.heap.abi.flags &= !arinsal_term::pflags::F_DELAY_GC;
                self.heap.abi.arity = 0;
                self.heap.abi.current = std::ptr::null();
                return Ok((consumed_reds, ReceiveHelper::Exiting));
            }
            if self.inbox.peek().is_some() {
                return Ok((consumed_reds, ReceiveHelper::Message));
            }
            if left_reds <= 0 {
                break;
            }
        }
        Ok((consumed_reds, ReceiveHelper::Yield))
    }

    /// A message sent through an alias is handled only while the alias is active, and a
    /// `reply` alias is deactivated by the first one. `None` drops the message; otherwise
    /// whether the alias is a priority alias, and whether this message deactivated it (its
    /// priority item is deleted once the message is in the queue).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_alias_message, ERTS_ALIAS_ONCE),
    // OTP-29.1.1.
    pub(super) fn alias_message_accepted(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        alias: Term,
    ) -> Option<(bool, bool)> {
        use crate::monitor_link::{node_flag, node_type};

        if alias == Term::NIL {
            return Some((false, false));
        }
        let mut origin = match self.monitors.remove_if(alias, |flags| {
            flags & (node_flag::STATE_ALIAS_MASK | node_flag::SPAWN_PENDING)
                == node_flag::STATE_ALIAS_ONCE
        }) {
            Ok(Some(origin)) => origin,
            Ok(None) => return None,
            Err(flags) => {
                if flags & node_flag::STATE_ALIAS_MASK == 0 || flags & node_flag::SPAWN_PENDING != 0
                {
                    return None;
                }
                return Some((flags & node_flag::PRIO_ALIAS != 0, false));
            }
        };
        let flags = origin.view().flags();
        let priority = flags & node_flag::PRIO_ALIAS != 0;
        origin.view_mut().update_flags(
            0,
            node_flag::STATE_ALIAS_MASK | node_flag::PRIO_ALIAS | node_flag::PRIO_ML,
        );
        if flags & node_flag::PRIO_ML != 0 {
            Self::prio_item_deleted(
                &mut self.inbox,
                &mut self.psd,
                &mut self.heap.abi.sig_qs.recv_mrk_blk,
                crate::receive::PrioItemType::Monitor,
            );
        }
        match flags & node_flag::TYPE_MASK {
            node_type::MONITOR_PROC => {
                crate::signals::erts_proc_sig_send_demonitor(ctx.esdp(), ctx.pid(), origin);
            }
            node_type::MONITOR_PORT => {
                let port = origin.view().other();
                crate::port::demonitor_port(self, ctx.pid(), port, origin);
            }
            node_type::MONITOR_DIST_PROC => {
                crate::dist::demonitor_remote(self.runtime, ctx.pid(), origin);
            }
            _ => {}
        }
        Some((priority, priority))
    }

    /// Check alias state for an exit signal without applying `handle_alias_message`'s
    /// reply-once deactivation.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4632-4660 (handle_exit_signal),
    // OTP-29.1.1.
    pub(super) fn alias_exit_accepted(&self, alias: Term) -> Option<bool> {
        use crate::monitor_link::node_flag;

        let flags = self.monitors.get(alias)?.flags();
        if flags & node_flag::STATE_ALIAS_MASK == 0 || flags & node_flag::SPAWN_PENDING != 0 {
            return None;
        }
        Some(flags & node_flag::PRIO_ALIAS != 0)
    }

    /// Resolve the alias and turn the queued alternative-action signal into a message.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6020-6220 (handle_altact_msg), OTP-29.1.1.
    pub(super) fn handle_altact_msg(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        signal: MessageNodePtr,
        next: SaveField,
        traced: bool,
    ) -> i32 {
        let event = MessageNode::value_of(signal).expect("queued alternative-action message");
        let Payload::Message(message, _) = &event.payload else {
            unreachable!("the alternative-action signal holds a message");
        };
        let alias = message.alias;
        let priority = message.is_priority();
        let Some((alias_priority, prio_alias_deactivated)) =
            self.alias_message_accepted(ctx, alias)
        else {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 2;
        };

        let mut cnt = 1;
        let event = MessageNode::value_mut_of(signal).expect("queued alternative-action message");
        queued_mut(event).alias = Term::NIL;
        if priority && alias_priority {
            let mut node = self.sig_cont_mut().remove_nm_sig(signal, None);
            let message = queued_mut(&mut node);
            // erl_proc_sig_queue.c:6191-6196: decode a priority message before insertion.
            if message.is_external() {
                cnt = 50;
                if !erts_proc_sig_decode_dist(Some(self.runtime), message, true) {
                    if prio_alias_deactivated {
                        Self::prio_item_deleted(
                            &mut self.inbox,
                            &mut self.psd,
                            &mut self.heap.abi.sig_qs.recv_mrk_blk,
                            crate::receive::PrioItemType::Alias,
                        );
                    }
                    return cnt;
                }
            }
            let (_, cost) = self.convert_prepared_signal(ctx, next, node, true, traced);
            cnt += cost;
        } else {
            if priority {
                let event =
                    MessageNode::value_mut_of(signal).expect("queued alternative-action message");
                queued_mut(event).priority = false;
            }
            self.sig_cont_mut()
                .convert_prepared_sig_to_msg(signal, traced);
            if !traced {
                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                    &mut self.psd,
                    &mut self.inbox,
                    self.runtime,
                    self.heap.abi.self_pid,
                );
            }
        }
        // The queue stays installed until the message has been inserted.
        if prio_alias_deactivated {
            Self::prio_item_deleted(
                &mut self.inbox,
                &mut self.psd,
                &mut self.heap.abi.sig_qs.recv_mrk_blk,
                crate::receive::PrioItemType::Alias,
            );
        }
        Self::erts_proc_notify_new_message(ctx);
        cnt
    }
}
