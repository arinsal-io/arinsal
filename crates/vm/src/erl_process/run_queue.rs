//! `ErtsRunQueue`: one cache-line aligned run queue per normal scheduler plus the two
//! shared dirty run queues (`ERTS_DIRTY_CPU_RUNQ`, `ERTS_DIRTY_IO_RUNQ`).
//!
//! Port of erts/emulator/beam/erl_process.h:472-527 (`struct ErtsRunQueue_`,
//! `ErtsAlignedRunQueue`, `erts_aligned_run_queues`, `ERTS_RUNQ_IX`) and
//! erts/emulator/beam/erl_process.c (`enqueue_process`, `dequeue_process`,
//! `check_requeue_process`, `unqueue_process`, `wake_scheduler`, `wake_dirty_scheduler`),
//! OTP-29.1.1.
//!
//! The lists are intrusive like erts' (links in the process, see `raw`); a second entry of an
//! already queued process (`active_sys_enqueue`) is a proxy node.

pub(crate) mod raw;

use std::pin::Pin;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering};

use arinsal_thr_progress::ethread::{ErtsMtx, EthrMutexGuard};

use super::{DirtyKind, first_process_queue, psflg};
use crate::drv::ports::raw::PortPtr;
use crate::proc_ref::ProcPtr;
pub(crate) use raw::{RunPrioQueue, free_proxy_proc, make_proxy_proc};

/// `ERTS_MAX_MISC_OPS`: the misc ops one exec_misc_ops pass detaches and runs. Its loop steps
/// `ERTS_MAX_MISC_OPS - 1` links from the first op, so the detached prefix holds
/// `ERTS_MAX_MISC_OPS` ops.
// Port of erts/emulator/beam/erl_process.h:375 (ERTS_MAX_MISC_OPS) and erl_process.c:12055
// (exec_misc_ops), OTP-29.1.1.
pub(crate) const ERTS_MAX_MISC_OPS: usize = 5;

// Port of erts/emulator/beam/erl_process.h (ERTS_NUM_DIRTY_RUNQS, ERTS_DIRTY_CPU_RUNQ,
// ERTS_DIRTY_IO_RUNQ), OTP-29.1.1.
const ERTS_NUM_DIRTY_RUNQS: usize = 2;

/// `ERTS_RUNQ_IX(ix)`.
#[inline(always)]
pub(crate) fn runq(ix: usize) -> &'static ErtsRunQueue {
    &raw::aligned_run_queues()[ix]
}

/// Lock the run queue still named by `prt->run_queue` after acquiring its mutex.
// Port of erts/emulator/beam/erl_port.h:237 (erts_port_runq), OTP-29.1.1.
pub(crate) fn erts_port_runq(port: &crate::drv::Port) -> LockedRunQueue<'static> {
    let mut address = port.run_queue().get();
    loop {
        let guard = raw::runq_from_ptr(address).lock();
        let current = port.run_queue().get();
        if address == current {
            return guard;
        }
        drop(guard);
        address = current;
    }
}

/// Normal queues occupy the first `erts_no_run_queues` entries.
#[inline(always)]
pub(super) fn normal_run_queues() -> &'static [ErtsRunQueue] {
    &raw::aligned_run_queues()[..crate::balance::no_run_queues()]
}

/// Dirty CPU and dirty I/O each use one queue, in that order.
#[inline(always)]
pub(super) fn dirty_run_queue(kind: DirtyKind) -> &'static ErtsRunQueue {
    runq(crate::balance::no_run_queues() + kind.index())
}

/// One cache-line aligned `ErtsRunQueue` (`ErtsAlignedRunQueue` in `erl_process.h:472-525`).
///
/// The hot fields (`mtx`, `flags`, `procs`, `max_len`, `len`) are grouped at the start of the
/// struct for cache locality during task stealing and enqueue/dequeue, matching `erl_process.h:488`.
// Port of erts/emulator/beam/erl_process.h:472-525 (`struct ErtsRunQueue_`), OTP-29.1.1.
#[repr(C, align(64))]
pub(crate) struct ErtsRunQueue {
    /// `rq->mtx`: mutex protecting the intrusive lists and non-atomic balance history.
    mtx: ErtsMtx,
    /// `rq->flags`: queue occupancy bits, migration flags, and run-queue state flags.
    pub(crate) flags: AtomicU32,
    /// `rq->procs`: per-priority stats, intrusive queues, context switches and reductions.
    pub(crate) procs: raw::ErtsRunQueueProcs,
    /// `rq->max_len`: high-water mark of total run queue length since last balance check.
    pub(crate) max_len: AtomicI32,
    /// `rq->len`: total run queue length across all priorities (processes + ports).
    pub(crate) len: AtomicI32,

