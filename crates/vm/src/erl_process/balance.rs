//! Run queue load balancing: per run queue length and reduction statistics, migration
//! paths, and the periodic balance check that computes them.
//!
//! Port of erts/emulator/beam/erl_process.c:3800-3870 (balance_info.no_runqs),
//! erl_process.c:4746-5530 (migration paths, check_balance, change_no_used_runqs) and
//! erl_process.h:131-215,789-875 (run queue flags and length bookkeeping), OTP-29.1.1.
//!
//! Ports with scheduled tasks are queued on the run queues at the port priority level
//! (`ERTS_PORT_PRIO_LEVEL`), which has its own statistics and migration path.

mod raw;

use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence,
};
use std::sync::{Arc, Mutex};

use crate::Task;
use crate::run_queue::ProcQueues;
use crate::thr_progress::ThreadEvent;
use raw::{BalanceArray, sort_run_queue_compare};

// Port of erts/emulator/beam/erl_process.h:128-132, OTP-29.1.1.
/// Process priority levels (`ERTS_NO_PROC_PRIO_LEVELS`).
pub(crate) const PROC_PRIO_LEVELS: usize = 4;
/// The port level (`ERTS_PORT_PRIO_LEVEL`).
pub(crate) const PORT_PRIO_LEVEL: usize = PROC_PRIO_LEVELS;
/// Process levels plus the port level (`ERTS_NO_PRIO_LEVELS`).
pub(crate) const PRIO_LEVELS: usize = PROC_PRIO_LEVELS + 1;
pub(crate) const PRIORITY_NORMAL: usize = 2;
pub(crate) const PRIORITY_LOW: usize = 3;

// Port of erts/emulator/beam/erl_process.c:63-65, OTP-29.1.1.
const CONTEXT_REDS: i64 = 4_000;
pub(crate) const CHECK_BALANCE_REDS_PER_SCHED: i64 = 2000 * CONTEXT_REDS;
pub(crate) const CALL_CHECK_BALANCE_REDS: i64 = CHECK_BALANCE_REDS_PER_SCHED / 2;
// Port of erts/emulator/beam/erl_process.h:373-379, OTP-29.1.1.
pub(crate) const RESCHEDULE_LOW: u8 = 8;
const FULL_REDS_HISTORY_AVG_SHFT: u32 = 3;
pub(crate) const FULL_REDS_HISTORY_SIZE: usize = (1 << FULL_REDS_HISTORY_AVG_SHFT) - 1;

// Port of erts/emulator/beam/erl_process.h:136-187 (run queue flags), OTP-29.1.1.
const QMASK: u32 = (1 << PRIO_LEVELS) - 1;
// Port of erl_process.h:140-172 (run-queue qmask and migration flag layout), OTP-29.1.1.
const EMIGRATE_SHFT: u32 = PRIO_LEVELS as u32;
pub(crate) const IMMIGRATE_SHFT: u32 = EMIGRATE_SHFT + PRIO_LEVELS as u32;
const EVACUATE_SHFT: u32 = IMMIGRATE_SHFT + PRIO_LEVELS as u32;
const FLG_BASE2: u32 = EVACUATE_SHFT + PRIO_LEVELS as u32;
pub(crate) const EMIGRATE_QMASK: u32 = QMASK << EMIGRATE_SHFT;
pub(crate) const IMMIGRATE_QMASK: u32 = QMASK << IMMIGRATE_SHFT;
pub(crate) const EVACUATE_QMASK: u32 = QMASK << EVACUATE_SHFT;
pub(crate) const FLG_OUT_OF_WORK: u32 = 1 << FLG_BASE2;
pub(crate) const FLG_HALFTIME_OUT_OF_WORK: u32 = 1 << (FLG_BASE2 + 1);
/// The scheduler of the run queue is offline or stopped by blocked multi-scheduling
/// (`ERTS_RUNQ_FLG_SUSPENDED`).
pub(crate) const FLG_SUSPENDED: u32 = 1 << (FLG_BASE2 + 2);
/// The scheduler of the run queue must look at its CPU binding (`ERTS_RUNQ_FLG_CHK_CPU_BIND`).
pub(crate) const FLG_CHK_CPU_BIND: u32 = 1 << (FLG_BASE2 + 3);
pub(crate) const FLG_INACTIVE: u32 = 1 << (FLG_BASE2 + 4);
/// The scheduler of the run queue has not declared itself out of work (`ERTS_RUNQ_FLG_NONEMPTY`).
pub(crate) const FLG_NONEMPTY: u32 = 1 << (FLG_BASE2 + 5);
/// The scheduler of this run queue is executing (`ERTS_RUNQ_FLG_EXEC`).
pub(crate) const FLG_EXEC: u32 = 1 << (FLG_BASE2 + 6);
/// Blocked multi-scheduling hands execution between normal scheduler 1 and dirty scheduler 1
/// of each type (`ERTS_RUNQ_FLG_MSB_EXEC`, set on run queue 0 only).
pub(crate) const FLG_MSB_EXEC: u32 = 1 << (FLG_BASE2 + 7);
pub(crate) const FLG_MISC_OP: u32 = 1 << (FLG_BASE2 + 8);
/// An orderly halt is in progress: the run queue schedules ports only
/// (`ERTS_RUNQ_FLG_HALTING`, set by `handle_reap_ports`).
pub(crate) const FLG_HALTING: u32 = 1 << (FLG_BASE2 + 9);
pub(crate) const RUNQ_QMASK: u32 = (1 << PRIO_LEVELS) - 1;
pub(crate) const PROC_QMASK: u32 = (1 << PROC_PRIO_LEVELS) - 1;
pub(crate) const PORT_BIT: u32 = 1 << PORT_PRIO_LEVEL;
const MIGRATION_QMASKS: u32 = EMIGRATE_QMASK | IMMIGRATE_QMASK | EVACUATE_QMASK;
const MIGRATION_INFO: u32 =
    MIGRATION_QMASKS | FLG_INACTIVE | FLG_OUT_OF_WORK | FLG_HALFTIME_OUT_OF_WORK;

pub(crate) const fn flg_emigrate(prio: usize) -> u32 {
    1 << (EMIGRATE_SHFT + prio as u32)
}
pub(crate) const fn flg_immigrate(prio: usize) -> u32 {
    1 << (IMMIGRATE_SHFT + prio as u32)
}
pub(crate) const fn flg_evacuate(prio: usize) -> u32 {
    1 << (EVACUATE_SHFT + prio as u32)
}

/// Balance statistics of one run queue.
///
/// Port of erts/emulator/beam/erl_process.h:440-515 (`ErtsRunQueueInfo` len, max_len and
/// reds; `ErtsRunQueue` len, max_len, flags, check_balance_reds, waiting), OTP-29.1.1.
#[repr(align(64))]
pub(crate) struct RunQueueBalance {
    len: [AtomicI32; PRIO_LEVELS],
    max_len: [AtomicI32; PRIO_LEVELS],
    reds: [AtomicI64; PRIO_LEVELS],
    total_len: AtomicI32,
    total_max_len: AtomicI32,
    /// Migration info flags (`ERTS_RUNQ_FLGS_MIGRATION_INFO` part of `rq->flags`).
    pub(crate) flags: AtomicU32,
    pub(crate) check_balance_reds: AtomicI64,
    /// `rq->procs.reductions`: the actual reductions of the process slices this run queue's
    /// scheduler ran (port tasks excluded, as erts_get_total_reductions reads it).
    procs_reductions: AtomicU64,
    /// `rq->procs.context_switches`.
    context_switches: AtomicU64,
    /// Schedulers of this run queue sleeping for work (`rq->waiting`).
    pub(crate) waiting: AtomicI32,
    /// `rq->wakeup_other` and `rq->wakeup_other_reds`. The owner updates these with plain
    /// loads and stores, under the run-queue lock when a queue has multiple schedulers.
    pub(crate) wakeup_other: AtomicI32,
    pub(crate) wakeup_other_reds: AtomicI32,
    /// The global `no_empty_run_queues` of a normal run queue; `None` for a dirty one, which
    /// erts leaves out of that count (`ERTS_RUNQ_IX_IS_DIRTY`).
    no_empty_run_queues: Option<Arc<NoEmptyRunQueues>>,
    /// `rq->sched_util` is written by the owning scheduler at work/idle transitions.
    pub(super) sched_util: RunQueueSchedUtil,
}

