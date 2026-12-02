//! An `ErtsRunQueue`: the lock, process, port and misc queues, and scheduler state.
//!
//! Port of erts/emulator/beam/erl_process.h (`ErtsRunQueue.procs`, `ErtsRunPrioQueue`,
//! `ERTS_RUNQ_FLGS_PROCS_QMASK`) and erts/emulator/beam/erl_process.c (`enqueue_process`,
//! `dequeue_process`, `check_requeue_process`, `unqueue_process`), OTP-29.1.1.
//!
//! The lists are intrusive like erts' (links in the process, see `raw`); a second entry of an
//! already queued process (`active_sys_enqueue`) is a proxy node.

pub(crate) mod raw;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::proc_ref::ProcPtr;
use crate::{RunPort, Task, first_process_queue, psflg};
pub(crate) use raw::{RqLink, RunPrioQueue, free_proxy_proc, make_proxy_proc};

/// Four callbacks are detached by one exec_misc_ops pass (ERTS_MAX_MISC_OPS - 1).
// Port of erts/emulator/beam/erl_process.h:375, OTP-29.1.1.
pub(crate) const MISC_OPS_PER_PASS: usize = 4;

/// A normal scheduler's run queue or a shared dirty run queue.
// `repr(C)`: the lock leads the cache-line aligned run queue, as `mtx` leads `ErtsRunQueue` in
// `ErtsAlignedRunQueue` (erl_process.h), with `len`/`flags` behind it.
#[repr(C)]
pub(crate) struct ProcQueues<T: Task> {
    /// `rq->mtx` as far as the process lists are concerned.
    lists: raw::RqMutex<raw::Lists<T>>,
    /// `rq->len`, `rq->max_len`, `rq->flags` (migration info), `rq->check_balance_reds` and
    /// `rq->waiting`: the rest of `ErtsRunQueue`, reached through `Deref`.
    pub(crate) info: crate::balance::RunQueueBalance,
    /// `rq->scheduler`: its normal scheduler, or scheduler 1 of a dirty run queue.
    pub(crate) scheduler: &'static crate::SchedulerSlot<T>,
    /// `rq->ix`: the two dirty queues follow the normal queues.
    pub(crate) ix: usize,
    /// `rq->sleepers`: only dirty schedulers join this list.
    pub(crate) sleepers: arinsal_erts_process::ssi::ErtsSchedulerSleepList,
}

impl<T: Task> std::ops::Deref for ProcQueues<T> {
    type Target = crate::balance::RunQueueBalance;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.info
    }
}

impl<T: Task> ProcQueues<T> {
    /// `no_empty_run_queues`: the global count of a normal run queue, `None` for a dirty one.
    pub(crate) fn new(
        no_empty_run_queues: Option<std::sync::Arc<crate::balance::NoEmptyRunQueues>>,
        scheduler: &'static crate::SchedulerSlot<T>,
        ix: usize,
    ) -> Self {
        Self {
            lists: raw::RqMutex::new(raw::Lists::new(no_empty_run_queues.is_none())),
            info: crate::balance::RunQueueBalance::new(no_empty_run_queues),
            scheduler,
            ix,
            sleepers: Default::default(),
        }
    }

    /// `wake_scheduler`: poke the scheduler through the run queue's `scheduler->ssi`.
    // Port of erts/emulator/beam/erl_process.c:3729 (wake_scheduler), OTP-29.1.1.
    pub(crate) fn wake_scheduler(&self) {
        arinsal_erts_process::ssi::ssi_wake(self.scheduler.ssi());
    }

    /// Wake the most recent dirty sleeper, or this run queue's scheduler 1.
    // Port of erts/emulator/beam/erl_process.c (wake_dirty_scheduler), OTP-29.1.1.
    pub(crate) fn wake_dirty_scheduler(&self) {
        if let Some(ssi) = self.sleepers.pop() {
            std::sync::atomic::fence(Ordering::SeqCst);
            arinsal_erts_process::ssi::ssi_wake(ssi);
        } else {
            self.wake_scheduler();
        }
    }

    /// Non-empty priority queues (`flags & ERTS_RUNQ_FLGS_PROCS_QMASK`).
    #[inline]
    pub(crate) fn qmask(&self) -> u32 {
        self.info.process_qmask()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.qmask() == 0
    }

    /// Runnable process, port, or misc-op flags in the run queue.
    #[inline]
    pub(crate) fn has_runnable_work(&self) -> bool {
        self.info.has_runnable_work()
    }

