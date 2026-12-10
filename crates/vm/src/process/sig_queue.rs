//! Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use super::*;
use arinsal_term::message::sigtag;

pub(crate) mod adj_msgq;
pub(crate) mod debug;
pub(crate) mod raw;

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
pub(crate) fn clear_seq_trace_token(node: MessageNodePtr) {
    use arinsal_term::message::sigtag;

    if let Some(message) = MessageNode::message_mut_of(node) {
        // ERTS_CLEAR_SEQ_TOKEN of a message: `ERL_MESSAGE_TOKEN(mp)`, word 3 of its node.
        message.token = Term::NIL;
        return;
    }
    let tag = MessageNode::tag_of(node);
    if sigtag::is_gen_exit(tag) {
        MessageNode::gen_exit_fragment_of(node).clear_exit_signal_token(tag);
    } else if sigtag::is_dist_spawn_reply(tag) {
        MessageNode::clear_dist_spawn_reply_token_of(node);
    } else {
        MessageNode::clear_altact_seq_token_of(node);
    }
}

/// `data.attached = ERTS_MSG_COMBINED_HFRAG`, `ERL_MESSAGE_TERM(sig) = msg` and
/// `ERL_MESSAGE_TOKEN(sig)` of a GEN_EXIT signal of `tag` converted into a message: the token
/// of its `ErtsSeqTokenExitSignalData`, `NIL` without one.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_exit_signal,
// convert_prepared_sig_to_msg_attached), OTP-29.1.1.
pub(super) fn gen_exit_message_words(
    signal: MessageNodePtr,
    tag: usize,
    msg: Term,
) -> MessageWords {
    MessageWords {
        data: Some(MessageData::combined()),
        term: msg,
        token: MessageNode::gen_exit_fragment_of(signal).exit_signal_token(tag),
    }
}

impl Process {}