// Port of erts/emulator/beam/erl_process.c:881-887 (scheduler utilization), OTP-29.1.1.
const SCHED_AVG_UTIL_WRITE_MARKER: u64 = u64::MAX;
const SCHED_UTIL_SHORT_INTERVAL: u64 = 1_000_000_000;
const SCHED_UTIL_LONG_INTERVAL: u64 = 10_000_000_000;
const SCHED_UTIL_IGNORE_IMBALANCE_DIFF: i32 = 5_000;
const GET_AVG_MAX_UNLOCKED_TRY: i32 = 50;

/// Port of erts/emulator/beam/erl_process.h:435 (ErtsRunQueueSchedUtil), OTP-29.1.1.
#[repr(C)]
pub(super) struct RunQueueSchedUtil {
    last: AtomicU64,
    short_interval: AtomicU64,
    long_interval: AtomicU64,
    is_working: AtomicI32,
}

impl RunQueueSchedUtil {
    // Port of erts/emulator/beam/erl_process.c:1003 (init_runq_sched_util), OTP-29.1.1.
    fn new(enabled: bool) -> Self {
        Self {
            last: AtomicU64::new(if enabled {
                0
            } else {
                SCHED_AVG_UTIL_WRITE_MARKER
            }),
            short_interval: AtomicU64::new(0),
            long_interval: AtomicU64::new(0),
            is_working: AtomicI32::new(0),
        }
    }

