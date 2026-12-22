// Port of erts/emulator/beam/erl_message.c, OTP-29.1.1.

use crate::erl_proc_sig_queue::{PendingSlot, with_pending_slot};
use crate::*;
use arinsal_term::{ErtsSignalPrivQueues as SigQs, Term, erl_proc_sig_queue::ErtsSignalRun};

impl ProcRef {
    // Port of erts/emulator/beam/erl_message.c:420-427 (queue_messages), OTP-29.1.1.
    fn restore_pending_message_signal(
        &self,
        esdp: Option<&ErtsSchedulerData>,
        signal: OwnedSignal<Event>,
    ) {
        let previous = with_pending_slot(esdp, |slot| slot.replace(self.pid(), signal))
            .expect("a pending signal belongs to a normal scheduler");
        debug_assert!(previous.is_none());
    }
}

impl ProcRef {
    /// Append one linked run of messages, possibly preceded by the sender's pending monitor.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_messages, queue_messages),
    // OTP-29.1.1.
    #[inline]
    pub(crate) fn queue_messages<'p>(
        &'p self,
        from: Term,
        mut messages: ErtsSignalRun<Event>,
        msgq: Option<&mut MsgqLock<'p>>,
        receiver_locks: ErtsProcLocks,
        esdp: Option<&ErtsSchedulerData>,
    ) {
        #[cfg(debug_assertions)]
        {
            let fmsg = messages
                .first_message()
                .expect("a run of messages holds a message");
            let words = MessageNode::message_words_of(fmsg);
            debug_assert!(!words.term.is_non_value());
            debug_assert!(!MessageNode::from_of(fmsg).is_non_value());
            debug_assert!(
                words.token == Term::atom(arinsal_term::atoms::UNDEFINED)
                    || words.token == Term::NIL
                    || words.token.classify() == arinsal_term::TermKind::Tuple
            );
        }
        // Beyond erts (docs/runtime/direct-signals.md).
        if msgq.is_none()
            && messages.is_single()
            && crate::erl_proc_sig_queue::try_push_private(self, receiver_locks, &mut messages)
        {
            self.erts_proc_notify_new_message(receiver_locks);
            return;
        }
        let locks = receiver_locks
            | if msgq.is_some() {
                ERTS_PROC_LOCK_MSGQ
            } else {
                0
            };
        if self.erts_proc_sig_queue_try_enqueue_to_buffer(from, locks, &mut messages) {
            return;
        }

        let mut locked_msgq;
        let msgq = match msgq {
            Some(held) => {
                locked_msgq = None;
                held
            }
            None => {
                debug_assert_eq!(receiver_locks & ERTS_PROC_LOCK_MSGQ, 0);
                locked_msgq = Some(self.lock_msgq());
                locked_msgq.as_mut().expect("MSGQ acquired here")
            }
        };
        let p_state = self.proc_state();
        let state = p_state.read_nob();
        if state.intersects(psflg::EXITING) {
            drop(locked_msgq);
            if messages.has_non_messages() {
                let signal = messages.pop_front().expect("prepended pending signal");
                self.restore_pending_message_signal(esdp, signal);
            }
            return;
        }

        self.maybe_install_buffers_locked(state);
        let queue = self.sig_inq(msgq);
        if messages.is_single() {
            self.link_message(queue, &mut messages, state);
            drop(locked_msgq);
            self.erts_proc_notify_new_message(locks);
        } else {
            let state = self.enqueue_signals(p_state, queue, &mut messages, state);
            drop(locked_msgq);
            self.erts_proc_notify_new_sig(state, psflg::ACTIVE);
        }
    }
}
/// Send one message from *not* a local process: store the term, `from` and the token
/// `am_undefined` (seq_trace does not follow such messages) and queue it. `msgq` is the MSGQ
/// lock the caller holds (`receiver_locks & ERTS_PROC_LOCK_MSGQ`).
// Port of erts/emulator/beam/erl_message.c:493 (erts_queue_message), OTP-29.1.1.
#[inline]
pub fn erts_queue_message<'p>(
    receiver: &'p ProcRef,
    receiver_locks: ErtsProcLocks,
    mut mp: MessageNode,
    msg: Term,
    from: Term,
    msgq: Option<&mut MsgqLock<'p>>,
) {
    debug_assert!(!from.is_pid());
    let words = mp.message_words_mut();
    words.term = msg;
    words.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
    mp.set_from(from);
    receiver.queue_messages(from, ErtsSignalRun::new(mp, 1), msgq, receiver_locks, None);
}

