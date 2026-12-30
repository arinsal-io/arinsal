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

use arinsal_thr_progress::erts_cache_aligned;
use std::ptr::NonNull;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence,
};

use crate::run_queue::raw::{
    erts_get_migration_paths, erts_get_migration_paths_managed, migration_paths, runq_from_ptr,
};
use crate::run_queue::{ErtsRunQueue, RqHold, normal_run_queues, runq};
use crate::thr_progress::EthrEvent;
use raw::{BalanceArray, sort_run_queue_compare};

// Port of erts/emulator/beam/erl_process.c:304-350 (`balance_info`, `no_empty_run_queues`,
// `no_waiting_scheds`, `erts_no_run_queues`, `erts_runq_supervision_*`), OTP-29.1.1.
erts_cache_aligned! {
    static BALANCE_INFO: BalanceInfo = BalanceInfo {
        checking_balance: AtomicBool::new(false),
        halftime: AtomicBool::new(true),
        state: raw::BalanceUpdate::new(BalanceState::INIT),
        n: AtomicU64::new(0),
        no_runqs: AtomicU32::new(0),
    };
}
/// `no_empty_run_queues` and `no_waiting_scheds`, neighbours in erl_process.c: a scheduler that
/// goes to wait or wakes up writes both, so they share a line, and only with each other.
struct WaitCounts {
    no_empty_run_queues: AtomicI32,
    no_waiting_scheds: AtomicUsize,
}
erts_cache_aligned! {
    static WAIT_COUNTS: WaitCounts = WaitCounts {
        no_empty_run_queues: AtomicI32::new(0),
        no_waiting_scheds: AtomicUsize::new(0),
    };
}
static ERTS_NO_RUN_QUEUES: AtomicUsize = AtomicUsize::new(0);
static RUNQ_SUPERVISION_INTERVAL: AtomicU64 = AtomicU64::new(0);
erts_cache_aligned! {
    static RUNQ_SUPERVISOR_SLEEPING: AtomicBool = AtomicBool::new(false);
}
erts_cache_aligned! {
    static RUNQ_SUPERVISION_EVENT: EthrEvent = EthrEvent::new();
}

#[inline(always)]
fn balance_info() -> &'static BalanceInfo {
    &BALANCE_INFO
}

/// Port of erts/emulator/beam/erl_process.c:342 (`no_waiting_scheds`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn no_waiting_scheds() -> usize {
    WAIT_COUNTS.no_waiting_scheds.load(Ordering::Relaxed)
}

#[inline(always)]
pub(crate) fn inc_waiting_scheds() {
    WAIT_COUNTS
        .no_waiting_scheds
        .fetch_add(1, Ordering::Relaxed);
}

#[inline(always)]
pub(crate) fn dec_waiting_scheds() {
    WAIT_COUNTS
        .no_waiting_scheds
        .fetch_sub(1, Ordering::Relaxed);
}

// Port of erts/emulator/beam/erl_process.c:3778 (ERTS_NO_*_RUNQS_*), OTP-29.1.1.
const NO_USED_RUNQS_SHIFT: u32 = 16;
const NO_RUNQS_MASK: u32 = 0xffff;

/// Port of erts/emulator/beam/erl_process.h (ERTS_RUNQ_IX_IS_DIRTY), OTP-29.1.1.
#[inline]
pub(super) fn runq_ix_is_dirty(ix: usize) -> bool {
    ix >= no_run_queues()
}

/// `erts_no_run_queues` excludes the two dirty queues.
#[inline]
pub(super) fn no_run_queues() -> usize {
    ERTS_NO_RUN_QUEUES.load(Ordering::Relaxed)
}

/// Initialize the run queue counters before initializing the entries.
// Port of erts/emulator/beam/erl_process.c (erts_init_scheduling), OTP-29.1.1.
pub(super) fn init_run_queue_counts(normal: usize, supervision: u64) {
    WAIT_COUNTS.no_empty_run_queues.store(0, Ordering::Relaxed);
    WAIT_COUNTS.no_waiting_scheds.store(0, Ordering::Relaxed);
    ERTS_NO_RUN_QUEUES.store(normal, Ordering::Relaxed);
    RUNQ_SUPERVISION_INTERVAL.store(supervision, Ordering::Relaxed);
}

/// Configured `+sfwi` supervision interval in milliseconds (`erts_runq_supervision_interval`).
// Port of erts/emulator/beam/erl_process.c (erts_runq_supervision_interval), OTP-29.1.1.
pub(super) fn runq_supervision_interval() -> u64 {
    RUNQ_SUPERVISION_INTERVAL.load(Ordering::Relaxed)
}

/// Initialize the supervisor's event before starting its thread.
// Port of erts/emulator/beam/erl_process.c (erts_start_schedulers), OTP-29.1.1.
pub(super) fn init_runq_supervision() {
    RUNQ_SUPERVISOR_SLEEPING.store(false, Ordering::Relaxed);
    // `ethr_event_init(&runq_supervision_event)`.
    RUNQ_SUPERVISION_EVENT.reset();
}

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
const CONTEXT_REDS: i32 = 4_000;
pub(crate) const CHECK_BALANCE_REDS_PER_SCHED: i32 = 2000 * CONTEXT_REDS;
pub(crate) const CALL_CHECK_BALANCE_REDS: i32 = CHECK_BALANCE_REDS_PER_SCHED / 2;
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

/// A halting run queue counts only its ports and misc ops.
// Port of erts/emulator/beam/erl_process.c:110-122 (ERTS_IS_RUNQ_EMPTY_PORTS_FLGS,
// runq_got_work_to_execute_flags), OTP-29.1.1.
#[inline]
pub(crate) fn runq_got_work_to_execute_flags(flags: u32) -> bool {
    if flags & FLG_HALTING != 0 {
        return flags & (PORT_BIT | FLG_MISC_OP) != 0;
    }
    flags & (RUNQ_QMASK | FLG_MISC_OP) != 0
}

const MIGRATION_QMASKS: u32 = EMIGRATE_QMASK | IMMIGRATE_QMASK | EVACUATE_QMASK;
/// `ERTS_RUNQ_FLGS_MIGRATION_INFO` (erl_process.h:184-187): the per-priority migration bits
/// live only in the migration paths, never in `rq->flags`.
const MIGRATION_INFO: u32 = FLG_INACTIVE | FLG_OUT_OF_WORK | FLG_HALFTIME_OUT_OF_WORK;

