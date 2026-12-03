//! Port of erts/emulator/beam/erl_proc_sig_queue.c and erl_message.c, OTP-29.1.1.

use super::*;
use arinsal_sched::psflg;
use arinsal_term::ErtsSignalPrivQueues as SigQs;

mod raw;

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
        next: SaveField,
        from: Term,
        mut node: MessageNode,
        priority: bool,
        traced: bool,
    ) {
        node.set_from(from);
        self.convert_prepared_signal(next, node, priority, traced);
        Self::erts_proc_notify_new_message(&self.heap.abi.state);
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
        c_p: &crate::erl_process::Process<Self>,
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
                let flags = &mut self.heap.abi.sig_qs.flags;
                c_p.set_on_heap_msgq(scheduler, flags);
                if *flags & SigQs::FS_OFF_HEAP_MSGQ_CHNG == 0 {
                    self.heap
                        .abi
                        .state
                        .fetch_and(!psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
                }
            }
            _ => return Ok(Term::NON_VALUE),
        }
        Ok(old)
    }
}

/// Outcome of [`Process::receive_helper`] (`*msgpp` / `*get_outp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiveHelper {
    /// The message node at the save pointer.
    Message(MessageNodePtr),
    /// No message at save or signal to handle. Continue to wait with MSGQ held.
    Wait,
    /// Suspended or out of reductions. Schedule out and resume at `loop_rec`.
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

    /// A message sent through an alias is handled only while the alias is active, and a
    /// `reply` alias is deactivated by the first one. `None` drops the message; otherwise
    /// whether the alias is a priority alias, and whether this message deactivated it (its
    /// priority item is deleted once the message is in the queue).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_alias_message, ERTS_ALIAS_ONCE),
    // OTP-29.1.1.
    pub(super) fn alias_message_accepted(&mut self, alias: Term) -> Option<(bool, bool)> {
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
        let pid = self.self_pid().expect("a running process has a pid");
        match flags & node_flag::TYPE_MASK {
            node_type::MONITOR_PROC => {
                let c_p = self.signal_probe().expect("alias receiver holds MAIN");
                arinsal_sched::erts_get_scheduler_data(|esdp| {
                    crate::signals::erts_proc_sig_send_demonitor(
                        esdp,
                        c_p.process::<Process>(),
                        origin,
                    );
                })
                .expect("demonitor signal handling runs on a scheduler");
            }
            node_type::MONITOR_PORT => {
                let port = origin.view().other();
                crate::port::demonitor_port(self.runtime, pid, port, origin);
            }
            node_type::MONITOR_DIST_PROC => {
                crate::dist::demonitor_remote(self.runtime, pid, origin);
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

    /// Free a fragmented distributed alternative-action signal whose `hfrag.next` went to its
    /// message: `ERL_MESSAGE_TERM(sig) = NIL`, `data.attached = ERTS_MSG_COMBINED_HFRAG`, then
    /// `erts_cleanup_messages(sig)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6182-6186 (handle_altact_msg), OTP-29.1.1.
    fn cleanup_dist_frag_altact(mut sig: MessageNode) {
        sig.convert_to_message(MessageWords {
            data: Some(MessageData::combined()),
            term: Term::NIL,
            token: Term::NIL,
        });
        drop(sig);
    }

    /// Resolve the alias and turn the queued alternative-action signal into a message.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6020-6220 (handle_altact_msg), OTP-29.1.1.
    pub(super) fn handle_altact_msg(
        &mut self,
        signal: MessageNodePtr,
        next: SaveField,
        traced: bool,
    ) -> i32 {
        use arinsal_term::message::sigtag;

        let tag = MessageNode::tag_of(signal);
        // erl_proc_sig_queue.c (get_altact_msg_data): a local signal carries the sender, the
        // message, the optional alias, the optional token and, for a heap-fragment signal, the
        // fragment's address in the info tuple its `ERL_MESSAGE_FROM` refers to.
        let local = sigtag::is_local_altact(tag).then(|| {
            let extra = sigtag::xtra(tag);
            let mut fields = arinsal_term::raw::Tuple::try_from(MessageNode::from_of(signal))
                .expect("local alternative-action info tuple")
                .elements();
            let from = fields.next().expect("alternative-action sender");
            let term = fields.next().expect("alternative-action message");
            let alias = if extra & sigtag::ALTACT_ALIAS != 0 {
                fields.next().expect("alternative-action alias")
            } else {
                Term::NIL
            };
            let token = if extra & sigtag::ALTACT_TOKEN != 0 {
                fields.next().expect("alternative-action token")
            } else {
                Term::NIL
            };
            (from, term, alias, token, extra & sigtag::ALTACT_PRIO != 0)
        });
        // erl_proc_sig_queue.c (get_altact_msg_data): a distribution signal carries the
        // sender, the optional alias and the optional token in its combined fragment.
        let (alias, token, priority) = match local {
            Some((_, _, alias, token, priority)) => (alias, token, priority),
            None => {
                let (_, alias, token) = MessageNode::dist_altact_data_of(signal);
                (alias, token, sigtag::xtra(tag) & sigtag::ALTACT_PRIO != 0)
            }
        };
        let Some((alias_priority, prio_alias_deactivated)) = self.alias_message_accepted(alias)
        else {
            drop(self.sig_cont_mut().remove_nm_sig(signal, None));
            return 2;
        };

        let mut cnt = 1;
        if let Some((from, term, _, token, _)) = local {
            // erl_proc_sig_queue.c:6115-6131 (handle_altact_msg): `ERL_MESSAGE_FROM(sig) =
            // from`, then the signal becomes the message with the data of its type.
            let data = match sigtag::ty(tag) {
                sigtag::TYPE_HEAP => None,
                sigtag::TYPE_OFF_HEAP => Some(MessageData::combined()),
                _ => Some(MessageData::heap_frag(
                    MessageNode::take_altact_heap_frag_of(signal),
                )),
            };
            *MessageNode::from_mut_of(signal) = from;
            let words = MessageWords { data, term, token };
            if priority && alias_priority {
                let mut node = self.sig_cont_mut().remove_nm_sig(signal, None);
                node.convert_to_message(words);
                let (_, cost) = self.convert_prepared_signal(next, node, true, traced);
                cnt += cost;
            } else {
                self.sig_cont_mut()
                    .convert_prepared_sig_to_msg(signal, words, traced);
                if !traced {
                    crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                        &mut self.psd,
                        &mut self.inbox,
                        self.runtime,
                        self.heap.abi.self_pid,
                    );
                }
            }
        } else {
            // erl_proc_sig_queue.c:6136-6198 (ERTS_SIG_Q_TYPE_DIST, ERTS_SIG_Q_TYPE_DIST_FRAG).
            let fragmented = sigtag::ty(tag) == sigtag::TYPE_DIST_FRAG;
            // Fragmented message: a message reference takes over `sig->hfrag.next`.
            let message = fragmented.then(|| {
                let words = MessageWords {
                    data: Some(MessageNode::take_dist_altact_frag_of(signal)),
                    term: Term::NON_VALUE,
                    token,
                };
                let mut message = MessageNode::new_message(words, 0);
                message.set_from(MessageNode::from_of(signal));
                message
            });
            if priority && alias_priority {
                let sig = self.sig_cont_mut().remove_nm_sig(signal, None);
                let message = match message {
                    Some(message) => {
                        Self::cleanup_dist_frag_altact(sig);
                        cnt = 8;
                        message
                    }
                    None => {
                        let mut sig = sig;
                        let words = MessageNode::dist_altact_external_words_of(signal, token);
                        sig.convert_to_message(words);
                        cnt = 0;
                        sig
                    }
                };
                // erl_proc_sig_queue.c:6191-6196: decode a priority message before insertion.
                cnt += 50;
                if !erts_proc_sig_decode_dist(Some(self.runtime), message.as_ptr(), true) {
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
                let (_, cost) = self.convert_prepared_signal(next, message, true, traced);
                cnt += cost;
            } else {
                match message {
                    Some(message) => {
                        let sig = self.sig_cont_mut().convert_to_msg(signal, message, traced);
                        Self::cleanup_dist_frag_altact(sig);
                        cnt += 8;
                    }
                    None => {
                        // convert_prepared_sig_to_external_msg: the signal is the message.
                        let words = MessageNode::dist_altact_external_words_of(signal, token);
                        self.sig_cont_mut()
                            .convert_prepared_sig_to_msg(signal, words, traced);
                    }
                }
                if !traced {
                    crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_on(
                        &mut self.psd,
                        &mut self.inbox,
                        self.runtime,
                        self.heap.abi.self_pid,
                    );
                }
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
        Self::erts_proc_notify_new_message(&self.heap.abi.state);
        cnt
    }
}