    pub(crate) fn misc_ops_pending(&self) -> bool {
        self.info.flags.load(Ordering::Acquire) & crate::balance::FLG_MISC_OP != 0
    }

    pub(crate) fn enqueue_port(&self, port: Arc<dyn RunPort>) {
        self.lock().enqueue_port(port);
    }

    pub(crate) fn schedule_misc_op(&self, op: Box<raw::MiscOp>) {
        self.lock().schedule_misc_op(op);
    }

    /// `erts_runq_lock`.
    #[inline]
    pub(crate) fn lock(&self) -> LockedRunQueue<'_, T> {
        LockedRunQueue {
            owner: self,
            lists: self.lists.lock(),
        }
    }

    /// `erts_mtx_trylock` on `rq->mtx`: `None` is EBUSY.
    #[inline]
    pub(crate) fn try_lock(&self) -> Option<LockedRunQueue<'_, T>> {
        self.lists
            .try_lock()
            .map(|lists| LockedRunQueue { owner: self, lists })
    }

    /// Lock, `enqueue_process(runq, prio, p)`, unlock.
    // Port of erts/emulator/beam/erl_process.c:6868 (add2runq: erts_runq_lock,
    // enqueue_process, erts_runq_unlock), OTP-29.1.1.
    #[inline]
    pub(crate) fn enqueue_process(&self, prio: usize, p: ProcPtr<T>) {
        self.lock().enqueue_process(prio, p);
    }
}

/// A run queue whose lock the caller holds: what an erts function that takes `ErtsRunQueue *rq`
/// documented as locked works on. Dropping it is `erts_runq_unlock`.
pub(crate) struct LockedRunQueue<'a, T: Task> {
    owner: &'a ProcQueues<T>,
    lists: raw::RqGuard<'a, raw::Lists<T>>,
}