    /// Sample both work windows before changing the owning scheduler's work state.
    // Port of erts/emulator/beam/erl_process.c:922 (update_avg_sched_util), OTP-29.1.1.
    pub(super) fn update_avg_sched_util(&self, now: u64, is_working: bool) {
        let last = self.last.load(Ordering::Relaxed);
        if now <= last {
            return;
        }
        let worked = self.is_working.load(Ordering::Relaxed) != 0;
        let short = calc_sched_worktime(
            worked,
            now,
            last,
            SCHED_UTIL_SHORT_INTERVAL,
            self.short_interval.load(Ordering::Relaxed),
        );
        let long = calc_sched_worktime(
            worked,
            now,
            last,
            SCHED_UTIL_LONG_INTERVAL,
            self.long_interval.load(Ordering::Relaxed),
        );

        self.last
            .store(SCHED_AVG_UTIL_WRITE_MARKER, Ordering::Relaxed);
        fence(Ordering::Release);
        self.is_working
            .store(i32::from(is_working), Ordering::Relaxed);
        self.short_interval.store(short, Ordering::Relaxed);
        self.long_interval.store(long, Ordering::Relaxed);
        fence(Ordering::Release);
        self.last.store(now, Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_process.c:890 (calc_sched_worktime), OTP-29.1.1.
fn calc_sched_worktime(
    is_working: bool,
    now: u64,
    last: u64,
    interval: u64,
    old_worktime: u64,
) -> u64 {
    if now <= last {
        return old_worktime;
    }
    let new = now - last;
    if new >= interval {
        return if is_working { interval } else { 0 };
    }
    let mut worktime = old_worktime * ((interval - new) / 1000) / (interval / 1000);
    if is_working {
        worktime += new;
    }
    worktime
}

impl<T: Task> ProcQueues<T> {
    // Port of erts/emulator/beam/erl_process.c:955 (erts_get_sched_util), OTP-29.1.1.
    fn get_sched_util(&self, initially_locked: bool, short_interval: bool) -> i32 {
        let util = &self.sched_util;
        let (old_worktime, interval) = if short_interval {
            (&util.short_interval, SCHED_UTIL_SHORT_INTERVAL)
        } else {
            (&util.long_interval, SCHED_UTIL_LONG_INTERVAL)
        };

        let mut tries = 0;
        let mut runq_lock = None;
        let (last, is_working, old_worktime) = loop {
            let last = util.last.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let is_working = util.is_working.load(Ordering::Relaxed) != 0;
            let old_worktime = old_worktime.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if util.last.load(Ordering::Relaxed) == last {
                break (last, is_working, old_worktime);
            }
            if !initially_locked && runq_lock.is_none() {
                tries += 1;
                if tries >= GET_AVG_MAX_UNLOCKED_TRY {
                    runq_lock = Some(self.lock());
                }
            }
        };
        drop(runq_lock);
        let now = super::clock_nanos(super::monotonic_base());
        let worktime = calc_sched_worktime(is_working, now, last, interval, old_worktime);
        ((worktime * 1_000_000) / interval) as i32
    }
}

/// The global `no_empty_run_queues` count with the run-queue supervisor's wake-up.
// Port of erts/emulator/beam/erl_process.c:344-346 (runq_supervision_event,
// runq_supervisor_sleeping) and :2955-3013 (empty_runq_aux, non_empty_runq), OTP-29.1.1.
pub(crate) struct NoEmptyRunQueues {
    count: AtomicI32,
    /// `erts_runq_supervision_interval != 0`.
    supervised: bool,
    /// `runq_supervisor_sleeping`.
    supervisor_sleeping: AtomicBool,
    /// `runq_supervision_event`.
    supervision_event: ThreadEvent,
}

impl NoEmptyRunQueues {
    fn new(supervised: bool) -> Self {
        Self {
            count: AtomicI32::new(0),
            supervised,
            supervisor_sleeping: AtomicBool::new(false),
            supervision_event: ThreadEvent::new(),
        }
    }

    /// `empty_runq_aux`: one more empty run queue.
    fn inc(&self) {
        if !self.supervised {
            self.count.fetch_add(1, Ordering::Release);
        } else {
            self.count.fetch_add(1, Ordering::SeqCst);
            if self.supervisor_sleeping.load(Ordering::Relaxed) {
                self.supervision_event.signal();
            }
        }
    }

    /// `non_empty_runq`: one empty run queue less.
    fn dec(&self) {
        if !self.supervised {
            self.count.fetch_sub(1, Ordering::Release);
        } else {
            let no = self.count.fetch_sub(1, Ordering::SeqCst) - 1;
            if no > 0 && self.supervisor_sleeping.load(Ordering::Relaxed) {
                self.supervision_event.signal();
            }
        }
    }
}

impl RunQueueBalance {
    /// `rq->wakeup_other_reds += reds` of the scheduler executing the work.
    #[inline(always)]
    pub(crate) fn add_wakeup_other_reds(&self, reds: u32) {
        let previous = self.wakeup_other_reds.load(Ordering::Relaxed);
        self.wakeup_other_reds
            .store(previous.wrapping_add(reds as i32), Ordering::Relaxed);
    }

    pub(crate) fn new(
        no_empty_run_queues: Option<Arc<NoEmptyRunQueues>>,
        utilization_balancing: bool,
    ) -> Self {
        Self {
            wakeup_other: AtomicI32::new(0),
            wakeup_other_reds: AtomicI32::new(0),
            len: std::array::from_fn(|_| AtomicI32::new(0)),
            max_len: std::array::from_fn(|_| AtomicI32::new(0)),
            reds: std::array::from_fn(|_| AtomicI64::new(0)),
            total_len: AtomicI32::new(0),
            total_max_len: AtomicI32::new(0),
            flags: AtomicU32::new(FLG_NONEMPTY),
            check_balance_reds: AtomicI64::new(CALL_CHECK_BALANCE_REDS),
            procs_reductions: AtomicU64::new(0),
            context_switches: AtomicU64::new(0),
            waiting: AtomicI32::new(0),
            no_empty_run_queues,
            sched_util: RunQueueSchedUtil::new(utilization_balancing),
        }
    }

    /// `erts_add_runq_len`, with `rq->mtx` held: the lengths change by plain loads and stores
    /// (the lock orders the writers); the run queue's first entry marks it non-empty
    /// (`erts_non_empty_runq`), the first entry of a priority sets its `rq->flags` bit.
    // Port of erts/emulator/beam/erl_process.h:798-827 (erts_add_runq_len), OTP-29.1.1.
    #[inline]
    pub(crate) fn add_len(&self, prio: usize, n: i32) {
        let mut len = self.total_len.load(Ordering::Relaxed);
        if len == 0 {
            self.non_empty_runq();
        }
        len += n;
        if self.total_max_len.load(Ordering::Relaxed) < len {
            self.total_max_len.store(len, Ordering::Relaxed);
        }
        self.total_len.store(len, Ordering::Relaxed);
        let mut len = self.len[prio].load(Ordering::Relaxed);
        if len == 0 {
            debug_assert_eq!(self.flags.load(Ordering::Relaxed) & (1 << prio), 0);
            self.flags.fetch_or(1 << prio, Ordering::Release);
        }
        len += n;
        if self.max_len[prio].load(Ordering::Relaxed) < len {
            self.max_len[prio].store(len, Ordering::Relaxed);
        }
        self.len[prio].store(len, Ordering::Release);
    }

    /// `erts_sub_runq_len`, with `rq->mtx` held: plain loads and stores; the last entry of a
    /// priority clears its `rq->flags` bit.
    // Port of erts/emulator/beam/erl_process.h:836-858 (erts_sub_runq_len), OTP-29.1.1.
    #[inline]
    pub(crate) fn sub_len(&self, prio: usize, n: i32) {
        let len = self.total_len.load(Ordering::Relaxed) - n;
        debug_assert!(len >= 0);
        self.total_len.store(len, Ordering::Relaxed);
        let len = self.len[prio].load(Ordering::Relaxed) - n;
        debug_assert!(len >= 0);
        if len == 0 {
            debug_assert_ne!(self.flags.load(Ordering::Relaxed) & (1 << prio), 0);
            self.flags.fetch_and(!(1 << prio), Ordering::Relaxed);
        }
        self.len[prio].store(len, Ordering::Release);
    }

    /// Publish one priority bit in `rq->flags` while the run-queue mutex is held.
    #[inline]
    pub(crate) fn set_rq_flag(&self, flag: u32) {
        self.flags.fetch_or(flag, Ordering::Release);
    }

    /// Clear one priority bit in `rq->flags` while the run-queue mutex is held.
    #[inline]
    pub(crate) fn clear_rq_flag(&self, flag: u32) {
        self.flags.fetch_and(!flag, Ordering::Release);
    }

    /// The process-priority part of `rq->flags` (`ERTS_RUNQ_FLGS_PROCS_QMASK`).
    #[inline]
    pub(crate) fn process_qmask(&self) -> u32 {
        self.flags.load(Ordering::Relaxed) & PROC_QMASK
    }

    /// `runq_got_work_to_execute_flags`: a halting run queue counts only its ports.
    // Port of erts/emulator/beam/erl_process.c:117 (runq_got_work_to_execute_flags), OTP-29.1.1.
    #[inline]
    pub(crate) fn has_runnable_work(&self) -> bool {
        let flags = self.flags.load(Ordering::Acquire);
        if flags & FLG_HALTING != 0 {
            return flags & PORT_BIT != 0;
        }
        flags & (RUNQ_QMASK | FLG_MISC_OP) != 0
    }

    /// Port of erts/emulator/beam/erl_process.c:2977 (empty_runq / empty_runq_aux), OTP-29.1.1:
    /// the scheduler of this run queue declares itself out of work. Returns the old flags.
    pub(crate) fn empty_runq(&self) -> u32 {
        let old = self.flags.fetch_and(!FLG_NONEMPTY, Ordering::AcqRel);
        if old & FLG_NONEMPTY != 0
            && let Some(count) = &self.no_empty_run_queues
        {
            count.inc();
        }
        old
    }

    /// Port of erts/emulator/beam/erl_process.c:2993 (non_empty_runq), OTP-29.1.1.
    pub(crate) fn non_empty_runq(&self) {
        if self.flags.load(Ordering::Relaxed) & FLG_NONEMPTY != 0 {
            return;
        }
        let old = self.flags.fetch_or(FLG_NONEMPTY, Ordering::AcqRel);
        if old & FLG_NONEMPTY == 0
            && let Some(count) = &self.no_empty_run_queues
        {
            count.dec();
        }
    }

    /// Processes and ports queued on this run queue (`rq->len`).
    /// Port of erts/emulator/beam/erl_process.c:5616 (erts_atomic32_read_dirty(&rq->len)),
    /// OTP-29.1.1.
    pub(crate) fn total_len(&self) -> i32 {
        self.total_len.load(Ordering::Relaxed)
    }

    /// Whether the scheduler of this run queue is executing (`ERTS_RUNQ_FLG_EXEC`).
    pub(crate) fn is_executing(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLG_EXEC != 0
    }

    /// Set or clear `ERTS_RUNQ_FLG_EXEC` as the scheduler enters or leaves execution.
    pub(crate) fn set_executing(&self, executing: bool) {
        if executing {
            self.flags.fetch_or(FLG_EXEC, Ordering::AcqRel);
        } else {
            self.flags.fetch_and(!FLG_EXEC, Ordering::AcqRel);
        }
    }

    /// Port of erts/emulator/beam/erl_process.h:879 (RUNQ_READ_LEN), OTP-29.1.1.
    pub(crate) fn len(&self, prio: usize) -> i32 {
        self.len[prio].load(Ordering::Relaxed)
    }

    /// Port of erts/emulator/beam/erl_process.h:529 (ERTS_PROC_REDUCTIONS_EXECUTED),
    /// OTP-29.1.1.
    ///
    /// Only the scheduler owning the run queue calls this; erts updates the fields with plain
    /// `+=`/`-=` (check_balance's halftime pass stores `check_balance_reds` of other run queues
    /// without their lock as well), so a load and a store without a read-modify-write is the
    /// erts operation.
    pub(crate) fn reductions_executed(&self, prio: usize, reds: i64) {
        let r = &self.reds[prio];
        r.store(
            r.load(Ordering::Relaxed).wrapping_add(reds),
            Ordering::Relaxed,
        );
        let c = &self.check_balance_reds;
        c.store(
            c.load(Ordering::Relaxed).wrapping_sub(reds),
            Ordering::Relaxed,
        );
    }

    /// The run-queue part of ERTS_PROC_REDUCTIONS_EXECUTED: `rq->procs.reductions += areds`,
    /// `rq->procs.prio_info[prio].reds += reds`, `rq->check_balance_reds -= reds`; plain
    /// stores of the owning scheduler, as [`Self::reductions_executed`].
    // Port of erts/emulator/beam/erl_process.h:529-534 (ERTS_PROC_REDUCTIONS_EXECUTED),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn proc_reductions_executed(&self, prio: usize, reds: u32, areds: u32) {
        let r = &self.procs_reductions;
        r.store(
            r.load(Ordering::Relaxed).wrapping_add(u64::from(areds)),
            Ordering::Relaxed,
        );
        self.reductions_executed(prio, i64::from(reds));
        self.add_wakeup_other_reds(areds);
    }

    /// `rq->procs.context_switches++` by the owning scheduler.
    // Port of erts/emulator/beam/erl_process.c:10176 (erts_schedule), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn inc_context_switches(&self) {
        let c = &self.context_switches;
        c.store(c.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
    }

    /// `rq->procs.reductions`, read by erts_get_total_reductions.
    pub(crate) fn procs_reductions(&self) -> u64 {
        self.procs_reductions.load(Ordering::Relaxed)
    }

    /// `rq->procs.context_switches`, read by erts_get_total_context_switches.
    pub(crate) fn context_switches(&self) -> u64 {
        self.context_switches.load(Ordering::Relaxed)
    }

    /// Port of erts/emulator/beam/erl_process.c:4226 (resume_run_queue statistics reset),
    /// OTP-29.1.1.
    pub(crate) fn reset_statistics(&self) {
        self.check_balance_reds
            .store(CALL_CHECK_BALANCE_REDS, Ordering::Relaxed);
        for prio in 0..PRIO_LEVELS {
            let len = self.len[prio].load(Ordering::Relaxed);
            self.max_len[prio].store(len, Ordering::Relaxed);
            self.reds[prio].store(0, Ordering::Relaxed);
        }
        let len = self.total_len.load(Ordering::Relaxed);
        self.total_max_len.store(len, Ordering::Relaxed);
    }
}

/// Migration limits and peer run queue of one priority.
///
/// Port of erts/emulator/beam/erl_process.h:417-428 (`ErtsMigrationPath.prio`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MigrationPrio {
    pub(crate) limit_here: i32,
    pub(crate) limit_other: i32,
    pub(crate) runq: Option<usize>,
    pub(crate) flags: u32,
}

impl MigrationPrio {
    const NONE: Self = Self {
        limit_here: -1,
        limit_other: -1,
        runq: None,
        flags: 0,
    };
}

/// Port of erts/emulator/beam/erl_process.h:417 (`ErtsMigrationPath`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MigrationPath {
    /// The limits are in ppm when this path was built from scheduler utilization.
    pub(crate) sched_util: i32,
    pub(crate) flags: u32,
    pub(crate) misc_evac_runq: Option<usize>,
    pub(crate) prio: [MigrationPrio; PRIO_LEVELS],
}