impl crate::CP<'_> {
    /// Clear tokens in `sig_qs.first` and `sig_qs.cont` under MAIN and MSGQ.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_clear_seq_trace_tokens),
    // OTP-29.1.1.
    pub(crate) fn erts_proc_sig_clear_seq_trace_tokens(&mut self) {
        self.msgq()
            .iter_mut()
            .for_each(|message| message.token = Term::NIL);
        for node in self.sig_cont_mut().nodes() {
            clear_seq_trace_token(node);
        }
    }

    /// Keep a converted ordinary message at its signal position, or put a priority message
    /// at the priority queue's end marker and trace it there.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3804-3890 (convert_to_msg) and
    // insert_prepared_prio_msg_attached, OTP-29.1.1.
    pub(super) fn convert_prepared_signal(
        &mut self,
        next: SaveField,
        mut node: MessageNode,
        priority: bool,
        traced: bool,
    ) -> (SaveField, i32) {
        debug_assert!(node.is_message());
        if priority {
            let from = node.from();
            let (field, term, cnt) = self.insert_prio_message(node);
            if traced {
                crate::trace::trace_receive(self.process(), from, term);
            }
            let (heap, _, psd) = self.rootset_mut();
            crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                psd,
                &mut heap.abi.sig_qs,
                heap.abi
                    .common
                    .id
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
            (field, cnt)
        } else {
            self.sig_cont_mut()
                .insert_converted_message(next, node, traced);
            if !traced {
                let (heap, _, psd) = self.rootset_mut();
                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                    psd,
                    &mut heap.abi.sig_qs,
                    heap.abi
                        .common
                        .id
                        .load(std::sync::atomic::Ordering::Relaxed),
                );
            }
            (next, 0)
        }
    }

    /// Restore the prepared message at its queue position or insert it in the priority queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_prepared_sig_to_msg,
    // insert_prepared_prio_msg), OTP-29.1.1.
    pub(super) fn convert_prepared_exit_signal(
        &mut self,
        next: SaveField,
        signal: MessageNodePtr,
        words: MessageWords,
        priority: bool,
        traced: bool,
    ) -> (SaveField, i32) {
        if priority {
            let mut node = self.sig_cont_mut().remove_nm_sig(signal, None);
            node.convert_to_message(words);
            self.convert_prepared_signal(next, node, true, traced)
        } else {
            self.sig_cont_mut()
                .convert_prepared_sig_to_msg(signal, words, traced);
            if !traced {
                let (heap, _, psd) = self.rootset_mut();
                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                    psd,
                    &mut heap.abi.sig_qs,
                    heap.abi
                        .common
                        .id
                        .load(std::sync::atomic::Ordering::Relaxed),
                );
            }
            (next, 0)
        }
    }

    /// Trace the ordinary messages up to the next non-message signal. `true` means this
    /// batch exhausted the receive tracing budget.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8634 (handle_msg_tracing), OTP-29.1.1.
    fn handle_msg_tracing(&mut self, cursor: &mut SaveField) -> bool {
        if self.sig_cont_mut().handled_marker_at(*cursor) {
            *cursor = self.msgq().next_of(*cursor).expect("queued marker");
        }
        let mut cnt = 0;
        while let Some(tag) = self.msgq().tag_at(*cursor) {
            if sigtag::is_signal(tag) {
                break;
            }
            if cnt > 200 {
                return true;
            }
            self.sig_cont_mut().change_mlenoffs(-1);
            let from = self.msgq().from_at(*cursor);
            let msgp = self
                .msgq()
                .node_at(*cursor)
                .expect("the private-queue cursor names a message");
            let decoded = if MessageNode::message_words_of(msgp).is_external() {
                cnt += 50;
                super::message::erts_proc_sig_decode_dist(msgp, false)
            } else {
                true
            };
            let term = decoded.then(|| (MessageNode::message_words_of(msgp).term, from));
            if let Some((term, from)) = term {
                self.sig_cont_mut().account_traced_message();
                let (heap, _, psd) = self.rootset_mut();
                crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                    psd,
                    &mut heap.abi.sig_qs,
                    heap.abi
                        .common
                        .id
                        .load(std::sync::atomic::Ordering::Relaxed),
                );
                crate::trace::trace_receive(self.process(), from, term);
                *cursor = self.msgq().next_of(*cursor).expect("queued message");
                cnt += 1;
            } else {
                self.sig_cont_mut().remove_message(*cursor);
            }
        }
        false
    }

    /// Handle one non-message signal; returns its reduction count (`cnt`) in units of
    /// 1/`ERTS_SIG_REDS_CNT_FACTOR` reduction, without the `cnt++` every signal costs.
    // Port of the signal cases of erts/emulator/beam/erl_proc_sig_queue.c:6336-6968
    // (erts_proc_sig_handle_incoming), OTP-29.1.1.
    fn handle_signal(
        &mut self,
        esdp: &ErtsSchedulerData,
        signal: Signal,
        next: SaveField,
        traced: bool,
    ) -> i32 {
        match signal {
            // Port of erl_bif_info.c:4998-5022 (proc_sig_block), OTP-29.1.1.
            crate::Signal::ProcSigBlock(milliseconds) => {
                if milliseconds > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(milliseconds as u64));
                }
                0
            }
            crate::Signal::SyncSuspend => {
                unreachable!("sync suspend is handled with its owning fragment")
            }
            crate::Signal::Monitor { half } => {
                let (monitors, lt_monitors) = self.monitor_trees_mut();
                crate::Process::insert_target_process_monitor_half(monitors, lt_monitors, half);
                2
            }
            crate::Signal::DistDemonitor(_) => {
                unreachable!("distributed demonitor is handled with its owning fragment")
            }
            crate::Signal::DemonitorOrigin(origin) => {
                let kind = origin.view().kind();
                let (monitors, lt_monitors) = self.monitor_trees_mut();
                crate::Process::remove_demonitored_target_half(monitors, lt_monitors, origin, kind)
            }
            crate::Signal::MonitorDownHalf { half, .. } => {
                self.handle_monitor_down_half(next, half, traced)
            }
            crate::Signal::ProcessInfo(request) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:6794
                // (ERTS_SIG_Q_OP_PROCESS_INFO, handle_process_info at :5312, which costs at
                // least 8), OTP-29.1.1.
                crate::natives::proc::handle_process_info(self, esdp, request)
            }
            crate::Signal::GroupLeader(request) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:6778 (ERTS_SIG_Q_OP_GROUP_LEADER).
                crate::signals::handle_group_leader(self, esdp, request);
                1
            }
            crate::Signal::PersistentMonitorMessage { .. } => {
                unreachable!("persistent monitor messages are converted in their queue node")
            }
            crate::Signal::Rpc(_) => {
                unreachable!("rpc signals are handled with the loop's cnt and limit")
            }
            crate::Signal::DistLink(shared) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_LINK,
                // ERTS_LNK_TYPE_DIST_PROC), OTP-29.1.1: a duplicate takes its dist half out of
                // the connection.
                if let Some(link) = crate::dist::DistLinkHalf::take(&shared) {
                    let remote = link.view().external_pid();
                    match self.links_mut().lookup_insert(link) {
                        Ok(()) => {
                            if let Some(remote) = remote {
                                self.trace_link_signal(arinsal_term::atoms::GETTING_LINKED, remote);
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
            crate::Signal::DistUnlink(op) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK,
                // ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
                let mut cnt = 0;
                let remote = op.remote.term();
                let active = self
                    .links_mut()
                    .get_external(remote)
                    .is_some_and(|link| link.unlinking() == 0);
                if active && let Some(link) = self.links_mut().remove_external(remote) {
                    // erl_proc_sig_queue.c:6680-6684: a priority link is a priority item.
                    if link.view().is_priority() {
                        self.prio_item_deleted(crate::receive::PrioItemType::Link);
                    }
                    let deleted = link.dist_delete_other();
                    link.release_external(deleted);
                    cnt += 8;
                    self.trace_link_signal(arinsal_term::atoms::GETTING_UNLINKED, remote);
                }
                crate::dist::reply_dist_unlink_ack(&op);
                cnt + 1
            }
            crate::Signal::DistUnlinkAck(op) => {
                // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK_ACK,
                // ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
                let remote = op.remote.term();
                if self
                    .links_mut()
                    .get_external(remote)
                    .is_some_and(|link| link.unlinking() == op.id)
                    && let Some(link) = self.links_mut().remove_external(remote)
                {
                    let deleted = link.dist_delete_other();
                    link.release_external(deleted);
                    8
                } else {
                    0
                }
            }
            crate::Signal::Unlink { .. } | crate::Signal::UnlinkAckSignal { .. } => {
                unreachable!("a local unlink operation is handled from its signal node")
            }
            crate::Signal::Link | crate::Signal::TraceChangeState(_) => {
                unreachable!("local links and tracer changes are handled from their signal nodes")
            }
            crate::Signal::LiteralAreaCopy(_) | crate::Signal::MoveMsgqOffHeap(_) => {
                unreachable!("queue adjustments are handled from their signal nodes")
            }
            crate::Signal::NifSelect => {
                unreachable!("NIF select signals are converted with their inline fragment")
            }
            crate::Signal::Flush => {
                unreachable!("FLUSH is handled in handle_incoming before handle_signal")
            }
        }
    }

    /// Create the link and monitor of a distributed spawn and queue its reply message, as one
    /// signal. Returns the reduction count including the signal itself.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:5690 (handle_dist_spawn_reply), OTP-29.1.1.
    fn handle_dist_spawn_reply(&mut self, signal: MessageNodePtr, traced: bool) -> i32 {
        use crate::monitor_link::node_flag;
        let data = MessageNode::dist_spawn_reply_data_of(signal);
        let (id, result, message) = (data.reference, data.result, data.message);
        let mut cnt = 1;
        let Some(mut omon) = self
            .monitors_mut()
            .get_mut(id)
            .filter(|omon| omon.info().spawn_pending())
        else {
            if let Some(link) = MessageNode::take_dist_spawn_reply_link_of(signal) {
                let deleted = link.dist_delete_other();
                link.release_external(deleted);
            }
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return cnt + 1;
        };
        let flags = omon.info().flags();
        let (tag, tag_hfrag) = omon.take_spawn_reply_tag();
        MessageNode::patch_dist_spawn_reply_tag_of(signal, tag);
        let link = MessageNode::take_dist_spawn_reply_link_of(signal);
        let mut convert_to_message = true;
        let adjust_monitor;
        if result.as_atom().is_some() {
            // Spawn error; the distribution code created no link. Delete the monitor.
            debug_assert!(link.is_none());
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
            let dist = omon
                .info()
                .dist_target()
                .expect("a pending spawn has a distribution monitor")
                .dist()
                .clone();
            if let Some(link) = link {
                let deleted = link.dist_delete_other();
                link.release_external(deleted);
            }
            crate::dist::spawn_reply_abandoned(self, &dist, result);
            adjust_monitor = false;
            convert_to_message = false;
        } else {
            if flags & node_flag::SPAWN_NO_SMSG != 0 {
                convert_to_message = false;
            }
            let linked = link.is_some();
            // The monitor half is updated before the link is inserted (erts does it after):
            // `omon` borrows the monitor tree of `c_p`, and nothing observes the order.
            adjust_monitor = flags & node_flag::SPAWN_MONITOR != 0;
            if adjust_monitor {
                // Port of erl_proc_sig_queue.c:5848-5875 (handle_dist_spawn_reply),
                // OTP-29.1.1. DOWN reads the child pid from the origin half after
                // the pending monitor becomes an ordinary monitor.
                omon.update_flags(0, node_flag::SPAWNS);
                omon.info().set_item(result);
                cnt += 2;
            }
            if let Some(mut link) = link {
                cnt += 1;
                let link_priority = flags & node_flag::SPAWN_LINK_PRIO != 0;
                if link_priority {
                    link.view_mut().set_priority(true);
                }
                self.links_mut().insert(link);
                if link_priority {
                    self.prio_item_added(crate::receive::PrioItemType::Link);
                }
            }
            // `linking(c_p, result)`: emitted after the monitor half is updated, which nothing
            // observes in between, so the borrow of the monitor tree has ended.
            if linked {
                crate::trace::trace_proc(self.process(), arinsal_term::atoms::LINK, &[result]);
            }
        }
        if !adjust_monitor {
            // Delete monitor; either spawn error or no monitor requested.
            let mut omon = self
                .monitors_mut()
                .remove(id)
                .expect("pending spawn monitor");
            omon.view_mut().update_flags(0, node_flag::SPAWNS);
            crate::dist::release_origin(omon);
            cnt += 2;
        }
        if convert_to_message {
            let token = MessageNode::dist_spawn_reply_token_of(signal);
            self.sig_cont_mut().convert_prepared_sig_to_msg(
                signal,
                MessageWords {
                    data: Some(MessageData::combined()),
                    term: message,
                    token,
                },
                traced,
            );
            if let Some(fragment) = tag_hfrag {
                MessageNode::attach_dist_spawn_reply_tag_of(signal, fragment);
            }
            self.proc_ptr()
                .erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
        } else {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
        }
        cnt
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_suspend), OTP-29.1.1.
    fn handle_suspend(
        &mut self,
        monitor: std::ptr::NonNull<crate::monitor_link::ProcessSuspendMonitor>,
        yield_: &mut bool,
    ) {
        use crate::monitor_link::raw;
        use crate::proc_create::raw::{init_pending_suspend, pending_suspend};
        if self.heap().abi.state.load(Ordering::Relaxed) & crate::psflg::DIRTY_RUNNING == 0 {
            crate::suspend::activate(self, raw::suspend_state(monitor));
            *yield_ = true;
        } else {
            if pending_suspend(self.psd_mut()).is_none() {
                init_pending_suspend(self.psd_mut());
            }
            let pending = pending_suspend(self.psd_mut()).expect("pending dirty suspend");
            raw::push_pending_suspend(&mut pending.mon, monitor);
        }
    }

    /// Handle an exit signal (`ERTS_SIG_Q_TYPE_GEN_EXIT` with `ERTS_SIG_Q_OP_EXIT` or
    /// `ERTS_SIG_Q_OP_EXIT_LINKED`) whose prepared tuple and reason are in its fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_exit_signal), OTP-29.1.1.
    fn handle_exit_signal(
        &mut self,
        next: SaveField,
        signal: MessageNodePtr,
        tag: usize,
        traced: bool,
    ) -> (i32, bool) {
        use arinsal_term::message::sigtag;
        let op = sigtag::op(tag);
        let extra = sigtag::xtra(tag);
        let data = super::message::exit_signal_data(&MessageNode::gen_exit_fragment_of(signal));
        let from = data.from;
        let mut prio = false;
        let mut prio_link_removed = false;
        let mut ignore = false;
        let mut linked = false;
        if extra & sigtag::ALTACT_ALIAS != 0 {
            match self.process().alias_exit_accepted(data.reference) {
                // Not an active alias...
                None => ignore = true,
                Some(prio_alias) => prio = extra & sigtag::ALTACT_PRIO != 0 && prio_alias,
            }
        } else if op == sigtag::OP_EXIT_LINKED {
            let link = if from.is_pointer() {
                if let Some(id) = data.connection_id()
                    && self
                        .process()
                        .links()
                        .get_external(from)
                        .is_some_and(|link| {
                            link.external_dist()
                                .is_some_and(|dist| dist.connection_id != id)
                        })
                {
                    // The exit is due to the loss of a connection the current link was not
                    // set up on: the link is left unaffected and the signal dropped.
                    None
                } else {
                    self.links_mut().remove_external(from)
                }
            } else {
                self.links_mut().remove(from)
            };
            match link {
                // No longer active.
                None => ignore = true,
                Some(link) => {
                    let view = link.view();
                    linked = view.unlinking() == 0;
                    ignore = !linked;
                    if view.is_priority() {
                        prio_link_removed = true;
                        prio = linked;
                    }
                    if view.is_external() {
                        let deleted = link.dist_delete_other();
                        link.release_external(deleted);
                    } else {
                        drop(link);
                    }
                }
            }
        }

        let mut reason = data.reason;
        let mut message = data.message;
        if !ignore && reason.is_non_value() {
            // This GEN_EXIT was received from another node, decode the exit reason.
            let decoded = super::message::erts_proc_sig_decode_dist_exit(
                tag,
                MessageNode::gen_exit_fragment_of(signal),
            );
            if decoded {
                let data =
                    super::message::exit_signal_data(&MessageNode::gen_exit_fragment_of(signal));
                (reason, message) = (data.reason, data.message);
            } else {
                // Bad distribution message; remove it from queue...
                ignore = true;
            }
        }

        let kill = Term::atom(arinsal_term::atoms::KILL);
        let mut cnt = 1;
        let mut exit = false;
        let mut converted = false;
        if !ignore {
            if (op != sigtag::OP_EXIT || reason != kill) && self.process().trap_exit() {
                let words = gen_exit_message_words(signal, tag, message);
                let (_, cost) =
                    self.convert_prepared_exit_signal(next, signal, words, prio, traced);
                cnt += cost;
                converted = true;
            } else if reason == Term::atom(arinsal_term::atoms::NORMAL) && !data.normal_kills() {
                // Ignore it...
                ignore = true;
            } else {
                // Terminate...
                exit = true;
                if op == sigtag::OP_EXIT && reason == kill {
                    reason = Term::atom(arinsal_term::atoms::KILLED);
                }
            }
        }

        if ignore || exit {
            if exit {
                // `data.attached = ERTS_MSG_COMBINED_HFRAG`, `ERL_MESSAGE_TERM(sig) =
                // xsigd->message`, erts_save_message_in_proc.
                let words = gen_exit_message_words(signal, tag, message);
                let mut node = self.sig_cont_mut().remove_nm_sig(signal, None);
                node.convert_to_message(words);
                self.erts_save_message_in_proc(node);
                self.erts_set_self_exiting(reason);
                cnt += 1;
            } else {
                // destroy
                drop(self.sig_cont_mut().remove_nm_sig(signal, None));
                cnt += 1;
            }
        }

        if !exit {
            if converted {
                self.proc_ptr()
                    .erts_proc_notify_new_message(crate::process_lock::ERTS_PROC_LOCK_MAIN);
            }
            if linked {
                self.trace_link_signal(arinsal_term::atoms::GETTING_UNLINKED, from);
            }
        }

        if prio_link_removed {
            // After the message is inserted, so that the prio queue is still installed for it.
            self.prio_item_deleted(crate::receive::PrioItemType::Link);
        }
        (cnt, exit)
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (linking, getting_linked,
    // getting_unlinked), OTP-29.1.1.
    fn trace_link_signal(&mut self, operation: arinsal_term::Atom, peer: Term) {
        crate::trace::trace_proc(self.process(), operation, &[peer]);
    }

    /// Insert a flush signal and set `FS_FLUSHING_SIGS`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3520-3560
    // (`erts_proc_sig_init_flush_signals`), OTP-29.1.1.
    pub(crate) fn erts_proc_sig_init_flush_signals(&mut self, flags: i32, from: Term) {
        debug_assert!(
            self.heap().abi.sig_qs.flags
                & (crate::receive::FS_FLUSHING_SIGS | crate::receive::FS_FLUSHED_SIGS)
                == 0
        );
        // `proc_queue_signal(NULL, id, ..)`: the flush is queued as sent by `id` (a pid or a
        // port), which selects the outer-queue buffer slot.
        let (from_id, force_flush, slot) = match flags {
            ERTS_PROC_SIG_FLUSH_FLG_FROM_ALL => (
                Term::from(
                    self.process()
                        .self_pid()
                        .expect("a running process has a pid"),
                ),
                true,
                None,
            ),
            ERTS_PROC_SIG_FLUSH_FLG_FROM_ID => (from, false, None),
            _ => {
                self.set_gc_enabled(false);
                crate::proc_create::raw::fetch_signals(self);
                self.heap_mut().abi.sig_qs.flags |= crate::receive::FS_FLUSHING_SIGS;
                return;
            }
        };
        self.process()
            .queue_self_flush(from_id, force_flush, slot)
            .expect("Failed to send flush signal to ourselves");
        self.set_gc_enabled(false);
        crate::proc_create::raw::fetch_signals(self);
        self.heap_mut().abi.sig_qs.flags |= crate::receive::FS_FLUSHING_SIGS;
    }

    /// Flush signals the caller may have sent to itself before gathering `process_info`.
    // Port of erts/emulator/beam/erl_bif_info.c:1198-1271 (`pi_maybe_flush_signals`),
    // OTP-29.1.1.
    pub(crate) fn pi_maybe_flush_signals(&mut self) -> FlushSignals {
        use crate::receive::{FS_FLUSHED_SIGS, FS_FLUSHING_SIGS};
        let flags = self.heap().abi.sig_qs.flags;
        if flags & FS_FLUSHED_SIGS != 0 {
            debug_assert!(flags & FS_FLUSHING_SIGS != 0);
            self.heap_mut().abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
            self.set_gc_enabled(true);
            return FlushSignals::Done;
        }
        let state = self.heap().abi.state.load(Ordering::Relaxed);
        let start_flush = flags & FS_FLUSHING_SIGS == 0;
        if start_flush && !self.proc_ptr().maybe_self_sigs() {
            if state & crate::psflg::MSG_SIG_IN_Q != 0 {
                crate::proc_create::raw::fetch_signals(self);
            }
            return FlushSignals::Done;
        }
        let mut state = state;
        if start_flush {
            let id = Term::from(
                self.process()
                    .self_pid()
                    .expect("a running process has a pid"),
            );
            self.erts_proc_sig_init_flush_signals(ERTS_PROC_SIG_FLUSH_FLG_FROM_ID, id);
            if self.heap().abi.sig_qs.flags & FS_FLUSHED_SIGS != 0 {
                self.heap_mut().abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return FlushSignals::Done;
            }
        }
        debug_assert!(self.heap().abi.sig_qs.flags & FS_FLUSHING_SIGS != 0);
        let mut reds_left = self.heap().abi.fcalls;
        loop {
            let mut sreds = reds_left;
            let max = sreds;
            crate::proc_create::raw::handle_incoming(
                self.as_ptr(),
                &mut state,
                &mut sreds,
                max,
                true,
            );
            crate::natives::bif::bump_reds(self, sreds);
            if state & crate::psflg::EXITING != 0 {
                return FlushSignals::Exiting;
            }
            if self.heap().abi.sig_qs.flags & FS_FLUSHED_SIGS != 0 {
                self.heap_mut().abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return FlushSignals::Done;
            }
            reds_left -= sreds;
            if reds_left <= 0 {
                return FlushSignals::Yield;
            }
        }
    }

    /// `bif_handle_signals_return/2`: flush signals from `from` then return `value`.
    // Port of erts/emulator/beam/bif.c:5452-5498 (`bif_handle_signals_return`), OTP-29.1.1.
    pub(crate) fn bif_handle_signals_return(&mut self, from: Term, value: Term) -> Term {
        use crate::receive::{FS_FLUSHED_SIGS, FS_FLUSHING_SIGS};
        if self.heap().abi.sig_qs.flags & FS_FLUSHED_SIGS != 0 {
            debug_assert!(self.heap().abi.sig_qs.flags & FS_FLUSHING_SIGS != 0);
            self.heap_mut().abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
            self.set_gc_enabled(true);
            return value;
        }
        if self.heap().abi.sig_qs.flags & FS_FLUSHING_SIGS == 0 {
            let flags = if from.is_pid() || from.is_port() {
                ERTS_PROC_SIG_FLUSH_FLG_FROM_ID
            } else {
                ERTS_PROC_SIG_FLUSH_FLG_FROM_ALL
            };
            self.erts_proc_sig_init_flush_signals(flags, from);
            if self.heap().abi.sig_qs.flags & FS_FLUSHED_SIGS != 0 {
                self.heap_mut().abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return value;
            }
        }
        debug_assert!(self.heap().abi.sig_qs.flags & FS_FLUSHING_SIGS != 0);
        let mut reds_left = self.heap().abi.fcalls;
        let mut state = self.heap().abi.state.load(Ordering::Relaxed);
        while reds_left > 0 {
            let mut sreds = reds_left;
            let max = sreds;
            crate::proc_create::raw::handle_incoming(
                self.as_ptr(),
                &mut state,
                &mut sreds,
                max,
                true,
            );
            crate::natives::bif::bump_reds(self, sreds);
            if state & crate::psflg::EXITING != 0 {
                return self.erts_bif_exited();
            }
            if self.heap().abi.sig_qs.flags & FS_FLUSHED_SIGS != 0 {
                self.heap_mut().abi.sig_qs.flags &= !(FS_FLUSHED_SIGS | FS_FLUSHING_SIGS);
                self.set_gc_enabled(true);
                return value;
            }
            reds_left -= sreds;
        }
        crate::bif_traps::vbump_all_reds(self);
        crate::natives::bif::handle_signals_from_return(self, from, value)
    }

    /// `ERTS_BIF_EXITED(c_p)`: leave the exit value installed by `erts_set_self_exiting`.
    // Port of erts/emulator/beam/bif.h (ERTS_BIF_EXITED), OTP-29.1.1.
    pub(crate) fn erts_bif_exited(&mut self) -> Term {
        let abi = &mut self.heap_mut().abi;
        abi.catches = 0;
        abi.exc.freason = arinsal_term::exc::EXTAG_EXIT | arinsal_term::exc::EXF_PANIC;
        Term::NON_VALUE
    }
}

impl Process {
    /// Send the received unlink operation back from a running or exiting process.
    // Port of erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK), OTP-29.1.1.
    pub(super) fn reply_unlink(
        p: &mut crate::CP<'_>,
        from: Term,
        operation: crate::monitor_link::UnlinkOp,
    ) {
        let sender = p.pid();
        if from.is_pid() {
            let ack = operation.into_ack_signal::<
                crate::proc_create::MonitorInfo,
                crate::proc_create::OriginMonitor,
                Event,
            >(sender.into());
            let _ = crate::erts_proc_sig_send_signal_node(
                p.process(),
                Pid::from_internal(from),
                ack,
                sigtag::OP_UNLINK_ACK,
            );
        } else {
            crate::port::unlink_ack(p, sender, operation);
        }
    }

    fn handle_unlink_ack_signal(
        links: &mut crate::proc_create::LinkTree,
        from: Term,
        id: u64,
    ) -> i32 {
        // Port of erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK_ACK), OTP-29.1.1.
        if links
            .delete_if(from, |node| node.view().unlinking() == id)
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
    sync: Option<crate::OwnedSignal<Event>>,
}

impl Drop for PendingSuspend {
    fn drop(&mut self) {
        while crate::monitor_link::raw::pop_pending_suspend(&mut self.mon).is_some() {}
        while crate::OwnedSignal::pop_pending(&mut self.sync).is_some() {}
    }
}

impl Process {}

impl Process {}

/// `func` of an `ErtsProcSigRPC`: runs in the receiving process `c_p` with `arg`. `redsp` is
/// `NULL` for a direct call; on entry it holds the reductions left, on return the reductions
/// used (negative to force a yield). A non-immediate result lives in `*bpp`, or on `c_p`'s heap
/// for a direct call (`bpp == NULL`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:213 (ErtsProcSigRPC.func), OTP-29.1.1.
pub(crate) type RpcFunc = fn(
    *mut Process,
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
    /// The `ErtsProcSysTask` of `sched_sig_sys_task` (erl_process.c).
    SysTask(crate::SysTask),
    /// `ErtsTraceInfoProcReq` of `trace_info_tracee` (erl_bif_trace.c).
    TraceInfo(crate::natives::erl_bif_trace::ErtsTraceInfoProcReq),
}

/// Send `func(arg)` to run in process `to`. With `reply` the result is the reference the caller
/// receives `{Ref, Result}` on, else `ok`; `None` (`THE_NON_VALUE`) when `to` is gone.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3368 (erts_proc_sig_send_rpc_request,
// erts_proc_sig_send_rpc_request_prio with prio -1), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_rpc_request(
    c_p: *mut Process,
    to: Pid,
    reply: bool,
    func: RpcFunc,
    arg: Option<RpcArg>,
) -> Option<Term> {
    erts_proc_sig_send_rpc_request_prio(c_p, to, reply, func, arg, None).ok()
}

/// [`erts_proc_sig_send_rpc_request`] elevating the target's signal handling to `prio` (`None`:
/// the caller's user priority, `prio == -1`). The signal takes `arg`; when `to` is gone the
/// signal is destroyed and `arg` is back with the caller, which still owns it in erts.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3378 (erts_proc_sig_send_rpc_request_prio),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_rpc_request_prio(
    c_p: *mut Process,
    to: Pid,
    reply: bool,
    func: RpcFunc,
    arg: Option<RpcArg>,
    prio: Option<crate::Priority>,
) -> Result<Term, Option<RpcArg>> {
    let sender = crate::CP::bif_p(c_p.cast()).proc_ptr();
    let requester = if reply {
        sender.pid().into()
    } else {
        Term::NIL
    };
    let mut rpc = raw::ProcSigRpc::new(requester, func, arg);
    let res = if reply {
        rpc.prepare_reply(c_p)
    } else {
        Term::atom(arinsal_term::atoms::OK)
    };
    let sent =
        crate::erts_proc_sig_send_signal_node(&sender, to, rpc.into_signal(), sigtag::OP_RPC);
    match sent {
        Ok(()) => {
            crate::signals::elevate_sig_handling_prio(c_p, to, prio);
            Ok(res)
        }
        Err(error) if error.error() == crate::Error::NoProcess => {
            let (_, Signal::Rpc(mut rpc)) = error.into_parts() else {
                unreachable!("the failed signal was an RPC");
            };
            let arg = rpc.take_arg();
            drop(rpc);
            if reply {
                raw::restore_rpc_save(c_p);
            }
            Err(arg)
        }
        Err(error) => {
            panic!("erts_proc_sig_send_rpc_request has no failure except NoProcess: {error}")
        }
    }
}

/// Run an unlinked RPC under MAIN. Take its reply fields only after the callback returns.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:3564 (handle_rpc), OTP-29.1.1.
fn handle_rpc(
    c_p: *mut Process,
    mut rpc: raw::ProcSigRpc,
    cnt: i32,
    limit: i32,
    yield_: &mut bool,
) -> i32 {
    let mut reds = ((limit - cnt) / SIG_REDS_CNT_FACTOR).max(1);
    let mut bp = None;
    let res = rpc.run(c_p, &mut reds, &mut bp);
    if reds < 0 {
        *yield_ = true;
        reds = -reds;
    }

    if let Some(requester) = rpc.requester() {
        let sender = crate::CP::bif_p(c_p.cast()).proc_ptr();
        crate::proc_create::raw::with_proc_sched_data(c_p, |esdp| {
            crate::erts_proc_lookup(esdp, requester, |rp| {
                let words = raw::OREF_WORDS;
                let msg =
                    Message::alloc_message_fragment(sender.pid().into(), 3 + words, true, |hp| {
                        let msg = rpc.reply(hp, res);
                        if let Some(bp) = bp {
                            hp.attach_message_buffer(bp.into_fragment());
                        }
                        msg
                    });
                let _ = crate::erts_queue_proc_message(esdp, &sender, rp.proc_ref(), 0, msg);
            });
        });
    }
    reds * SIG_REDS_CNT_FACTOR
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

/// `send_gen_exit_signal`: allocate one combined `ErtsMessage` block with the copied token,
/// `from`, reference, reason and prepared `{'EXIT', From, Reason}` /
/// `{'DOWN', Ref, Type, From, Reason}` tuple followed by `ErtsExitSignalData` (and optional
/// `ErtsDistExternal`), run sequential trace output when active, and queue via
/// `proc_queue_signal`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1627-1841 (send_gen_exit_signal), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The fields are those of send_gen_exit_signal.
fn send_gen_exit_signal(
    mut sender: Option<&mut crate::CP<'_>>,
    from_tag: Term,
    from: Term,
    from_type: Term,
    to: Term,
    op: u32,
    reason: Term,
    dist_ext: Option<crate::dist::DistInput<'_>>,
    mut reference: Term,
    token: Term,
    normal_kills: bool,
    connection_id: Option<u32>,
    prio: bool,
) {
    use arinsal_term::message::{ExitSignalData, sigtag};

    let mut extra = 0;
    let pid = if let Some(pid) = Pid::from_term(to) {
        pid
    } else {
        debug_assert!(reference == Term::NIL);
        let Some(pid_data) = to.local_pid_ref_pid_data() else {
            return;
        };
        reference = to;
        extra |= sigtag::ALTACT_ALIAS;
        Pid::from_data(pid_data)
    };
    if prio {
        extra |= sigtag::ALTACT_PRIO;
    }

    debug_assert!(reason.is_non_value() == dist_ext.is_some());
    debug_assert!(from_tag.is_immed());
    debug_assert!(
        from_type == Term::atom(arinsal_term::atoms::PROCESS)
            || from_type == Term::atom(arinsal_term::atoms::PORT)
    );

    let has_token = token != Term::NIL;
    let token_words = if has_token {
        extra |= sigtag::ALTACT_TOKEN;
        if token.is_immed() {
            0
        } else {
            size_object(token)
        }
    } else {
        0
    };

    let seq_trace = sender.is_some() && has_token;
    if seq_trace && let Some(c_p) = sender.as_deref_mut() {
        crate::seq_trace::update_serial(c_p.as_ptr());
    }

    let from_words = if from.is_immed() {
        0
    } else {
        size_object(from)
    };
    let reference_words = if reference.is_immed() {
        0
    } else {
        size_object(reference)
    };
    // `sizeof(ErtsSeqTokenExitSignalData)` with a token, else `sizeof(ErtsExitSignalData)`.
    let tag = sigtag::make_tag(op, sigtag::TYPE_GEN_EXIT, extra);
    let mut words = from_words + token_words + reference_words + ExitSignalData::words(tag);
    let reason_words = if !reason.is_non_value() {
        let reason_words = if reason.is_immed() {
            0
        } else {
            size_object(reason)
        };
        words += reason_words + if op == sigtag::OP_MONITOR_DOWN { 6 } else { 4 };
        reason_words
    } else {
        if let Some(crate::dist::DistInput::Stack(_, edep)) = &dist_ext {
            words += arinsal_term::dist_ext::erts_dist_ext_size(edep).expect("descriptor size");
        }
        0
    };

    let mut node = MessageNode::new_gen_exit(tag, words);
    node.set_from(from_tag);
    let mut heap = node.heap_fragment().expect("GEN_EXIT has a fragment");
    let s_token = if token_words == 0 {
        token
    } else {
        arinsal_term::copy_struct(token, &mut heap, token_words)
    };
    let s_from = if from_words == 0 {
        from
    } else {
        arinsal_term::copy_struct(from, &mut heap, from_words)
    };
    let s_ref = if reference_words == 0 {
        reference
    } else {
        arinsal_term::copy_struct(reference, &mut heap, reference_words)
    };
    let (s_message, s_reason) = if !reason.is_non_value() {
        let s_reason = if reason_words == 0 {
            reason
        } else {
            arinsal_term::copy_struct(reason, &mut heap, reason_words)
        };
        let s_message = if op == sigtag::OP_MONITOR_DOWN {
            TermBuilder::new(&mut heap).tuple5(
                Term::atom(arinsal_term::atoms::DOWN),
                s_ref,
                from_type,
                s_from,
                s_reason,
            )
        } else {
            TermBuilder::new(&mut heap).tuple3(
                Term::atom(arinsal_term::atoms::EXIT_2),
                s_from,
                s_reason,
            )
        };
        (s_message, s_reason)
    } else {
        (Term::NON_VALUE, Term::NON_VALUE)
    };
    heap.set_exit_signal_data(
        ExitSignalData {
            message: s_message,
            from: s_from,
            reason: s_reason,
            reference: if s_ref.is_pointer() {
                s_ref
            } else {
                ExitSignalData::link(normal_kills, connection_id)
            },
        },
        has_token.then_some(s_token),
    );
    match dist_ext {
        None => {}
        Some(crate::dist::DistInput::Stack(_, edep)) => heap.place_exit_dist_ext(
            tag,
            arinsal_external::external_dist::erts_make_dist_ext_copy(&edep),
        ),
        Some(crate::dist::DistInput::Fragmented { external, .. }) => {
            heap.set_exit_dist_ext_hfrag(external);
        }
    }

    if seq_trace && let Some(c_p) = sender.as_deref() {
        crate::seq_trace::do_seq_trace_output(c_p.process(), pid, to, s_token, s_message);
    }

    // erl_proc_sig_queue.c:1833-1840: ensure we're ordered relative to the sender process if
    // one exists, and not `from` as it may be a name instead of a pid. A signal whose order
    // key is not a pid or port (a monitored `{Name, Node}`) flushes the signal buffers.
    let sender_ref = sender.as_deref().map(|c_p| c_p.process());
    let order_by = sender_ref.map_or(from, |c_p| c_p.pid().into());
    let force_flush = !matches!(
        order_by.classify(),
        arinsal_term::TermKind::Pid | arinsal_term::TermKind::Port
    );
    let op = arinsal_term::message::sigtag::op(node.tag());
    let _ = crate::proc_queue_signal(sender_ref, order_by, pid, node, force_flush, op);
}

/// Send an `ERTS_SIG_Q_OP_EXIT` signal from `from` to `to` (internal pid or alias ref).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2515-2538 (erts_proc_sig_send_exit), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_exit(
    sender: Option<&mut crate::CP<'_>>,
    from: Term,
    to: Term,
    reason: Term,
    token: Term,
    normal_kills: bool,
    prio: bool,
) {
    debug_assert!(
        sender
            .as_deref()
            .is_none_or(|c_p| Term::from(c_p.pid()) == from)
    );
    let (from_tag, from_type) = if from.is_immed() {
        debug_assert!(from.is_pid() || from.is_port());
        let from_type = if from.is_port() {
            Term::atom(arinsal_term::atoms::PORT)
        } else {
            Term::atom(arinsal_term::atoms::PROCESS)
        };
        (from, from_type)
    } else {
        let Some(arinsal_term::Identity::Pid { node, .. }) = from.identity() else {
            unreachable!("erts_proc_sig_send_exit: external from must be a pid");
        };
        (Term::atom(node), Term::atom(arinsal_term::atoms::PROCESS))
    };
    send_gen_exit_signal(
        sender,
        from_tag,
        from,
        from_type,
        to,
        sigtag::OP_EXIT,
        reason,
        None,
        Term::NIL,
        token,
        normal_kills,
        None,
        prio,
    );
}

/// Send a distributed `ERTS_SIG_Q_OP_EXIT` signal (`DOP_EXIT2*` / `DOP_ALTACT_SIG_SEND` exit).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2541-2550 (erts_proc_sig_send_dist_exit),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_dist_exit(
    sysname: arinsal_term::Atom,
    from: Term,
    to: Term,
    dist_ext: Option<crate::dist::DistInput<'_>>,
    reason: Term,
    token: Term,
    prio: bool,
) {
    send_gen_exit_signal(
        None,
        Term::atom(sysname),
        from,
        Term::atom(arinsal_term::atoms::PROCESS),
        to,
        sigtag::OP_EXIT,
        reason,
        dist_ext,
        Term::NIL,
        token,
        false,
        None,
        prio,
    );
}