impl<T: Task> LockedRunQueue<'_, T> {
    /// `erts_schedule`: clear the wakeup counters before the queue goes idle.
    pub(crate) fn reset_wakeup_other(&mut self) {
        self.owner.wakeup_other.store(0, Ordering::Relaxed);
        self.owner.wakeup_other_reds.store(0, Ordering::Relaxed);
    }
    /// Read the run queue's history sum and selected slot while holding `rq->mtx`.
    // Port of erts/emulator/beam/erl_process.c:4988-4991 (check_balance), OTP-29.1.1.
    pub(crate) fn full_reds_history_sample(&self, index: usize) -> (i64, i64) {
        (
            self.lists.full_reds_history_sum,
            self.lists.full_reds_history[index],
        )
    }

    /// Write the run queue's history sum and selected slot while holding `rq->mtx`.
    // Port of erts/emulator/beam/erl_process.c:5443-5446 (check_balance), OTP-29.1.1.
    pub(crate) fn set_full_reds_history_sample(&mut self, index: usize, sum: i64, change: i64) {
        self.lists.full_reds_history_sum = sum;
        self.lists.full_reds_history[index] = change;
    }

    /// `enqueue_process(rq, prio, p)`: count the entry at `prio` (`erts_inc_runq_len`) and link
    /// `p`, the process or a proxy of it, at the tail of its priority queue.
    // Port of erts/emulator/beam/erl_process.c:3957 (enqueue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn enqueue_process(&mut self, prio: usize, p: ProcPtr<T>) {
        self.owner.info.add_len(prio, 1);
        self.lists.enqueue_process(prio, p);
    }

    /// Select from the lowest set process-priority bit. Normal and low share a list,
    /// whose head can go to the tail before the scheduler picks again.
    // Port of erts/emulator/beam/erl_process.c:9993-10042 (pick_next_process), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn pick_next_process(&mut self, state: &mut u32) -> Option<ProcPtr<T>> {
        loop {
            let (prio_q, _) = first_process_queue(self.owner.qmask())?;
            if prio_q == crate::balance::PRIORITY_NORMAL && self.lists.check_requeue_process(prio_q)
            {
                continue;
            }
            let p = self
                .dequeue_process(prio_q, state)
                .expect("occupied run queue");
            debug_assert_eq!(crate::queue_index(psflg::prq_prio(*state) as usize), prio_q);
            return Some(p);
        }
    }

    /// Unlink the head and charge its recorded process state priority to the run queue.
    // Port of erts/emulator/beam/erl_process.c:3990-4036 (unqueue_process and
    // dequeue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn dequeue_process(&mut self, queue: usize, state: &mut u32) -> Option<ProcPtr<T>> {
        let p = self.lists.dequeue_process(queue, state)?;
        self.owner.info.sub_len(psflg::prq_prio(*state) as usize, 1);
        Some(p)
    }

    /// Move the first eligible process of the requested priority off the source run queue.
    // Port of erts/emulator/beam/erl_process.c:4180 (immigrate), OTP-29.1.1.
    pub(crate) fn immigrate(&mut self, prio: usize, to: usize) -> Option<ProcPtr<T>> {
        let p = self.lists.immigrate(prio, to)?;
        self.owner.info.sub_len(prio, 1);
        Some(p)
    }

    pub(crate) fn take_chain(
        &mut self,
        queue: usize,
        max: usize,
        to: usize,
    ) -> raw::ProcessChain<T> {
        let chain = self.lists.take_chain(queue, max, to);
        for (prio, count) in chain.counts().iter().copied().enumerate() {
            if count != 0 {
                self.owner.info.sub_len(prio, count as i32);
            }
        }
        chain
    }

    /// Append a stolen intrusive chain with one `rq->mtx` acquisition.
    pub(crate) fn append_chain(&mut self, chain: raw::ProcessChain<T>) {
        for (prio, count) in chain.counts().iter().copied().enumerate() {
            if count != 0 {
                self.owner.info.add_len(prio, count as i32);
            }
        }
        self.lists.append_chain(chain);
    }

    /// Append the port before publishing its new run-queue length.
    // Port of erts/emulator/beam/erl_port_task.c:941-961 (enqueue_port), OTP-29.1.1.
    pub(crate) fn enqueue_port(&mut self, port: Arc<dyn RunPort>) {
        self.lists.enqueue_port(port);
        self.owner.info.add_len(crate::balance::PORT_PRIO_LEVEL, 1);
        if self.owner.info.flags.load(Ordering::Relaxed) & crate::balance::FLG_HALTING != 0 {
            self.owner.info.non_empty_runq();
        }
    }

    pub(crate) fn pop_port(&mut self) -> Option<Arc<dyn RunPort>> {
        let port = self.lists.pop_port()?;
        self.owner.info.sub_len(crate::balance::PORT_PRIO_LEVEL, 1);
        Some(port)
    }

    pub(crate) fn schedule_misc_op(&mut self, op: Box<raw::MiscOp>) {
        self.lists.enqueue_misc_op(op);
        self.owner.info.set_rq_flag(crate::balance::FLG_MISC_OP);
        self.owner.info.non_empty_runq();
    }

    pub(crate) fn detach_misc_ops(&mut self, max: usize) -> Option<Box<raw::MiscOp>> {
        let ops = self.lists.detach_misc_ops(max);
        if self.lists.misc_ops_is_empty() {
            self.owner.info.clear_rq_flag(crate::balance::FLG_MISC_OP);
        }
        ops
    }
}

/// A scheduler's hold on its own run queue across `erts_schedule`: the lock is taken after the
/// previous process is scheduled out and given up wherever erts calls `erts_runq_unlock`.
pub(crate) struct RqHold<'a, T: Task> {
    rq: &'a ProcQueues<T>,
    guard: Option<LockedRunQueue<'a, T>>,
}

impl<'a, T: Task> RqHold<'a, T> {
    /// A hold on `rq` that starts unlocked.
    pub(crate) fn new(rq: &'a ProcQueues<T>) -> Self {
        Self { rq, guard: None }
    }

    /// The run queue held (`rq`), locked or not.
    #[inline(always)]
    pub(crate) fn run_queue(&self) -> &'a ProcQueues<T> {
        self.rq
    }

    /// `erts_runq_lock`.
    pub(crate) fn lock(&mut self) {
        if self.guard.is_none() {
            self.guard = Some(self.rq.lock());
        }
    }

    /// `erts_runq_unlock`.
    pub(crate) fn unlock(&mut self) {
        self.guard = None;
    }

    /// Keep a lock obtained through the port's run-queue pointer.
    // Port of erts/emulator/beam/erl_process.c:4167-4171 (immigrate), OTP-29.1.1.
    pub(crate) fn set_locked(&mut self, guard: LockedRunQueue<'a, T>) {
        assert!(std::ptr::eq(self.rq, guard.owner), "unexpected run queue");
        self.guard = Some(guard);
    }

    /// The locked run queue; only valid between `lock` and `unlock`.
    pub(crate) fn locked(&mut self) -> &mut LockedRunQueue<'a, T> {
        self.guard.as_mut().expect("run queue is locked")
    }
}
