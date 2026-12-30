// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    DirtyKind, ErtsSchedulerData, ProcPtr, Scheduler, balance, current_main_holder,
    dirty_run_queue, erl_time_sup, erts_active_schedulers, erts_dirty_cpu_schedulers,
    erts_dirty_io_schedulers, erts_no_schedulers, erts_normal_schedulers, erts_run_queues_len,
    normal_run_queue_counts, normal_run_queues, relock_current_main, run_queue, run_queue_lengths,
    thr_progress, unlock_current_main,
};
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::Cell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// `sched_wall_time_ts` from `erl_process.c:845-857` (native OS monotonic nanoseconds).
// Port of erts/emulator/beam/erl_process.c:845 (`sched_wall_time_ts`), OTP-29.1.1.
#[inline(always)]
fn sched_wall_time_ts() -> u64 {
    erl_time_sup::erts_os_monotonic_time() as u64
}

#[derive(Clone, Default)]
struct SchedulerAccountingSnapshot {
    active_ns: u64,
    total_ns: u64,
}

/// One normal scheduler's `sched_wall_time` fields.
// Port of erts/emulator/beam/erl_process.h (sched_wall_time) and erl_process.c:826,1227,
// OTP-29.1.1.
#[derive(Clone, Copy, Default)]
pub(super) struct SchedWallTime {
    /// `u.need`: wall time or run queue utilization requires a timestamp at transitions.
    pub(super) need: bool,
    pub(super) enabled: bool,
    pub(super) start: u64,
    pub(super) working_total_ns: u64,
    pub(super) working_start_ns: u64,
}

pub(super) enum SchedulerWallTimeData {
    Normal(Cell<SchedWallTime>),
    Dirty(DirtySchedulerWallTime),
}

/// Wall-time counters copied by a scheduler's `reply_sched_wall_time` callback.
#[derive(Clone, Copy, Debug, Default)]
pub struct SchedulerWallTimeSnapshot {
    /// One-based normal scheduler id.
    pub scheduler: u32,
    /// Time spent working, in nanoseconds.
    pub working_ns: u64,
    /// Total time since this scheduler enabled wall time, in nanoseconds.
    pub total_ns: u64,
}

impl SchedWallTime {
    // Port of erts/emulator/beam/erl_process.c:1227 (reply_sched_wall_time), OTP-29.1.1.
    fn set_enabled(&mut self, enabled: bool, utilization_balancing: bool) {
        if self.enabled == enabled {
            return;
        }
        if enabled {
            let ts = sched_wall_time_ts();
            *self = Self {
                need: true,
                enabled: true,
                start: ts,
                working_total_ns: 0,
                working_start_ns: 0,
            };
        } else {
            self.need = utilization_balancing;
            self.enabled = false;
        }
    }

    fn change_working(&mut self, ts: u64, working: bool) {
        if !self.enabled || (self.working_start_ns != SCHED_WTIME_IDLE) == working {
            return;
        }
        let rel = ts.wrapping_sub(self.start);
        if working {
            self.working_start_ns = rel;
        } else {
            self.working_total_ns = self
                .working_total_ns
                .wrapping_add(rel.saturating_sub(self.working_start_ns));
            self.working_start_ns = SCHED_WTIME_IDLE;
        }
    }

    fn snapshot(self) -> SchedulerAccountingSnapshot {
        if !self.enabled {
            return SchedulerAccountingSnapshot::default();
        }
        let total_ns = sched_wall_time_ts().wrapping_sub(self.start);
        let active_ns = if self.working_start_ns == SCHED_WTIME_IDLE {
            self.working_total_ns
        } else {
            self.working_total_ns
                .wrapping_add(total_ns.saturating_sub(self.working_start_ns))
        };
        SchedulerAccountingSnapshot {
            active_ns: active_ns.min(total_ns),
            total_ns,
        }
    }
}

/// Dirty scheduler wall time, read remotely using the `sched_wall_time.u.mod` seqlock.
// Port of erts/emulator/beam/erl_process.c (init_sched_wall_time, dirty_sched_wall_time_change,
// read_dirty_sched_wall_time), OTP-29.1.1.
pub(crate) struct DirtySchedulerWallTime {
    mod_seq: AtomicU32,
    start_ns: u64,
    working_total_ns: AtomicU64,
    working_start_ns: AtomicU64,
}

const SCHED_WTIME_IDLE: u64 = u64::MAX;