/// Send a distributed `ERTS_SIG_Q_OP_EXIT_LINKED` signal (`DOP_EXIT*`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2690-2705 (erts_proc_sig_send_dist_link_exit),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_dist_link_exit(
    sysname: arinsal_term::Atom,
    from: Term,
    to: Term,
    dist_ext: Option<crate::dist::DistInput<'_>>,
    reason: Term,
    token: Term,
) {
    send_gen_exit_signal(
        None,
        Term::atom(sysname),
        from,
        Term::atom(arinsal_term::atoms::PROCESS),
        to,
        sigtag::OP_EXIT_LINKED,
        reason,
        dist_ext,
        Term::NIL,
        token,
        false,
        None,
        false,
    );
}

/// Send a linked `noconnection` exit signal for a dropped distribution connection.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2553-2576
// (erts_proc_sig_send_link_exit_noconnection), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_link_exit_noconnection(
    from_tag: Term,
    from: Term,
    to: Term,
    connection_id: u32,
) {
    send_gen_exit_signal(
        None,
        from_tag,
        from,
        Term::atom(arinsal_term::atoms::PROCESS),
        to,
        sigtag::OP_EXIT_LINKED,
        Term::atom(arinsal_term::atoms::NOCONNECTION),
        None,
        Term::NIL,
        Term::NIL,
        false,
        Some(connection_id),
        false,
    );
}

