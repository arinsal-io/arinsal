//! The suspend protocol (erts erl_process.c:9013-9200, 7235-7330, 9369-9413, and the suspend
//! cases of erl_proc_sig_queue.c handle_suspend and the monitor-down path).
//!
//! A suspend by one process of another is a suspend monitor: the suspender holds the counter, the
//! suspendee holds the ACTIVE bit, both in one shared object (erts `ErtsMonitorSuspend`). The
//! suspendee counts its active suspends (erts `p->rcount`), and its `SUSPENDED` state bit is the
//! source of truth for "suspended", as erts' `ERTS_PSFLG_SUSPENDED` is.

use std::sync::atomic::{AtomicUsize, Ordering};

use arinsal_sched::{Payload, Pid, RunCtx, Signal, psflg};

use arinsal_term::{Term, TermBuilder, size_object};

use crate::monitor_link::node_type;
use crate::proc_create::{ProcessMonitor, ProcessMonitorData};
use crate::process::{Message, MessageNode, Runtime};
use crate::{Process, VmError};

/// Set by the suspendee once it applied the suspends (`ERTS_MSUSPEND_STATE_FLG_ACTIVE`).
const ACTIVE: usize = 1 << (usize::BITS - 1);
const COUNT_MASK: usize = ACTIVE - 1;

/// Sets or clears the `SUSPENDED` bit of the process's own state word (erts
/// `ERTS_PSFLG_SUSPENDED` in `p->state`), written only by the suspendee itself or under its
/// main lock. The word is reached through the process, not its process-table entry, so an
/// exiting process that has left the table suspends as erts' does after
/// ERTS_CONTINUE_EXIT_FREE.
// Port of erts/emulator/beam/erl_process.c:7235 (suspend_process: `erts_atomic32_read_bor_relb(
// &p->state, ERTS_PSFLG_SUSPENDED)`), OTP-29.1.1.
fn mirror_bit(process: &Process, on: bool) {
    let state = &process.heap.abi.state;
    if on {
        state.fetch_or(psflg::SUSPENDED, Ordering::AcqRel);
    } else {
        state.fetch_and(!psflg::SUSPENDED, Ordering::AcqRel);
    }
}

/// Whether `pid` is suspended, read from its state bit (cross-thread safe).
pub(crate) fn suspended_bit(runtime: &Runtime, pid: Pid) -> bool {
    runtime
        .scheduler()
        .ok()
        .and_then(|scheduler| {
            scheduler.with_proc_state(pid, |state| {
                state.load(Ordering::Acquire) & psflg::SUSPENDED != 0
            })
        })
        .unwrap_or(false)
}

/// What `erts_internal_suspend_process_2` decided (erl_process.c:9013-9163).
pub(crate) struct SuspendOutcome {
    /// The suspend count of this process changed (`res` is `true`).
    pub(crate) changed: bool,
    /// The caller waits for a `{Ref, Res}` reply (`sync`).
    pub(crate) sync: bool,
    /// The target is gone: the monitor was dropped again.
    pub(crate) noproc: bool,
}

/// `erts_internal_suspend_process_2` (erl_process.c:9013) for a remote target. `Err` is a full
/// counter. A target that is not running, not exiting and has no pending signals is suspended
/// directly under its main lock (`erts_try_lock_sig_free_proc`, `suspend_process`); any other
/// gets the suspend signal.
pub(crate) fn suspend_remote(
    process: &mut Process,
    origin: Pid,
    target: Pid,
    unless_suspending: bool,
    asynchronous: bool,
) -> Result<SuspendOutcome, ()> {
    if unless_suspending && let Some(monitor) = process.monitors.suspend_lookup(target.into()) {
        return Ok(SuspendOutcome {
            changed: false,
            sync: !asynchronous && monitor.suspend_state().load(Ordering::Relaxed) & ACTIVE == 0,
            noproc: false,
        });
    }

    let (monitor, mut target_half) = process.monitors.suspend_lookup_create(
        process.heap.alloc_ix(),
        origin.into(),
        target.into(),
    );
    let state = monitor.suspend_state();
    let mstate = state.fetch_add(1, Ordering::Release) + 1;
    if mstate & COUNT_MASK == COUNT_MASK {
        state.fetch_sub(1, Ordering::Relaxed);
        return Err(());
    }
    if target_half.is_none() {
        return Ok(SuspendOutcome {
            changed: true,
            sync: !asynchronous && mstate & ACTIVE == 0,
            noproc: false,
        });
    }

    if let Ok(scheduler) = process.runtime.scheduler() {
        match scheduler.suspend_signal_free(
            target,
            Process::sig_cont_empty,
            |rp| {
                rp.heap.abi.rcount += 1;
                rp.runtime.erts_pause_proc_timer(rp);
            },
            |rp| {
                let half = target_half.take().expect("new suspend target half");
                rp.lt_monitors.insert(half);
                state.fetch_or(ACTIVE, Ordering::Release);
            },
        ) {
            Ok(()) => {
                return Ok(SuspendOutcome {
                    changed: true,
                    sync: false,
                    noproc: false,
                });
            }
            Err(arinsal_sched::SignalFreeError::NoProcess) => {}
            Err(arinsal_sched::SignalFreeError::Busy) => {
                let half = target_half.take().expect("new suspend target half");
                match scheduler.signal_ordered_node(
                    origin.into(),
                    target,
                    ProcessMonitorData::half_signal(half),
                ) {
                    Ok(()) => {
                        return Ok(SuspendOutcome {
                            changed: true,
                            sync: !asynchronous,
                            noproc: false,
                        });
                    }
                    Err(error) => {
                        let (_, Signal::Monitor { half }) = error.into_parts() else {
                            unreachable!("rejected suspend monitor signal")
                        };
                        target_half = Some(half);
                    }
                }
            }
        }
    }
    let monitor = process
        .monitors
        .remove_suspend(target.into())
        .expect("new suspend origin half");
    ProcessMonitor::release_both(monitor, target_half.expect("new suspend target half"));
    Ok(SuspendOutcome {
        changed: true,
        sync: false,
        noproc: true,
    })
}