    // Fields above are commonly accessed by other cores during task stealing (erl_process.h:488).
    /// `rq->ix`: index in `erts_aligned_run_queues` (normal `0..erts_no_run_queues`, then dirty).
    pub(crate) ix: usize,
    /// `rq->sleepers`: intrusive circular LIFO sleeper list (dirty run queues only).
    pub(crate) sleepers: arinsal_erts_process::ssi::ErtsSchedulerSleepList,
    /// `rq->scheduler`: its normal scheduler, or scheduler 1 of a dirty run queue.
    scheduler: AtomicPtr<crate::ErtsSchedulerData>,
    /// `rq->waiting`: non-zero while this run queue's scheduler is waiting for work.
    pub(crate) waiting: AtomicI32,
    /// `rq->woken`: cleared when entering `scheduler_wait` (`erl_process.c:2940`).
    pub(crate) woken: AtomicI32,
    /// `rq->check_balance_reds`: countdown to the next balance check.
    pub(crate) check_balance_reds: AtomicI32,
    /// `rq->full_reds_history_sum` and `rq->full_reds_history[]`, guarded by `mtx`.
    full_reds_history: raw::FullRedsHistory,
    /// `rq->out_of_work_count`: cleared on balance statistics reset (`erl_process.c:5450`).
    pub(crate) out_of_work_count: AtomicI32,
    /// `rq->wakeup_other`: accumulated wakeup-other metric.
    pub(crate) wakeup_other: AtomicI32,
    /// `rq->wakeup_other_reds`: reductions executed since the last wakeup-other check.
    pub(crate) wakeup_other_reds: AtomicI32,
    /// `rq->misc`: intrusive misc-op callback list, guarded by `mtx`.
    misc: raw::ErtsRunQueueMisc,
    /// `rq->ports`: port priority info and intrusive port list, guarded by `mtx`.
    pub(crate) ports: raw::ErtsRunQueuePorts,
    /// `rq->sched_util`: scheduler utilization window state (`+sub`).
    pub(super) sched_util: crate::balance::RunQueueSchedUtil,
}

impl ErtsRunQueue {
    /// This run queue as `prt->run_queue` and the migration paths hold it.
    #[inline(always)]
    pub(crate) fn as_ptr(&self) -> *mut ErtsRunQueue {
        std::ptr::from_ref(self).cast_mut()
    }

    /// This run queue as `p->run_queue` names it below the VM.
    #[inline(always)]
    pub(crate) fn head_ptr(&self) -> *mut arinsal_term::ErtsRunQueueHead {
        self.as_ptr().cast()
    }

    /// The run queue a `p->run_queue` word (bound flag cleared) names.
    #[inline(always)]
    pub(crate) fn from_head_ptr(head: *mut arinsal_term::ErtsRunQueueHead) -> *mut ErtsRunQueue {
        head.cast()
    }

    /// Initialize one `ErtsRunQueue` inside `erts_aligned_run_queues`.
    // Port of erts/emulator/beam/erl_process.c:6122-6198 (`erts_init_scheduling`), OTP-29.1.1.
    fn new(ix: usize, utilization_balancing: bool) -> Self {
        Self {
            mtx: ErtsMtx::new(),
            flags: AtomicU32::new(crate::balance::FLG_NONEMPTY),
            procs: raw::ErtsRunQueueProcs::new(),
            max_len: AtomicI32::new(0),
            len: AtomicI32::new(0),
            ix,
            sleepers: Default::default(),
            scheduler: AtomicPtr::new(std::ptr::null_mut()),
            waiting: AtomicI32::new(0),
            woken: AtomicI32::new(0),
            check_balance_reds: AtomicI32::new(crate::balance::CALL_CHECK_BALANCE_REDS),
            full_reds_history: raw::FullRedsHistory::new(),
            out_of_work_count: AtomicI32::new(0),
            wakeup_other: AtomicI32::new(0),
            wakeup_other_reds: AtomicI32::new(0),
            misc: raw::ErtsRunQueueMisc::new(),
            ports: raw::ErtsRunQueuePorts::new(),
            sched_util: crate::balance::RunQueueSchedUtil::new(utilization_balancing),
        }
    }

