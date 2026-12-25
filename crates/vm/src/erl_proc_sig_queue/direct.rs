//! Signals and messages their sender acts on itself. Beyond erts
//! (docs/runtime/direct-signals.md): erts queues every signal on the receiver, which fetches
//! and handles it when it runs. A receiver that executes nowhere and has no signal before this
//! one is in the state its own handler would find it in, so the sender may take the handler's
//! step under the receiver's main lock. The lock and state test is
//! `erts_try_lock_sig_free_proc` of erts/emulator/beam/erl_process.c, OTP-29.1.1, without the
//! message queue lock: messages do not order a monitor, a link or an alias.

use super::queues::MessageQueueList as MessageQueue;
use crate::erl_process::erl_trace;
use crate::monitor_link::{Link, LinkMut, node_flag, node_type};
use crate::proc_create::{ProcessMonitor, ProcessMonitorData, raw};
use crate::raw::erl_process_ffi::erts_system_monitor_long_msgq_on;
use crate::receive::FS_NON_FETCH_CNT_MASK;
use crate::sig_queue::OwnedSignal;
use crate::{
    CP, ERTS_PROC_LOCK_MAIN, ErtsProcLocks, Event, MainLock, MsgqLock, Pid, ProcRef, Process, psflg,
};
use arinsal_term::erl_proc_sig_queue::ErtsSignalRun;
use arinsal_term::message::sigtag;
use arinsal_term::pflags::{F_DELAY_GC, F_DEMONITORED, F_DISABLE_GC};
use arinsal_term::{PsFlg, Term};
use std::mem::ManuallyDrop;
use std::sync::atomic::Ordering;

/// Receiver states in which a signal goes through the queue: executing (its own code or a
/// dirty handler may be inside the fields a signal changes), exiting, or with a non-message
/// signal ahead of the new one.
const QUEUE_STATE: PsFlg = psflg::RUNNING
    .union(psflg::RUNNING_SYS)
    .union(psflg::DIRTY_RUNNING)
    .union(psflg::DIRTY_RUNNING_SYS)
    .union(psflg::EXITING)
    .union(psflg::FREE)
    .union(psflg::NMSG_SIG_IN_Q)
    .union(psflg::SIG_Q);

/// Receiver states in which a message goes through the outer queue: behind another message
/// there, and to a process that keeps its messages off heap or that is not about to run.
const MESSAGE_QUEUE_STATE: PsFlg = QUEUE_STATE
    .union(psflg::MSG_SIG_IN_Q)
    .union(psflg::OFF_HEAP_MSGQ)
    .union(psflg::SUSPENDED);

/// States of a process that leaves its scheduler and is to be scheduled in again, or exits.
const WAKING_STATE: PsFlg = psflg::ACTIVE
    .union(psflg::ACTIVE_SYS)
    .union(psflg::SYS_TASKS)
    .union(psflg::DIRTY_WORK)
    .union(psflg::EXITING)
    .union(psflg::FREE);

/// Whether the sender may act for `rp`, whose main lock it holds. A signal the sender queued
/// earlier shows in the state: it was set by this thread, or before the process moved here. A
/// parallel sender buffer may hold one whose bit a fetch just cleared, and a traced or
/// profiled receiver reports its scheduling, so both take the queue.
#[inline(always)]
fn is_sig_free(rp: &Process) -> bool {
    !rp.proc_state().read_nob().intersects(QUEUE_STATE)
        && !rp.has_buffers()
        && !is_traced(rp)
        && !crate::natives::misc::profile_runnable_procs()
}

/// Whether the wake-up by a queued signal would do nothing for `rp` but handle the signal. A
/// receiver with a collection due is collected when it is scheduled in (`ERTS_IS_GC_DESIRED` in
/// `erts_schedule`), so its signals wake it through the queue.
#[inline(always)]
fn may_stay_asleep(rp: &CP<'_>) -> bool {
    !raw::is_gc_desired(rp)
}

