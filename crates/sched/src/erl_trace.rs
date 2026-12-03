//! Port of erts/emulator/beam/erl_trace.c (ErtsTracerRef list), OTP-29.1.1.

use std::sync::atomic::{AtomicU32, Ordering};
mod raw;
pub(crate) use raw::TraceMessageQueues;

use crate::sig_queue::SignalQueue;
use crate::{Inner, Pid, Process, RunCtx, Scheduler, Task, mailbox::psflg, misc_aux_work};
use arinsal_term::Term;

/// `F_SENSITIVE` in the all-trace-flags word.
// Port of erts/emulator/beam/erl_process.h (F_TRACE_FLAG), OTP-29.1.1.
pub const F_SENSITIVE: u32 = 1 << 3;

/// `F_TRACE_RECEIVE` in the all-trace-flags word.
// Port of erts/emulator/beam/erl_process.h (F_TRACE_FLAG), OTP-29.1.1.
pub const F_TRACE_RECEIVE: u32 = 1 << 5;

/// One `ErtsTracerRef` linked from a tracee.
pub struct ErtsTracerRef<Tr, S> {
    next: Option<Box<Self>>,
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
pub struct ErtsTracee<Tr, S> {
    first_ref: Option<Box<ErtsTracerRef<Tr, S>>>,
}

impl<Tr, S> Default for ErtsTracee<Tr, S> {
    fn default() -> Self {
        Self { first_ref: None }
    }
}

impl<Tr, S> ErtsTracee<Tr, S> {
    /// Whether `first_ref` is NULL.
    pub fn is_empty(&self) -> bool {
        self.first_ref.is_none()
    }

    /// Walk the live tracer references with the tracee locked.
    pub fn iter(&self) -> impl Iterator<Item = &ErtsTracerRef<Tr, S>> {
        std::iter::successors(self.first_ref.as_deref(), |r| r.next.as_deref())
    }

    /// Find a tracer reference while holding all locks needed for a write.
    pub fn find_mut(
        &mut self,
        mut matches: impl FnMut(&ErtsTracerRef<Tr, S>) -> bool,
    ) -> Option<&mut ErtsTracerRef<Tr, S>> {
        let mut next = self.first_ref.as_deref_mut();
        while let Some(reference) = next {
            if matches(reference) {
                return Some(reference);
            }
            next = reference.next.as_deref_mut();
        }
        None
    }

    /// Allocate a tracer reference and link it at the head (`new_tracer_ref`).
    pub fn insert(&mut self, session: S, flags: u64, tracer: Tr) {
        self.first_ref = Some(Box::new(ErtsTracerRef {
            next: self.first_ref.take(),
            session,
            flags: AtomicU32::new(flags.try_into().expect("32-bit trace flags")),
            tracer,
        }));
    }

    /// Unlink and free refs that no longer belong to the tracee.
    pub fn retain(&mut self, mut keep: impl FnMut(&ErtsTracerRef<Tr, S>) -> bool) {
        let mut link = &mut self.first_ref;
        while let Some(reference) = link {
            if keep(reference) {
                link = &mut link.as_mut().expect("current tracee link").next;
            } else {
                *link = link.take().and_then(|mut reference| reference.next.take());
            }
        }
    }

    /// Free all tracer refs (`delete_all_trace_refs`).
    pub fn clear(&mut self) {
        self.retain(|_| false);
    }
}

impl<Tr, S> Drop for ErtsTracee<Tr, S> {
    fn drop(&mut self) {
        self.clear();
    }
}

impl<T: Task> Scheduler<T> {
    /// `erts_proc_lookup_raw`: lend a process pointer for the lifetime of the callback.
    pub fn with_proc_lookup<R>(&self, pid: Pid, f: impl FnOnce(&Process<T>) -> R) -> Option<R> {
        self.with_proc_lookup_raw(pid, |proc| f(proc))
    }

    /// Queue one trace NIF message. A failed MSGQ trylock or an existing queue for the
    /// receiver appends the message to the tracee's FIFO for that receiver.
    // Port of erts/emulator/beam/erl_nif.c:998-1083 (enif_send), OTP-29.1.1.
    pub fn enif_send_trace(
        &self,
        tracee: &Process<T>,
        sender: Option<Pid>,
        receiver: Pid,
        prepare: impl FnOnce() -> Option<T::Message>,
    ) -> bool {
        self.with_proc_lookup_raw(receiver, |target| {
            if target.input.state().load(Ordering::Relaxed) & psflg::EXITING != 0 {
                return false;
            }
            let from = sender.map_or(Term::atom(arinsal_term::atoms::UNDEFINED), Term::from);
            let Some(message) = prepare() else {
                return false;
            };
            let mut message = crate::plain_message_node(from, message);
            let mut queue = tracee.lock_trace();
            let pending = queue.for_receiver(receiver);
            if pending.is_none()
                && let Some(msgq) = target.input.try_lock_msgq()
            {
                drop(queue);
                let mut messages = SignalQueue::new_unbound();
                messages.init();
                messages.push_back_node(message);
                self.inner
                    .queue_trace_messages(sender, target, &mut messages, 1, Some(msgq), None);
                return true;
            }
            // erl_nif.c (enif_send): `ERL_MESSAGE_TOKEN(mp) = am_undefined`.
            message.message_words_mut().token =
                arinsal_term::Term::atom(arinsal_term::atoms::UNDEFINED);
            if let Some(messages) = pending {
                messages.push_back_node(message);
            } else {
                queue.insert(receiver, message);
                drop(queue);
                self.inner.schedule_flush_trace_messages(tracee, false);
            }
            true
        })
        .unwrap_or(false)
    }
}

impl<T: Task> Inner<T> {
    // Port of erts/emulator/beam/erl_process.c:11705 (erts_schedule_flush_trace_messages),
    // OTP-29.1.1. Dirty-running tracees are also serviced by ordinary scheduler 1's aux work.
    pub(crate) fn schedule_flush_trace_messages(&self, tracee: &Process<T>, force_on_proc: bool) {
        let pid = tracee.pid();
        let state = tracee.input.state();
        const DIRTY_RUNNING: u32 = psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS;
        if force_on_proc || state.load(Ordering::Relaxed) & DIRTY_RUNNING == 0 {
            if let Some(task) = T::trace_flush_task(pid) {
                let _ = self.erts_schedule_process_sys_task(
                    pid,
                    tracee.user_priority(),
                    task,
                    psflg::EXITING,
                    None,
                );
            }
            if force_on_proc || state.load(Ordering::SeqCst) & DIRTY_RUNNING == 0 {
                return;
            }
        }
        crate::erts_schedule_misc_aux_work(
            1,
            flush_dirty_trace_messages::<T>,
            misc_aux_work::boxed_arg(pid),
        );
    }

