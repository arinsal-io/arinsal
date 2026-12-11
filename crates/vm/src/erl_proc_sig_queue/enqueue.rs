// Port of erts/emulator/beam/erl_proc_sig_queue.c, OTP-29.1.1.

use crate::erl_process::{
    DirtySignals, PendingSlot, erl_trace, in_dirty_state_word, need_dirty_sig_handling, raw,
    sched_data_key,
};
use crate::*;
use arinsal_term::message::sigtag;
use std::sync::atomic::Ordering;

/// Run `f` on the pending signal slot of the normal scheduler running the caller.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1081-1082 (proc_queue_signal), OTP-29.1.1.
#[inline(always)]
pub(crate) fn with_pending_slot<R>(
    esdp: Option<&ErtsSchedulerData>,
    f: impl FnOnce(&PendingSlot) -> R,
) -> Option<R> {
    match esdp {
        Some(esdp) => esdp.as_normal().map(|esdp| f(&esdp.pending_signal)),
        None => sched_data_key::erts_get_scheduler_data(|esdp| {
            esdp.as_normal().map(|esdp| f(&esdp.pending_signal))
        })
        .flatten(),
    }
}
/// Queue a monitor target half directly (`erts_proc_sig_send_monitor`), returning the target
/// half untouched when the receiver is gone.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2954 (erts_proc_sig_send_monitor), OTP-29.1.1.
#[inline]
pub fn erts_proc_sig_send_monitor(
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    target: crate::proc_create::ProcessMonitor,
) -> Result<(), crate::proc_create::ProcessMonitor> {
    let mut node = Some(crate::proc_create::ProcessMonitorData::target_monitor_signal(target));
    if proc_queue_signal(sender, from, to, &mut node, false, sigtag::OP_MONITOR) {
        Ok(())
    } else {
        Err(crate::proc_create::ProcessMonitorData::take_signal_half(
            node.expect("rejected monitor"),
        ))
    }
}

/// Queue a prepared NIF select message as `OP_NIF_SELECT`. A dead recipient leaves ownership
/// of the node with the caller.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2619 (erts_proc_sig_send_nif_select),
// OTP-29.1.1.
pub fn erts_proc_sig_send_nif_select(
    to: Pid,
    node: OwnedSignal<Event>,
) -> Result<(), OwnedSignal<Event>> {
    debug_assert_eq!(sigtag::op(node.tag()), sigtag::OP_NIF_SELECT);
    let mut node = Some(node);
    let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
    if proc_queue_signal(None, from, to, &mut node, false, sigtag::OP_NIF_SELECT) {
        Ok(())
    } else {
        Err(node.expect("rejected select signal"))
    }
}

/// Send the link half as its signal, returning that half if the process has gone.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link), OTP-29.1.1.
pub fn erts_proc_sig_send_link(
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    node: OwnedSignal<Event>,
) -> Result<(), OwnedSignal<Event>> {
    debug_assert_eq!(sigtag::OP_LINK, sigtag::op(node.tag()));
    let mut node = Some(node);
    if proc_queue_signal(sender, from, to, &mut node, false, sigtag::OP_LINK) {
        Ok(())
    } else {
        Err(node.expect("rejected link"))
    }
}