impl MigrationPath {
    pub(super) const NONE: Self = Self {
        sched_util: 0,
        flags: 0,
        misc_evac_runq: None,
        prio: [MigrationPrio::NONE; PRIO_LEVELS],
    };
}

#[derive(Clone, Copy, Default)]
struct PrevRise {
    active_runqs: usize,
    max_len: i64,
    reds: i64,
}

/// Port of erts/emulator/beam/erl_process.c:304-322 (`balance_info` fields guarded by
/// `update_mtx`), OTP-29.1.1.
struct BalanceState {
    forced_check_balance: bool,
    last_active_runqs: usize,
    prev_rise: PrevRise,
    full_reds_history_index: usize,
    /// Startup-sized `run_queue_info` workspace from `erl_process.c`.
    run_queue_info: BalanceArray<QueueBalance>,
    /// Startup-sized `run_queue_compare` workspace from `erl_process.c`.
    run_queue_compare: BalanceArray<RunQueueCompare>,
}

/// One run queue's balance statistics as read by check_balance.
///
/// Port of erts/emulator/beam/erl_process.c:4685 (`ErtsRunQueueBalance`), OTP-29.1.1.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Sample {
    pub(crate) flags: u32,
    pub(crate) max_len: [i32; PRIO_LEVELS],
    pub(crate) reds: [i32; PRIO_LEVELS],
    pub(crate) total_max_len: i32,
}

// Port of erts/emulator/beam/erl_process.c:4722 (ErtsRunQueueBalance.prio), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PrioBalance {
    max_len: i32,
    avail: i32,
    reds: i32,
    migration_limit: i32,
    emigrate_to: i32,
    immigrate_from: i32,
}

// Port of erts/emulator/beam/erl_process.c:4720 (ErtsRunQueueBalance), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct QueueBalance {
    flags: u32,
    prio: [PrioBalance; PRIO_LEVELS],
    reds: i32,
    full_reds: i32,
    full_reds_history_sum: i32,
    full_reds_history_change: i32,
    max_len: i32,
    sched_util: i32,
}

// Port of erts/emulator/beam/erl_process.c:4740 (ErtsRunQueueCompare), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RunQueueCompare {
    qix: i32,
    len: i32,
}

/// Port of erts/emulator/beam/erl_process.c:4760 (ERTS_PERCENT), OTP-29.1.1.
fn percent(x: i64, y: i64) -> i64 {
    if y == 0 {
        if x == 0 { 100 } else { i64::from(i32::MAX) }
    } else {
        (100 * x) / y
    }
}

/// Run queue balancing state shared by all normal schedulers.
pub(crate) struct Balance<T: Task> {
    /// The run queues, each with its balance statistics (`ErtsRunQueue`).
    pub(crate) rqs: Arc<[ProcQueues<T>]>,
    checking_balance: AtomicBool,
    halftime: AtomicBool,
    state: Mutex<BalanceState>,
    /// Completed balance checks (`balance_info.n`).
    n: AtomicU64,
    /// Active run queues (`balance_info.no_runqs` active part).
    no_active_runqs: AtomicUsize,
    /// Used run queues (`balance_info.no_runqs` used part).
    no_used_runqs: AtomicUsize,
    /// Published contiguous migration path block (`erts_migration_paths`).
    paths: crate::run_queue::raw::MigrationPaths,
    compact_load: bool,
    /// Utilization balancing requested by `+sub`.
    pub(super) utilization_balancing: bool,
    /// Run queues whose scheduler declared itself out of work (`no_empty_run_queues`).
    no_empty_run_queues: Arc<NoEmptyRunQueues>,
}

impl<T: Task> Balance<T> {
    /// Port of erts/emulator/beam/erl_process.c:6201-6207 (run_queue_info/run_queue_compare
    /// preallocation), 6330-6343 (balance_info initialization), and 4797 (init_migration_paths),
    /// OTP-29.1.1.
    pub(crate) fn new(
        scheduler_data: &'static [crate::SchedulerSlot<T>],
        online: usize,
        compact_load: bool,
        utilization_balancing: bool,
        runq_supervised: bool,
        progress: Arc<crate::thr_progress::ThrProgress>,
    ) -> Self {
        let schedulers = scheduler_data.len();
        let no_empty_run_queues = Arc::new(NoEmptyRunQueues::new(runq_supervised));
        Self {
            rqs: scheduler_data
                .iter()
                .enumerate()
                .map(|(ix, scheduler)| {
                    ProcQueues::new(
                        Some(Arc::clone(&no_empty_run_queues)),
                        scheduler,
                        ix,
                        utilization_balancing,
                    )
                })
                .collect(),
            checking_balance: AtomicBool::new(false),
            halftime: AtomicBool::new(true),
            state: Mutex::new(BalanceState::new(schedulers)),
            n: AtomicU64::new(0),
            no_active_runqs: AtomicUsize::new(online),
            no_used_runqs: AtomicUsize::new(online),
            paths: crate::run_queue::raw::MigrationPaths::new(schedulers, Arc::clone(&progress)),
            compact_load: compact_load && !utilization_balancing,
            utilization_balancing,
            no_empty_run_queues,
        }
    }

    /// Port of erts/emulator/beam/erl_process.c:2977 (empty_runq / empty_runq_aux), OTP-29.1.1:
    /// the scheduler of run queue `ix` declares itself out of work. Returns the old flags.
    pub(crate) fn empty_runq(&self, ix: usize) -> u32 {
        self.rq(ix).empty_runq()
    }

    /// Port of erts/emulator/beam/erl_process.c:2993 (non_empty_runq), OTP-29.1.1.
    pub(crate) fn non_empty_runq(&self, ix: usize) {
        self.rq(ix).non_empty_runq();
    }

    /// `erts_atomic32_read_acqb(&no_empty_run_queues)`.
    pub(crate) fn no_empty_run_queues(&self) -> i32 {
        self.no_empty_run_queues.count.load(Ordering::Acquire)
    }

    /// `no_runqs_to_supervise`: the used run queues when some but not all are empty, else 0.
    // Port of erts/emulator/beam/erl_process.c:5749 (no_runqs_to_supervise), OTP-29.1.1.
    pub(crate) fn no_runqs_to_supervise(&self) -> usize {
        let nerq = self.no_empty_run_queues();
        if nerq <= 0 {
            return 0;
        }
        let (_, used) = self.no_runqs();
        if nerq as usize >= used {
            return 0;
        }
        used
    }

    /// The sleep of `runq_supervisor` while there is nothing to supervise: reset
    /// `runq_supervision_event`, look again, wait. Returns the run queues to supervise.
    // Port of erts/emulator/beam/erl_process.c:5766-5779 (runq_supervisor), OTP-29.1.1.
    pub(crate) fn runq_supervisor_wait(&self, stopped: impl Fn() -> bool) -> usize {
        let shared = &self.no_empty_run_queues;
        shared.supervisor_sleeping.store(true, Ordering::Relaxed);
        loop {
            shared.supervision_event.reset();
            let no_rqs = self.no_runqs_to_supervise();
            if no_rqs != 0 || stopped() {
                shared.supervisor_sleeping.store(false, Ordering::Relaxed);
                return no_rqs;
            }
            shared.supervision_event.wait();
        }
    }

    /// Wake the run-queue supervisor out of its event wait so it sees a stopped runtime.
    pub(crate) fn wake_runq_supervisor(&self) {
        self.no_empty_run_queues.supervision_event.signal();
    }

    /// Number of completed balance checks (`erts_debug:get_internal_state(nbalance)`).
    pub(crate) fn checks(&self) -> u64 {
        self.n.load(Ordering::Relaxed)
    }

    fn rq(&self, ix: usize) -> &RunQueueBalance {
        &self.rqs[ix.min(self.rqs.len() - 1)].info
    }

    /// Port of erts/emulator/beam/erl_process.c:3800 (get_no_runqs), OTP-29.1.1.
    pub(crate) fn no_runqs(&self) -> (usize, usize) {
        (
            self.no_active_runqs.load(Ordering::Acquire),
            self.no_used_runqs.load(Ordering::Acquire),
        )
    }