    // Port of erts/emulator/beam/erl_message.c:528-560 (erts_queue_proc_message[s]), OTP-29.1.1.
    fn queue_trace_messages<'a>(
        &self,
        sender: Option<Pid>,
        target: &'a crate::ProcRef<T>,
        messages: &mut SignalQueue<crate::Event<T::Message>>,
        num_msgs: usize,
        msgq: Option<crate::ProcLockGuard<'a, SignalQueue<crate::Event<T::Message>>>>,
        local: Option<&crate::Local<T>>,
    ) {
        if sender == Some(target.pid()) {
            target.set_maybe_self_sigs();
        }
        let pending = if msgq.is_some() && sender.is_some() {
            crate::with_pending_slot(local, |slot| slot.take_for(target.id())).flatten()
        } else {
            local.and_then(|local| local.pending_signal.take_for(target.id()))
        };
        let mut chain;
        let messages = if let Some(pending) = pending {
            chain = SignalQueue::new_unbound();
            chain.init();
            chain.push_back_node(pending);
            chain.append(messages);
            &mut chain
        } else {
            messages
        };
        let from = sender.map_or(Term::atom(arinsal_term::atoms::UNDEFINED), Term::from);
        let nonmsg = messages.has_non_messages();
        match target
            .input
            .queue_messages(&self.progress_domain, from, messages, num_msgs, msgq)
        {
            Some(state) if nonmsg => self.erts_proc_notify_new_sig(target, state, psflg::ACTIVE),
            Some(_) => self.erts_proc_notify_new_message(target),
            None if nonmsg => {
                // erl_message.c::queue_messages restores the prepended pending signal
                // before cleaning up the messages to an exiting receiver.
                let pending = messages
                    .pop_front_signal()
                    .expect("prepended pending signal");
                let previous =
                    crate::with_pending_slot(local, |slot| slot.replace(target.pid(), pending))
                        .expect("a pending signal belongs to a normal scheduler");
                debug_assert!(previous.is_none());
            }
            None => {}
        }
    }

    pub(crate) fn flush_trace_messages(
        &self,
        tracee: &Process<T>,
        local: Option<&crate::Local<T>>,
    ) -> i32 {
        raw::flush(tracee, |receiver, messages, num_msgs| {
            let queue = |target: &crate::ProcRef<T>| {
                if target.input.state().load(Ordering::Relaxed) & psflg::EXITING != 0 {
                    return false;
                }
                self.queue_trace_messages(
                    Some(tracee.pid()),
                    target,
                    messages,
                    num_msgs,
                    None,
                    local,
                );
                true
            };
            if crate::thr_progress::is_managed_thread_of(&self.progress) {
                self.table
                    .with_live_managed(receiver, queue)
                    .unwrap_or(false)
            } else {
                self.table.with_live(receiver, queue).unwrap_or(false)
            }
        })
    }
}

// Port of erts/emulator/beam/erl_process.c:11684 (flush_dirty_trace_messages), OTP-29.1.1.
fn flush_dirty_trace_messages<T: Task>(arg: crate::ErtsMiscAuxWorkArgument) {
    let pid = *misc_aux_work::take_boxed_arg::<Pid>(arg);
    crate::erts_get_scheduler_data::<T, _>(|esdp| {
        let inner = &esdp.run_queue;
        if let Some(proc) = inner.table.lookup(pid) {
            let _main = proc.lock_main();
            if proc.input.state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
                inner.flush_trace_messages(&proc, None);
            }
        }
    });
}

impl<T: Task> RunCtx<'_, T> {
    /// The live process pointer to put in `ErlNifEnv.tracee` for this synchronous call.
    pub fn tracee(&self) -> &Process<T> {
        &self.proc
    }

    /// Drain trace messages as `ERTS_PSTT_FTMQ` or at process exit, holding MAIN.
    pub fn flush_trace_messages(&self) -> i32 {
        self.esdp
            .run_queue
            .flush_trace_messages(&self.proc, self.esdp.local())
    }
}
