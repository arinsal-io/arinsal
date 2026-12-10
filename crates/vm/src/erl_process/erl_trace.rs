//! Port of erts/emulator/beam/erl_trace.c (ErtsTracerRef list), OTP-29.1.1.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
mod raw;
pub(crate) use raw::TraceMessageQueues;

use super::{
    ErtsSchedulerData, Pid, ProcRef, Process, Scheduler, erts_proc, mailbox::psflg,
    schedule_generic_sys_task_inner,
};
use crate::sig_queue::ErtsSignalInQueue;
use arinsal_term::Term;

/// `F_SENSITIVE` in the all-trace-flags word.
// Port of erts/emulator/beam/erl_process.h (F_TRACE_FLAG), OTP-29.1.1.
pub const F_SENSITIVE: u32 = 1 << 3;

/// `F_TRACE_RECEIVE` in the all-trace-flags word.
// Port of erts/emulator/beam/erl_process.h (F_TRACE_FLAG), OTP-29.1.1.
pub const F_TRACE_RECEIVE: u32 = 1 << 5;

/// `F_TRACE_SOL`, set on link.
pub const F_TRACE_SOL: u32 = 1 << 8;
/// `F_TRACE_SOL1`, set on first link.
pub const F_TRACE_SOL1: u32 = 1 << 9;
const TRACEE_FLAGS: u64 = ((1 << 25) - 1) & !((1 << 3) | (1 << 12) | (1 << 18) | (1 << 19));

pub use raw::TraceInfo;

// Port of erts/emulator/beam/erl_proc_sig_queue.c:603-662 (sig_enqueue_trace), OTP-29.1.1.
pub(crate) fn sig_enqueue_trace(sender: &Process, signals: &mut ErtsSignalInQueue) {
    sender.change_own_tracee(F_SENSITIVE, |refs| {
        for reference in refs.iter() {
            let flags = reference.flags() & TRACEE_FLAGS;
            if flags & u64::from(F_TRACE_SOL | F_TRACE_SOL1) == 0 {
                continue;
            }
            let session = reference.session.erts_ref_trace_session();
            let flags_off = if flags & u64::from(F_TRACE_SOL1) != 0 {
                F_TRACE_SOL | F_TRACE_SOL1
            } else {
                0
            };
            signals.prepend_non_message(TraceInfo::into_signal(
                flags,
                u64::from(flags_off),
                reference.tracer.clone(),
                session,
            ));
            reference.set_mark(flags_off, false);
        }
    });
}

/// One `ErtsTracerRef` linked from a tracee.
pub struct ErtsTracerRef<Tr, S> {
    next: Option<NonNull<Self>>,
    /// The trace session referenced by this node.
    pub session: S,
    flags: AtomicU32,
    /// The Erlang tracer or tracer module and state.
    pub tracer: Tr,
}

impl<Tr, S> ErtsTracerRef<Tr, S> {
    /// The ref's flags, including the return-to mark written under MAIN in `next_catch`.
    pub fn flags(&self) -> u64 {
        u64::from(self.flags.load(Ordering::Relaxed))
    }

    /// Update flags while holding every process lock or the port lock.
    pub fn set_flags(&mut self, flags: u64) {
        *self.flags.get_mut() = flags.try_into().expect("32-bit trace flags");
    }

    /// Update the return-to mark under MAIN. Tracee readers can hold a different lock.
    pub fn set_mark(&self, mark: u32, on: bool) {
        if on {
            self.flags.fetch_or(mark, Ordering::Relaxed);
        } else {
            self.flags.fetch_and(!mark, Ordering::Relaxed);
        }
    }

    /// Copy a tracer and its flags with a counted session owner while the link is protected.
    pub fn snapshot<U>(&self, session: U) -> TracerRefSnapshot<Tr, U>
    where
        Tr: Clone,
    {
        TracerRefSnapshot {
            session,
            flags: self.flags(),
            tracer: self.tracer.clone(),
        }
    }
}