/// Send a local linked exit signal to `to`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2579-2598 (erts_proc_sig_send_link_exit),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_link_exit_to(
    sender: Option<&mut crate::CP<'_>>,
    from: Term,
    to: Term,
    reason: Term,
    token: Term,
) {
    debug_assert!(
        sender
            .as_deref()
            .is_none_or(|c_p| Term::from(c_p.pid()) == from)
    );
    debug_assert!(from.is_pid() || from.is_port());
    let from_type = if from.is_port() {
        Term::atom(arinsal_term::atoms::PORT)
    } else {
        Term::atom(arinsal_term::atoms::PROCESS)
    };
    send_gen_exit_signal(
        sender,
        from,
        from,
        from_type,
        to,
        sigtag::OP_EXIT_LINKED,
        reason,
        None,
        Term::NIL,
        token,
        false,
        None,
        false,
    );
}

/// Send a local linked exit signal and release the link half.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2579-2598 (erts_proc_sig_send_link_exit),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_link_exit(
    sender: Option<&mut crate::CP<'_>>,
    from: Term,
    link: crate::monitor_link::Link,
    reason: Term,
    token: Term,
) {
    let to = link.view().other();
    erts_proc_sig_send_link_exit_to(sender, from, to, reason, token);
    drop(link);
}