    /// `rq->procs.prio_info[prio]` for process priorities, `rq->ports.info` for ports.
    #[inline(always)]
    pub(crate) fn prio_info(&self, prio: usize) -> &raw::ErtsRunQueueInfo {
        if prio < crate::balance::PROC_PRIO_LEVELS {
            &self.procs.prio_info[prio]
        } else {
            debug_assert_eq!(prio, crate::balance::PORT_PRIO_LEVEL);
            &self.ports.info
        }
    }

    /// Set `rq->scheduler` while initializing the scheduler data.
    // Port of erts/emulator/beam/erl_process.c:6015-6021 (init_scheduler_data), OTP-29.1.1.
    pub(super) fn set_scheduler(&self, scheduler: &'static crate::ErtsSchedulerData) {
        self.scheduler
            .store(std::ptr::from_ref(scheduler).cast_mut(), Ordering::Relaxed);
    }

    /// `wake_scheduler`: poke the scheduler through `rq->scheduler->ssi`.
    // Port of erts/emulator/beam/erl_process.c:3729 (wake_scheduler), OTP-29.1.1.
    #[inline]
    pub(crate) fn wake_scheduler(&self) {
        arinsal_erts_process::ssi::ssi_wake(self.scheduler().ssi);
    }

    /// Wake the most recent dirty sleeper, or this run queue's scheduler 1.
    // Port of erts/emulator/beam/erl_process.c:3746 (wake_dirty_scheduler), OTP-29.1.1.
    #[inline]
    pub(crate) fn wake_dirty_scheduler(&'static self) {
        if let Some(ssi) = self.sleepers.pop() {
            std::sync::atomic::fence(Ordering::SeqCst);
            arinsal_erts_process::ssi::ssi_wake(ssi);
        } else {
            self.wake_scheduler();
        }
    }

    /// Deliver the queue's wakeup after publishing new work and unlocking its mutex.
    // Port of erts/emulator/beam/erl_process.c:3914 (smp_notify_inc_runq), OTP-29.1.1.
    // Beyond erts: a scheduler that runs a process or a port task does not poke itself. The poke
    // would store the flags already there, two locked operations: that scheduler takes this
    // queue's lock in erts_schedule before it can wait, and finds the entry there. Without either
    // it may be inside scheduler_wait, where the poke is what ends the wait.
    #[inline]
    pub(crate) fn erts_notify_inc_runq(&'static self) {
        if crate::balance::runq_ix_is_dirty(self.ix) {
            self.wake_dirty_scheduler();
        } else if !super::sched_data_key::erts_get_scheduler_data_ref().is_some_and(|esdp| {
            std::ptr::eq(esdp.runq(), self)
                && !(esdp.current_process.get().is_null() && esdp.current_port.get().is_null())
        }) {
            self.wake_scheduler();
        }
    }

    /// Non-empty priority queues (`flags & ERTS_RUNQ_FLGS_PROCS_QMASK`).
    #[inline]
    pub(crate) fn qmask(&self) -> u32 {
        self.process_qmask()
    }

    pub(crate) fn misc_ops_pending(&self) -> bool {
        self.flags.load(Ordering::Acquire) & crate::balance::FLG_MISC_OP != 0
    }

    pub(crate) fn schedule_misc_op(&'static self, op: Box<raw::MiscOp>) {
        self.lock().schedule_misc_op(op);
    }

    /// `erts_runq_lock`.
    #[inline]
    pub(crate) fn lock(&'static self) -> LockedRunQueue<'static> {
        LockedRunQueue {
            owner: self,
            guard: Pin::static_ref(&self.mtx).lock(),
        }
    }

    /// `erts_mtx_trylock` on `rq->mtx`: `None` is EBUSY.
    #[inline]
    pub(crate) fn try_lock(&'static self) -> Option<LockedRunQueue<'static>> {
        Pin::static_ref(&self.mtx)
            .try_lock()
            .map(|guard| LockedRunQueue { owner: self, guard })
    }

    /// Lock, `enqueue_process(runq, prio, p)`, unlock.
    // Port of erts/emulator/beam/erl_process.c:6868 (add2runq: erts_runq_lock,
    // enqueue_process, erts_runq_unlock), OTP-29.1.1.
    #[inline]
    pub(crate) fn enqueue_process(&'static self, prio: usize, p: ProcPtr) {
        self.lock().enqueue_process(prio, p);
    }
}

/// A run queue whose lock the caller holds: what an erts function that takes `ErtsRunQueue *rq`
/// documented as locked works on. Dropping it is `erts_runq_unlock`.
pub(crate) struct LockedRunQueue<'a> {
    owner: &'static ErtsRunQueue,
    guard: EthrMutexGuard<'a>,
}

impl<'a> LockedRunQueue<'a> {
    #[inline(always)]
    pub(crate) fn run_queue(&self) -> &'static ErtsRunQueue {
        self.owner
    }