impl DirtySchedulerWallTime {
    pub(super) fn new() -> Self {
        Self {
            mod_seq: AtomicU32::new(0),
            start_ns: sched_wall_time_ts(),
            working_total_ns: AtomicU64::new(0),
            working_start_ns: AtomicU64::new(SCHED_WTIME_IDLE),
        }
    }

    fn change_working(&self, now_ts: u64, working: bool) {
        let mut mod_seq = self.mod_seq.load(Ordering::Relaxed);
        debug_assert_eq!(mod_seq & 1, 0);
        mod_seq = mod_seq.wrapping_add(1);
        self.mod_seq.store(mod_seq, Ordering::Relaxed);
        fence(Ordering::Release);
        let ts = now_ts.wrapping_sub(self.start_ns);
        let started = self.working_start_ns.load(Ordering::Relaxed);
        if working {
            debug_assert_eq!(started, SCHED_WTIME_IDLE);
            self.working_start_ns.store(ts, Ordering::Relaxed);
        } else {
            debug_assert_ne!(started, SCHED_WTIME_IDLE);
            self.working_total_ns.store(
                self.working_total_ns
                    .load(Ordering::Relaxed)
                    .wrapping_add(ts.saturating_sub(started)),
                Ordering::Relaxed,
            );
            self.working_start_ns
                .store(SCHED_WTIME_IDLE, Ordering::Relaxed);
        }
        fence(Ordering::Release);
        self.mod_seq
            .store(mod_seq.wrapping_add(1), Ordering::Relaxed);
    }

    fn snapshot(&self, now_ts: u64) -> SchedulerAccountingSnapshot {
        loop {
            let mod_1 = self.mod_seq.load(Ordering::Acquire);
            if mod_1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let total = self.working_total_ns.load(Ordering::Relaxed);
            let working_start = self.working_start_ns.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.mod_seq.load(Ordering::Relaxed) != mod_1 {
                continue;
            }
            let total_ns = now_ts.wrapping_sub(self.start_ns);
            let working_ns = if working_start == SCHED_WTIME_IDLE || total_ns < working_start {
                total
            } else {
                total.wrapping_add(total_ns.saturating_sub(working_start))
            };
            return SchedulerAccountingSnapshot {
                active_ns: working_ns.min(total_ns),
                total_ns,
            };
        }
    }
}

fn dirty_run_queue_lengths() -> [u64; 2] {
    [DirtyKind::Cpu, DirtyKind::Io].map(|kind| dirty_run_queue(kind).total_len().max(0) as u64)
}

/// Reads the dirty scheduler counters from the requester's scheduler, as
/// `reply_sched_wall_time` does for its one aggregate reply.
// Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time and
// read_dirty_sched_wall_time), OTP-29.1.1.
fn dirty_scheduler_wall_time_snapshots(include_dirty_io: bool) -> Vec<SchedulerWallTimeSnapshot> {
    let now_ts = sched_wall_time_ts();
    let mut scheduler = erts_no_schedulers() + 1;
    let mut snapshots = Vec::new();
    for esdp in erts_dirty_cpu_schedulers() {
        let snapshot = esdp.dirty_wall_time().snapshot(now_ts);
        snapshots.push(SchedulerWallTimeSnapshot {
            scheduler: u32::try_from(scheduler).unwrap_or(u32::MAX),
            working_ns: snapshot.active_ns,
            total_ns: snapshot.total_ns,
        });
        scheduler += 1;
    }
    if include_dirty_io {
        for esdp in erts_dirty_io_schedulers() {
            let snapshot = esdp.dirty_wall_time().snapshot(now_ts);
            snapshots.push(SchedulerWallTimeSnapshot {
                scheduler: u32::try_from(scheduler).unwrap_or(u32::MAX),
                working_ns: snapshot.active_ns,
                total_ns: snapshot.total_ns,
            });
            scheduler += 1;
        }
    }
    snapshots
}

fn scheduler_stats(current_reductions: u64) -> SchedulerStats {
    let dirty_run_queue_lengths = dirty_run_queue_lengths();
    let context_switches = erts_get_total_context_switches();
    let reductions = erts_normal_schedulers()
        .iter()
        .map(ErtsSchedulerData::reductions)
        .sum::<u64>()
        .saturating_add(current_reductions);
    SchedulerStats {
        run_queue_lengths: run_queue_lengths(),
        active_tasks: normal_run_queue_counts(true),
        context_switches,
        reductions,
        active_schedulers: erts_active_schedulers() as u64,
        elapsed_ns: (erl_time_sup::erts_get_monotonic_time_opt(None)
            - erl_time_sup::ERTS_MONOTONIC_BEGIN)
            .max(0) as u64,
        dirty_run_queue_lengths,
    }
}