/// Send a signal via the current scheduler data and the receiver's process table slot.
/// On success the queue takes the node. On failure it remains owned by the sender.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1076 (proc_queue_signal), OTP-29.1.1.
pub(crate) fn proc_queue_signal(
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    signal: &mut Option<OwnedSignal<Event>>,
    force_flush: bool,
    op: u32,
) -> bool {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal:
    // `ASSERT(ERTS_SIG_IS_NON_MSG(sig))`), OTP-29.1.1: messages go through
    // erts_queue_proc_message.
    debug_assert!(signal.as_ref().is_some_and(mailbox::non_message_signal));
    debug_assert_eq!(
        op,
        sigtag::op(signal.as_ref().expect("signal to enqueue").tag())
    );
    debug_assert!(sender.is_none_or(|sender| sender.id() == from.word()));
    // erl_proc_sig_queue.c:1082-1083: `esdp = erts_get_scheduler_data()`, then
    // `is_normal_sched`.
    sched_data_key::with_scheduler_data(|esdp| {
        let normal = esdp.and_then(ErtsSchedulerData::as_normal);
        if let Some(normal_esdp) = normal {
            // erl_proc_sig_queue.c:1104-1145: a normal scheduler holds a process monitor
            // in esdp->pending_signal; a second monitor swaps and sends the previous one.
            if op == sigtag::OP_MONITOR
                && sigtag::ty(signal.as_ref().expect("monitor to enqueue").tag())
                    == sigtag::TYPE_MON_PROC
            {
                let Some((previous_to, previous)) = normal_esdp
                    .pending_signal
                    .replace(to, signal.take().expect("monitor to hold"))
                else {
                    return true;
                };
                let mut previous = Some(previous);
                if !queue_signal_inner(
                    Some(normal_esdp),
                    sender,
                    from,
                    previous_to,
                    &mut previous,
                    None,
                    false,
                    sigtag::OP_MONITOR,
                ) {
                    bounce_rejected_monitor(sender, from, previous.expect("rejected monitor"));
                }
                return true;
            }
            // erl_proc_sig_queue.c:1146-1166: a subsequent signal to the same target carries
            // the held monitor ahead of it.
            let pending = normal_esdp.pending_signal.take_for(to.word());
            return queue_signal_inner(
                Some(normal_esdp),
                sender,
                from,
                to,
                signal,
                pending,
                force_flush,
                op,
            );
        }
        queue_signal_inner(None, sender, from, to, signal, None, force_flush, op)
    })
}

#[cold]
#[inline(never)]
fn lookup_raw_unmanaged(to: Pid) -> Option<ProcRef> {
    erts_proc().lookup_raw_inc_refc(to)
}

#[cold]
#[inline(never)]
fn queue_traced_link(
    sender: &Process,
    from: arinsal_term::Term,
    process: &ProcPtr,
    signal: &mut Option<OwnedSignal<Event>>,
    pending: Option<OwnedSignal<Event>>,
) -> bool {
    let mut run = ErtsSignalInQueue::new_unbound();
    run.init();
    run.push_back_node(signal.take().expect("link to trace"));
    erl_trace::sig_enqueue_trace(sender, &mut run);
    let has_pending = pending.is_some();
    if let Some(pending) = pending {
        run.prepend_non_message(pending);
    }
    if let Some((state, _)) =
        process.enqueue_signal_run(process.proc_state(), from, &mut run, 0, None)
    {
        process.erts_proc_notify_new_sig(state, 0);
        return true;
    }
    let held = has_pending.then(|| run.pop_front_signal().expect("pending monitor"));
    while let Some(node) = run.pop_front_signal() {
        if run.is_empty() {
            if let Some(held) = held {
                bounce_rejected_monitor(Some(sender), from, held);
            }
            *signal = Some(node);
            return false;
        }
    }
    unreachable!("rejected signal run ends at the link")
}

/// Look up the receiver and enqueue the signal with any monitor held for the same receiver.
/// A failed lookup answers the held monitor with `noproc` and leaves the signal with its owner.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal, from `rp =
// erts_proc_lookup_raw(pid)` / `first_last_done`), OTP-29.1.1.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn queue_signal_inner(
    esdp: Option<&ErtsSchedulerData>,
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    signal: &mut Option<OwnedSignal<Event>>,
    pending: Option<OwnedSignal<Event>>,
    force_flush: bool,
    op: u32,
) -> bool {
    // erl_proc_sig_queue.c:1181 and erl_process.h (erts_proc_lookup_raw): a normal
    // scheduler keeps the target alive through its thread-progress interval. Other
    // callers hold the counted result of erts_proc_lookup_raw_inc_refc.
    let retained;
    let process = if esdp.is_some() {
        erts_proc().erts_proc_lookup_raw(to, |proc| proc.ptr())
    } else {
        retained = lookup_raw_unmanaged(to);
        retained.as_ref().map(ProcRef::ptr)
    };
    let Some(process) = process else {
        if let Some(held) = pending {
            bounce_rejected_monitor(sender, from, held);
        }
        return false;
    };
    queue_signal_first_last_done(process, sender, from, signal, pending, force_flush, op)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal, first_last_done), OTP-29.1.1.