pub(crate) const fn flg_emigrate(prio: usize) -> u32 {
    1 << (EMIGRATE_SHFT + prio as u32)
}
pub(crate) const fn flg_immigrate(prio: usize) -> u32 {
    1 << (IMMIGRATE_SHFT + prio as u32)
}
pub(crate) const fn flg_evacuate(prio: usize) -> u32 {
    1 << (EVACUATE_SHFT + prio as u32)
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
    pub(crate) fn new(enabled: bool) -> Self {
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

impl ErtsRunQueue {
    // Port of erts/emulator/beam/erl_process.c:955 (erts_get_sched_util), OTP-29.1.1.
    fn get_sched_util(&'static self, initially_locked: bool, short_interval: bool) -> i32 {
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
        let now = crate::erl_time_sup::erts_os_monotonic_time() as u64;
        let worktime = calc_sched_worktime(is_working, now, last, interval, old_worktime);
        ((worktime * 1_000_000) / interval) as i32
    }

    /// `rq->wakeup_other_reds += reds` of the scheduler executing the work.
    #[inline(always)]
    pub(crate) fn add_wakeup_other_reds(&self, reds: u32) {
        let previous = self.wakeup_other_reds.load(Ordering::Relaxed);
        self.wakeup_other_reds
            .store(previous.wrapping_add(reds as i32), Ordering::Relaxed);
    }

    /// `erts_add_runq_len`, with `rq->mtx` held: the lengths change by plain loads and stores
    /// (the lock orders the writers); the run queue's first entry marks it non-empty
    /// (`erts_non_empty_runq`), the first entry of a priority sets its `rq->flags` bit.
    // Port of erts/emulator/beam/erl_process.h:798-827 (erts_add_runq_len), OTP-29.1.1.
    #[inline]
    pub(crate) fn add_len(&self, prio: usize, n: i32) {
        let mut len = self.len.load(Ordering::Relaxed);
        if len == 0 {
            self.non_empty_runq();
        }
        len += n;
        if self.max_len.load(Ordering::Relaxed) < len {
            self.max_len.store(len, Ordering::Relaxed);
        }
        self.len.store(len, Ordering::Relaxed);
        let info = self.prio_info(prio);
        let mut len = info.len.load(Ordering::Relaxed);
        if len == 0 {
            debug_assert_eq!(self.flags.load(Ordering::Relaxed) & (1 << prio), 0);
            self.flags.fetch_or(1 << prio, Ordering::Release);
        }
        len += n;
        if info.max_len.load(Ordering::Relaxed) < len {
            info.max_len.store(len, Ordering::Relaxed);
        }
        info.len.store(len, Ordering::Release);
    }

    /// Port of erts/emulator/beam/erl_process.c:2955-2990 (empty_runq_aux,
    /// empty_runq_get_old_flags), OTP-29.1.1. Returns the flags before declaring no work.
    pub(crate) fn empty_runq(&self) -> u32 {
        let old = self.flags.fetch_and(!FLG_NONEMPTY, Ordering::Release);
        if !runq_ix_is_dirty(self.ix) && old & FLG_NONEMPTY != 0 {
            debug_assert!({
                let empty = WAIT_COUNTS.no_empty_run_queues.load(Ordering::Relaxed);
                0 <= empty && empty < 2 * ERTS_NO_RUN_QUEUES.load(Ordering::Relaxed) as i32
            });
            if RUNQ_SUPERVISION_INTERVAL.load(Ordering::Relaxed) == 0 {
                WAIT_COUNTS
                    .no_empty_run_queues
                    .fetch_add(1, Ordering::Release);
            } else {
                WAIT_COUNTS
                    .no_empty_run_queues
                    .fetch_add(1, Ordering::SeqCst);
                if RUNQ_SUPERVISOR_SLEEPING.load(Ordering::Relaxed) {
                    RUNQ_SUPERVISION_EVENT.signal();
                }
            }
        }
        old
    }

    /// Port of erts/emulator/beam/erl_process.c:2993 (non_empty_runq), OTP-29.1.1.
    pub(crate) fn non_empty_runq(&self) {
        let old = self.flags.fetch_or(FLG_NONEMPTY, Ordering::Release);
        if !runq_ix_is_dirty(self.ix) && old & FLG_NONEMPTY == 0 {
            debug_assert!({
                let empty = WAIT_COUNTS.no_empty_run_queues.load(Ordering::Relaxed);
                0 < empty && empty <= 2 * ERTS_NO_RUN_QUEUES.load(Ordering::Relaxed) as i32
            });
            if RUNQ_SUPERVISION_INTERVAL.load(Ordering::Relaxed) == 0 {
                WAIT_COUNTS
                    .no_empty_run_queues
                    .fetch_sub(1, Ordering::Release);
            } else {
                let no = WAIT_COUNTS
                    .no_empty_run_queues
                    .fetch_sub(1, Ordering::SeqCst)
                    - 1;
                if no > 0 && RUNQ_SUPERVISOR_SLEEPING.load(Ordering::Relaxed) {
                    RUNQ_SUPERVISION_EVENT.signal();
                }
            }
        }
    }

    /// `erts_sub_runq_len`, with `rq->mtx` held: plain loads and stores; the last entry of a
    /// priority clears its `rq->flags` bit.
    // Port of erts/emulator/beam/erl_process.h:836-858 (erts_sub_runq_len), OTP-29.1.1.
    #[inline]
    pub(crate) fn sub_len(&self, prio: usize, n: i32) {
        let len = self.len.load(Ordering::Relaxed) - n;
        debug_assert!(len >= 0);
        self.len.store(len, Ordering::Relaxed);
        let info = self.prio_info(prio);
        let len = info.len.load(Ordering::Relaxed) - n;
        debug_assert!(len >= 0);
        if len == 0 {
            debug_assert_ne!(self.flags.load(Ordering::Relaxed) & (1 << prio), 0);
            self.flags.fetch_and(!(1 << prio), Ordering::Relaxed);
        }
        info.len.store(len, Ordering::Release);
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

    /// Replace the `mask` bits of `rq->flags` with those of `flags` in one atomic update and
    /// return the old flags.
    // Port of erts/emulator/beam/erl_process.h:240 (ERTS_RUNQ_FLGS_READ_BSET) and
    // erl_threads.h (erts_atomic32_read_bset_relb), OTP-29.1.1.
    #[inline]
    pub(crate) fn read_bset_flags(&self, mask: u32, flags: u32) -> u32 {
        self.flags
            .fetch_update(Ordering::Release, Ordering::Relaxed, |old| {
                Some((old & !mask) | (flags & mask))
            })
            .unwrap_or_else(|old| old)
    }

    /// The process-priority part of `rq->flags` (`ERTS_RUNQ_FLGS_PROCS_QMASK`).
    #[inline]
    pub(crate) fn process_qmask(&self) -> u32 {
        self.flags.load(Ordering::Relaxed) & PROC_QMASK
    }

    /// Read the run-queue flags and test for runnable work.
    #[inline]
    pub(crate) fn has_runnable_work(&self) -> bool {
        runq_got_work_to_execute_flags(self.flags.load(Ordering::Acquire))
    }

    /// Processes and ports queued on this run queue (`rq->len`).
    /// Port of erts/emulator/beam/erl_process.c:5616 (erts_atomic32_read_dirty(&rq->len)),
    /// OTP-29.1.1.
    #[inline]
    pub(crate) fn total_len(&self) -> i32 {
        self.len.load(Ordering::Relaxed)
    }

    /// Whether the scheduler of this run queue is executing (`ERTS_RUNQ_FLG_EXEC`).
    pub(crate) fn is_executing(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLG_EXEC != 0
    }

    /// Set or clear `ERTS_RUNQ_FLG_EXEC` as the scheduler enters or leaves execution,
    /// returning the updated flags word (`ERTS_RUNQ_FLGS_SET_NOB` / `ERTS_RUNQ_FLGS_UNSET_NOB`).
    // Port of erts/emulator/beam/erl_process.c:9845-9848 (erts_schedule), OTP-29.1.1.
    pub(crate) fn set_executing(&self, executing: bool) -> u32 {
        if executing {
            self.flags.fetch_or(FLG_EXEC, Ordering::AcqRel) | FLG_EXEC
        } else {
            self.flags.fetch_and(!FLG_EXEC, Ordering::AcqRel) & !FLG_EXEC
        }
    }

    /// Port of erts/emulator/beam/erl_process.h:879 (RUNQ_READ_LEN), OTP-29.1.1.
    #[inline]
    pub(crate) fn len(&self, prio: usize) -> i32 {
        self.prio_info(prio).len.load(Ordering::Relaxed)
    }

    /// Port of erts/emulator/beam/erl_process.h:529 (ERTS_PROC_REDUCTIONS_EXECUTED),
    /// OTP-29.1.1.
    ///
    /// Only the scheduler owning the run queue calls this; erts updates the fields with plain
    /// `+=`/`-=` under the owner's run-queue lock, so a load and a store without a
    /// read-modify-write is the erts operation.
    #[inline(always)]
    pub(crate) fn reductions_executed(&self, prio: usize, reds: i32) {
        let r = &self.prio_info(prio).reds;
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
        let r = &self.procs.reductions;
        r.store(
            r.load(Ordering::Relaxed).wrapping_add(u64::from(areds)),
            Ordering::Relaxed,
        );
        self.reductions_executed(prio, reds as i32);
        self.add_wakeup_other_reds(areds);
    }

    /// `rq->procs.context_switches++` by the owning scheduler.
    // Port of erts/emulator/beam/erl_process.c:10176 (erts_schedule), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn inc_context_switches(&self) {
        let c = &self.procs.context_switches;
        c.store(c.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
    }

    /// `rq->procs.reductions`, read by erts_get_total_reductions.
    pub(crate) fn procs_reductions(&self) -> u64 {
        self.procs.reductions.load(Ordering::Relaxed)
    }

    /// `rq->procs.context_switches`, read by erts_get_total_context_switches.
    pub(crate) fn context_switches(&self) -> u64 {
        self.procs.context_switches.load(Ordering::Relaxed)
    }

    /// Port of erts/emulator/beam/erl_process.c:4244-4258 (resume_run_queue statistics reset),
    /// OTP-29.1.1.
    pub(crate) fn reset_statistics(&self) {
        self.check_balance_reds
            .store(CALL_CHECK_BALANCE_REDS, Ordering::Relaxed);
        for prio in 0..PRIO_LEVELS {
            let info = self.prio_info(prio);
            let len = info.len.load(Ordering::Relaxed);
            info.max_len.store(len, Ordering::Relaxed);
            info.reds.store(0, Ordering::Relaxed);
        }
        let len = self.len.load(Ordering::Relaxed);
        self.max_len.store(len, Ordering::Relaxed);
    }
}

/// Migration limits and peer run queue of one priority.
///
/// Port of erts/emulator/beam/erl_process.h:445-460 (`ErtsMigrationPath.prio`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MigrationPrio {
    pub(crate) limit_here: i32,
    pub(crate) limit_other: i32,
    pub(crate) runq: Option<NonNull<crate::run_queue::ErtsRunQueue>>,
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

/// Port of erts/emulator/beam/erl_process.h:445 (`ErtsMigrationPath`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MigrationPath {
    /// The limits are in ppm when this path was built from scheduler utilization.
    pub(crate) sched_util: i32,
    pub(crate) flags: u32,
    pub(crate) misc_evac_runq: Option<NonNull<crate::run_queue::ErtsRunQueue>>,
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

// Port of erts/emulator/beam/erl_process.c:317-321 (balance_info.prev_rise), OTP-29.1.1.
#[derive(Clone, Copy)]
struct PrevRise {
    active_runqs: i32,
    reds: i32,
    max_len: i32,
}

impl PrevRise {
    const INIT: Self = Self {
        active_runqs: 0,
        reds: 0,
        max_len: 0,
    };
}

/// Port of erts/emulator/beam/erl_process.c:304-322 (`balance_info` fields guarded by
/// `update_mtx`), OTP-29.1.1.
struct BalanceState {
    forced_check_balance: bool,
    last_active_runqs: i32,
    prev_rise: PrevRise,
    full_reds_history_index: usize,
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

/// Global `balance_info` shared by all normal schedulers (`erl_process.c:304-322`).
// Port of erts/emulator/beam/erl_process.c:304-322 (`balance_info`), OTP-29.1.1.
struct BalanceInfo {
    checking_balance: AtomicBool,
    halftime: AtomicBool,
    state: raw::BalanceUpdate,
    /// Completed balance checks (`balance_info.n`).
    n: AtomicU64,
    /// `balance_info.no_runqs` publishes the active and used counts in one word.
    no_runqs: AtomicU32,
}

/// Initialize `balance_info`, `run_queue_info` and `run_queue_compare` in `erts_init_scheduling`.
// Port of erts/emulator/beam/erl_process.c:6105-6108 (erts_sched_balance_util turns compact
// load off), 6199-6207 (run_queue_info/run_queue_compare preallocation), 6330-6343
// (balance_info initialization), OTP-29.1.1.
pub(crate) fn init_balance_info(online: usize, compact_load: bool, utilization_balancing: bool) {
    use crate::erl_process::{ERTS_SCHED_BALANCE_UTIL, ERTS_SCHED_COMPACT_LOAD};
    ERTS_SCHED_BALANCE_UTIL.store(utilization_balancing, Ordering::Relaxed);
    ERTS_SCHED_COMPACT_LOAD.store(compact_load && !utilization_balancing, Ordering::Relaxed);
    let no_schedulers = no_run_queues();
    let bi = balance_info();
    // init_no_runqs(no_schedulers_online, no_schedulers_online).
    bi.no_runqs.store(
        (online as u32 & NO_RUNQS_MASK) | ((online as u32 & NO_RUNQS_MASK) << NO_USED_RUNQS_SHIFT),
        Ordering::Relaxed,
    );
    let mut locked = bi.state.lock();
    let (state, run_queue_info, run_queue_compare) = locked.workspaces();
    if no_schedulers != 1 {
        *run_queue_info = BalanceArray::new(no_schedulers);
        *run_queue_compare = BalanceArray::new(no_schedulers);
    }
    state.last_active_runqs = no_schedulers as i32;
    state.forced_check_balance = false;
    state.full_reds_history_index = 0;
    state.prev_rise = PrevRise::INIT;
    drop(locked);
    bi.halftime.store(true, Ordering::Relaxed);
    bi.checking_balance.store(false, Ordering::Relaxed);
    bi.n.store(0, Ordering::Relaxed);
}

/// `erts_sched_balance_util`.
#[inline(always)]
pub(crate) fn utilization_balancing() -> bool {
    crate::erl_process::ERTS_SCHED_BALANCE_UTIL.load(Ordering::Relaxed)
}

/// `erts_atomic32_read_acqb(&no_empty_run_queues)`.
pub(crate) fn no_empty_run_queues() -> i32 {
    WAIT_COUNTS.no_empty_run_queues.load(Ordering::Acquire)
}

/// `no_runqs_to_supervise`: the used run queues when some but not all are empty, else 0.
// Port of erts/emulator/beam/erl_process.c:5749 (no_runqs_to_supervise), OTP-29.1.1.
pub(crate) fn no_runqs_to_supervise() -> usize {
    let nerq = no_empty_run_queues();
    if nerq <= 0 {
        return 0;
    }
    let (_, used) = no_runqs();
    if nerq as usize >= used {
        return 0;
    }
    used
}

/// The sleep of `runq_supervisor` while there is nothing to supervise: reset
/// `runq_supervision_event`, look again, wait. Returns the run queues to supervise.
// Port of erts/emulator/beam/erl_process.c:5766-5779 (runq_supervisor), OTP-29.1.1.
pub(crate) fn runq_supervisor_wait() -> usize {
    let event = &RUNQ_SUPERVISION_EVENT;
    RUNQ_SUPERVISOR_SLEEPING.store(true, Ordering::Relaxed);
    loop {
        event.reset();
        let no_rqs = no_runqs_to_supervise();
        if no_rqs != 0 {
            RUNQ_SUPERVISOR_SLEEPING.store(false, Ordering::Relaxed);
            return no_rqs;
        }
        event.wait();
    }
}

/// Number of completed balance checks (`erts_debug:get_internal_state(nbalance)`).
pub(crate) fn checks() -> u64 {
    balance_info().n.load(Ordering::Relaxed)
}

/// Port of erts/emulator/beam/erl_process.c:3800 (get_no_runqs), OTP-29.1.1.
#[inline]
pub(crate) fn no_runqs() -> (usize, usize) {
    let counts = balance_info().no_runqs.load(Ordering::Relaxed);
    (
        (counts & NO_RUNQS_MASK) as usize,
        (counts >> NO_USED_RUNQS_SHIFT) as usize,
    )
}

/// Port of erts/emulator/beam/erl_process.c:3842 (try_inc_no_active_runqs), OTP-29.1.1.
pub(crate) fn try_inc_no_active_runqs(active: usize) -> bool {
    let bi = balance_info();
    let counts = bi.no_runqs.load(Ordering::Relaxed);
    if (counts >> NO_USED_RUNQS_SHIFT) < active as u32
        || (counts & NO_RUNQS_MASK) + 1 != active as u32
    {
        return false;
    }
    let updated = (counts & !NO_RUNQS_MASK) | (active as u32 & NO_RUNQS_MASK);
    bi.no_runqs
        .compare_exchange(counts, updated, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

/// Path from the block published to this managed scheduler (`erts_get_migration_paths_managed`).
// Port of erts/emulator/beam/erl_process.c:9817-9818 (erts_schedule), OTP-29.1.1.
#[inline(always)]
pub(crate) fn migration_path_managed(ix: usize) -> &'static MigrationPath {
    &erts_get_migration_paths_managed()[ix]
}

/// Resolve target run queue for `erts_schedule_misc_op`: unmanaged threads fall back to
/// `ERTS_RUNQ_IX(0)`, managed threads redirect through `mpaths->mpath[rq->ix].misc_evac_runq`.
// Port of erts/emulator/beam/erl_process.c:12021-12032 (erts_schedule_misc_op), OTP-29.1.1.
pub(crate) fn misc_op_run_queue(rq: &'static ErtsRunQueue) -> &'static ErtsRunQueue {
    match erts_get_migration_paths() {
        None => runq(0),
        Some(mpaths) => mpaths[rq.ix]
            .misc_evac_runq
            .map_or(rq, |evac| runq_from_ptr(evac.as_ptr())),
    }
}

/// Port of erts/emulator/beam/erl_process.c:4071 (check_immigration_need), OTP-29.1.1.
pub(crate) fn check_immigration_need(
    c_rq: &ErtsRunQueue,
    path: &MigrationPath,
    prio: usize,
) -> Option<&'static ErtsRunQueue> {
    let migration = &path.prio[prio];
    debug_assert_ne!(path.flags & flg_immigrate(prio), 0);
    let f_rq = runq_from_ptr(migration.runq?.as_ptr());
    if path.sched_util != 0 {
        return None;
    }
    let flags = f_rq.flags.load(Ordering::Acquire);
    if migration.flags & flg_evacuate(prio) != 0 || flags & FLG_INACTIVE != 0 {
        return Some(f_rq);
    }
    if c_rq.len(prio) < migration.limit_here && f_rq.len(prio) > migration.limit_other {
        return Some(f_rq);
    }
    None
}

/// Port of erts/emulator/beam/erl_process.c:5476 (change_no_used_runqs), OTP-29.1.1.
pub(crate) fn change_no_used_runqs(used: usize) {
    let bi = balance_info();
    debug_assert!(used > 0);
    let mut state = bi.state.lock();
    bi.set_no_used_runqs(used);
    let old_mpaths = migration_paths().publish_with(|paths, old| {
        for (qix, path) in paths.iter_mut().enumerate().take(used) {
            *path = MigrationPath {
                flags: old[qix].flags & !MIGRATION_QMASKS,
                ..MigrationPath::NONE
            };
        }
        for (qix, path) in paths.iter_mut().enumerate().skip(used) {
            *path = MigrationPath::NONE;
            let to_rq = NonNull::from(runq(qix % used));
            path.flags = EMIGRATE_QMASK | EVACUATE_QMASK;
            path.misc_evac_runq = Some(to_rq);
            for prio in &mut path.prio {
                prio.runq = Some(to_rq);
            }
        }
    });
    migration_paths().retire_mpaths(old_mpaths);
    // Make sure that we balance soon...
    state.forced_check_balance = true;
    drop(state);
    // erl_process.c:5530-5532: under the lock of run queue 0.
    let rq0 = runq(0);
    let _queue = rq0.lock();
    rq0.check_balance_reds.store(0, Ordering::Release);
}

/// Port of erts/emulator/beam/erl_process.c:4894 (check_balance), OTP-29.1.1.
///
/// `c_rq` is the run queue whose scheduler ran out of balance reductions; it is locked on entry
/// and on return. A balance check already running elsewhere, or a single balanced run queue,
/// returns with it still locked; otherwise it is unlocked while every run queue is read and
/// reset (each of them is locked in turn, `c_rq` too).
// Out of line, as check_balance is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
pub(crate) fn check_balance(rq: &mut RqHold<'_>) {
    let c_rq = rq.run_queue();
    let bi = balance_info();
    if bi.checking_balance.swap(true, Ordering::AcqRel) {
        c_rq.check_balance_reds.store(i32::MAX, Ordering::Relaxed);
        return;
    }
    let (_, blnc_no_rqs) = no_runqs();
    if blnc_no_rqs == 1 {
        c_rq.check_balance_reds.store(i32::MAX, Ordering::Relaxed);
        bi.checking_balance.store(false, Ordering::Release);
        return;
    }
    rq.unlock();
    if bi.halftime.swap(false, Ordering::AcqRel) {
        bi.checking_balance.store(false, Ordering::Release);
        // ERTS_FOREACH_RUNQ (erl_process.c:522-532, 4929-4936): each run queue is locked
        // while its flags and check_balance_reds are updated.
        for orq in normal_run_queues() {
            let _queue = orq.lock();
            if orq.waiting.load(Ordering::Acquire) != 0 {
                orq.flags
                    .fetch_or(FLG_HALFTIME_OUT_OF_WORK, Ordering::AcqRel);
            } else {
                orq.flags
                    .fetch_and(!FLG_HALFTIME_OUT_OF_WORK, Ordering::AcqRel);
            }
            orq.check_balance_reds
                .store(CALL_CHECK_BALANCE_REDS, Ordering::Relaxed);
        }
        rq.lock();
        return;
    }
    let mut locked = bi.state.lock();
    let (state, run_queue_info, run_queue_compare) = locked.workspaces();
    let forced = std::mem::take(&mut state.forced_check_balance);
    let (current_active, blnc_no_rqs) = no_runqs();
    if blnc_no_rqs == 1 {
        drop(locked);
        rq.lock();
        c_rq.check_balance_reds.store(i32::MAX, Ordering::Relaxed);
        bi.checking_balance.store(false, Ordering::Release);
        return;
    }
    let rqs = normal_run_queues();
    let blnc_no_rqs = blnc_no_rqs.min(rqs.len());
    // Read balance information for all run queues.
    let freds_hist_ix = state.advance_full_reds_history_index();
    for (qix, rq) in rqs.iter().take(blnc_no_rqs).enumerate() {
        let queue = rq.lock();
        let info = &mut run_queue_info[qix];
        info.flags = rq.flags.load(Ordering::Acquire);
        for pix in 0..PRIO_LEVELS {
            let pinfo = rq.prio_info(pix);
            info.prio[pix].max_len = pinfo.max_len.load(Ordering::Relaxed);
            info.prio[pix].reds = pinfo.reds.load(Ordering::Relaxed);
        }
        let (full_reds_history_sum, full_reds_history_change) =
            queue.full_reds_history_sample(freds_hist_ix);
        info.full_reds_history_sum = full_reds_history_sum;
        info.full_reds_history_change = full_reds_history_change;
        info.max_len = rq.max_len.load(Ordering::Relaxed);
        rq.check_balance_reds.store(i32::MAX, Ordering::Relaxed);
        if utilization_balancing() {
            info.sched_util = rq.get_sched_util(true, false);
        }
    }
    let (active, sched_util_balancing) = plan(
        state,
        &mut run_queue_info[..blnc_no_rqs],
        &mut run_queue_compare[..blnc_no_rqs],
        current_active,
        forced,
        crate::erl_process::ERTS_SCHED_COMPACT_LOAD.load(Ordering::Relaxed),
        utilization_balancing(),
    );
    state.last_active_runqs = active as i32;
    bi.set_no_active_runqs(active);
    bi.halftime.store(true, Ordering::Release);
    let info = &run_queue_info[..blnc_no_rqs];
    let old_mpaths = migration_paths().publish_with(|paths, old| {
        write_migration_paths(info, &mut paths[..blnc_no_rqs], sched_util_balancing);
        // Keep offline run queues as is.
        paths[blnc_no_rqs..].copy_from_slice(&old[blnc_no_rqs..]);
    });
    // Reset balance statistics in all online queues.
    for (rq, info) in rqs.iter().zip(info) {
        let mut queue = rq.lock();
        let mut flags = info.flags;
        if rq.waiting.load(Ordering::Acquire) != 0 {
            flags |= FLG_OUT_OF_WORK;
        }
        queue.set_full_reds_history_sample(
            freds_hist_ix,
            info.full_reds_history_sum,
            info.full_reds_history_change,
        );
        // erl_process.c:5451.
        rq.read_bset_flags(MIGRATION_INFO, flags);
        rq.max_len
            .store(rq.len.load(Ordering::Relaxed), Ordering::Relaxed);
        for prio in 0..PRIO_LEVELS {
            let pinfo = rq.prio_info(prio);
            pinfo
                .max_len
                .store(pinfo.len.load(Ordering::Relaxed), Ordering::Relaxed);
            pinfo.reds.store(0, Ordering::Relaxed);
        }
        rq.out_of_work_count.store(0, Ordering::Relaxed);
        rq.check_balance_reds
            .store(CALL_CHECK_BALANCE_REDS, Ordering::Relaxed);
    }
    bi.checking_balance.store(false, Ordering::Release);
    bi.n.fetch_add(1, Ordering::Relaxed);
    migration_paths().retire_mpaths(old_mpaths);
    drop(locked);
    rq.lock();
}

impl BalanceInfo {
    // Port of erts/emulator/beam/erl_process.c:3810 (set_no_used_runqs), OTP-29.1.1.
    fn set_no_used_runqs(&self, used: usize) {
        let used = (used as u32 & NO_RUNQS_MASK) << NO_USED_RUNQS_SHIFT;
        let mut counts = self.no_runqs.load(Ordering::Relaxed);
        loop {
            let new = used | (counts & NO_RUNQS_MASK);
            match self
                .no_runqs
                .compare_exchange(counts, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(current) => counts = current,
            }
        }
    }

    // Port of erts/emulator/beam/erl_process.c:3825 (set_no_active_runqs), OTP-29.1.1.
    fn set_no_active_runqs(&self, active: usize) {
        let active = active as u32 & NO_RUNQS_MASK;
        let mut counts = self.no_runqs.load(Ordering::Relaxed);
        while counts & NO_RUNQS_MASK != active {
            let new = (counts & !NO_RUNQS_MASK) | active;
            match self
                .no_runqs
                .compare_exchange(counts, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(current) => counts = current,
            }
        }
    }
}

/// Port of erts/emulator/beam/erl_process.h:2486 (erts_check_emigration_need), OTP-29.1.1.
#[inline]
pub(crate) fn erts_check_emigration_need(
    current: &'static ErtsRunQueue,
    prio: usize,
) -> Option<&'static ErtsRunQueue> {
    emigration_need(
        &erts_get_migration_paths()?[current.ix],
        current,
        prio,
        || false,
    )
}

/// [`erts_check_emigration_need`] for an entry that `stays()` when only the balance of use
/// (`+sub true`) would move it. Beyond erts.
#[inline]
pub(crate) fn erts_check_emigration_need_unless(
    current: &'static ErtsRunQueue,
    prio: usize,
    stays: impl FnOnce() -> bool,
) -> Option<&'static ErtsRunQueue> {
    emigration_need(
        &erts_get_migration_paths()?[current.ix],
        current,
        prio,
        stays,
    )
}

/// The decision of `erts_check_emigration_need` on the published `path` of `current`. `stays` is
/// asked where the balance of use decides: after the forced moves (evacuation, an inactive
/// queue), which it cannot cancel, and before the utilization of both queues is read.
#[inline]
fn emigration_need(
    path: &MigrationPath,
    current: &'static ErtsRunQueue,
    prio: usize,
    stays: impl FnOnce() -> bool,
) -> Option<&'static ErtsRunQueue> {
    let flags = path.flags;
    if flags & flg_emigrate(prio) == 0 {
        return None;
    }
    let migration = &path.prio[prio];
    if flags & flg_evacuate(prio) != 0 {
        return migration.runq.map(|rq| runq_from_ptr(rq.as_ptr()));
    }
    if flags & FLG_INACTIVE != 0 && current.flags.load(Ordering::Acquire) & FLG_INACTIVE != 0 {
        return migration.runq.map(|rq| runq_from_ptr(rq.as_ptr()));
    }
    if path.sched_util != 0 {
        if stays() {
            return None;
        }
        let target = runq_from_ptr(migration.runq.expect("utilization migration peer").as_ptr());
        if target.flags.load(Ordering::Acquire) & FLG_NONEMPTY == 0
            && target.get_sched_util(false, true) < migration.limit_other
            && current.get_sched_util(false, true) > migration.limit_here
        {
            return Some(target);
        }
    } else if current.len(prio) > migration.limit_here
        && let Some(target) = migration.runq.map(|rq| runq_from_ptr(rq.as_ptr()))
        && target.len(prio) < migration.limit_other
    {
        return Some(target);
    }
    None
}

impl BalanceState {
    /// The static initializer; `init_balance_info` sets the fields erts_init_scheduling sets.
    const INIT: Self = Self {
        forced_check_balance: false,
        last_active_runqs: 0,
        prev_rise: PrevRise::INIT,
        full_reds_history_index: 0,
    };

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
    info: &mut [QueueBalance],
    compare: &mut [RunQueueCompare],
    current_active: usize,
    forced: bool,
    compact_load: bool,
    utilization_balancing: bool,
) -> (usize, bool) {
    let blnc_no_rqs = info.len();
    debug_assert_eq!(compare.len(), blnc_no_rqs);
    // Port of erts/emulator/beam/erl_process.c:4756 (ERTS_UPDATE_FULL_REDS), OTP-29.1.1.
    let update_full_reds = |queue: &mut QueueBalance, last_reds: i32| {
        queue.full_reds = (queue.full_reds_history_sum + last_reds) >> FULL_REDS_HISTORY_AVG_SHFT;
        queue.full_reds_history_sum -= queue.full_reds_history_change;
        queue.full_reds_history_sum += last_reds;
        queue.full_reds_history_change = last_reds;
    };

    let mut full_scheds = 0_i32;
    let mut half_full_scheds = 0_i32;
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
            update_full_reds(queue, CHECK_BALANCE_REDS_PER_SCHED);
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
    let mut active: usize;
    let mut all_active = !compact_load;
    // erts keeps the run queue counts of check_balance in `int`s.
    let current_active = current_active as i32;
    let nrqs = blnc_no_rqs as i32;
    if !all_active && !forced && half_full_scheds != nrqs {
        let mut min = 1;
        if min < half_full_scheds {
            min = half_full_scheds;
        }
        let mut act: i32 = if full_scheds != 0 {
            ((scheds_reds - 1) / i64::from(CHECK_BALANCE_REDS_PER_SCHED) + 1) as i32
        } else {
            state.last_active_runqs - 1
        };
        if state.last_active_runqs < current_active {
            // ERTS_BLNCE_SAVE_RISE stores the Sint64 sum in the int `prev_rise.reds`.
            state.prev_rise = PrevRise {
                active_runqs: current_active,
                max_len: mmax_len,
                reds: scheds_reds as i32,
            };
            act = current_active;
        } else if act < state.prev_rise.active_runqs
            && percent(i64::from(mmax_len), i64::from(state.prev_rise.max_len)) >= 90
            && percent(scheds_reds, i64::from(state.prev_rise.reds)) >= 90
        {
            act = state.prev_rise.active_runqs;
        }
        if act < min {
            act = min;
        } else if act > nrqs {
            act = nrqs;
        }
        active = act as usize;
        if act == nrqs {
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
                max_len: mmax_len,
                reds: scheds_reds as i32,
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
                runq: Some(NonNull::from(runq(mqix))),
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

    /// `balance_info`'s update fields and the `run_queue_info`/`run_queue_compare` arrays as
    /// erts_init_scheduling leaves them for `schedulers`.
    struct InitState {
        state: BalanceState,
        run_queue_info: BalanceArray<QueueBalance>,
        run_queue_compare: BalanceArray<RunQueueCompare>,
    }

    impl InitState {
        fn plan(
            &mut self,
            current_active: usize,
            forced: bool,
            compact_load: bool,
            utilization_balancing: bool,
            blnc_no_rqs: usize,
        ) -> (usize, bool) {
            plan(
                &mut self.state,
                &mut self.run_queue_info[..blnc_no_rqs],
                &mut self.run_queue_compare[..blnc_no_rqs],
                current_active,
                forced,
                compact_load,
                utilization_balancing,
            )
        }
    }

    fn init_state(schedulers: usize) -> InitState {
        InitState {
            state: BalanceState {
                last_active_runqs: schedulers as i32,
                ..BalanceState::INIT
            },
            run_queue_info: BalanceArray::new(schedulers),
            run_queue_compare: BalanceArray::new(schedulers),
        }
    }
    use similar_asserts::assert_eq;

    /// The scheduler `erl_init` built through `erts_init_scheduling`, before any scheduler
    /// thread starts.
    fn unstarted_scheduler(workers: usize) -> &'static crate::Scheduler {
        crate::boot::test_scheduler_unstarted(workers)
    }

    /// `check_balance(c_rq)` as erts_schedule calls it: with `c_rq` locked, which it is again
    /// on return.
    fn locked_check_balance(c_rq: &'static ErtsRunQueue) {
        let mut rq = RqHold::new(c_rq);
        rq.lock();
        check_balance(&mut rq);
        assert!(
            c_rq.try_lock().is_none(),
            "check_balance returns with c_rq locked"
        );
        rq.unlock();
    }

    fn busy(normal_max_len: i32) -> Sample {
        Sample {
            flags: 0,
            max_len: [0, 0, normal_max_len, 0, 0],
            reds: [0, 0, CHECK_BALANCE_REDS_PER_SCHED, 0, 0],
            total_max_len: normal_max_len,
        }
    }

    fn run_plan(
        state: &mut InitState,
        samples: &[Sample],
        current_active: usize,
        forced: bool,
        compact_load: bool,
    ) -> (usize, Vec<MigrationPath>) {
        let mut paths = vec![MigrationPath::NONE; samples.len()];
        let full_reds_history_sum = CHECK_BALANCE_REDS_PER_SCHED * FULL_REDS_HISTORY_SIZE as i32;
        let history_index = state.state.advance_full_reds_history_index();
        let full_reds_history = [CHECK_BALANCE_REDS_PER_SCHED; FULL_REDS_HISTORY_SIZE];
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
        let (active, sched_util) =
            state.plan(current_active, forced, compact_load, false, samples.len());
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

        let single = init_state(1);
        assert!(single.run_queue_info.is_empty());
        assert!(single.run_queue_compare.is_empty());
    }

    #[test]
    fn long_queue_emigrates_to_short_queue() {
        let _scheduler = unstarted_scheduler(2);
        let mut st = init_state(2);
        let (planned, paths) = run_plan(&mut st, &[busy(100), busy(10)], 2, false, true);
        assert_eq!(planned, 2);
        // Average max length 55 at full availability.
        let from = paths[0];
        let to = paths[1];
        let emigrate = flg_emigrate(PRIORITY_NORMAL);
        let immigrate = flg_immigrate(PRIORITY_NORMAL);
        assert_eq!(from.flags & emigrate, emigrate);
        assert_eq!(to.flags & immigrate, immigrate);
        assert_eq!(
            from.prio[PRIORITY_NORMAL].runq,
            Some(NonNull::from(runq(1)))
        );
        assert_eq!(to.prio[PRIORITY_NORMAL].runq, Some(NonNull::from(runq(0))));
        assert_eq!(from.prio[PRIORITY_NORMAL].limit_here, 55);
        assert_eq!(to.prio[PRIORITY_NORMAL].limit_here, 55);
    }

    #[test]
    fn long_port_queue_emigrates_to_short_queue() {
        let _scheduler = unstarted_scheduler(2);
        let mut st = init_state(2);
        let ports = |max_len: i32| Sample {
            flags: 0,
            max_len: [0, 0, 0, 0, max_len],
            reds: [0, 0, 0, 0, CHECK_BALANCE_REDS_PER_SCHED],
            total_max_len: max_len,
        };
        let (_, paths) = run_plan(&mut st, &[ports(40), ports(0)], 2, false, true);
        let from = paths[0];
        let to = paths[1];
        let emigrate = flg_emigrate(PORT_PRIO_LEVEL);
        let immigrate = flg_immigrate(PORT_PRIO_LEVEL);
        assert_eq!(from.flags & emigrate, emigrate);
        assert_eq!(to.flags & immigrate, immigrate);
        assert_eq!(
            from.prio[PORT_PRIO_LEVEL].runq,
            Some(NonNull::from(runq(1)))
        );
        assert_eq!(to.prio[PORT_PRIO_LEVEL].runq, Some(NonNull::from(runq(0))));
        // Ports are always fully available; process levels see no process reductions.
        assert_eq!(from.prio[PORT_PRIO_LEVEL].limit_here, 20);
        assert_eq!(from.flags & flg_emigrate(PRIORITY_NORMAL), 0);
    }

    #[test]
    fn balanced_queues_get_no_paths() {
        let _scheduler = unstarted_scheduler(2);
        let mut st = init_state(2);
        let (_, paths) = run_plan(&mut st, &[busy(10), busy(10)], 2, false, true);
        assert!(paths.iter().all(|path| path.flags == 0));
    }

    #[test]
    fn scheduler_utilization_balance_uses_ppm_and_ignores_minor_deltas() {
        let _scheduler = unstarted_scheduler(4);
        let mut state = init_state(4);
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
        let (active, sched_util) = state.plan(4, false, false, true, 4);
        let mut paths = [MigrationPath::NONE; 4];
        write_migration_paths(&state.run_queue_info, &mut paths, sched_util);
        assert_eq!(active, 4);
        assert!(paths.iter().all(|path| path.sched_util == 1));
        assert_eq!(
            paths[0].prio[PRIORITY_NORMAL].runq,
            Some(NonNull::from(runq(3)))
        );
        assert_eq!(
            paths[3].prio[PRIORITY_NORMAL].runq,
            Some(NonNull::from(runq(0)))
        );
        assert_eq!(paths[0].prio[PRIORITY_NORMAL].limit_here, 500_000);
        assert_eq!(paths[3].prio[PRIORITY_NORMAL].limit_here, 500_000);
        assert_eq!(paths[1].flags, 0);
        assert_eq!(paths[2].flags, 0);
    }

    #[test]
    fn compact_load_deactivates_idle_run_queues() {
        let _scheduler = unstarted_scheduler(4);
        let mut st = init_state(4);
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
            assert_eq!(
                path.prio[PRIORITY_NORMAL].runq,
                Some(NonNull::from(runq(0)))
            );
        }
        // Without compact load every run queue stays active.
        let mut st = init_state(4);
        let (planned, _) = run_plan(&mut st, &[little, idle, idle, idle], 4, false, false);
        assert_eq!(planned, 4);
    }

    #[test]
    fn full_reds_history_rotates() {
        let _scheduler = unstarted_scheduler(2);
        let rq = runq(0);
        locked_check_balance(rq);
        locked_check_balance(rq);
        let queue = rq.lock();
        let (history_sum, history_change) = queue.full_reds_history_sample(0);
        assert_eq!(
            history_sum,
            CHECK_BALANCE_REDS_PER_SCHED * FULL_REDS_HISTORY_SIZE as i32
                - CHECK_BALANCE_REDS_PER_SCHED
        );
        assert_eq!(history_change, 0);
        assert_eq!(
            queue.full_reds_history_sample(1),
            (history_sum, CHECK_BALANCE_REDS_PER_SCHED)
        );
        drop(queue);
        assert_eq!(balance_info().state.lock().full_reds_history_index, 1);
    }

    #[test]
    fn balance_counts_checks_after_halftime() {
        let _scheduler = unstarted_scheduler(2);
        let rq = runq(0);
        locked_check_balance(rq);
        assert_eq!(checks(), 0);
        locked_check_balance(rq);
        assert_eq!(checks(), 1);
        assert_eq!(
            runq(1).check_balance_reds.load(Ordering::Relaxed),
            CALL_CHECK_BALANCE_REDS
        );
    }

    #[test]
    fn migration_paths_publish_only_after_the_full_pass() {
        let _scheduler = unstarted_scheduler(2);
        let rqs = normal_run_queues();
        for (rq, len) in rqs.iter().zip([100, 10]) {
            rq.add_len(PRIORITY_NORMAL, len);
            rq.reductions_executed(PRIORITY_NORMAL, CHECK_BALANCE_REDS_PER_SCHED);
        }
        let before = migration_paths().snapshot();

        locked_check_balance(&rqs[0]);
        assert_eq!(migration_paths().snapshot(), before);
        assert_eq!(checks(), 0);

        locked_check_balance(&rqs[0]);
        let published = migration_paths().snapshot();
        assert_ne!(published, before);
        let emigrate = flg_emigrate(PRIORITY_NORMAL);
        let immigrate = flg_immigrate(PRIORITY_NORMAL);
        assert_eq!(published[0].flags & emigrate, emigrate);
        assert_eq!(published[1].flags & immigrate, immigrate);
        assert_eq!(checks(), 1);
    }

    #[test]
    fn offline_run_queues_evacuate() {
        let _scheduler = unstarted_scheduler(4);
        change_no_used_runqs(2);
        let paths = migration_paths().snapshot();
        assert_eq!(
            paths[3].prio[PRIORITY_LOW].runq,
            Some(NonNull::from(runq(1)))
        );
        assert_eq!(paths[3].misc_evac_runq, Some(NonNull::from(runq(1))));
        assert_eq!(paths[1].misc_evac_runq, None);
        // erts_get_migration_paths returns null to unmanaged callers.
        assert!(erts_check_emigration_need(runq(3), 1).is_none());
        assert!(erts_check_emigration_need(runq(1), 1).is_none());
        assert!(std::ptr::eq(misc_op_run_queue(runq(3)), runq(0)));
    }

    /// An entry that would stay for the balance of use is still evacuated from a queue that goes
    /// out of use: its path is published before the queue is marked as suspended.
    #[test]
    fn evacuation_is_not_asked_whether_the_entry_stays() {
        let _scheduler = unstarted_scheduler(4);
        change_no_used_runqs(2);
        let evacuated =
            emigration_need(migration_path_managed(3), runq(3), PRIORITY_NORMAL, || {
                panic!("asked for a forced move")
            });
        assert!(evacuated.is_some_and(|target| std::ptr::eq(target, runq(1))));
        let in_use = emigration_need(migration_path_managed(1), runq(1), PRIORITY_NORMAL, || true);
        assert!(in_use.is_none());
    }

    #[test]
    fn offline_run_queue_evacuates_misc_ops_in_fifo_order() {
        use std::sync::atomic::AtomicUsize;

        static SUM: AtomicUsize = AtomicUsize::new(0);
        fn record(arg: usize) {
            SUM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v * 10 + arg))
                .unwrap();
        }

        let _scheduler = unstarted_scheduler(4);
        change_no_used_runqs(2);
        let source = runq(3);
        let target = runq_from_ptr(
            migration_path_managed(3)
                .misc_evac_runq
                .expect("runq 3 evacuates to runq 1")
                .as_ptr(),
        );
        assert!(std::ptr::eq(target, runq(1)));

        source.schedule_misc_op(crate::run_queue::raw::MiscOp::new(record, 1));
        source.schedule_misc_op(crate::run_queue::raw::MiscOp::new(record, 2));
        assert!(source.misc_ops_pending());
        assert!(!target.misc_ops_pending());

        let ops = source
            .lock()
            .take_all_misc_ops()
            .expect("queued misc ops on source");
        assert!(!source.misc_ops_pending());
        target.lock().append_misc_ops(ops);
        // erl_process.c:4337-4345: evacuate_run_queue moves the list and marks the target
        // non-empty, but does not set ERTS_RUNQ_FLG_MISC_OP on it.
        assert!(target.lock().has_misc_ops());
        assert!(!target.misc_ops_pending());

        let detached = target
            .lock()
            .detach_misc_ops(crate::run_queue::ERTS_MAX_MISC_OPS);
        assert!(!target.misc_ops_pending());
        crate::run_queue::raw::execute_misc_ops(detached);
        assert_eq!(SUM.load(Ordering::Relaxed), 12);
    }

    /// One exec_misc_ops pass runs ERTS_MAX_MISC_OPS (5) ops; the rest stay queued with
    /// ERTS_RUNQ_FLG_MISC_OP set (erl_process.c:12055, exec_misc_ops).
    #[test]
    fn exec_misc_ops_pass_runs_erts_max_misc_ops() {
        use std::sync::atomic::AtomicUsize;

        static RAN: AtomicUsize = AtomicUsize::new(0);
        fn record(_: usize) {
            RAN.fetch_add(1, Ordering::Relaxed);
        }

        let _scheduler = unstarted_scheduler(2);
        let rq = runq(0);
        for arg in 0..6 {
            rq.schedule_misc_op(crate::run_queue::raw::MiscOp::new(record, arg));
        }
        let detached = rq
            .lock()
            .detach_misc_ops(crate::run_queue::ERTS_MAX_MISC_OPS);
        assert!(rq.misc_ops_pending());
        crate::run_queue::raw::execute_misc_ops(detached);
        assert_eq!(RAN.load(Ordering::Relaxed), 5);
        let detached = rq
            .lock()
            .detach_misc_ops(crate::run_queue::ERTS_MAX_MISC_OPS);
        assert!(!rq.misc_ops_pending());
        crate::run_queue::raw::execute_misc_ops(detached);
        assert_eq!(RAN.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn halting_runq_counts_misc_ops_and_online_subset_inits_active_runqs() {
        assert!(!runq_got_work_to_execute_flags(
            FLG_HALTING | (1 << PRIORITY_NORMAL)
        ));
        assert!(runq_got_work_to_execute_flags(FLG_HALTING | PORT_BIT));
        assert!(runq_got_work_to_execute_flags(FLG_HALTING | FLG_MISC_OP));

        // early_init: the allocators, then check_io before erts_thr_progress_init counts its
        // poll threads.
        let pre = crate::natives::erl_cpu_topology::erts_pre_early_init_cpu_topology();
        let mut argv = ["arinsal", "-S", "4", "-SDcpu", "1", "--"]
            .map(String::from)
            .to_vec();
        crate::erl_init::early_init(&mut argv, pre, &[]);
        let _scheduler = crate::Scheduler::build(
            crate::Config {
                workers: 4,
                max_processes: 1_048_576,
                reductions: 4_000,
                dirty_cpu_schedulers: 4,
                dirty_io_schedulers: 10,
                compact_load: true,
                utilization_balancing: false,
                forced_wakeup_interval: None,
                port_parallelism: None,
                scheduler_bind_type: None,
                sched_thread_stack_sizes: crate::erl_process::ERTS_DEFAULT_SCHED_STACK_SIZES,
            },
            2,
            1,
        );
        assert_eq!(no_runqs(), (2, 2));
    }
}