/// `erts_proc_sig_send_sync_suspend` (erl_proc_sig_queue.c:3192): queues the reply request behind
/// the suspend. A target that is gone is answered here, on the requester itself.
pub(crate) fn send_sync_suspend(
    process: &mut Process,
    me: Pid,
    target: Pid,
    tag: Term,
    reply: Term,
    asynchronous: bool,
) -> Result<bool, VmError> {
    let tag_words = size_object(tag);
    let mut node = arinsal_sched::plain_event_node_with_fragment(
        Payload::Signal(Signal::SyncSuspend),
        3 + tag_words + 3,
    );
    let mut heap = node.heap_fragment().expect("sync suspend fragment");
    let tag = arinsal_term::copy_struct(tag, &mut heap, tag_words).expect("sync suspend tag");
    let message = TermBuilder::new(&mut heap).tuple2(tag, reply);
    heap.set_sync_suspend_data(message, me.into(), asynchronous);
    let scheduler = process.runtime.scheduler()?;
    match scheduler.signal_ordered_node(me.into(), target, node) {
        Ok(()) => Ok(true),
        Err(error) => {
            let (_, reply) = prepare_sync_reply(error.into_node(), |asynchronous| {
                Some(Term::atom(if asynchronous {
                    arinsal_term::atoms::BADARG
                } else {
                    arinsal_term::atoms::EXITED
                }))
            });
            process
                .signal_probe()
                .expect("a running process has a signal queue")
                .send_self_node(me, reply)
                .map_err(|error| VmError::Unsupported(format!("sync suspend reply: {error}")))?;
            Ok(false)
        }
    }
}

/// `sync_suspend_reply` (erl_proc_sig_queue.c:5480): the target answers with its state at the
/// time it handles the request.
pub(crate) fn sync_reply(ctx: &mut RunCtx<'_, crate::Process>, node: MessageNode) {
    let (requester, reply) = sync_reply_node(node, ctx.proc_state().load(Ordering::Acquire));
    match ctx.queue_message_node(requester, reply) {
        Ok(()) | Err(arinsal_sched::Error::NoProcess) => {}
        Err(error) => panic!("a suspend reply has no send error except NoProcess: {error}"),
    }
}

/// Convert an already prepared sync request to its reply without moving its fragment.
pub(crate) fn sync_reply_node(node: MessageNode, state: u32) -> (Pid, MessageNode) {
    prepare_sync_reply(node, |asynchronous| {
        let atom = if state & psflg::EXITING != 0 {
            if asynchronous { "exited" } else { "badarg" }
        } else if state & psflg::SUSPENDED == 0 {
            if asynchronous {
                "not_suspended"
            } else {
                "internal_error"
            }
        } else {
            return None;
        };
        Some(crate::atom_cache::put(atom))
    })
}

fn prepare_sync_reply(
    mut node: MessageNode,
    result: impl FnOnce(bool) -> Option<Term>,
) -> (Pid, MessageNode) {
    let (message, requester) = Message::sync_suspend_data(&mut node, result);
    node.payload = Payload::Message(
        Message::combined_message(message),
        Term::atom(arinsal_term::atoms::SYSTEM),
    );
    arinsal_sched::event_node_set_tag(&mut node);
    (requester, node)
}

/// `resume_process_1` (erl_process.c:9181): drops one suspend of `target` this process holds.
/// `None` when this process holds none.
pub(crate) fn resume_remote(process: &mut Process, me: Pid, target: Pid) -> Option<()> {
    let monitor = process.monitors.suspend_lookup(target.into())?;
    let state = monitor.suspend_state().fetch_sub(1, Ordering::Release) - 1;
    if state & COUNT_MASK == 0 {
        let origin = process
            .monitors
            .remove_suspend(target.into())
            .expect("retiring suspend origin half");
        if let Ok(scheduler) = process.runtime.scheduler() {
            let _ = scheduler.signal_ordered_node(
                me.into(),
                target,
                ProcessMonitorData::half_signal(origin),
            );
        }
    }
    Some(())
}