/// Read the counters used by the scheduler's `statistics/1` selectors.
// Port of erts/emulator/beam/erl_process.c:erts_get_total_context_switches,
// erts_get_total_reductions, and run_queues_len_aux, OTP-29.1.1.
fn statistics_counters() -> (u64, u64, u64) {
    let reductions = collect_total_reductions(std::convert::identity);
    let context_switches = erts_get_total_context_switches();
    let run_queue = erts_run_queues_len(false, false).into_iter().sum();
    (run_queue, reductions, context_switches)
}

// Port of erts/emulator/beam/erl_process.c (erts_get_total_reductions), OTP-29.1.1.
fn collect_total_reductions<R>(finish: impl FnOnce(u64) -> R) -> R {
    run_queue::raw::atomic_foreach_runq(
        run_queue::raw::aligned_run_queues().iter(),
        0u64,
        |total, rq| total.wrapping_add(rq.procs_reductions()),
        finish,
    )
}

fn exact_total_reductions() -> (u64, u64) {
    thr_progress::erts_thr_progress_block();
    let total = normal_run_queues()
        .iter()
        .fold(0u64, |total, rq| total.wrapping_add(rq.procs_reductions()));
    let delta = total.wrapping_sub(LAST_EXACT_REDUCTIONS.swap(total, Ordering::Relaxed));
    thr_progress::erts_thr_progress_unblock();
    (total, delta)
}

impl ErtsSchedulerData {
    /// Scheduler-wide reductions committed before this process turn.
    pub fn total_reductions(&self) -> u64 {
        erts_get_total_reductions(self)
    }
    /// Read exact reductions while all other managed schedulers are paused at a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        erts_get_exact_total_reductions(self)
    }
    /// Read cheap scheduler counters without taking a scheduler-local snapshot.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        statistics_counters()
    }
    /// `erts_sched_stats` plus the running slice's `current` reductions
    /// (`erts_current_reductions`: used so far, not yet reported).
    pub fn scheduler_stats(&self, current: u32) -> SchedulerStats {
        scheduler_stats(u64::from(current))
    }
    /// `esdp->sched_wall_time.enabled` changed by `reply_sched_wall_time`.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time), OTP-29.1.1.
    pub fn set_wall_time_enabled(&self, enabled: bool) {
        if let SchedulerWallTimeData::Normal(state) = &self.sched_wall_time {
            let mut value = state.get();
            value.set_enabled(enabled, balance::utilization_balancing());
            state.set(value);
        }
    }
    /// `esdp->sched_wall_time.enabled` read by `erts_sched_wall_time_request`.
    // Port of erts/emulator/beam/erl_process.c (erts_sched_wall_time_request), OTP-29.1.1.
    pub fn scheduler_wall_time_enabled(&self) -> bool {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => state.get().enabled,
            SchedulerWallTimeData::Dirty(_) => true,
        }
    }
    /// Snapshot the scheduler's own wall-time counters on its owning thread.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time), OTP-29.1.1.
    pub fn scheduler_wall_time_snapshot(&self) -> SchedulerWallTimeSnapshot {
        let snapshot = self.wall_time_snapshot();
        SchedulerWallTimeSnapshot {
            scheduler: u32::try_from(self.no()).unwrap_or(u32::MAX),
            working_ns: snapshot.active_ns,
            total_ns: snapshot.total_ns,
        }
    }
    /// Snapshot dirty schedulers while handling the request on the requester's scheduler.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time and
    // read_dirty_sched_wall_time), OTP-29.1.1.
    pub fn dirty_scheduler_wall_time_snapshots(
        &self,
        include_dirty_io: bool,
    ) -> Vec<SchedulerWallTimeSnapshot> {
        dirty_scheduler_wall_time_snapshots(include_dirty_io)
    }
    /// Update `sched_wall_time.working` at a scheduler work/idle transition.
    // Port of erts/emulator/beam/erl_process.c (sched_wall_time_change), OTP-29.1.1.
    pub fn sched_wall_time_change(&self, working: bool) {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => {
                let mut value = state.get();
                if value.need {
                    let ts = sched_wall_time_ts();
                    self.runq().sched_util.update_avg_sched_util(ts, working);
                    value.change_working(ts, working);
                    state.set(value);
                }
            }
            SchedulerWallTimeData::Dirty(state) => {
                state.change_working(sched_wall_time_ts(), working);
            }
        }
    }
    fn wall_time_snapshot(&self) -> SchedulerAccountingSnapshot {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => state.get().snapshot(),
            SchedulerWallTimeData::Dirty(state) => state.snapshot(sched_wall_time_ts()),
        }
    }
}