#[inline(always)]
fn queue_signal_first_last_done(
    process: ProcPtr,
    sender: Option<&Process>,
    from: arinsal_term::Term,
    signal: &mut Option<OwnedSignal<Event>>,
    pending: Option<OwnedSignal<Event>>,
    force_flush: bool,
    op: u32,
) -> bool {
    // erl_proc_sig_queue.c:1190-1205 (proc_queue_signal): mark a self signal, then enqueue
    // first..last as one run, including any process monitor held for this receiver.
    if sender.is_some_and(|sender| std::ptr::eq(sender, &**process)) {
        process.set_maybe_self_sigs();
    }
    if op == sigtag::OP_LINK
        && let Some(sender) = sender
        && sender.erts_trace_flags() & (erl_trace::F_TRACE_SOL | erl_trace::F_TRACE_SOL1) != 0
    {
        return queue_traced_link(sender, from, &process, signal, pending);
    }
    let node = signal.take().expect("signal to enqueue");
    let (first, last) = match pending {
        Some(held) => (held, Some(node)),
        None => (node, None),
    };
    match process.push_routed_chain(
        process.proc_state(),
        || signal_buffer_slot(from),
        first,
        last,
        0,
        force_flush,
    ) {
        Ok(state) => {
            process.erts_proc_notify_new_sig(state, 0);
            true
        }
        // erl_proc_sig_queue.c:1221-1241: FREE rejects the original signal and the held
        // monitor is answered with noproc.
        Err((first, None)) => {
            *signal = Some(first);
            false
        }
        Err((first, Some(last))) => {
            bounce_rejected_monitor(sender, from, first);
            *signal = Some(last);
            false
        }
    }
}
/// Send the current process's pending monitor before scheduling it out.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1254 (erts_proc_sig_send_pending), OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_pending(c_p: &Process, esdp: &ErtsSchedulerData) {
    let normal = esdp
        .as_normal()
        .expect("only a normal scheduler holds a pending monitor");
    let (to, sig) = normal.pending_signal.take().expect("pending monitor");
    let from = c_p.pid().into();
    debug_assert_eq!(from, crate::process::Message::monitor_signal_origin(&sig));
    send_held_monitor(Some(c_p), from, to, sig);
}
/// Publish the held monitor only when it is for `to`, so the signal to `to` goes after it.
/// `to` is the receiver's tagged id word (`receiver->common.id`).
#[inline(always)]
pub(crate) fn send_pending_signal_to(to: u64) {
    erts_get_scheduler_data(|esdp| {
        if let Some(normal) = esdp.as_normal()
            && let Some(sig) = normal.pending_signal.take_for(to)
        {
            let from = crate::process::Message::monitor_signal_origin(&sig);
            send_held_monitor(None, from, Pid::from_pixdata(to >> 4), sig);
        }
    });
}

/// Send a held process monitor now: `proc_queue_signal` of the monitor itself, from its
/// sender (`c_p->common.id`, the node's sender). The monitor BIF has already returned, so a
/// dead target must bounce DOWN (erl_proc_sig_queue.c:1131-1135 and
/// erts_proc_sig_send_pending, `erts_proc_sig_send_monitor_down(.., am_noproc)`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal, erts_proc_sig_send_pending),
// OTP-29.1.1.
#[inline(never)]
fn send_held_monitor(
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    sig: OwnedSignal<Event>,
) {
    let Some(process) = erts_proc().erts_proc_lookup_raw(to, |proc| proc.ptr()) else {
        bounce_rejected_monitor(sender, from, sig);
        return;
    };
    let mut sig = Some(sig);
    if !queue_signal_first_last_done(
        process,
        sender,
        from,
        &mut sig,
        None,
        false,
        sigtag::OP_MONITOR,
    ) {
        bounce_rejected_monitor(None, to.into(), sig.expect("rejected monitor"));
    }
}

