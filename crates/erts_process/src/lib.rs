//! Task-independent scheduler state and scheduler sleep operations.
// Port of erts/emulator/beam/erl_process.c (init_scheduler_data, erts_init_scheduling),
// OTP-29.1.1.

pub mod erl_poll;
pub mod msacc;
pub mod ssi;
pub mod sys_time;
pub mod unique;

mod aux_work;
pub mod raw;

pub use aux_work::{
    DebugWaitCompleted, ERTS_SSI_AUX_WORK_DD, ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP, ErtsAuxWorkData,
    erts_alloc_ensure_handle_delayed_dealloc_call, erts_alloc_notify_delayed_dealloc,
};
pub use raw::sched_data_key::{self, with_head};

use std::any::Any;
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

/// `ERTS_CONTEXT_REDS`.
pub const CONTEXT_REDS_SYS: u32 = 4000;

/// The task-independent fields of the scheduler data, embedded at offset zero of the
/// scheduler data that also owns the task-specific register and process types.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_), OTP-29.1.1.
#[repr(C)]
pub struct ErtsSchedulerData {
    /// Scheduler number minus one for normal schedulers.
    pub worker: Option<usize>,
    /// Scheduler type.
    pub sched_type: SchedulerType,
    /// Thread ID and reference and unique-integer counters.
    pub ref_unique: unique::SchedRefUnique,
    /// Scheduler-local match-specification process.
    pub match_pseudo_process: Cell<Option<Box<dyn Any>>>,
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
    /// Scheduler sleep info, shared with threads that wake this scheduler.
    pub ssi: &'static ssi::ErtsSchedulerSleepInfo,
    /// Scheduler-owned auxiliary work.
    pub aux_work_data: ErtsAuxWorkData,
}

impl ErtsSchedulerData {
    /// Charge reductions to the owning scheduler.
    #[inline]
    pub fn add_reductions(&self, reds: u64) {
        let old = self.reductions.load(Ordering::Relaxed);
        self.reductions
            .store(old.wrapping_add(reds), Ordering::Relaxed);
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