    /// `erts_schedule`: clear the wakeup counters before the queue goes idle.
    pub(crate) fn reset_wakeup_other(&mut self) {
        self.owner.wakeup_other.store(0, Ordering::Relaxed);
        self.owner.wakeup_other_reds.store(0, Ordering::Relaxed);
    }

    /// Read the run queue's history sum and selected slot while holding `rq->mtx`.
    // Port of erts/emulator/beam/erl_process.c:4988-4991 (check_balance), OTP-29.1.1.
    pub(crate) fn full_reds_history_sample(&self, index: usize) -> (i32, i32) {
        self.owner.full_reds_history.sample(&self.guard, index)
    }

    /// Write the run queue's history sum and selected slot while holding `rq->mtx`.
    // Port of erts/emulator/beam/erl_process.c:5443-5446 (check_balance), OTP-29.1.1.
    pub(crate) fn set_full_reds_history_sample(&mut self, index: usize, sum: i32, change: i32) {
        self.owner
            .full_reds_history
            .set_sample(&self.guard, index, sum, change);
    }

    /// `enqueue_process(rq, prio, p)`: count the entry at `prio` (`erts_inc_runq_len`) and link
    /// `p`, the process or a proxy of it, at the tail of its priority queue.
    // Port of erts/emulator/beam/erl_process.c:3957 (enqueue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn enqueue_process(&mut self, prio: usize, p: ProcPtr) {
        self.owner.add_len(prio, 1);
        self.owner.procs.enqueue_process(&self.guard, prio, p);
    }

    /// Select from the lowest set process-priority bit. Normal and low share a list,
    /// whose head can go to the tail before the scheduler picks again.
    // Port of erts/emulator/beam/erl_process.c:9993-10042 (pick_next_process), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn pick_next_process(&mut self, state: &mut arinsal_term::PsFlg) -> Option<ProcPtr> {
        loop {
            let (prio_q, _) = first_process_queue(self.owner.qmask())?;
            if prio_q == crate::balance::PRIORITY_NORMAL
                && self.owner.procs.check_requeue_process(&self.guard, prio_q)
            {
                continue;
            }
            let p = self
                .dequeue_process(prio_q, state)
                .expect("occupied run queue");
            debug_assert_eq!(super::queue_index(psflg::prq_prio(*state) as usize), prio_q);
            return Some(p);
        }
    }

    /// Unlink the head and charge its recorded process state priority to the run queue.
    // Port of erts/emulator/beam/erl_process.c:3990-4036 (unqueue_process and
    // dequeue_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn dequeue_process(
        &mut self,
        queue: usize,
        state: &mut arinsal_term::PsFlg,
    ) -> Option<ProcPtr> {
        let p = self
            .owner
            .procs
            .dequeue_process(&self.guard, queue, state)?;
        self.owner.sub_len(psflg::prq_prio(*state) as usize, 1);
        Some(p)
    }

    /// Move the first eligible process of the requested priority off the source run queue.
    // Port of erts/emulator/beam/erl_process.c:4180 (immigrate), OTP-29.1.1.
    pub(crate) fn immigrate(&mut self, prio: usize, to: &ErtsRunQueue) -> Option<ProcPtr> {
        let p = self.owner.procs.immigrate(&self.guard, prio, to)?;
        self.owner.sub_len(prio, 1);
        Some(p)
    }

    pub(crate) fn take_chain(
        &mut self,
        queue: usize,
        max: usize,
        to: &ErtsRunQueue,
    ) -> raw::ProcessChain {
        let chain = self.owner.procs.take_chain(&self.guard, queue, max, to);
        for (prio, count) in chain.counts().iter().copied().enumerate() {
            if count != 0 {
                self.owner.sub_len(prio, count as i32);
            }
        }
        chain
    }

    /// Append a stolen intrusive chain with one `rq->mtx` acquisition.
    pub(crate) fn append_chain(&mut self, chain: raw::ProcessChain) {
        for (prio, count) in chain.counts().iter().copied().enumerate() {
            if count != 0 {
                self.owner.add_len(prio, count as i32);
            }
        }
        self.owner.procs.append_chain(&self.guard, chain);
    }

    /// Append the port before publishing its new run-queue length.
    // Port of erts/emulator/beam/erl_port_task.c:941-961 (enqueue_port), OTP-29.1.1.
    pub(crate) fn enqueue_port(&mut self, port: PortPtr) {
        self.owner.ports.enqueue(&self.guard, port);
        self.owner.add_len(crate::balance::PORT_PRIO_LEVEL, 1);
        if self.owner.flags.load(Ordering::Relaxed) & crate::balance::FLG_HALTING != 0 {
            self.owner.non_empty_runq();
        }
    }

    /// `rq->ports.start != NULL`: `ports.info.len` counts the listed ports under `rq->mtx`.
    pub(crate) fn has_ports(&self) -> bool {
        self.owner.len(crate::balance::PORT_PRIO_LEVEL) != 0
    }

    pub(crate) fn pop_port(&mut self) -> Option<PortPtr> {
        let port = self.owner.ports.pop(&self.guard)?;
        self.owner.sub_len(crate::balance::PORT_PRIO_LEVEL, 1);
        Some(port)
    }

    pub(crate) fn schedule_misc_op(&mut self, op: Box<raw::MiscOp>) {
        self.owner.misc.enqueue(&self.guard, op);
        self.owner.non_empty_runq();
        self.owner.set_rq_flag(crate::balance::FLG_MISC_OP);
    }

    pub(crate) fn has_misc_ops(&self) -> bool {
        !self.owner.misc.is_empty(&self.guard)
    }

    // Port of erts/emulator/beam/erl_process.c:4329-4333 (evacuate_run_queue), OTP-29.1.1.
    pub(crate) fn take_all_misc_ops(&mut self) -> Option<raw::MiscOpList> {
        let ops = self.owner.misc.take_all(&self.guard)?;
        self.owner.clear_rq_flag(crate::balance::FLG_MISC_OP);
        Some(ops)
    }

    /// Append misc ops evacuated from another run queue. erts marks the queue non-empty here but
    /// leaves `ERTS_RUNQ_FLG_MISC_OP` alone.
    // Port of erts/emulator/beam/erl_process.c:4337-4345 (evacuate_run_queue), OTP-29.1.1.
    pub(crate) fn append_misc_ops(&mut self, ops: raw::MiscOpList) {
        self.owner.misc.append_list(&self.guard, ops);
        self.owner.non_empty_runq();
    }

    pub(crate) fn detach_misc_ops(&mut self, max: usize) -> Option<Box<raw::MiscOp>> {
        let ops = self.owner.misc.detach_batch(&self.guard, max);
        if self.owner.misc.is_empty(&self.guard) {
            self.owner.clear_rq_flag(crate::balance::FLG_MISC_OP);
        }
        ops
    }
}