/// The collection that the demonitor of a client would have started when it woke the running
/// process `c_p`, which ended the monitor itself with its reply (`F_DEMONITORED`), and its cost
/// in reductions, at most `reds`. `c_p` leaves its scheduler; unless it now waits, the next schedule-in looks.
#[inline]
pub(crate) fn collect_after_reply(c_p: &mut CP<'_>, reds: u32) -> u32 {
    raw::set_process_flag(c_p.as_ptr(), F_DEMONITORED, false);
    let state = c_p.process().proc_state().read_nob();
    if state.intersects(WAKING_STATE)
        || !raw::is_gc_desired(c_p)
        || raw::process_flags(c_p).intersects(F_DELAY_GC | F_DISABLE_GC)
    {
        return 0;
    }
    let cost = raw::scheduler_gc_proc(c_p.as_ptr(), reds as i32);
    u32::try_from(cost).expect("reductions of a collection")
}

#[inline(always)]
fn is_traced(process: &Process) -> bool {
    process.erts_trace_flags() & !crate::trace::F_SENSITIVE != 0
}

/// Whether the running process `me` may have a signal other than a message left to handle. Read
/// under the main lock of `rp`, the answer covers everything `rp` sent.
#[inline(always)]
fn has_signals(me: &Process) -> bool {
    me.proc_state()
        .read_nob()
        .intersects(psflg::NMSG_SIG_IN_Q | psflg::SIG_Q)
        || me.has_buffers()
}

/// `erts_proc_trylock(rp, ERTS_PROC_LOCK_MAIN)` of a receiver the sender may act for.
#[inline(always)]
pub(super) fn try_lock_sig_free(rp: &ProcRef) -> Option<MainLock<'_>> {
    // The first test keeps the lock word of an executing receiver out of this cache.
    if rp.proc_state().read_nob().intersects(QUEUE_STATE) {
        return None;
    }
    let mut main = rp.try_lock_main()?;
    (is_sig_free(rp) && may_stay_asleep(&CP::new(rp, &mut main))).then_some(main)
}

/// Apply the process monitor held for the receiver of a message about to be queued, or give it
/// back to go ahead of that message in the queue. `rp_locks` has the main lock when the message
/// was built on the receiver's heap. That message wakes the receiver in any case.
#[inline]
pub(crate) fn try_apply_held_monitor(
    rp: &ProcRef,
    rp_locks: ErtsProcLocks,
    held: OwnedSignal<Event>,
) -> Option<OwnedSignal<Event>> {
    if rp_locks & ERTS_PROC_LOCK_MAIN == 0 {
        let Some(mut main) = rp.try_lock_main() else {
            return Some(held);
        };
        if !is_sig_free(rp) {
            return Some(held);
        }
        CP::new(rp, &mut main).insert_target_monitor(held);
        return None;
    }
    if !is_sig_free(rp) {
        return Some(held);
    }
    // The sender releases the lock after it queued the message.
    let mut main = ManuallyDrop::new(MainLock::from_held(rp.native_abi()));
    CP::new(rp, &mut main).insert_target_monitor(held);
    None
}

/// Append one message to the private queue of an on-heap receiver, where the fetch of its next
/// receive would put it, when no signal is queued ahead of it. The caller notifies the receiver
/// as for a message in the outer queue. `false` leaves the message to that queue: every message
/// of an off-heap receiver goes there, as do messages of a run and those to a process in the
/// middle of its queue.
#[inline(always)]
pub(crate) fn try_push_private(
    rp: &ProcRef,
    rp_locks: ErtsProcLocks,
    messages: &mut ErtsSignalRun<Event>,
) -> bool {
    if rp.proc_state().read_nob().intersects(MESSAGE_QUEUE_STATE)
        || erts_system_monitor_long_msgq_on.load(Ordering::Relaxed) != 0
    {
        return false;
    }
    if rp_locks & ERTS_PROC_LOCK_MAIN == 0 {
        let Some(mut main) = rp.try_lock_main() else {
            return false;
        };
        return CP::new(rp, &mut main).push_private(messages);
    }
    // The sender releases the lock after the wake-up.
    let mut main = ManuallyDrop::new(MainLock::from_held(rp.native_abi()));
    CP::new(rp, &mut main).push_private(messages)
}

