//! Scheduler sleep operations and the types of `ErtsSchedulerData` fields used below the VM.
// Port of erts/emulator/beam/erl_process.c (init_scheduler_data, erts_init_scheduling),
// OTP-29.1.1.

// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

pub mod aux_work_tmo;
#[path = "erl_alloc/raw.rs"]
pub mod erl_alloc;
pub mod erl_poll;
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
    DebugWaitCompleted, DelayedAuxWorkWakeup, DelayedAuxWorkWakeupJob,
    ERTS_AUX_WORK_BATCH_REDUCTIONS, ERTS_DELAYED_WAKEUP_INFINITY, ERTS_DELAYED_WAKEUP_REDUCTIONS,
    ERTS_SSI_AUX_WORK_DD, ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP, ErtsAuxWorkData,
    erts_alloc_ensure_handle_delayed_dealloc_call, erts_alloc_notify_delayed_dealloc,
};

use std::sync::atomic::AtomicU64;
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

/// `Uint erts_system_monitor_long_schedule`: the lowest `long_schedule` limit (ms) of the
/// system monitor sessions, 0 when none monitors it. The scheduler reads it before each port
/// task, the generated `schedule_next` by its address before each slice. A Rust item, not an
/// exported C symbol, so the VM and BeamAsm reach it with direct loads.
// Port of erts/emulator/beam/erl_process.c:433 (erts_system_monitor_long_schedule), OTP-29.1.1.
#[allow(non_upper_case_globals)]
pub static erts_system_monitor_long_schedule: AtomicU64 = AtomicU64::new(0);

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
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_id), OTP-29.1.1: defined in the
// emulator next to `ErtsSchedulerData`.
#[inline]
pub fn erts_get_scheduler_id() -> usize {
    raw::emulator::erts_get_scheduler_id()
}

/// Scheduler type of the calling thread, defaulting to normal off-scheduler.
// Port of erts/emulator/beam/erl_process.h (`esdp->type` of erts_get_scheduler_data()),
// OTP-29.1.1: defined in the emulator next to `ErtsSchedulerData`.
#[inline]
pub fn current_scheduler_type() -> SchedulerType {
    raw::emulator::current_scheduler_type()
}

/// Read the calling scheduler's allocation origin `(id_atom_index, term)` for `set_alloc_tag`.
// Port of erts/emulator/beam/erl_alloc_util.c:817-848 (`set_alloc_tag`), OTP-29.1.1: the part
// that reads `erts_get_scheduler_data()` is defined in the emulator next to `ErtsSchedulerData`.
#[inline]
pub fn current_alloc_origin(code_atags: bool, default_id: u32) -> (u32, u64) {
    raw::emulator::current_alloc_origin(code_atags, default_id)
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
