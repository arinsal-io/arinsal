//! Task-independent scheduler state and scheduler sleep operations.
// Port of erts/emulator/beam/erl_process.c (init_scheduler_data, erts_init_scheduling),
// OTP-29.1.1.

pub mod aux_work_tmo;
pub mod erl_poll;
pub mod erl_time_sup;
pub mod msacc;
pub mod proc_list;
pub mod sched_random;
pub mod ssi;
pub mod sys_time;
pub mod twheel;
pub mod unique;

mod aux_work;
pub mod raw;

pub use aux_work::{
    DebugWaitCompleted, ERTS_SSI_AUX_WORK_DD, ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP, ErtsAuxWorkData,
    erts_alloc_ensure_handle_delayed_dealloc_call, erts_alloc_notify_delayed_dealloc,
};
pub use raw::sched_data_key::{self, with_head};

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// `ERTS_CONTEXT_REDS`.
pub const CONTEXT_REDS_SYS: u32 = 4000;

/// Convert elapsed dirty CPU scheduler time into reductions.
// Port of erts/emulator/beam/erl_process.h (`erts_time2reds`), OTP-29.1.1.
#[inline]
pub fn erts_time2reds(elapsed: Duration) -> u64 {
    let microseconds = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    if microseconds == 0 {
        return 1;
    }
    microseconds.saturating_mul(u64::from((CONTEXT_REDS_SYS - 1) / 1000 + 1))
}

/// The task-independent fields of the scheduler data, embedded at offset zero of the
/// scheduler data that also owns the task-specific register and process types.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_), OTP-29.1.1.
#[repr(C)]
pub struct ErtsSchedulerData {
    /// Scheduler number minus one for normal schedulers.
    pub worker: Option<usize>,
    /// Scheduler type.
    pub sched_type: SchedulerType,
    /// `esdp->flxctr_slot_no`, assigned by the decentralized counter group callback.
    pub flxctr_slot_no: Cell<u32>,
    /// Thread ID and reference and unique-integer counters.
    pub ref_unique: unique::SchedRefUnique,
    /// Number of normal schedulers.
    pub worker_count: usize,
    /// Reductions charged toward the context switch budget without executing work.
    pub virtual_reds: Cell<u32>,
    /// Scheduler's local random state.
    pub rand_state: Cell<u64>,
    /// Descriptors whose NIF read signals this scheduler has converted to messages.
    pub nif_select_fds: [Cell<std::os::fd::RawFd>; 5],
    /// Cumulative reductions charged to the scheduler.
    pub reductions: AtomicU64,
    /// `esdp->last_monotonic_time`, in the native nanosecond unit.
    pub last_monotonic_time: Cell<u64>,
    /// `esdp->last_os_monotonic_time`, in raw OS monotonic nanoseconds (`ERTS_CHECK_MONOTONIC_TIME`).
    pub last_os_monotonic_time: Cell<i64>,
    /// `esdp->check_time_reds`, reset by a monotonic clock read.
    pub check_time_reds: Cell<u32>,
    /// Scheduler sleep info, shared with threads that wake this scheduler.
    pub ssi: &'static ssi::ErtsSchedulerSleepInfo,
    /// Scheduler-owned auxiliary work.
    pub aux_work_data: ErtsAuxWorkData,
    /// The normal scheduler's timer wheel. Dirty schedulers have no wheel.
    pub timer_wheel: Cell<Option<&'static twheel::TimerWheel>>,
    /// Reference into the wheel's cached native monotonic deadline.
    pub next_tmo_ref: Cell<Option<&'static Cell<i64>>>,
}

impl ErtsSchedulerData {
    /// Charge reductions to the owning scheduler.
    #[inline]
    pub fn add_reductions(&self, reds: u64) {
        let old = self.reductions.load(Ordering::Relaxed);
        self.reductions
            .store(old.wrapping_add(reds), Ordering::Relaxed);
    }

    /// Charge reductions toward the next scheduler clock read.
    // Port of erts/emulator/beam/erl_process.h (ERTS_PROC_REDUCTIONS_EXECUTED and
    // ERTS_PORT_REDUCTIONS_EXECUTED), OTP-29.1.1.
    #[inline]
    pub fn add_check_time_reds(&self, reds: u32) {
        self.check_time_reds
            .set(self.check_time_reds.get().wrapping_add(reds));
    }
}

/// `ErtsSchedType` from erl_process.h.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerType {
    /// A normal scheduler.
    Normal,
    /// A dirty CPU scheduler.
    DirtyCpu,
    /// A dirty I/O scheduler.
    DirtyIo,
}

/// `erts_get_scheduler_id()`: normal scheduler number, or zero on any other thread.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_id), OTP-29.1.1.
#[inline]
pub fn erts_get_scheduler_id() -> usize {
    with_head(|esdp| {
        if esdp.sched_type == SchedulerType::Normal {
            esdp.worker.map_or(0, |worker| worker + 1)
        } else {
            0
        }
    })
    .unwrap_or(0)
}

/// Scheduler type of the calling thread, defaulting to normal off-scheduler.
pub fn current_scheduler_type() -> SchedulerType {
    with_head(|esdp| esdp.sched_type).unwrap_or(SchedulerType::Normal)
}

/// Zero-based index of the normal scheduler running on the calling thread.
// Port of erts/emulator/beam/erl_process.h (`erts_get_scheduler_data`, `erts_get_scheduler_id`),
// OTP-29.1.1.
pub fn current_normal_scheduler() -> Option<usize> {
    with_head(|esdp| esdp.worker).flatten()
}

/// `erts_no_schedulers` as seen from a scheduler thread.
// Port of erts/emulator/beam/erl_process.c (`erts_init_scheduling`), OTP-29.1.1.
pub fn current_normal_scheduler_count() -> Option<usize> {
    with_head(|_| unique::normal_scheduler_count() as usize)
}

impl SchedulerType {
    /// Whether this is a dirty scheduler type.
    pub fn is_dirty(self) -> bool {
        self != Self::Normal
    }
}

/// OTP's default microstate categories for this build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum MsaccState {
    /// Scheduler auxiliary work.
    Aux = 0,
    /// Polling and descriptor checks.
    CheckIo = 1,
    /// Erlang process execution.
    Emulator = 2,
    /// Garbage collection.
    Gc = 3,
    /// Scheduler work outside process execution.
    Other = 4,
    /// Port driver work.
    Port = 5,
    /// Scheduler sleeping.
    Sleep = 6,
}

/// Number of counters in a microstate accounting record.
pub const MSACC_STATE_COUNT: usize = 7;