    /// Port of erts/emulator/beam/erl_process.c:3842 (try_inc_no_active_runqs), OTP-29.1.1.
    pub(crate) fn try_inc_no_active_runqs(&self, active: usize) -> bool {
        if self.no_used_runqs.load(Ordering::Acquire) < active {
            return false;
        }
        self.no_active_runqs
            .compare_exchange(active - 1, active, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Path from the block published to this managed scheduler.
    // Port of erts/emulator/beam/erl_process.c:9817-9818 (erts_schedule), OTP-29.1.1.
    pub(crate) fn migration_path(&self, ix: usize) -> Option<&MigrationPath> {
        Some(&self.paths.erts_get_migration_paths()?[ix])
    }

    /// Read misc-op evacuation from the active migration path.
    /// Port of erts/emulator/beam/erl_process.c (erts_schedule_misc_op), OTP-29.1.1.
    pub(crate) fn misc_evac_run_queue(&self, ix: usize) -> Option<usize> {
        self.paths.erts_get_migration_paths()?[ix].misc_evac_runq
    }

    /// The run queue that run queue `ix` evacuates its entries of priority level `prio` to
    /// (`mp->prio[prio].runq` of an evacuating path); `None` when it does not evacuate.
    // Port of erts/emulator/beam/erl_process.c:4305-4460 (evacuate_run_queue), OTP-29.1.1.
    pub(crate) fn evacuation_run_queue(&self, ix: usize, prio: usize) -> Option<usize> {
        let path = &self.paths.erts_get_migration_paths()?[ix];
        (path.flags & flg_evacuate(prio) != 0)
            .then_some(path.prio[prio].runq)
            .flatten()
    }

    /// Port of erts/emulator/beam/erl_process.h:2486 (erts_check_emigration_need),
    /// OTP-29.1.1.
    #[inline]
    pub(crate) fn check_emigration_need(&self, c_rq: usize, prio: usize) -> Option<usize> {
        // Port of erl_process.h (erts_check_emigration_need): the flags and path fields are
        // read from the same ErtsMigrationPaths block, OTP-29.1.1.
        let path = &self.paths.erts_get_migration_paths()?[c_rq];
        // `flags = mp->flags` first; `mp->prio[prio]` is read only when emigrating.
        let flags = path.flags;
        if flags & flg_emigrate(prio) == 0 {
            return None;
        }
        let migration = &path.prio[prio];
        if flags & flg_evacuate(prio) != 0 {
            return migration.runq;
        }
        if flags & FLG_INACTIVE != 0
            && self.rqs[c_rq].flags.load(Ordering::Acquire) & FLG_INACTIVE != 0
        {
            return migration.runq;
        }
        if path.sched_util != 0 {
            let rq = migration.runq.expect("utilization migration peer");
            if self.rqs[rq].flags.load(Ordering::Acquire) & FLG_NONEMPTY == 0
                && self.rqs[rq].get_sched_util(false, true) < migration.limit_other
                && self.rqs[c_rq].get_sched_util(false, true) > migration.limit_here
            {
                return Some(rq);
            }
        } else if self.rqs[c_rq].len(prio) > migration.limit_here
            && let Some(n_rq) = migration.runq
            && self.rqs[n_rq].len(prio) < migration.limit_other
        {
            return Some(n_rq);
        }
        None
    }

    /// Port of erts/emulator/beam/erl_process.c:4071 (check_immigration_need), OTP-29.1.1.
    pub(crate) fn check_immigration_need(
        &self,
        c_rq: usize,
        path: &MigrationPath,
        prio: usize,
    ) -> Option<usize> {
        let migration = &path.prio[prio];
        debug_assert_ne!(path.flags & flg_immigrate(prio), 0);
        let f_rq = migration.runq?;
        if path.sched_util != 0 {
            return None;
        }
        let flags = self.rqs[f_rq].flags.load(Ordering::Acquire);
        if migration.flags & flg_evacuate(prio) != 0 || flags & FLG_INACTIVE != 0 {
            return Some(f_rq);
        }
        if self.rqs[c_rq].len(prio) < migration.limit_here
            && self.rqs[f_rq].len(prio) > migration.limit_other
        {
            return Some(f_rq);
        }
        None
    }

    /// Port of erts/emulator/beam/erl_process.c:5476 (change_no_used_runqs), OTP-29.1.1.
    pub(crate) fn change_no_used_runqs(&self, used: usize) {
        let used = used.clamp(1, self.rqs.len());
        let mut state = self.state.lock().unwrap();
        self.no_used_runqs.store(used, Ordering::Release);
        self.paths.publish_with(|paths, old| {
            for (qix, path) in paths.iter_mut().enumerate().take(used) {
                *path = MigrationPath {
                    flags: old[qix].flags & !MIGRATION_QMASKS,
                    ..MigrationPath::NONE
                };
            }
            for (qix, path) in paths.iter_mut().enumerate().skip(used) {
                *path = MigrationPath::NONE;
                let to_rq = qix % used;
                path.flags = EMIGRATE_QMASK | EVACUATE_QMASK;
                path.misc_evac_runq = Some(to_rq);
                for prio in &mut path.prio {
                    prio.runq = Some(to_rq);
                }
            }
        });
        // Make sure that we balance soon...
        state.forced_check_balance = true;
        drop(state);
        self.rqs[0].check_balance_reds.store(0, Ordering::Release);
    }

    /// Port of erts/emulator/beam/erl_process.c:4894 (check_balance), OTP-29.1.1.
    ///
    /// `c_rq` is the run queue whose scheduler ran out of balance reductions.
    // Out of line, as check_balance is in erts: erts_schedule's loop keeps only its own state live.
    #[inline(never)]
    pub(crate) fn check_balance(&self, c_rq: &ProcQueues<T>) {
        if self.checking_balance.swap(true, Ordering::AcqRel) {
            c_rq.check_balance_reds.store(i64::MAX, Ordering::Relaxed);
            return;
        }
        let (_, blnc_no_rqs) = self.no_runqs();
        if blnc_no_rqs == 1 {
            c_rq.check_balance_reds.store(i64::MAX, Ordering::Relaxed);
            self.checking_balance.store(false, Ordering::Release);
            return;
        }
        if self.halftime.swap(false, Ordering::AcqRel) {
            self.checking_balance.store(false, Ordering::Release);
            for rq in self.rqs.iter() {
                if rq.waiting.load(Ordering::Acquire) != 0 {
                    rq.flags
                        .fetch_or(FLG_HALFTIME_OUT_OF_WORK, Ordering::AcqRel);
                } else {
                    rq.flags
                        .fetch_and(!FLG_HALFTIME_OUT_OF_WORK, Ordering::AcqRel);
                }
                rq.check_balance_reds
                    .store(CALL_CHECK_BALANCE_REDS, Ordering::Relaxed);
            }
            return;
        }
        let mut state = self.state.lock().unwrap();
        let forced = std::mem::take(&mut state.forced_check_balance);
        let (current_active, blnc_no_rqs) = self.no_runqs();
        if blnc_no_rqs == 1 {
            drop(state);
            c_rq.check_balance_reds.store(i64::MAX, Ordering::Relaxed);
            self.checking_balance.store(false, Ordering::Release);
            return;
        }
        let blnc_no_rqs = blnc_no_rqs.min(self.rqs.len());
        // Read balance information for all run queues.
        let freds_hist_ix = state.advance_full_reds_history_index();
        for qix in 0..blnc_no_rqs {
            let rq = &self.rqs[qix];
            let queue = rq.lock();
            let info = &mut state.run_queue_info[qix];
            info.flags = rq.flags.load(Ordering::Acquire);
            for pix in 0..PRIO_LEVELS {
                info.prio[pix].max_len = rq.max_len[pix].load(Ordering::Relaxed);
                info.prio[pix].reds = rq.reds[pix].load(Ordering::Relaxed) as i32;
            }
            let (full_reds_history_sum, full_reds_history_change) =
                queue.full_reds_history_sample(freds_hist_ix);
            info.full_reds_history_sum = full_reds_history_sum as i32;
            info.full_reds_history_change = full_reds_history_change as i32;
            info.max_len = rq.total_max_len.load(Ordering::Relaxed);
            rq.check_balance_reds.store(i64::MAX, Ordering::Relaxed);
            if self.utilization_balancing {
                info.sched_util = rq.get_sched_util(true, false);
            }
        }
        let (active, sched_util_balancing) = plan(
            &mut state,
            current_active,
            forced,
            self.compact_load,
            self.utilization_balancing,
            blnc_no_rqs,
        );
        state.last_active_runqs = active;
        self.set_no_active_runqs(active);
        self.halftime.store(true, Ordering::Release);
        let info = &state.run_queue_info[..blnc_no_rqs];
        self.paths.publish_with(|paths, old| {
            write_migration_paths(info, &mut paths[..blnc_no_rqs], sched_util_balancing);
            // Keep offline run queues as is.
            paths[blnc_no_rqs..].copy_from_slice(&old[blnc_no_rqs..]);
        });
        // Reset balance statistics in all online queues.
        for (rq, info) in self.rqs.iter().zip(info) {
            let mut queue = rq.lock();
            let mut flags = info.flags;
            if rq.waiting.load(Ordering::Acquire) != 0 {
                flags |= FLG_OUT_OF_WORK;
            }
            queue.set_full_reds_history_sample(
                freds_hist_ix,
                i64::from(info.full_reds_history_sum),
                i64::from(info.full_reds_history_change),
            );
            let _ = rq
                .flags
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                    Some((old & !MIGRATION_INFO) | flags)
                });
            rq.total_max_len
                .store(rq.total_len.load(Ordering::Relaxed), Ordering::Relaxed);
            for prio in 0..PRIO_LEVELS {
                rq.max_len[prio].store(rq.len[prio].load(Ordering::Relaxed), Ordering::Relaxed);
                rq.reds[prio].store(0, Ordering::Relaxed);
            }
            rq.check_balance_reds
                .store(CALL_CHECK_BALANCE_REDS, Ordering::Relaxed);
        }
        self.checking_balance.store(false, Ordering::Release);
        self.n.fetch_add(1, Ordering::Relaxed);
    }

