//! Wake affinity: the run queue a process or port starts from when a normal scheduler makes it
//! runnable (docs/runtime/wake-affinity.md).
//!
//! Beyond erts. erts starts from the entity's own run queue (`p->run_queue`, `prt->run_queue`),
//! which only emigration, evacuation and stealing change (erl_process.c
//! select_enqueue_run_queue, erl_port_task.c erts_port_task_schedule). A chain of processes that
//! wake each other then stays spread over the schedulers that once stole them, and every message
//! crosses schedulers. Here the chain gathers on the scheduler that runs it, as Go's `ready`
//! puts a goroutine on the waker's P (proc.go), within the limits Linux puts on affine wakeups
//! (kernel/sched/fair.c wake_affine, wake_wide).
//!
//! Only the starting queue is chosen here. The caller applies migration paths, changes the
//! queue and enqueues under the queue's lock exactly as erts does, so what is read from another
//! scheduler's queue (`flags`, `len`) and process (`last_run`) is a hint read with relaxed
//! ordering: a stale value costs a worse placement, never a lost wakeup.

use super::*;
use crate::{balance, run_queue};
use arinsal_term::psflg;
use std::sync::atomic::Ordering;

/// A run shorter than this many reductions costs less than moving its message and its process
/// to another scheduler and back (about 1,000 cycles on x86-64). A `gen_server:call/2` client
/// uses more; a process that receives a message and answers or stores it uses fewer.
const SHORT_RUN_REDS: u8 = 14;

/// `last_run` of a process that used up a time slice: its run goes on.
const RUN_CONTINUES: u8 = u8::MAX;

/// `last_run` after a schedule-out that used `reds` reductions, `previous` before it. A run
/// lasts from a wake to the next wait. One of several time slices is long, however short its
/// last slice is, and so is one that left a dirty scheduler.
fn run_length(previous: u8, is_normal_sched: bool, reds: u32) -> u8 {
    if reds >= CONTEXT_REDS_SYS || !is_normal_sched {
        RUN_CONTINUES
    } else if previous == RUN_CONTINUES {
        RUN_CONTINUES - 1
    } else {
        reds.min(u32::from(RUN_CONTINUES - 1)) as u8
    }
}

/// Record the slice of `reds` reductions `p` just ran, before its schedule-out state change
/// lets another scheduler wake it.
#[inline]
pub(super) fn record_run(p: &Process, is_normal_sched: bool, reds: u32) {
    let last_run = &p.heap.abi.last_run;
    let previous = last_run.load(Ordering::Relaxed);
    last_run.store(
        run_length(previous, is_normal_sched, reds),
        Ordering::Relaxed,
    );
}

/// The run queue of `esdp` when it takes entries: a normal scheduler's, neither suspended nor
/// inactive (an enqueue there would only be evacuated again).
#[inline]
fn waker_run_queue(esdp: &ErtsSchedulerData) -> Option<&'static run_queue::ErtsRunQueue> {
    let here = esdp.runq();
    (esdp.sched_type == SchedulerType::Normal
        && here.flags.load(Ordering::Relaxed) & (balance::FLG_SUSPENDED | balance::FLG_INACTIVE)
            == 0)
        .then_some(here)
}

/// The scheduler of `rq` declared itself out of work (`ERTS_RUNQ_FLG_NONEMPTY` clear): it is
/// stealing, spinning or asleep, and the notify after the enqueue (`smp_notify_inc_runq`) starts
/// it at once. An enqueue on the waker's own queue notifies nobody, and an idle scheduler steals
/// only once. `no_empty_run_queues` is read first: while every scheduler has work it stays in
/// this core's cache and `rq` is not touched.
#[inline]
fn scheduler_is_idle(rq: &run_queue::ErtsRunQueue) -> bool {
    balance::no_empty_run_queues() > 0
        && rq.flags.load(Ordering::Relaxed) & balance::FLG_NONEMPTY == 0
}

/// The process `esdp` runs has more messages (private queue `sig_qs.mq_len`, in-queue
/// `ERTS_PSFLG_MSG_SIG_IN_Q`), so it keeps running after this wake: a server with requests
/// queued. Read on the process's own thread.
#[inline]
fn waker_keeps_running(esdp: &ErtsSchedulerData) -> bool {
    esdp.current_process().is_some_and(|waker| {
        let waker = waker.process();
        waker.heap.abi.sig_qs.mq_len != 0
            || waker
                .proc_state()
                .read_nob()
                .intersects(psflg::MSG_SIG_IN_Q)
    })
}

