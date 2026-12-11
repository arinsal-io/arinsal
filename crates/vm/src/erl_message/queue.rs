// Port of erts/emulator/beam/erl_message.c, OTP-29.1.1.

use crate::erl_proc_sig_queue::with_pending_slot;
use crate::*;
use arinsal_term::{ErtsSignalPrivQueues as SigQs, Term, erl_proc_sig_queue::ErtsSignalRun};
use std::sync::atomic::Ordering;

impl ProcRef {
    /// Append to the receiver's outer queue or a sender buffer, then notify the receiver.
    /// Local process messages can carry the sender scheduler's pending monitor ahead of them.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message,
    // prepend_pending_sig_maybe, queue_messages), OTP-29.1.1.
    /// `msgq` is the MSGQ lock the caller holds (`receiver_locks & ERTS_PROC_LOCK_MSGQ`).
    pub(crate) fn erts_queue_proc_message<'p>(
        &'p self,
        locks: ErtsProcLocks,
        from: arinsal_term::Term,
        mut signal: OwnedSignal<Event>,
        pending: Option<OwnedSignal<Event>>,
        msgq: Option<&mut MsgqLock<'p>>,
    ) {
        debug_assert_eq!(from, signal.from());
        debug_assert!(signal.is_message());
        let mut messages = ErtsSignalRun::new(signal, 1);
        if let Some(held) = pending {
            messages.prepend_non_message(held);
        }
        self.queue_messages(from, messages, msgq, locks, None);
    }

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
        let locks = receiver_locks
            | if msgq.is_some() {
                ERTS_PROC_LOCK_MSGQ
            } else {
                0
            };
        if self.erts_proc_sig_queue_try_enqueue_to_buffer(from, locks, &mut messages) {
            return;
        }

        let mut locked_msgq = None;
        let msgq = match msgq {
            Some(held) => held,
            None => {
                debug_assert_eq!(receiver_locks & ERTS_PROC_LOCK_MSGQ, 0);
                locked_msgq.insert(self.lock_msgq())
            }
        };
        let p_state = self.proc_state();
        let state = p_state.load(Ordering::Relaxed);
        if state & psflg::EXITING != 0 {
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
/// Queue a port or system message on the receiver the caller found.
// Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
pub fn erts_queue_message(
    _esdp: &ErtsSchedulerData,
    receiver: &ProcRef,
    receiver_locks: ErtsProcLocks,
    mut message: OwnedSignal<Event>,
) {
    receiver.erts_queue_proc_message(receiver_locks, message.from(), message, None, None);
}

/// Queue a system message on a process already retained by the auxiliary request.
// Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
pub fn erts_queue_system_message(
    esdp: &ErtsSchedulerData,
    process: &ProcRef,
    mut message: MessageNode,
) {
    message.set_from(arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM));
    erts_queue_message(esdp, process, 0, message);
}

/// Queue a local process message on the receiver the caller found.
// Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message), OTP-29.1.1.
pub fn erts_queue_proc_message<'p>(
    _esdp: &ErtsSchedulerData,
    sender: &Process,
    receiver: &'p ProcRef,
    receiver_locks: ErtsProcLocks,
    mut message: MessageNode,
    msgq: Option<&mut MsgqLock<'p>>,
) {
    if std::ptr::eq(sender, &**receiver) {
        sender.set_maybe_self_sigs();
    }
    let from = sender.pid().into();
    message.set_from(from);
    // erl_message.c (prepend_pending_sig_maybe): use the sender's bound normal scheduler.
    let pending = erts_proc_sched_data_addr(sender.scheduler_data().addr(), |esdp| {
        esdp.pending_signal.take_for(receiver.id().word())
    })
    .flatten();
    receiver.erts_queue_proc_message(receiver_locks, from, message, pending, msgq);
}

/// Attempt `ERTS_PROC_LOCK_MAIN` on a retained process and read its state under the lock.
// Port of erts/emulator/beam/erl_message.c:662-666 (erts_try_alloc_message_on_heap), OTP-29.1.1.
pub fn erts_proc_trylock_main<R>(
    process: &ProcRef,
    body: impl FnOnce(&mut CP<'_>, u32) -> R,
) -> Option<R> {
    let mut cell = process.try_lock_main()?;
    let state = process.proc_state().load(Ordering::Relaxed);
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
                    abi.state.fetch_or(psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
                    abi.sig_qs.flags |= SigQs::FS_OFF_HEAP_MSGQ_CHNG;
                    super::schedule_msgq_off_heap(me);
                }
            }
            Some(arinsal_term::atoms::ON_HEAP) => {
                self.set_on_heap_msgq();
                let abi = &mut self.heap_mut().abi;
                if abi.sig_qs.flags & SigQs::FS_OFF_HEAP_MSGQ_CHNG == 0 {
                    abi.state
                        .fetch_and(!psflg::OFF_HEAP_MSGQ, Ordering::Relaxed);
                }
            }
            _ => return Term::NON_VALUE,
        }
        old
    }
}

impl Scheduler {
    /// Queue a system reply to a process retained by a scheduler or an auxiliary thread.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
    pub fn erts_queue_system_message(&self, process: &ProcRef, mut message: MessageNode) {
        let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
        message.set_from(from);
        process.erts_queue_proc_message(0, from, message, None, None);
    }

    /// Queue a message from a port or system sender on the process its lookup found.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
    pub fn erts_queue_message(
        &self,
        receiver: &ProcRef,
        receiver_locks: ErtsProcLocks,
        mut message: OwnedSignal<Event>,
    ) {
        receiver.erts_queue_proc_message(receiver_locks, message.from(), message, None, None);
    }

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
        let state = process.proc_state().load(Ordering::Acquire);
        if state & psflg::EXITING != 0 {
            drop(msgq);
            return;
        }

        process.maybe_install_buffers_locked(state);
        process.link_message(process.sig_inq(&mut msgq), &mut messages, state);
        drop(msgq);
        process.erts_proc_notify_new_message(0);
    }
}