/// Bounce `am_noproc` directly using the held monitor's target half (zero allocation), matching
/// `erts_proc_sig_send_monitor_down(sender, from, (ErtsMonitor*)pend_sig, am_noproc)`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1140,1153,1235,2814
// (proc_queue_signal, erts_proc_sig_send_monitor_down), OTP-29.1.1.
#[cold]
#[inline(never)]
fn bounce_rejected_monitor(
    sender: Option<&Process>,
    from: arinsal_term::Term,
    held: OwnedSignal<Event>,
) {
    // Only an ERTS_MON_TYPE_PROC monitor is held (proc_queue_signal), and its origin is the
    // process that sent it (erts_proc_sig_send_monitor_down(sender, from, ..)).
    let half = crate::proc_create::ProcessMonitorData::take_signal_half(held);
    let watcher = Pid::from_internal(half.view().other());
    crate::process::send_monitor_down_signal(
        sender,
        from,
        watcher,
        half,
        arinsal_term::Term::atom(arinsal_term::atoms::NOPROC),
    );
}
/// `ErtsSchedSignalNotify`: what a fetch that lost a race with a sender-buffer insert asks
/// `sched_sig_notify` to do for process `pid`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1312-1316 (ErtsSchedSignalNotify), OTP-29.1.1.
struct ErtsSchedSignalNotify {
    pid: Pid,
    msig: bool,
    nmsig: bool,
}

/// The tail of `erts_proc_sig_fetch__`: when the fetch set an in-queue bit again on a process
/// missing the matching active flag, schedule `sched_sig_notify` as misc aux work, since the
/// locks the fetcher holds are unknown there. `pid` is read only then.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1494-1508 (erts_proc_sig_fetch__), OTP-29.1.1.
#[inline(always)]
pub fn erts_schedule_sched_sig_notify(pid: impl FnOnce() -> Pid, notify: SigNotify) {
    if !notify.any() {
        return;
    }
    // `esdp && esdp->type == ERTS_SCHED_NORMAL ? (int) esdp->no : 1`.
    let tid = match sched_data_key::erts_get_scheduler_id() {
        0 => 1,
        no => no,
    };
    let ssnp = ErtsSchedSignalNotify {
        pid: pid(),
        msig: notify.msig,
        nmsig: notify.nmsig,
    };
    misc_aux_work::schedule_owned(tid, move || sched_sig_notify(ssnp));
}

/// `sched_sig_notify`: notify the process unless the flags it was asked about are handled or
/// another thread set the active flag meanwhile.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1528-1564 (sched_sig_notify), OTP-29.1.1.
fn sched_sig_notify(ssnp: ErtsSchedSignalNotify) {
    sched_data_key::erts_get_scheduler_data(|esdp| {
        erts_proc_lookup_raw(esdp, ssnp.pid, |proc| {
            let state = proc.proc_ref().proc_state().load(Ordering::Acquire);
            let mut nmsig = ssnp.nmsig;
            let mut msig = ssnp.msig;
            if nmsig
                && (state & (psflg::SIG_Q | psflg::NMSG_SIG_IN_Q) == 0
                    || state & psflg::ACTIVE_SYS != 0)
            {
                // Either already handled or someone else set the active-sys flag.
                nmsig = false;
            }
            if msig && state & psflg::ACTIVE != 0 {
                // Someone else set the active flag.
                msig = false;
            }
            if nmsig {
                let enable = if msig { psflg::ACTIVE } else { 0 };
                proc.proc_ref().erts_proc_notify_new_sig(state, enable);
            } else if msig {
                proc.proc_ref().erts_proc_notify_new_message(0);
            }
        })
    });
}
/// Notify a receiver with the process locks already held by the caller.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message), OTP-29.1.1.
pub fn erts_proc_notify_new_message(process: &ProcRef, locks: ErtsProcLocks) {
    process.erts_proc_notify_new_message(locks);
}