/// Put the messages senders appended to the private queue of `rp`, as far as no receive has
/// reached them, back into the outer queue, whose lock the caller holds: receive tracing
/// starts, or there is a queue length limit, and both act on a message when it is fetched.
pub(crate) fn give_back_unfetched(rp: &mut CP<'_>, msgq: &mut MsgqLock<'_>) {
    if rp.heap().abi.sig_qs.unfetched.load(Ordering::Relaxed) == 0 {
        return;
    }
    let process = rp.process();
    MessageQueue::<Event>::new(&mut rp.heap_mut().abi.sig_qs)
        .give_back_unfetched(process.sig_inq(msgq));
    process.proc_state().read_bor_nob(psflg::MSG_SIG_IN_Q);
}

/// Apply a monitor, demonitor or link signal between processes, after the monitor held for the
/// same receiver, instead of queueing it. `false` leaves both with the caller, which queues them.
#[inline(always)]
pub(super) fn try_apply_signal(
    rp: &ProcRef,
    sender: Option<&Process>,
    signal: &mut Option<OwnedSignal<Event>>,
    held: &mut Option<OwnedSignal<Event>>,
    op: u32,
) -> bool {
    let ty = sigtag::ty(signal.as_ref().expect("signal to apply").tag());
    let between_processes = match op {
        sigtag::OP_MONITOR | sigtag::OP_DEMONITOR => ty == node_type::MONITOR_PROC,
        // A link from a process traced with `set_on_link` carries its trace flags.
        sigtag::OP_LINK => {
            ty == node_type::LINK_PROC
                && sender.is_some_and(|sender| {
                    sender.erts_trace_flags() & (erl_trace::F_TRACE_SOL | erl_trace::F_TRACE_SOL1)
                        == 0
                })
        }
        _ => false,
    };
    if !between_processes {
        return false;
    }
    let Some(mut main) = try_lock_sig_free(rp) else {
        return false;
    };
    let mut rp = CP::new(rp, &mut main);
    if let Some(held) = held.take() {
        rp.insert_target_monitor(held);
    }
    let signal = signal.take().expect("signal to apply");
    match op {
        sigtag::OP_MONITOR => rp.insert_target_monitor(signal),
        sigtag::OP_DEMONITOR => rp.remove_target_monitor(signal),
        _ => {
            // Already linked: `lookup_insert` hands the new half back and it is released.
            drop(
                rp.links_mut()
                    .lookup_insert(Link::from_signal_header(signal.into_raw().cast())),
            );
        }
    }
    true
}

/// Take both halves of the link between the running process `c_p` and `pid` out at once,
/// instead of an unlink signal to `pid` and its acknowledgement. The acknowledgement is ordered
/// behind the signals `pid` sent before: with one of those queued on `c_p` the signals are
/// used, as for a priority link, whose removal the owner accounts for.
pub(crate) fn try_unlink(c_p: &mut CP<'_>, pid: Pid) -> bool {
    let Some(rp) = crate::erl_process::proc_tab_lookup_raw(pid, |proc| proc.ptr()) else {
        return false;
    };
    let Some(mut main) = try_lock_sig_free(&rp) else {
        return false;
    };
    // Under the lock of `rp`, which keeps it from sending more.
    let me = c_p.process();
    if has_signals(me) {
        return false;
    }
    let mut rp = CP::new(&rp, &mut main);
    let removable = |link: LinkMut<'_>| link.view().unlinking() == 0 && !link.view().is_priority();
    let Some(peer) = rp.links_mut().delete_if(me.id(), removable) else {
        return false;
    };
    let mine = c_p.links_mut().delete_if(pid.into(), removable);
    match mine {
        Some(_) => true,
        None => {
            // No link to remove here, or a priority link.
            rp.links_mut().insert(peer);
            false
        }
    }
}