/// Send one message from the local process `sender`: store the term and `from`; the caller
/// has set the token. The sender's pending monitor signal to `receiver`, if any, goes ahead of
/// the message. `msgq` is the MSGQ lock the caller holds (`receiver_locks &
/// ERTS_PROC_LOCK_MSGQ`).
// Port of erts/emulator/beam/erl_message.c:528 (erts_queue_proc_message,
// prepend_pending_sig_maybe), OTP-29.1.1.
#[inline]
pub fn erts_queue_proc_message<'p>(
    sender: &Process,
    receiver: &'p ProcRef,
    receiver_locks: ErtsProcLocks,
    mut mp: MessageNode,
    msg: Term,
    msgq: Option<&mut MsgqLock<'p>>,
) {
    if std::ptr::eq(sender, &**receiver) {
        sender.set_maybe_self_sigs();
    }
    let from = sender.pid().into();
    mp.message_words_mut().term = msg;
    mp.set_from(from);
    let mut messages = ErtsSignalRun::new(mp, 1);
    prepend_pending_sig_maybe(sender, receiver, receiver_locks, &mut messages);
    receiver.queue_messages(from, messages, msgq, receiver_locks, None);
}

/// Send a run of `num_msgs` messages from the local process `sender` whose term, `from` and
/// token are already set (the tracee's postponed trace messages).
// Port of erts/emulator/beam/erl_message.c:549 (erts_queue_proc_messages), OTP-29.1.1.
pub(crate) fn erts_queue_proc_messages<'p>(
    sender: &Process,
    receiver: &'p ProcRef,
    receiver_locks: ErtsProcLocks,
    mut messages: ErtsSignalRun<Event>,
    msgq: Option<&mut MsgqLock<'p>>,
) {
    if std::ptr::eq(sender, &**receiver) {
        sender.set_maybe_self_sigs();
    }
    prepend_pending_sig_maybe(sender, receiver, receiver_locks, &mut messages);
    receiver.queue_messages(sender.pid().into(), messages, msgq, receiver_locks, None);
}

/// Apply the sender's pending signal to `receiver`, if any, or put it in front of `messages`
/// (docs/runtime/direct-signals.md).
// Port of erts/emulator/beam/erl_message.c:463 (prepend_pending_sig_maybe), OTP-29.1.1.
#[inline]
fn prepend_pending_sig_maybe(
    sender: &Process,
    receiver: &ProcRef,
    receiver_locks: ErtsProcLocks,
    messages: &mut ErtsSignalRun<Event>,
) {
    // `esdp = sender->scheduler_data`.
    if let Some(held) = erts_proc_sched_data_addr(sender.scheduler_data().addr(), |esdp| {
        esdp.pending_signal.take_for(receiver.id().word())
    })
    .flatten()
        && let Some(held) =
            crate::erl_proc_sig_queue::try_apply_held_monitor(receiver, receiver_locks, held)
    {
        messages.prepend_non_message(held);
    }
}