/// Send a distributed `ERTS_SIG_Q_OP_MONITOR_DOWN` signal (`DOP_MONITOR_P_EXIT*`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2795-2811
// (erts_proc_sig_send_dist_monitor_down), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_dist_monitor_down(
    sysname: arinsal_term::Atom,
    reference: Term,
    from: Term,
    to: Term,
    dist_ext: Option<crate::dist::DistInput<'_>>,
    reason: Term,
) {
    let node = Term::atom(sysname);
    let mut heap = [0; 3];
    let monitored = if from.as_atom().is_some() {
        arinsal_term::tuple2_at(heap.as_mut_ptr(), from, node)
    } else {
        from
    };
    send_gen_exit_signal(
        None,
        node,
        monitored,
        Term::atom(arinsal_term::atoms::PROCESS),
        to,
        sigtag::OP_MONITOR_DOWN,
        reason,
        dist_ext,
        reference,
        Term::NIL,
        false,
        None,
        false,
    );
}

/// Send a local `ERTS_SIG_Q_OP_MONITOR_DOWN` signal: immediate reasons (and suspend monitors)
/// reuse the target half directly; boxed reasons allocate one combined `GEN_EXIT` block and
/// release the target half.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2814-2894 (erts_proc_sig_send_monitor_down),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_monitor_down(
    sender: Option<&mut crate::CP<'_>>,
    from: Term,
    target: crate::proc_create::ProcessMonitor,
    reason: Term,
) {
    let to = Pid::from_internal(target.view().other());
    let is_suspend = target.view().kind() == crate::monitor_link::node_type::MONITOR_SUSPEND;
    if reason.is_immed() || is_suspend {
        let reason = if is_suspend {
            Term::atom(arinsal_term::atoms::UNDEFINED)
        } else {
            reason
        };
        let signal = crate::proc_create::ProcessMonitorData::half_down_signal(target, reason);
        let sender_ref = sender.as_deref().map(|c_p| c_p.process());
        let _ = crate::proc_queue_signal(
            sender_ref,
            from,
            to,
            signal,
            false,
            arinsal_term::message::sigtag::OP_MONITOR_DOWN,
        );
        return;
    }
    let monitor = target.view();
    let from_type = if from.is_port() {
        Term::atom(arinsal_term::atoms::PORT)
    } else {
        Term::atom(arinsal_term::atoms::PROCESS)
    };
    let name = monitor.port_name();
    let mut scratch = [0; 3];
    let monitored = name.map_or(from, |name| {
        let node = crate::atom_cache::put(crate::node_tables::this_node().0);
        arinsal_term::tuple2_at(scratch.as_mut_ptr(), Term::atom(name), node)
    });
    send_gen_exit_signal(
        sender,
        from,
        monitored,
        from_type,
        to.into(),
        sigtag::OP_MONITOR_DOWN,
        reason,
        None,
        monitor.reference_term(),
        Term::NIL,
        false,
        None,
        false,
    );
    drop(target);
}