/// Deferred notification when a held minor lock prevents sending to the dirty signal handler.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1009 (ErtsDirtySignalHandlerNotification),
// OTP-29.1.1.
struct ErtsDirtySignalHandlerNotification {
    pid: Pid,
    priority: Option<Priority>,
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:1016 (delayed_notify_dirty_signal_handler),
// OTP-29.1.1.
fn delayed_notify_dirty_signal_handler(notification: ErtsDirtySignalHandlerNotification) {
    sched_data_key::erts_get_scheduler_data(|esdp| {
        erts_proc_lookup(esdp, notification.pid, |proc| {
            let state = proc.proc_ref().proc_state().load(Ordering::Acquire);
            if need_dirty_sig_handling(state) {
                notify_dirty_signal_handler(notification.pid, state, notification.priority);
            }
        });
    });
}
/// Handle pending signals for a process running on a dirty scheduler.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
// (`erts_internal_dirty_process_handle_signals_1`), OTP-29.1.1: the main process lock is
// taken with a try-lock.
pub fn erts_internal_dirty_process_handle_signals_1(
    pid: Pid,
    handle: impl FnOnce(&mut CP<'_>, u32) -> bool,
) -> DirtySignals {
    erts_proc()
        .erts_proc_lookup_raw(pid, |process| {
            let state = process.proc_state().load(Ordering::Acquire);
            if !in_dirty_state_word(state) {
                return DirtySignals::Normal;
            }
            if state & (psflg::SIG_Q | psflg::SIG_IN_Q) == 0 {
                return DirtySignals::Idle;
            }
            let cell = process.try_lock_main();
            let state = process.proc_state().load(Ordering::SeqCst);
            if state & psflg::FREE != 0 {
                return DirtySignals::NoProc;
            }
            if !need_dirty_sig_handling(state) {
                return DirtySignals::Normal;
            }
            let Some(mut cell) = cell else {
                return DirtySignals::More;
            };
            if handle(&mut CP::new(process, &mut cell), state) {
                DirtySignals::Handled
            } else {
                DirtySignals::More
            }
        })
        .unwrap_or(DirtySignals::NoProc)
}

impl ProcRef {
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2063 (erts_proc_notify_new_sig), OTP-29.1.1.
    #[inline]
    pub(crate) fn erts_proc_notify_new_sig(&self, mut state: u32, enable: u32) {
        if state & (psflg::EXITING | psflg::ACTIVE_SYS) == 0 || !state & enable != 0 {
            state = self
                .active_sys_enqueue(None, enable, Some(state), psflg::FREE)
                .state;
        }
        if in_dirty_state_word(state) {
            self.erts_ensure_dirty_proc_signals_handled(state, None, 0);
        }
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message),
    // OTP-29.1.1. MSGQ orders the state load after a receiver that cleared ACTIVE to wait.
    #[inline]
    pub(crate) fn erts_proc_notify_new_message(&self, locks: ErtsProcLocks) {
        let state = self.proc_state().load(Ordering::Relaxed);
        if state & psflg::ACTIVE == 0 {
            self.schedule_process(Some(state), locks);
        }
        if need_dirty_sig_handling(state) {
            self.erts_ensure_dirty_proc_signals_handled(state, None, locks);
        }
    }
}

/// Send the target pid to the dirty sys process for its priority.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:979 (notify_dirty_signal_handler), OTP-29.1.1.
fn notify_dirty_signal_handler(pid: Pid, state: u32, priority: Option<Priority>) {
    debug_assert_ne!(state & (psflg::DIRTY_WORK | psflg::DIRTY_RUNNING), 0);
    let Some(handlers) = raw::dirty_signal_handlers() else {
        return;
    };
    let priority = priority.unwrap_or_else(|| Priority::from_index(psflg::usr_prio(state) as u8));
    let handler = handlers.for_priority(priority);
    let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
    let mut message = erts_alloc_message_term(pid.into());
    message.set_from(from);
    handler.erts_queue_proc_message(0, from, message, None);
}
impl Process {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1039
    // (erts_ensure_dirty_proc_signals_handled), OTP-29.1.1.
    pub(crate) fn erts_ensure_dirty_proc_signals_handled(
        &self,
        state: u32,
        priority: Option<Priority>,
        locks: ErtsProcLocks,
    ) {
        let pid = self.pid();
        if locks & process_lock::ERTS_PROC_LOCKS_ALL_MINOR == 0 {
            notify_dirty_signal_handler(pid, state, priority);
        } else {
            let tid = sched_data_key::erts_get_scheduler_id().max(1);
            misc_aux_work::schedule_owned(tid, move || {
                delayed_notify_dirty_signal_handler(ErtsDirtySignalHandlerNotification {
                    pid,
                    priority,
                });
            });
        }
    }
}