/// A tracer reference whose session and tracer are owned by the caller.
pub struct TracerRefSnapshot<Tr, S> {
    /// The counted session reference.
    pub session: S,
    /// Flags read under a process or port lock.
    pub flags: u64,
    /// The tracer held by the reference.
    pub tracer: Tr,
}

/// `ErtsTracee.first_ref`, a singly linked list in newest-first order.
#[repr(transparent)]
pub struct ErtsTracee<Tr, S> {
    first_ref: Option<NonNull<ErtsTracerRef<Tr, S>>>,
}

impl<Tr, S> Default for ErtsTracee<Tr, S> {
    fn default() -> Self {
        Self { first_ref: None }
    }
}

impl<Tr, S> Drop for ErtsTracee<Tr, S> {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Scheduler {
    /// `erts_proc_lookup_raw`: lend a process pointer for the lifetime of the callback.
    pub fn with_proc_lookup<R>(&self, pid: Pid, f: impl FnOnce(&Process) -> R) -> Option<R> {
        self.with_proc_lookup_raw(pid, |proc| f(proc))
    }

    /// Queue one trace NIF message on the receiver `enif_send` looked up. A failed MSGQ
    /// trylock or an existing queue for the receiver appends the message to the tracee's
    /// FIFO for that receiver.
    // Port of erts/emulator/beam/erl_nif.c:998-1083 (enif_send, the `env->tracee` branch),
    // OTP-29.1.1.
    pub fn enif_send_trace(
        &self,
        tracee: &Process,
        sender: Option<Pid>,
        target: &ProcRef,
        mut message: crate::MessageNode,
    ) {
        let receiver = target.pid();
        let from = sender.map_or(Term::atom(arinsal_term::atoms::UNDEFINED), Term::from);
        message.set_from(from);
        let mut queue = tracee.lock_trace();
        let pending = tracee
            .trace_msg_q(&mut queue)
            .for_receiver(Term::from(receiver));
        if pending.is_none()
            && let Some(msgq) = target.try_lock_msgq()
        {
            drop(queue);
            let mut messages = ErtsSignalInQueue::new_unbound();
            messages.init();
            messages.push_back_node(message);
            queue_trace_messages(sender, target, &mut messages, 1, Some(msgq), None);
            return;
        }
        // erl_nif.c (enif_send): `ERL_MESSAGE_TOKEN(mp) = am_undefined`.
        message.message_words_mut().token =
            arinsal_term::Term::atom(arinsal_term::atoms::UNDEFINED);
        if let Some(messages) = pending {
            messages.push_back_node(message);
        } else {
            tracee
                .trace_msg_q(&mut queue)
                .insert(Term::from(receiver), message);
            drop(queue);
            schedule_flush_trace_messages(tracee, false);
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:11705 (erts_schedule_flush_trace_messages),
// OTP-29.1.1. Dirty-running tracees are also serviced by ordinary scheduler 1's aux work.
pub(crate) fn schedule_flush_trace_messages(tracee: &Process, force_on_proc: bool) {
    let pid = tracee.pid();
    let state = tracee.proc_state();
    const DIRTY_RUNNING: u32 = psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS;
    if force_on_proc || state.load(Ordering::Relaxed) & DIRTY_RUNNING == 0 {
        // A dirty scheduler traces processes too: the lookup runs under
        // `dhndl = erts_thr_progress_unmanaged_delay()` (erl_process.c:11720-11724).
        let dhndl = crate::thr_progress::erts_thr_progress_unmanaged_delay();
        schedule_generic_sys_task_inner(pid, None, crate::signals::flush_trace_messages_task);
        dhndl.continue_();
        if force_on_proc || state.load(Ordering::SeqCst) & DIRTY_RUNNING == 0 {
            return;
        }
    }
    raw::schedule_flush_dirty_trace_messages(pid);
}

// Port of erts/emulator/beam/erl_message.c:528-560 (erts_queue_proc_message[s]), OTP-29.1.1.
fn queue_trace_messages<'a>(
    sender: Option<Pid>,
    target: &'a crate::ProcRef,
    messages: &mut ErtsSignalInQueue,
    num_msgs: usize,
    mut msgq: Option<crate::MsgqLock<'a>>,
    esdp: Option<&ErtsSchedulerData>,
) {
    if sender == Some(target.pid()) {
        target.set_maybe_self_sigs();
    }
    let pending = if msgq.is_some() && sender.is_some() {
        super::with_pending_slot(esdp, |slot| slot.take_for(target.id())).flatten()
    } else {
        esdp.and_then(|esdp| esdp.pending_signal.take_for(target.id()))
    };
    let mut chain;
    let messages = if let Some(pending) = pending {
        chain = ErtsSignalInQueue::new_unbound();
        chain.init();
        chain.push_back_node(pending);
        chain.append(messages);
        &mut chain
    } else {
        messages
    };
    let from = sender.map_or(Term::atom(arinsal_term::atoms::UNDEFINED), Term::from);
    let nonmsg = messages.has_non_messages();
    // `receiver_locks`: enif_send's MSGQ stays held through the notify and is released at its
    // `done:` label (erl_nif.c:1082-1086), after queue_messages returned.
    let receiver_locks = if msgq.is_some() {
        super::ERTS_PROC_LOCK_MSGQ
    } else {
        0
    };
    match target.queue_messages(target.proc_state(), from, messages, num_msgs, msgq.as_mut()) {
        Some(state) if nonmsg => target.erts_proc_notify_new_sig(state, psflg::ACTIVE),
        Some(_) => target.erts_proc_notify_new_message(receiver_locks),
        None if nonmsg => {
            // erl_message.c::queue_messages restores the prepended pending signal
            // before cleaning up the messages to an exiting receiver.
            let pending = messages
                .pop_front_signal()
                .expect("prepended pending signal");
            let previous =
                super::with_pending_slot(esdp, |slot| slot.replace(target.pid(), pending))
                    .expect("a pending signal belongs to a normal scheduler");
            debug_assert!(previous.is_none());
            messages.erts_cleanup_messages::<crate::Event>();
        }
        // erl_message.c:425 (queue_messages): `erts_cleanup_messages(first)` of a run an
        // exiting receiver drops.
        None => messages.erts_cleanup_messages::<crate::Event>(),
    }
    drop(msgq);
}

pub(crate) fn flush_trace_messages(tracee: &Process, esdp: Option<&ErtsSchedulerData>) -> i32 {
    raw::flush(tracee, |receiver, messages, num_msgs| {
        let queue = |target: &crate::ProcRef| {
            if target.proc_state().load(Ordering::Relaxed) & psflg::EXITING != 0 {
                return false;
            }
            queue_trace_messages(Some(tracee.pid()), target, messages, num_msgs, None, esdp);
            true
        };
        // erl_nif.c:776 (`rp = erts_proc_lookup(msgq->receiver)`): the flushing thread is a
        // normal scheduler or the misc aux work of flush_dirty_trace_messages, both managed.
        erts_proc()
            .erts_proc_lookup_raw(receiver, queue)
            .unwrap_or(false)
    })
}

// Port of erts/emulator/beam/erl_process.c:11684 (flush_dirty_trace_messages), OTP-29.1.1.
fn flush_dirty_trace_messages(arg: *mut std::ffi::c_void) {
    let pid = Pid::from_pixdata(arg.addr() as u64 >> 4);
    if let Some(proc) = erts_proc().lookup(pid) {
        let _main = proc.lock_main();
        if proc.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
            flush_trace_messages(&proc, None);
        }
    }
}

impl Process {
    /// Drain `p->trace_msg_q` with MAIN held.
    // Port of erts/emulator/beam/erl_nif.c (erts_flush_trace_messages), OTP-29.1.1.
    pub fn flush_trace_messages(&self, esdp: &crate::ErtsSchedulerData) -> i32 {
        flush_trace_messages(self, esdp.as_normal())
    }
}