/// `erts_proc_sig_signal_size(sig)`: the bytes a queued non-message signal occupies, by its
/// operation and type as erts switches on them. A signal erts keeps in a structure of its own
/// is sized by the structure this port keeps it in: the host structure of a host-overlaid node
/// (`ErtsSigUnlinkOp`, `ErtsSigGroupLeader`, ...), else the signal node with its value and
/// inline heap fragment.
///
/// Contract: `sig` is a live non-message node of a queue of the caller's process, which holds
/// MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_signal_size), OTP-29.1.1.
pub(crate) fn erts_proc_sig_signal_size(
    sig: std::ptr::NonNull<arinsal_term::message::SignalNode<Event>>,
) -> usize {
    type Node = crate::OwnedSignal<Event>;
    type Half = crate::proc_create::ProcessMonitorData;
    use crate::monitor_link::UnlinkOp;

    if crate::RecvMarker::is_marker_node(sig.cast()) {
        // ERTS_SIG_Q_OP_RECV_MARK: sizeof(ErtsRecvMarker).
        return std::mem::size_of::<crate::RecvMarker>();
    }
    let tag = Node::tag_of(sig);
    debug_assert!(sigtag::is_signal(tag));
    let (op, ty) = (sigtag::op(tag), sigtag::ty(tag));
    // A host-overlaid node is the header of its structure; a value node's value names it.
    let header = sig.cast::<u8>();
    let value = Node::value_of(sig).map(|event| &event.payload);
    // `sizeof(ErtsMessageRef) + ERTS_HEAP_FRAG_SIZE(hfrag.alloc_size)` and the `hfrag.next`
    // chain: the node, with its value when it carries one.
    let node_and_frags = || {
        let node = if sigtag::has_value(tag) {
            Node::signal_node_bytes_of(sig)
        } else {
            let alloc = Node::hfrag_alloc_size_of(sig);
            Node::MESSAGE_REF_BYTES
                + if alloc == 0 {
                    0
                } else {
                    arinsal_term::message::erts_heap_frag_size(alloc)
                }
        };
        node + Node::hfrag_next_bytes_of(sig)
    };
    match op {
        sigtag::OP_EXIT | sigtag::OP_EXIT_LINKED | sigtag::OP_MONITOR_DOWN => match value {
            _ if ty == sigtag::TYPE_GEN_EXIT => {
                Node::hfrag_alloc_size_of(sig) * std::mem::size_of::<Term>()
                    + Node::ERTS_MESSAGE_BYTES
                    - std::mem::size_of::<Term>()
            }
            Some(Signal::MonitorDownHalf { half, .. }) => half.view().size(),
            Some(_) => node_and_frags(),
            None => Half::host_signal_size(tag, header),
        },
        sigtag::OP_ADJ_MSGQ
        | sigtag::OP_SYNC_SUSPEND
        | sigtag::OP_PERSISTENT_MON_MSG
        | sigtag::OP_IS_ALIVE
        | sigtag::OP_DIST_SPAWN_REPLY
        | sigtag::OP_NIF_SELECT => node_and_frags(),
        sigtag::OP_ALTACT_MSG => {
            Node::MESSAGE_REF_BYTES
                + match ty {
                    sigtag::TYPE_HEAP => 0,
                    sigtag::TYPE_HEAP_FRAG => Node::data_heap_frag_bytes_of(sig),
                    // ERTS_SIG_Q_TYPE_OFF_HEAP, and the distribution types that keep their
                    // data in the node's inline fragment as an off-heap one does.
                    _ => {
                        arinsal_term::message::erts_heap_frag_size(Node::hfrag_alloc_size_of(sig))
                            + Node::hfrag_next_bytes_of(sig)
                    }
                }
        }
        sigtag::OP_DEMONITOR | sigtag::OP_MONITOR | sigtag::OP_LINK => match value {
            Some(Signal::Monitor { half } | Signal::DemonitorOrigin(half)) => half.view().size(),
            // ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR, and the port and dist links this port
            // queues as values: the signal node holds the reference or link data.
            Some(_) => node_and_frags(),
            None => Half::host_signal_size(tag, header),
        },
        sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK => match value {
            Some(Signal::DistUnlink(_) | Signal::DistUnlinkAck(_)) => {
                node_and_frags() + std::mem::size_of::<crate::DistUnlinkOp>()
            }
            Some(_) => node_and_frags(),
            None => UnlinkOp::SIGNAL_BYTES,
        },
        sigtag::OP_GROUP_LEADER => crate::GroupLeaderRequest::signal_size(match value {
            Some(Signal::GroupLeader(request)) => request.header(),
            _ => header,
        }),
        sigtag::OP_FLUSH => node_and_frags(),
        sigtag::OP_TRACE_CHANGE_STATE => crate::erl_process::TraceInfo::SIGNAL_BYTES,
        sigtag::OP_PROCESS_INFO => crate::ProcessInfoRequest::signal_size(match value {
            Some(Signal::ProcessInfo(request)) => request.header(),
            _ => header,
        }),
        sigtag::OP_RPC => match value {
            Some(Signal::Rpc(_)) | None => crate::process::sig_queue::raw::ProcSigRpc::SIGNAL_BYTES,
            Some(_) => node_and_frags(),
        },
        _ => unreachable!("unknown signal op {op}"),
    }
}
