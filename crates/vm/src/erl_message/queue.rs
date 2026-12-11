// Port of erts/emulator/beam/erl_message.c, OTP-29.1.1.

use crate::erl_proc_sig_queue::with_pending_slot;
use crate::*;
use arinsal_term::{ErtsSignalPrivQueues as SigQs, Term};
use std::sync::atomic::Ordering;

impl ProcRef {
    /// Append to the receiver's outer queue or a sender buffer, then notify the receiver.
    /// Local process messages can carry the sender scheduler's pending monitor ahead of them.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message,
    // prepend_pending_sig_maybe, queue_messages), OTP-29.1.1.
    pub(crate) fn erts_queue_proc_message(
        &self,
        locks: ErtsProcLocks,
        from: arinsal_term::Term,
        mut signal: OwnedSignal<Event>,
        pending: Option<OwnedSignal<Event>>,
    ) {
        debug_assert_eq!(from, signal.from());
        // erl_message.c:463 (prepend_pending_sig_maybe): the monitor and message share one
        // append. An altact message is a non-message signal on this queue.
        let num_msgs = usize::from(!mailbox::non_message_signal(&signal));
        let (first, last) = match pending {
            Some(held) => (held, Some(signal)),
            None => (signal, None),
        };
        let nonmsg = num_msgs == 0 || last.is_some();
        match self.push_routed_chain(
            self.proc_state(),
            || signal_buffer_slot(from),
            first,
            last,
            num_msgs,
            false,
        ) {
            Ok(state) => {
                if nonmsg {
                    let enable = if num_msgs != 0 { psflg::ACTIVE } else { 0 };
                    self.erts_proc_notify_new_sig(state, enable);
                } else {
                    self.erts_proc_notify_new_message(locks);
                }
            }
            Err((mut first, Some(message))) => {
                // erl_message.c:420-427: restore the pending signal, then clean up the message.
                first.clear_next();
                self.restore_pending_message_signal(None, first);
                drop(message);
            }
            // OwnedSignal drops the attached data and message node (erts_cleanup_messages).
            Err((message, None)) => drop(message),
        }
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

/// `erts_send_message` / `erts_queue_message` by receiver pid: the receiver is found
/// without a reference count (`erts_proc_lookup_raw`) and the message node is queued by
/// the queue function. `Err(NoProcess)` means the pid lookup failed.
// Port of erts/emulator/beam/erl_message.c (erts_send_message, erts_queue_message),
// OTP-29.1.1: a normal scheduler (`esdp` is Some: `!ERTS_SCHEDULER_IS_DIRTY(esdp)`, as in
// do_send) looks up without a delay; any other caller takes
// `erts_thr_progress_unmanaged_delay()`, which is a no-op on a managed thread.
fn erts_queue_message_pid(
    to: Pid,
    signal: OwnedSignal<Event>,
    esdp: Option<&ErtsSchedulerData>,
) -> Result<(), Error> {
    let mut signal = Some(signal);
    let queue = |process: &ProcRef| {
        let mut signal = signal.take().expect("message is queued once");
        let from = signal.from();
        if from.word() == process.id() {
            process.set_maybe_self_sigs();
        }
        let pending = esdp.and_then(|esdp| esdp.pending_signal.take_for(process.id()));
        process.erts_queue_proc_message(0, from, signal, pending);
    };
    let queued = if esdp.is_some() {
        erts_proc().erts_proc_lookup_raw(to, queue)
    } else {
        let _dhndl = erts_thr_progress_unmanaged_delay();
        erts_proc().erts_proc_lookup_raw(to, queue)
    };
    queued.ok_or(Error::NoProcess)
}

impl ProcRef {
    /// Append one linked run of messages, possibly preceded by the sender's pending monitor.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_messages, queue_messages),
    // OTP-29.1.1.
    pub(crate) fn queue_messages<'p>(
        &'p self,
        from: Term,
        messages: &mut ErtsSignalInQueue,
        num_msgs: usize,
        msgq: Option<&mut MsgqLock<'p>>,
        receiver_locks: ErtsProcLocks,
        esdp: Option<&ErtsSchedulerData>,
    ) {
        let pending = messages.has_non_messages();
        let locks = receiver_locks
            | if msgq.is_some() {
                ERTS_PROC_LOCK_MSGQ
            } else {
                0
            };
        match self.enqueue_signal_run(self.proc_state(), from, messages, num_msgs, msgq) {
            Some((state, buffered)) if pending || (!buffered && num_msgs > 1) => {
                self.erts_proc_notify_new_sig(state, psflg::ACTIVE);
            }
            Some(_) => self.erts_proc_notify_new_message(locks),
            None => {
                if pending {
                    let signal = messages
                        .pop_front_signal()
                        .expect("prepended pending signal");
                    self.restore_pending_message_signal(esdp, signal);
                }
                messages.erts_cleanup_messages::<Event>();
            }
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
    receiver.erts_queue_proc_message(receiver_locks, message.from(), message, None);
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
pub fn erts_queue_proc_message(
    _esdp: &ErtsSchedulerData,
    sender: &Process,
    receiver: &ProcRef,
    receiver_locks: ErtsProcLocks,
    mut message: MessageNode,
) {
    if std::ptr::eq(sender, &**receiver) {
        sender.set_maybe_self_sigs();
    }
    let from = sender.pid().into();
    message.set_from(from);
    // erl_message.c (prepend_pending_sig_maybe): use the sender's bound normal scheduler.
    let pending = erts_proc_sched_data_addr(sender.scheduler_data().addr(), |esdp| {
        esdp.pending_signal.take_for(receiver.id())
    })
    .flatten();
    receiver.erts_queue_proc_message(receiver_locks, from, message, pending);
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
/// `erts_send_message` of `msg` from `from` to `to` by a thread with scheduler data `esdp`.
// Port of erts/emulator/beam/erl_message.c (erts_send_message -> erts_queue_proc_message),
// OTP-29.1.1.
pub fn erts_send_message(
    esdp: &ErtsSchedulerData,
    from: impl Into<arinsal_term::Term>,
    to: Pid,
    mut msg: MessageNode,
) -> Result<(), Error> {
    msg.set_from(from.into());
    erts_queue_message_pid(to, msg, esdp.as_normal())
}

impl Process {
    /// Send a message directly to this process's own outer queue.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    pub fn send_self(&self, mut msg: MessageNode) -> Result<(), Error> {
        msg.set_from(self.pid().into());
        self.send_self_node(msg)
    }

    /// Send an already allocated message node to this process's own outer queue.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message), OTP-29.1.1.
    pub fn send_self_node(&self, signal: OwnedSignal<Event>) -> Result<(), Error> {
        let pid = self.pid();
        self.set_maybe_self_sigs();
        self.push_routed_node(self.proc_state(), || signal_buffer_slot(pid.into()), signal)
            .map_err(|_| Error::NoProcess)?;
        Ok(())
    }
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
    /// Queue a message from one logical sender.
    pub fn send(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        mut msg: MessageNode,
    ) -> Result<(), Error> {
        msg.set_from(from.into());
        erts_queue_message_pid(to, msg, None)
    }

    /// Queue a system reply to a process retained by a scheduler or an auxiliary thread.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
    pub fn erts_queue_system_message(&self, process: &ProcRef, mut message: MessageNode) {
        let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
        message.set_from(from);
        process.erts_queue_proc_message(0, from, message, None);
    }

    /// [`Self::send`] of a message node the sender allocated.
    pub fn send_node(&self, to: Pid, signal: OwnedSignal<Event>) -> Result<(), Error> {
        erts_queue_message_pid(to, signal, None)
    }

    /// Queue a message from a port or system sender on the process its lookup found.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
    pub fn erts_queue_message(
        &self,
        receiver: &ProcRef,
        receiver_locks: ErtsProcLocks,
        mut message: OwnedSignal<Event>,
    ) {
        receiver.erts_queue_proc_message(receiver_locks, message.from(), message, None);
    }

    /// Queue an external message. The ordering term is valid only during the enqueue.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn erts_queue_dist_message(
        &self,
        process: &ProcRef,
        from: arinsal_term::Term,
        message: OwnedSignal<Event>,
    ) {
        if process
            .push_dist_message(process.proc_state(), from, message)
            .is_some()
        {
            process.erts_proc_notify_new_message(0);
        }
    }
}