/// A scheduler's hold on its own run queue across `erts_schedule`: the lock is taken after the
/// previous process is scheduled out and given up wherever erts calls `erts_runq_unlock`.
pub(crate) struct RqHold<'a> {
    rq: &'static ErtsRunQueue,
    guard: Option<LockedRunQueue<'a>>,
}

impl<'a> RqHold<'a> {
    /// A hold on `rq` that starts unlocked.
    pub(crate) fn new(rq: &'static ErtsRunQueue) -> Self {
        Self { rq, guard: None }
    }

    /// The run queue held (`rq`), locked or not.
    #[inline(always)]
    pub(crate) fn run_queue(&self) -> &'static ErtsRunQueue {
        self.rq
    }

    /// `erts_runq_lock`.
    #[inline]
    pub(crate) fn lock(&mut self) {
        if self.guard.is_none() {
            self.guard = Some(self.rq.lock());
        }
    }

    /// `erts_runq_unlock`.
    #[inline]
    pub(crate) fn unlock(&mut self) {
        self.guard = None;
    }

    /// Keep a lock obtained through the port's run-queue pointer.
    // Port of erts/emulator/beam/erl_process.c:4167-4171 (immigrate), OTP-29.1.1.
    pub(crate) fn set_locked(&mut self, guard: LockedRunQueue<'a>) {
        assert!(std::ptr::eq(self.rq, guard.owner), "unexpected run queue");
        self.guard = Some(guard);
    }

    /// The locked run queue; only valid between `lock` and `unlock`.
    #[inline(always)]
    pub(crate) fn locked(&mut self) -> &mut LockedRunQueue<'a> {
        self.guard.as_mut().expect("run queue is locked")
    }
}