impl CP<'_> {
    /// The message step of `erts_proc_sig_fetch__` for one message and an empty middle queue.
    #[inline(always)]
    fn push_private(&mut self, messages: &mut ErtsSignalRun<Event>) -> bool {
        if self
            .process()
            .proc_state()
            .read_nob()
            .intersects(MESSAGE_QUEUE_STATE)
            || !is_sig_free(self.process())
        {
            return false;
        }
        let qs = &mut self.heap_mut().abi.sig_qs;
        if qs.cont.is_some() || !MessageQueue::new(qs).push_unfetched(messages) {
            return false;
        }
        qs.flags &= !FS_NON_FETCH_CNT_MASK;
        true
    }

    /// The `ERTS_SIG_Q_OP_MONITOR` step of a local process monitor.
    #[inline]
    fn insert_target_monitor(&mut self, signal: OwnedSignal<Event>) {
        let target: ProcessMonitor = ProcessMonitorData::take_signal_half(signal);
        self.lt_monitors_mut().insert(target);
    }

    /// The `ERTS_SIG_Q_OP_DEMONITOR` step of a local process monitor.
    #[inline]
    fn remove_target_monitor(&mut self, signal: OwnedSignal<Event>) {
        self.remove_origin(ProcessMonitorData::take_signal_half(signal));
    }

    /// Release both halves of the monitor of this process that `origin` belongs to.
    #[inline]
    fn remove_origin(&mut self, origin: ProcessMonitor) {
        match self.lt_monitors_mut().remove_target_of(&origin) {
            Some(target) => ProcessMonitor::release_both(origin, target),
            None => drop(origin),
        }
    }

    /// What handling a message that `sender` sends to `alias` would find and do now:
    /// `Some(true)` for an active alias, whose message is an ordinary one, `Some(false)` for an
    /// inactive one, whose messages are dropped. A message that ends its alias (`reply`,
    /// `reply_demonitor`) takes the alias out first, and with it the monitor of `sender` that
    /// the alias belongs to. `None` leaves the message to the receiver: a priority item, whose
    /// owner accounts for it, and a monitor of anyone but `sender`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_altact_msg: the alias step),
    // OTP-29.1.1.
    #[inline]
    pub(super) fn take_alias_message(&mut self, sender: &mut CP<'_>, alias: Term) -> Option<bool> {
        let Some(monitor) = self.monitors_mut().get(alias) else {
            return Some(false);
        };
        let flags = monitor.flags();
        let state = flags & node_flag::STATE_ALIAS_MASK;
        if state == 0 || flags & node_flag::SPAWN_PENDING != 0 {
            return Some(false);
        }
        if state != node_flag::STATE_ALIAS_ONCE {
            return Some(true);
        }
        if flags & (node_flag::PRIO_ALIAS | node_flag::PRIO_ML) != 0 {
            return None;
        }
        let of_sender = match flags & node_flag::TYPE_MASK {
            node_type::MONITOR_ALIAS => false,
            // The demonitor is a signal to `sender`, ordered behind those the receiver sent
            // before, the monitor itself among them. A traced one shows when it handles it.
            node_type::MONITOR_PROC
                if monitor.other() == sender.process().id()
                    && !has_signals(sender.process())
                    && !is_traced(sender.process()) =>
            {
                true
            }
            _ => return None,
        };
        let Ok(Some(mut origin)) = self.monitors_mut().remove_if(alias, |_| true) else {
            unreachable!("the alias was just found");
        };
        origin
            .view_mut()
            .update_flags(0, node_flag::STATE_ALIAS_MASK);
        if of_sender {
            sender.remove_origin(origin);
            raw::set_process_flag(sender.as_ptr(), F_DEMONITORED, true);
        }
        Some(true)
    }
}