// Port of erts/emulator/beam/erl_process.c (last_reductions, last_exact_reductions), OTP-29.1.1.
erts_cache_aligned! {
    static LAST_REDUCTIONS: AtomicU64 = AtomicU64::new(0);
}
erts_cache_aligned! {
    static LAST_EXACT_REDUCTIONS: AtomicU64 = AtomicU64::new(0);
}

/// Sum normal and dirty context switches under the ascending run queue locks.
// Port of erts/emulator/beam/erl_process.c (erts_get_total_context_switches), OTP-29.1.1.
pub(crate) fn erts_get_total_context_switches() -> u64 {
    run_queue::raw::atomic_foreach_runq(
        run_queue::raw::aligned_run_queues().iter(),
        0u64,
        |total, rq| total.wrapping_add(rq.context_switches()),
        std::convert::identity,
    )
}

/// `erts_get_total_reductions` (erl_process.c).
pub fn erts_get_total_reductions(_esdp: &ErtsSchedulerData) -> u64 {
    erts_get_total_reductions_with_diff().0
}

/// Advance `last_reductions` before releasing the run queue locks.
// Port of erts/emulator/beam/erl_process.c (erts_get_total_reductions), OTP-29.1.1.
pub(crate) fn erts_get_total_reductions_with_diff() -> (u64, u64) {
    collect_total_reductions(|total| {
        let delta = total.wrapping_sub(LAST_REDUCTIONS.swap(total, Ordering::Relaxed));
        (total, delta)
    })
}

/// Read the exact total reduction count after synchronizing other schedulers.
// Port of erts/emulator/beam/erl_process.c (`erts_get_exact_total_reductions`), OTP-29.1.1.
pub fn erts_get_exact_total_reductions(esdp: &ErtsSchedulerData) -> u64 {
    erts_get_exact_reductions_with_diff(esdp).0
}

/// Release process MAIN until the exact reduction total and history have been sampled.
// Port of erts/emulator/beam/erl_process.c (erts_get_exact_total_reductions), OTP-29.1.1.
pub(crate) fn erts_get_exact_reductions_with_diff(esdp: &ErtsSchedulerData) -> (u64, u64) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    let reductions = exact_total_reductions();
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
    reductions
}
/// The scheduler statistics `statistics/1` reads (erl_process.c).
pub fn erts_sched_stats(_esdp: &ErtsSchedulerData) -> SchedulerStats {
    scheduler_stats(0)
}
/// `erts_sched_wall_time_change` (erl_process.c, sched_wall_time).
pub fn erts_sched_wall_time_change(esdp: &ErtsSchedulerData, enabled: bool) {
    esdp.sched_wall_time_change(enabled);
}

/// A point-in-time snapshot of scheduler work and execution counters.
#[derive(Clone, Debug)]
pub struct SchedulerStats {
    /// Runnable processes assigned to each worker.
    pub run_queue_lengths: Vec<u64>,
    /// Runnable or currently running processes assigned to each worker.
    pub active_tasks: Vec<u64>,
    /// Number of task dispatches since scheduler creation.
    pub context_switches: u64,
    /// The schedulers' `esdp->reductions` since scheduler creation: each slice's `reds`
    /// (erl_process.c:9739) and the port task reductions (erl_port_task.c:1917).
    pub reductions: u64,
    /// Workers currently executing a task.
    pub active_schedulers: u64,
    /// Nanoseconds since scheduler creation.
    pub elapsed_ns: u64,
    /// Processes waiting in the dirty CPU and dirty I/O run queues.
    pub dirty_run_queue_lengths: [u64; 2],
}

impl Scheduler {
    /// Return scheduler-owned task counts and cumulative execution counters.
    pub fn stats(&self) -> SchedulerStats {
        scheduler_stats(0)
    }

    /// Read the counters used by the cheap `statistics/1` selectors without requesting worker
    /// snapshots.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        statistics_counters()
    }

    /// Read reductions after all other managed schedulers have reached a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        exact_total_reductions().0
    }
}