/// The run queue the unbound process `p` starts from when this thread makes it runnable: its
/// own (`home`), or the one of this scheduler. Inline up to the common case, a chain that has
/// gathered on the waker's scheduler.
#[inline(always)]
pub(super) fn wake_run_queue(
    p: &Process,
    home: &'static run_queue::ErtsRunQueue,
) -> &'static run_queue::ErtsRunQueue {
    match sched_data_key::erts_get_scheduler_data_ref() {
        Some(esdp) if !std::ptr::eq(esdp.runq(), home) => starting_run_queue(p, home, esdp),
        _ => home,
    }
}

/// `home`, or the waker's queue when `p`
/// - would not run at once at home, whose scheduler is busy, and
/// - runs shortly, so that crossing schedulers costs more than waiting for the waker, or
///   the waker is about to wait and has the shorter queue.
#[inline(never)]
fn starting_run_queue(
    p: &Process,
    home: &'static run_queue::ErtsRunQueue,
    esdp: &ErtsSchedulerData,
) -> &'static run_queue::ErtsRunQueue {
    match waker_run_queue(esdp) {
        Some(here)
            if !scheduler_is_idle(home)
                && (p.heap.abi.last_run.load(Ordering::Relaxed) < SHORT_RUN_REDS
                    || !waker_keeps_running(esdp) && here.total_len() < home.total_len()) =>
        {
            here
        }
        _ => home,
    }
}

/// The unbound process `p`, about to join `runq`, runs next on the scheduler that wakes it: the
/// queue is this scheduler's and empty, the process it runs has no more messages, and the last
/// run of `p` was short. The two take turns, so a second scheduler has nothing to do for them:
/// the balancing of `+sub true` would move `p` to an idle one, and this scheduler, out of work
/// when its process waits, would steal it back.
#[inline(never)]
pub(super) fn takes_turns_with_waker(p: &Process, runq: &run_queue::ErtsRunQueue) -> bool {
    sched_data_key::erts_get_scheduler_data_ref().is_some_and(|esdp| {
        std::ptr::eq(esdp.runq(), runq)
            && waker_run_queue(esdp).is_some()
            && runq.total_len() == 0
            && p.heap.abi.last_run.load(Ordering::Relaxed) < SHORT_RUN_REDS
            && esdp.current_process().is_some()
            && !waker_keeps_running(esdp)
    })
}

/// The run queue a port starts from when a process makes it runnable
/// (`erts_port_task_schedule` for a scheduled signal), if not its own (`home`): the one of the
/// process's scheduler, unless the port's scheduler is idle or the process keeps running. A
/// thread with no process running (the I/O poller, a port task) leaves the port where the
/// process that drives it put it.
#[inline]
pub(crate) fn port_wake_run_queue(
    home: &run_queue::ErtsRunQueue,
) -> Option<&'static run_queue::ErtsRunQueue> {
    let esdp = sched_data_key::erts_get_scheduler_data_ref()?;
    esdp.current_process()?;
    let here = waker_run_queue(esdp)?;
    (!std::ptr::eq(here, home) && !scheduler_is_idle(home) && !waker_keeps_running(esdp))
        .then_some(here)
}

/// A process on the scheduler `esdp` executes a driver call on `port` immediately
/// (io.c try_imm_drv_call): the port's run queue becomes that scheduler's, so the tasks it gets
/// next (socket input, timeouts) run, and send their messages, where the process runs.
///
/// The queue changes as in erts (`erts_set_runq_port`): with the lock of the queue the port
/// names held (`erts_port_runq`), and only while the port is in no queue and not executing. A
/// thread that activates the port sets `IN_RUNQ` before it takes that lock: either its lock
/// comes first and the flag is visible here through it, or it finds the new queue when
/// `erts_port_runq` rereads the pointer under the lock.
pub(crate) fn port_follow_caller(port: &crate::drv::Port, esdp: &ErtsSchedulerData) {
    let here = esdp.runq();
    if std::ptr::eq(port.run_queue().get().cast_const(), here) || waker_run_queue(esdp).is_none() {
        return;
    }
    let _home = run_queue::erts_port_runq(port);
    if port.sched_flags()
        & (crate::drv::port_task::PTS_FLG_IN_RUNQ | crate::drv::port_task::PTS_FLG_EXEC)
        == 0
    {
        port.run_queue().set(here);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_length_covers_the_whole_run() {
        assert_eq!(run_length(0, true, 5), 5);
        // The remnant of a run of several time slices is long.
        let yielded = run_length(5, true, CONTEXT_REDS_SYS);
        assert!(run_length(yielded, true, 3) >= SHORT_RUN_REDS);
        // The next run is measured on its own.
        assert_eq!(run_length(run_length(yielded, true, 3), true, 3), 3);
        // So is a run that left a dirty scheduler.
        assert!(run_length(run_length(3, false, 1), true, 1) >= SHORT_RUN_REDS);
        // Reductions beyond the byte never look like a run that continues.
        assert_eq!(run_length(0, true, 3999), RUN_CONTINUES - 1);
    }
}