    /// Port of erts/emulator/beam/erl_process.c:3825 (set_no_active_runqs), OTP-29.1.1.
    fn set_no_active_runqs(&self, active: usize) {
        self.no_active_runqs.store(active, Ordering::Release);
    }
}

impl<T: Task> Drop for Balance<T> {
    fn drop(&mut self) {
        // MigrationPaths releases its fixed pool after scheduler threads have stopped.
    }
}

impl BalanceState {
    // Port of erts/emulator/beam/erl_process.c:6201-6207, 6330-6343 (erts_init_scheduling),
    // OTP-29.1.1.
    fn new(schedulers: usize) -> Self {
        Self {
            forced_check_balance: false,
            last_active_runqs: schedulers,
            prev_rise: PrevRise::default(),
            full_reds_history_index: 0,
            run_queue_info: BalanceArray::new(schedulers),
            run_queue_compare: BalanceArray::new(schedulers),
        }
    }

    /// Select the current history slot and advance the index for the next balance pass.
    // Port of erts/emulator/beam/erl_process.c:4966-4969 (check_balance), OTP-29.1.1.
    fn advance_full_reds_history_index(&mut self) -> usize {
        let index = self.full_reds_history_index;
        self.full_reds_history_index += 1;
        if self.full_reds_history_index >= FULL_REDS_HISTORY_SIZE {
            self.full_reds_history_index = 0;
        }
        index
    }
}

/// Compute availability, migration limits and peers for the balanced run queues.
///
/// Port of erts/emulator/beam/erl_process.c:4962-5395 (check_balance), OTP-29.1.1.
fn plan(
    state: &mut BalanceState,
    current_active: usize,
    forced: bool,
    compact_load: bool,
    utilization_balancing: bool,
    blnc_no_rqs: usize,
) -> (usize, bool) {
    let info = &mut state.run_queue_info[..blnc_no_rqs];
    let compare = &mut state.run_queue_compare[..blnc_no_rqs];
    // Port of erts/emulator/beam/erl_process.c:4756 (ERTS_UPDATE_FULL_REDS), OTP-29.1.1.
    let update_full_reds = |queue: &mut QueueBalance, last_reds: i32| {
        queue.full_reds = (queue.full_reds_history_sum + last_reds) >> FULL_REDS_HISTORY_AVG_SHFT;
        queue.full_reds_history_sum -= queue.full_reds_history_change;
        queue.full_reds_history_sum += last_reds;
        queue.full_reds_history_change = last_reds;
    };

    let mut full_scheds = 0_i32;
    let mut half_full_scheds = 0_usize;
    let mut full_scheds_reds = 0_i64;
    let mut scheds_reds = 0_i64;
    let mut mmax_len = 0;

    // Calculate availability for each priority in each run queue.
    for queue in info.iter_mut() {
        let mut treds = 0_i32;
        if queue.flags & FLG_OUT_OF_WORK != 0 {
            for prio in &mut queue.prio {
                prio.avail = 100;
                treds += prio.reds;
            }
            if queue.flags & FLG_HALFTIME_OUT_OF_WORK == 0 {
                half_full_scheds += 1;
            }
            update_full_reds(queue, CHECK_BALANCE_REDS_PER_SCHED as i32);
        } else {
            for prio in &queue.prio {
                treds += prio.reds;
            }
            if treds == 0 {
                for prio in &mut queue.prio {
                    prio.avail = 0;
                }
            } else {
                let mut xreds = 0_i64;
                let procreds = i64::from(treds) - i64::from(queue.prio[PORT_PRIO_LEVEL].reds);
                for pix in 0..PROC_PRIO_LEVELS {
                    let av = if xreds == 0 {
                        100
                    } else if procreds == xreds {
                        0
                    } else {
                        let av = (100 * (procreds - xreds)) / procreds;
                        if av == 0 { 1 } else { av }
                    };
                    queue.prio[pix].avail = av as i32;
                    if pix < PRIORITY_NORMAL {
                        xreds += i64::from(queue.prio[pix].reds);
                    }
                }
                queue.prio[PORT_PRIO_LEVEL].avail = 100;
            }
            update_full_reds(queue, treds);
            full_scheds_reds += i64::from(queue.full_reds);
            full_scheds += 1;
            half_full_scheds += 1;
        }
        queue.reds = treds;
        scheds_reds += i64::from(queue.reds);
        mmax_len = mmax_len.max(queue.max_len);
    }

    let sched_util_balancing =
        !compact_load && utilization_balancing && full_scheds < blnc_no_rqs as i32;
    let mut active;
    let mut all_active = !compact_load;
    if !all_active && !forced && half_full_scheds != blnc_no_rqs {
        let min = half_full_scheds.max(1);
        active = if full_scheds != 0 {
            ((scheds_reds - 1) / CHECK_BALANCE_REDS_PER_SCHED + 1).max(0) as usize
        } else {
            state.last_active_runqs.saturating_sub(1)
        };
        if state.last_active_runqs < current_active {
            state.prev_rise = PrevRise {
                active_runqs: current_active,
                max_len: i64::from(mmax_len),
                reds: scheds_reds,
            };
            active = current_active;
        } else if active < state.prev_rise.active_runqs
            && percent(i64::from(mmax_len), state.prev_rise.max_len) >= 90
            && percent(scheds_reds, state.prev_rise.reds) >= 90
        {
            active = state.prev_rise.active_runqs;
        }
        if active < min {
            active = min;
        } else if active > blnc_no_rqs {
            active = blnc_no_rqs;
        }
        if active == blnc_no_rqs {
            all_active = true;
        } else {
            for queue in &mut info[..active] {
                queue.flags = 0;
                for prio in &mut queue.prio {
                    prio.emigrate_to = -1;
                    prio.immigrate_from = -1;
                    prio.migration_limit = 0;
                }
            }
            for (qix, queue) in info.iter_mut().enumerate().skip(active) {
                queue.flags = FLG_INACTIVE;
                for (pix, prio) in queue.prio.iter_mut().enumerate() {
                    queue.flags |= flg_emigrate(pix);
                    prio.emigrate_to = (qix % active) as i32;
                    prio.immigrate_from = -1;
                    prio.migration_limit = 0;
                }
            }
        }
    } else {
        if compact_load && state.last_active_runqs < current_active {
            state.prev_rise = PrevRise {
                active_runqs: current_active,
                max_len: i64::from(mmax_len),
                reds: scheds_reds,
            };
        }
        all_active = true;
        active = blnc_no_rqs;
    }

    if all_active {
        active = blnc_no_rqs;
        if sched_util_balancing {
            let avg_util =
                info.iter().map(|queue| queue.sched_util).sum::<i32>() / blnc_no_rqs as i32;
            for queue in info.iter_mut() {
                queue.flags = 0;
                for prio in &mut queue.prio {
                    prio.emigrate_to = -1;
                    prio.immigrate_from = -1;
                    prio.avail = 100;
                    prio.max_len = queue.sched_util;
                    prio.migration_limit = avg_util;
                }
            }
        } else {
            let mut avg = QueueBalance::default();
            for queue in info.iter_mut() {
                if full_scheds_reds > 0 && queue.flags & FLG_OUT_OF_WORK == 0 {
                    // Calculate availability compared to other schedulers.
                    let tmp = i64::from(queue.full_reds) * i64::from(full_scheds);
                    for prio in &mut queue.prio {
                        prio.avail = ((i64::from(prio.avail) * tmp) / full_scheds_reds) as i32;
                    }
                }
                // Calculate average max length.
                for (pix, prio) in queue.prio.iter_mut().enumerate() {
                    prio.emigrate_to = -1;
                    prio.immigrate_from = -1;
                    avg.prio[pix].max_len += prio.max_len;
                    avg.prio[pix].avail += prio.avail;
                }
            }
            for prio in &mut avg.prio {
                if prio.max_len != 0 && prio.avail != 0 {
                    prio.max_len =
                        ((100 * i64::from(prio.max_len) - 1) / i64::from(prio.avail)) as i32 + 1;
                }
            }
            // Calculate migration limits for all priority queues in all run queues.
            for queue in info.iter_mut() {
                queue.flags = 0;
                for (pix, prio) in queue.prio.iter_mut().enumerate() {
                    prio.migration_limit = if avg.prio[pix].max_len == 0 || prio.avail == 0 {
                        0
                    } else {
                        ((i64::from(avg.prio[pix].max_len) * i64::from(prio.avail) - 1) / 100 + 1)
                            as i32
                    };
                }
            }
        }
        // Setup migration paths for all priorities.
        for pix in 0..PRIO_LEVELS {
            setup_migration_paths(info, pix, compare, sched_util_balancing);
        }
    }
    (active, sched_util_balancing)
}