/// Attempt `ERTS_PROC_LOCK_MAIN` on a retained process and read its state under the lock.
// Port of erts/emulator/beam/erl_message.c:662-666 (erts_try_alloc_message_on_heap), OTP-29.1.1.
pub fn erts_proc_trylock_main<R>(
    process: &ProcRef,
    body: impl FnOnce(&mut CP<'_>, arinsal_term::PsFlg) -> R,
) -> Option<R> {
    let mut cell = process.try_lock_main()?;
    let state = process.proc_state().read_nob();
    Some(body(&mut CP::new(process, &mut cell), state))
}
impl crate::CP<'_> {
    /// Remove sender buffers and publish the private on-heap mode with MSGQ held.
    // Port of erts/emulator/beam/erl_message.c (erts_change_message_queue_management),
    // OTP-29.1.1.
    pub(crate) fn set_on_heap_msgq(&mut self) {
        use arinsal_term::ErtsSignalPrivQueues as SigQs;
        // `erts_proc_lock(c_p, ERTS_PROC_LOCK_MSGQ)`: kept past its guard while the fields it
        // protects are borrowed from `c_p` mutably, then resumed and released.
        let p = self.proc_ptr();
        let msgq = crate::MsgqLock::lock(p.native_abi()).keep_locked();
        let arinsal_term::NativeAbi {
            sig_inq,
            sig_inq_buffers,
            sig_inq_contention_counter,
            sig_qs,
            ..
        } = &mut self.heap_mut().abi;
        crate::mailbox::erts_proc_sig_queue_flush_and_deinstall_buffers(
            sig_inq_buffers,
            sig_inq_contention_counter,
            sig_inq.get_mut(),
        );
        // The flags change while MSGQ is held, so no buffer holds messages while
        // FS_ON_HEAP_MSGQ is set and MSGQ is held.
        let flags = &mut sig_qs.flags;
        *flags = (*flags & !SigQs::FS_OFF_HEAP_MSGQ) | SigQs::FS_ON_HEAP_MSGQ;
        drop(crate::MsgqLock::resume(p.native_abi(), msgq));
    }
}

impl crate::CP<'_> {
    // Port of erts/emulator/beam/erl_message.c (erts_change_message_queue_management),
    // OTP-29.1.1.
    pub(crate) fn erts_change_message_queue_management(&mut self, new_state: Term) -> Term {
        let old = self.process().message_queue_data().to_term();
        if old == new_state {
            return old;
        }
        match new_state.as_atom() {
            Some(arinsal_term::atoms::OFF_HEAP) => {
                let me = self
                    .process()
                    .self_pid()
                    .expect("process changing its message queue");
                let abi = &mut self.heap_mut().abi;
                let flags = &mut abi.sig_qs.flags;
                *flags = (*flags & !SigQs::FS_ON_HEAP_MSGQ) | SigQs::FS_OFF_HEAP_MSGQ;
                if *flags & SigQs::FS_OFF_HEAP_MSGQ_CHNG == 0 {
                    abi.state.read_bor_nob(psflg::OFF_HEAP_MSGQ);
                    abi.sig_qs.flags |= SigQs::FS_OFF_HEAP_MSGQ_CHNG;
                    super::schedule_msgq_off_heap(me);
                }
            }
            Some(arinsal_term::atoms::ON_HEAP) => {
                self.set_on_heap_msgq();
                let abi = &mut self.heap_mut().abi;
                if abi.sig_qs.flags & SigQs::FS_OFF_HEAP_MSGQ_CHNG == 0 {
                    abi.state.read_band_nob(!psflg::OFF_HEAP_MSGQ);
                }
            }
            _ => return Term::NON_VALUE,
        }
        old
    }
}

impl Scheduler {
    /// Queue an external message. The ordering term is valid only during the enqueue.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn erts_queue_dist_message(
        &self,
        process: &ProcRef,
        from: arinsal_term::Term,
        message: OwnedSignal<Event>,
    ) {
        let mut messages = ErtsSignalRun::new(message, 1);
        if !from.is_pid()
            && from.classify() == arinsal_term::TermKind::Pid
            && process.erts_proc_sig_queue_try_enqueue_to_buffer(from, 0, &mut messages)
        {
            return;
        }
        let mut msgq = process.lock_msgq();
        let state = process.proc_state().read_acqb();
        if state.intersects(psflg::EXITING) {
            drop(msgq);
            return;
        }

        process.maybe_install_buffers_locked(state);
        process.link_message(process.sig_inq(&mut msgq), &mut messages, state);
        drop(msgq);
        process.erts_proc_notify_new_message(0);
    }
}

impl PendingSlot {
    /// Take the held signal when it is for `to` (`esdp->pending_signal.to != receiver->common.id`).
    // Port of erts/emulator/beam/erl_message.c:469-476 (prepend_pending_sig_maybe), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn take_for(&self, to: u64) -> Option<OwnedSignal<Event>> {
        if self.to.get() != to {
            return None;
        }
        self.to.set(Self::NO_TARGET);
        self.sig.take()
    }
}
