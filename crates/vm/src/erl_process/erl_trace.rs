//! Port of erts/emulator/beam/erl_trace.c (ErtsTracerRef list), OTP-29.1.1.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
mod raw;
pub(crate) use raw::TraceMessageQueues;

use super::{
    Pid, ProcRef, Process, Scheduler, erts_proc, mailbox::psflg, schedule_generic_sys_task_inner,
};
use arinsal_term::{Term, erl_proc_sig_queue::ErtsSignalRun};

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
pub(crate) fn sig_enqueue_trace(sender: &Process, signals: &mut ErtsSignalRun<crate::Event>) {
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
    pub(crate) next: Option<NonNull<Self>>,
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
    pub(crate) first_ref: Option<NonNull<ErtsTracerRef<Tr, S>>>,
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

    /// The `env->tracee` branch of `enif_send`: a message that cannot take the receiver's
    /// MSGQ lock now (a FIFO for the receiver exists, or the trylock fails) goes to the
    /// tracee's FIFO for that receiver; otherwise the message comes back with the MSGQ lock
    /// for `enif_send` to queue it.
    // Port of erts/emulator/beam/erl_nif.c:1016-1074 (enif_send, the `env->tracee` branch),
    // OTP-29.1.1.
    pub(crate) fn enif_send_trace<'p>(
        &self,
        tracee: &Process,
        sender: Option<Pid>,
        target: &'p ProcRef,
        mut message: crate::MessageNode,
        msg: Term,
    ) -> Option<(crate::MessageNode, crate::MsgqLock<'p>)> {
        let receiver = target.pid();
        let mut queue = tracee.lock_trace();
        let pending = tracee
            .trace_msg_q(&mut queue)
            .for_receiver(Term::from(receiver));
        if pending.is_none()
            && let Some(msgq) = target.try_lock_msgq()
        {
            drop(queue);
            return Some((message, msgq));
        }
        // `ERL_MESSAGE_TERM(mp) = msg; ERL_MESSAGE_FROM(mp) = from;
        // ERL_MESSAGE_TOKEN(mp) = am_undefined`.
        let from = sender.map_or(Term::atom(arinsal_term::atoms::UNDEFINED), Term::from);
        let words = message.message_words_mut();
        words.term = msg;
        words.token = Term::atom(arinsal_term::atoms::UNDEFINED);
        message.set_from(from);
        if let Some(messages) = pending {
            messages.push_back_node(message);
        } else {
            tracee
                .trace_msg_q(&mut queue)
                .insert(Term::from(receiver), message);
            drop(queue);
            schedule_flush_trace_messages(tracee, false);
        }
        None
    }
}

// Port of erts/emulator/beam/erl_process.c:11705 (erts_schedule_flush_trace_messages),
// OTP-29.1.1. Dirty-running tracees are also serviced by ordinary scheduler 1's aux work.
pub(crate) fn schedule_flush_trace_messages(tracee: &Process, force_on_proc: bool) {
    let pid = tracee.pid();
    let state = tracee.proc_state();
    const DIRTY_RUNNING: arinsal_term::PsFlg = psflg::DIRTY_RUNNING.union(psflg::DIRTY_RUNNING_SYS);
    if force_on_proc || !state.read_nob().intersects(DIRTY_RUNNING) {
        // A dirty scheduler traces processes too: the lookup runs under
        // `dhndl = erts_thr_progress_unmanaged_delay()` (erl_process.c:11720-11724).
        let dhndl = crate::thr_progress::erts_thr_progress_unmanaged_delay();
        schedule_generic_sys_task_inner(pid, None, crate::signals::flush_trace_messages_task);
        dhndl.continue_();
        if force_on_proc || !state.read_mb().intersects(DIRTY_RUNNING) {
            return;
        }
    }
    raw::schedule_flush_dirty_trace_messages(pid);
}

// Port of erts/emulator/beam/erl_process.c:11684 (flush_dirty_trace_messages), OTP-29.1.1.
fn flush_dirty_trace_messages(arg: *mut std::ffi::c_void) {
    let pid = Pid::from_pixdata(arg.addr() as u64 >> 4);
    if let Some(proc) = erts_proc().lookup(pid) {
        let _main = proc.lock_main();
        if !proc.proc_state().read_nob().intersects(psflg::EXITING) {
            proc.erts_flush_trace_messages();
        }
    }
}

impl Process {
    /// Drain `p->trace_msg_q` with only MAIN held; returns the reductions spent.
    // Port of erts/emulator/beam/erl_nif.c:747 (erts_flush_trace_messages), OTP-29.1.1.
    pub fn erts_flush_trace_messages(&self) -> i32 {
        raw::flush(self, |receiver, messages, num_msgs| {
            // `rp = erts_proc_lookup(msgq->receiver)`: an exiting receiver is not found. The
            // flushing thread is a normal scheduler or the misc aux work of
            // flush_dirty_trace_messages, both managed.
            let queue = |rp: &ProcRef| {
                if rp.proc_state().read_nob().intersects(psflg::EXITING) {
                    return false;
                }
                // `rp_locks = c_p_locks` (MAIN) when the tracee sends to itself.
                let rp_locks = if std::ptr::eq(self, &**rp) {
                    crate::ERTS_PROC_LOCK_MAIN
                } else {
                    0
                };
                crate::erl_message::erts_queue_proc_messages(
                    self,
                    rp,
                    rp_locks,
                    messages.take_run(num_msgs),
                    None,
                );
                true
            };
            erts_proc()
                .erts_proc_lookup_raw(receiver, queue)
                .unwrap_or(false)
        })
    }
}