// Port of erts/emulator/beam/erl_process.c:5361-5409 (check_balance), OTP-29.1.1.
fn write_migration_paths(info: &[QueueBalance], paths: &mut [MigrationPath], sched_util: bool) {
    for (path, queue) in paths.iter_mut().zip(info) {
        let flags = queue.flags;
        *path = MigrationPath {
            sched_util: i32::from(sched_util),
            flags,
            misc_evac_runq: None,
            prio: [MigrationPrio::NONE; PRIO_LEVELS],
        };
        for pix in 0..PRIO_LEVELS {
            let mqix = if flags & flg_emigrate(pix) != 0 {
                queue.prio[pix].emigrate_to as usize
            } else if flags & flg_immigrate(pix) != 0 {
                queue.prio[pix].immigrate_from as usize
            } else {
                continue;
            };
            path.prio[pix] = MigrationPrio {
                limit_here: queue.prio[pix].migration_limit,
                limit_other: info[mqix].prio[pix].migration_limit,
                runq: Some(mqix),
                flags: info[mqix].flags,
            };
        }
    }
}

/// Port of erts/emulator/beam/erl_process.c:5222-5357 (check_balance migration path
/// setup for one priority), OTP-29.1.1.
fn setup_migration_paths(
    info: &mut [QueueBalance],
    pix: usize,
    compare: &mut [RunQueueCompare],
    sched_util_balancing: bool,
) {
    let blnc_no_rqs = info.len();
    let mut low = 0;
    let mut high = 0;
    for (qix, queue) in info.iter().enumerate() {
        let mut len_diff = queue.prio[pix].max_len - queue.prio[pix].migration_limit;
        if sched_util_balancing
            && (-SCHED_UTIL_IGNORE_IMBALANCE_DIFF..=SCHED_UTIL_IGNORE_IMBALANCE_DIFF)
                .contains(&len_diff)
        {
            len_diff = 0;
        }
        compare[qix] = RunQueueCompare {
            qix: qix as i32,
            len: len_diff,
        };
        if len_diff < 0 {
            low += 1;
        } else if len_diff > 0 {
            high += 1;
        }
    }
    if low == 0 || high == 0 {
        return;
    }
    sort_run_queue_compare(compare);
    let mut tix = 0_usize;
    let mut fix = blnc_no_rqs as isize - 1;
    let mut eof = false;
    let mut eot = false;
    loop {
        if compare[fix as usize].len <= 0 {
            eof = true;
        }
        if compare[tix].len >= 0 {
            eot = true;
        }
        if eof || eot {
            break;
        }
        let from_qix = compare[fix as usize].qix as usize;
        let to_qix = compare[tix].qix as usize;
        if info[from_qix].prio[pix].avail == 0 {
            info[from_qix].flags |= flg_evacuate(pix);
            info[to_qix].flags |= flg_evacuate(pix);
        }
        info[from_qix].flags |= flg_emigrate(pix);
        info[to_qix].flags |= flg_immigrate(pix);
        info[from_qix].prio[pix].emigrate_to = to_qix as i32;
        info[to_qix].prio[pix].immigrate_from = from_qix as i32;
        tix += 1;
        fix -= 1;
    }
    if !eot && eof {
        if fix < blnc_no_rqs as isize - 1 {
            fix += 1;
        }
        if compare[fix as usize].len > 0 {
            let mut fix2: isize = -1;
            while (tix as isize) < fix {
                if compare[tix].len >= 0 {
                    break;
                }
                if fix2 < fix {
                    fix2 = blnc_no_rqs as isize - 1;
                }
                let from_qix = compare[fix2 as usize].qix as usize;
                let to_qix = compare[tix].qix as usize;
                if info[from_qix].prio[pix].avail == 0 {
                    info[to_qix].flags |= flg_evacuate(pix);
                }
                info[to_qix].flags |= flg_immigrate(pix);
                info[to_qix].prio[pix].immigrate_from = from_qix as i32;
                tix += 1;
                fix2 -= 1;
            }
        }
    } else if !eof && eot {
        tix = tix.saturating_sub(1);
        if compare[tix].len < 0 {
            let mut tix2 = 0_usize;
            while (tix as isize) < fix {
                if compare[fix as usize].len <= 0 {
                    break;
                }
                if tix2 > tix {
                    tix2 = 0;
                }
                let from_qix = compare[fix as usize].qix as usize;
                let to_qix = compare[tix2].qix as usize;
                if info[from_qix].prio[pix].avail == 0 {
                    info[from_qix].flags |= flg_evacuate(pix);
                }
                info[from_qix].flags |= flg_emigrate(pix);
                info[from_qix].prio[pix].emigrate_to = to_qix as i32;
                fix -= 1;
                tix2 += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    fn test_progress() -> Arc<crate::thr_progress::ThrProgress> {
        arinsal_difftest::start_test_allocators();
        crate::thr_progress::init(0, 0, 0)
    }

    /// A task type for the run queues the balance tests create.
    struct IdleTask {
        id: u64,
    }

    impl Task for IdleTask {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            _esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
            {
                let _ = c_p.clear_active_unless_queued();
            }
        }
    }

    fn state(schedulers: usize) -> BalanceState {
        arinsal_difftest::start_test_allocators();
        BalanceState::new(schedulers)
    }

    fn busy(normal_max_len: i32) -> Sample {
        Sample {
            flags: 0,
            max_len: [0, 0, normal_max_len, 0, 0],
            reds: [0, 0, CHECK_BALANCE_REDS_PER_SCHED as i32, 0, 0],
            total_max_len: normal_max_len,
        }
    }

    fn run_plan(
        state: &mut BalanceState,
        samples: &[Sample],
        current_active: usize,
        forced: bool,
        compact_load: bool,
    ) -> (usize, Vec<MigrationPath>) {
        let mut paths = vec![MigrationPath::NONE; samples.len()];
        let full_reds_history_sum =
            CHECK_BALANCE_REDS_PER_SCHED as i32 * FULL_REDS_HISTORY_SIZE as i32;
        let history_index = state.advance_full_reds_history_index();
        let full_reds_history = [CHECK_BALANCE_REDS_PER_SCHED as i32; FULL_REDS_HISTORY_SIZE];
        for (qix, sample) in samples.iter().enumerate() {
            let mut queue = QueueBalance {
                flags: sample.flags,
                full_reds_history_sum,
                full_reds_history_change: full_reds_history[history_index],
                max_len: sample.total_max_len,
                ..QueueBalance::default()
            };
            for pix in 0..PRIO_LEVELS {
                queue.prio[pix].max_len = sample.max_len[pix];
                queue.prio[pix].reds = sample.reds[pix];
            }
            state.run_queue_info[qix] = queue;
        }
        let (active, sched_util) = plan(
            state,
            current_active,
            forced,
            compact_load,
            false,
            samples.len(),
        );
        write_migration_paths(
            &state.run_queue_info[..samples.len()],
            &mut paths,
            sched_util,
        );
        (active, paths)
    }

    #[test]
    fn run_queue_balance_records_match_erts_layout() {
        use std::mem::offset_of;

        assert_eq!(size_of::<PrioBalance>(), 24);
        assert_eq!(size_of::<QueueBalance>(), 148);
        assert_eq!(offset_of!(QueueBalance, prio), 4);
        assert_eq!(offset_of!(QueueBalance, reds), 124);
        assert_eq!(offset_of!(QueueBalance, sched_util), 144);
        assert_eq!(size_of::<RunQueueCompare>(), 8);
        assert_eq!(offset_of!(RunQueueCompare, len), 4);

        let single = BalanceState::new(1);
        assert!(single.run_queue_info.is_empty());
        assert!(single.run_queue_compare.is_empty());
    }

    #[test]
    fn long_queue_emigrates_to_short_queue() {
        let mut st = state(2);
        let (planned, paths) = run_plan(&mut st, &[busy(100), busy(10)], 2, false, true);
        assert_eq!(planned, 2);
        // Average max length 55 at full availability.
        let from = paths[0];
        let to = paths[1];
        let emigrate = flg_emigrate(PRIORITY_NORMAL);
        let immigrate = flg_immigrate(PRIORITY_NORMAL);
        assert_eq!(from.flags & emigrate, emigrate);
        assert_eq!(to.flags & immigrate, immigrate);
        assert_eq!(from.prio[PRIORITY_NORMAL].runq, Some(1));
        assert_eq!(to.prio[PRIORITY_NORMAL].runq, Some(0));
        assert_eq!(from.prio[PRIORITY_NORMAL].limit_here, 55);
        assert_eq!(to.prio[PRIORITY_NORMAL].limit_here, 55);
    }

    #[test]
    fn long_port_queue_emigrates_to_short_queue() {
        let mut st = state(2);
        let ports = |max_len: i32| Sample {
            flags: 0,
            max_len: [0, 0, 0, 0, max_len],
            reds: [0, 0, 0, 0, CHECK_BALANCE_REDS_PER_SCHED as i32],
            total_max_len: max_len,
        };
        let (_, paths) = run_plan(&mut st, &[ports(40), ports(0)], 2, false, true);
        let from = paths[0];
        let to = paths[1];
        let emigrate = flg_emigrate(PORT_PRIO_LEVEL);
        let immigrate = flg_immigrate(PORT_PRIO_LEVEL);
        assert_eq!(from.flags & emigrate, emigrate);
        assert_eq!(to.flags & immigrate, immigrate);
        assert_eq!(from.prio[PORT_PRIO_LEVEL].runq, Some(1));
        assert_eq!(to.prio[PORT_PRIO_LEVEL].runq, Some(0));
        // Ports are always fully available; process levels see no process reductions.
        assert_eq!(from.prio[PORT_PRIO_LEVEL].limit_here, 20);
        assert_eq!(from.flags & flg_emigrate(PRIORITY_NORMAL), 0);
    }

    #[test]
    fn balanced_queues_get_no_paths() {
        let mut st = state(2);
        let (_, paths) = run_plan(&mut st, &[busy(10), busy(10)], 2, false, true);
        assert!(paths.iter().all(|path| path.flags == 0));
    }

    #[test]
    fn scheduler_utilization_balance_uses_ppm_and_ignores_minor_deltas() {
        let mut state = state(4);
        for (qix, (queue, sched_util)) in state
            .run_queue_info
            .iter_mut()
            .zip([900_000, 505_000, 495_000, 100_000])
            .enumerate()
        {
            queue.sched_util = sched_util;
            if qix == 3 {
                queue.flags = FLG_OUT_OF_WORK;
            }
        }
        let (active, sched_util) = plan(&mut state, 4, false, false, true, 4);
        let mut paths = [MigrationPath::NONE; 4];
        write_migration_paths(&state.run_queue_info, &mut paths, sched_util);
        assert_eq!(active, 4);
        assert!(paths.iter().all(|path| path.sched_util == 1));
        assert_eq!(paths[0].prio[PRIORITY_NORMAL].runq, Some(3));
        assert_eq!(paths[3].prio[PRIORITY_NORMAL].runq, Some(0));
        assert_eq!(paths[0].prio[PRIORITY_NORMAL].limit_here, 500_000);
        assert_eq!(paths[3].prio[PRIORITY_NORMAL].limit_here, 500_000);
        assert_eq!(paths[1].flags, 0);
        assert_eq!(paths[2].flags, 0);
    }

    #[test]
    fn compact_load_deactivates_idle_run_queues() {
        let mut st = state(4);
        let idle = Sample {
            flags: FLG_OUT_OF_WORK | FLG_HALFTIME_OUT_OF_WORK,
            ..Sample::default()
        };
        let little = Sample {
            reds: [0, 0, 1000, 0, 0],
            ..Sample::default()
        };
        let (planned, paths) = run_plan(&mut st, &[little, idle, idle, idle], 4, false, true);
        assert_eq!(planned, 1);
        for path in &paths[1..] {
            assert_eq!(path.flags & FLG_INACTIVE, FLG_INACTIVE);
            assert_eq!(path.prio[PRIORITY_NORMAL].runq, Some(0));
        }
        // Without compact load every run queue stays active.
        let mut st = state(4);
        let (planned, _) = run_plan(&mut st, &[little, idle, idle, idle], 4, false, false);
        assert_eq!(planned, 4);
    }

    #[test]
    fn full_reds_history_rotates() {
        let balance = Balance::<IdleTask>::new(
            crate::SchedulerSlot::allocate(2),
            2,
            true,
            false,
            false,
            test_progress(),
        );
        balance.check_balance(&balance.rqs[0]);
        balance.check_balance(&balance.rqs[0]);
        let queue = balance.rqs[0].lock();
        let (history_sum, history_change) = queue.full_reds_history_sample(0);
        assert_eq!(
            history_sum,
            CHECK_BALANCE_REDS_PER_SCHED * FULL_REDS_HISTORY_SIZE as i64
                - CHECK_BALANCE_REDS_PER_SCHED
        );
        assert_eq!(history_change, 0);
        assert_eq!(
            queue.full_reds_history_sample(1),
            (history_sum, CHECK_BALANCE_REDS_PER_SCHED)
        );
        drop(queue);
        assert_eq!(balance.state.lock().unwrap().full_reds_history_index, 1);
    }

    #[test]
    fn balance_counts_checks_after_halftime() {
        let balance = Balance::<IdleTask>::new(
            crate::SchedulerSlot::allocate(2),
            2,
            true,
            false,
            false,
            test_progress(),
        );
        balance.check_balance(&balance.rqs[0]);
        assert_eq!(balance.checks(), 0);
        balance.check_balance(&balance.rqs[0]);
        assert_eq!(balance.checks(), 1);
        assert_eq!(
            balance.rqs[1].check_balance_reds.load(Ordering::Relaxed),
            CALL_CHECK_BALANCE_REDS
        );
    }

    #[test]
    fn migration_paths_publish_only_after_the_full_pass() {
        let balance = Balance::<IdleTask>::new(
            crate::SchedulerSlot::allocate(2),
            2,
            true,
            false,
            false,
            test_progress(),
        );
        for (rq, len) in balance.rqs.iter().zip([100, 10]) {
            rq.add_len(PRIORITY_NORMAL, len);
            rq.reductions_executed(PRIORITY_NORMAL, CHECK_BALANCE_REDS_PER_SCHED);
        }
        let before = balance.paths.snapshot();

        balance.check_balance(&balance.rqs[0]);
        assert_eq!(balance.paths.snapshot(), before);
        assert_eq!(balance.checks(), 0);

        balance.check_balance(&balance.rqs[0]);
        let published = balance.paths.snapshot();
        assert_ne!(published, before);
        let emigrate = flg_emigrate(PRIORITY_NORMAL);
        let immigrate = flg_immigrate(PRIORITY_NORMAL);
        assert_eq!(published[0].flags & emigrate, emigrate);
        assert_eq!(published[1].flags & immigrate, immigrate);
        assert_eq!(balance.checks(), 1);
    }

    #[test]
    fn offline_run_queues_evacuate() {
        let balance = Balance::<IdleTask>::new(
            crate::SchedulerSlot::allocate(4),
            4,
            true,
            false,
            false,
            test_progress(),
        );
        balance.change_no_used_runqs(2);
        let paths = balance.paths.snapshot();
        assert_eq!(paths[3].prio[PRIORITY_LOW].runq, Some(1));
        // erts_get_migration_paths returns null to unmanaged callers.
        assert_eq!(balance.check_emigration_need(3, 1), None);
        assert_eq!(balance.check_emigration_need(1, 1), None);
    }
}