/// Handle the target half of an exiting suspendee.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_MONITOR_DOWN), OTP-29.1.1.
pub(crate) fn suspendee_down(
    monitors: &mut crate::proc_create::MonitorTree,
    target: ProcessMonitor,
) {
    if let Some(origin) = monitors.remove_suspend_origin_of(&target) {
        ProcessMonitor::release_both(origin, target);
    }
}

/// Send the target half to the suspender when its suspendee exits.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
pub(crate) fn send_suspend_down(ctx: &mut RunCtx<'_, Process>, target: ProcessMonitor) {
    use arinsal_term::message::sigtag;
    let origin = Pid::from_internal(target.view().other());
    let signal =
        ProcessMonitorData::half_down_signal(target, Term::atom(arinsal_term::atoms::UNDEFINED));
    let _ = ctx.signal_node(origin, signal, sigtag::OP_MONITOR_DOWN);
}

/// `process_info(P, suspending)` rows `{Suspendee, Active, Outstanding}` for this process
/// (erl_bif_info.c:727): an applied suspend is active, one not yet applied is outstanding.
pub(crate) fn suspending_of(process: &Process) -> Vec<(Pid, usize, usize)> {
    process
        .monitors
        .iter()
        .filter(|monitor| monitor.kind() == node_type::MONITOR_SUSPEND)
        .map(|monitor| {
            let target = Pid::from_internal(monitor.other());
            let state = monitor.suspend_state().load(Ordering::Relaxed);
            let count = state & COUNT_MASK;
            if state & ACTIVE != 0 {
                (target, count, 0)
            } else {
                (target, 0, count)
            }
        })
        .collect()
}

/// Applies a suspend monitor on this process (erl_proc_sig_queue.c handle_suspend, erl_process.c:9140
/// activate_suspend_monitor): the process counts one more active suspend, and its timers pause.
pub(crate) fn activate(process: &mut Process, pid: Pid, state: &AtomicUsize) {
    process.runtime.erts_pause_proc_timer(process);
    if let Ok(scheduler) = process.runtime.scheduler() {
        scheduler.pause_target_timers(pid);
    }
    let old = state.fetch_or(ACTIVE, Ordering::Acquire);
    debug_assert_eq!(old & ACTIVE, 0);
    suspend_self(process);
}

/// Releases a suspend monitor on this process (erl_proc_sig_queue.c:6609): its ACTIVE bit clears and
/// the count drops; the last release clears `SUSPENDED` and resumes the timers.
pub(crate) fn release(process: &mut Process, pid: Pid, state: &AtomicUsize) {
    if state.fetch_and(!ACTIVE, Ordering::Acquire) & ACTIVE != 0 {
        resume_self(process);
        process.runtime.erts_resume_proc_timer(process);
        if let Ok(scheduler) = process.runtime.scheduler() {
            scheduler.resume_target_timers(pid);
        }
    }
}

/// Runtime-internal suspend of the calling process (erl_process.c:9369, erts_suspend): one suspend
/// it takes on itself, undone by [`resume_self`] or by [`Runtime::resume_internal`].
pub(crate) fn suspend_self(process: &mut Process) {
    process.heap.abi.rcount += 1;
    if process.heap.abi.rcount == 1 {
        mirror_bit(process, true);
    }
}

/// [`suspend_self`] as a condition: always true, so it can sit in an `&&` chain.
pub(crate) fn suspend_self_true(process: &mut Process) -> bool {
    suspend_self(process);
    true
}

/// Undoes one [`suspend_self`] of the calling process (erl_process.c:9402, erts_resume).
pub(crate) fn resume_self(process: &mut Process) -> bool {
    if process.heap.abi.rcount == 0 {
        return false;
    }
    process.heap.abi.rcount -= 1;
    let resumed = process.heap.abi.rcount == 0;
    if resumed {
        mirror_bit(process, false);
    }
    resumed
}

impl Runtime {
    /// Internal resume of `pid` from any thread: a signal the process applies itself, so the count
    /// is only ever changed by its own thread (erts_resume_processes takes the process lock).
    pub(crate) fn resume_internal(&self, pid: Pid) -> bool {
        self.scheduler()
            .is_ok_and(|scheduler| scheduler.signal(pid, pid, Signal::SuspendResume).is_ok())
    }

    /// Internal suspend of `pid` from another thread: the receiver takes the suspend when it
    /// handles the signal, as erts applies a suspend signal to a busy process.
    pub(crate) fn suspend_internal_remote(&self, pid: Pid) -> bool {
        self.scheduler()
            .is_ok_and(|scheduler| scheduler.signal(pid, pid, Signal::SuspendInternal).is_ok())
    }

    /// Whether `pid` is suspended (its state bit).
    pub(crate) fn suspend_active(&self, pid: Pid) -> bool {
        suspended_bit(self, pid)
    }

    /// `1` while `pid` is suspended and `0` otherwise: callers test for zero, as erts tests the
    /// state bit (`ERTS_PSFLG_SUSPENDED`); the count itself lives on the suspended process.
    pub(crate) fn suspend_total_of(&self, pid: Pid) -> u32 {
        u32::from(suspended_bit(self, pid))
    }
}
