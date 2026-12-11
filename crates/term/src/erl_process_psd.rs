//! Process-specific data: the `ErtsPSD` slot array `p->psd` points at, and its slot indices.
//!
//! Port of erts/emulator/beam/erl_process.h:883-911 (`ErtsPSD`, `ERTS_PSD_*`), OTP-29.1.1.
//! The lock table of each slot and the typed slot accessors are in the VM.

use std::ffi::c_void;
use std::sync::atomic::AtomicPtr;

#[allow(unsafe_code)]
mod raw;

pub use raw::{erts_psd_get, erts_psd_get_mut};

/// `ERTS_PSD_ERROR_HANDLER`.
pub const ERTS_PSD_ERROR_HANDLER: usize = 0;
/// `ERTS_PSD_SAVED_CALLS_BUF`.
pub const ERTS_PSD_SAVED_CALLS_BUF: usize = 1;
/// `ERTS_PSD_SCHED_ID`.
pub const ERTS_PSD_SCHED_ID: usize = 2;
/// `ERTS_PSD_CALL_TIME_BP`.
pub const ERTS_PSD_CALL_TIME_BP: usize = 3;
/// `ERTS_PSD_DELAYED_GC_TASK_QS`.
pub const ERTS_PSD_DELAYED_GC_TASK_QS: usize = 4;
/// `ERTS_PSD_NFUNC_TRAP_WRAPPER`.
pub const ERTS_PSD_NFUNC_TRAP_WRAPPER: usize = 5;
/// `ERTS_PSD_ETS_OWNED_TABLES`.
pub const ERTS_PSD_ETS_OWNED_TABLES: usize = 6;
/// `ERTS_PSD_ETS_FIXED_TABLES`.
pub const ERTS_PSD_ETS_FIXED_TABLES: usize = 7;
/// `ERTS_PSD_DIST_ENTRY`.
pub const ERTS_PSD_DIST_ENTRY: usize = 8;
/// `ERTS_PSD_CALL_MEMORY_BP`.
pub const ERTS_PSD_CALL_MEMORY_BP: usize = 9;
/// `ERTS_PSD_TS_EVENT`.
pub const ERTS_PSD_TS_EVENT: usize = 10;
/// `ERTS_PSD_SYSMON_MSGQ_LEN_LOW`.
pub const ERTS_PSD_SYSMON_MSGQ_LEN_LOW: usize = 11;
/// `ERTS_PSD_PRIO_Q_INFO`.
pub const ERTS_PSD_PRIO_Q_INFO: usize = 12;
/// `ERTS_PSD_PENDING_SUSPEND`.
pub const ERTS_PSD_PENDING_SUSPEND: usize = 13;
/// `ERTS_PSD_SIZE`.
pub const ERTS_PSD_SIZE: usize = 14;

/// `ErtsPSD { void *data[ERTS_PSD_SIZE] }`. A slot is read and written under the locks
/// [`erts_psd_required_locks`] names for it; the slots are atomic so a STATUS-slot write by
/// another thread and the owner's main-lock slots never form a data race.
#[repr(C)]
pub struct ErtsPSD {
    /// `psd->data`.
    pub data: [AtomicPtr<c_void>; ERTS_PSD_SIZE],
}

impl ErtsPSD {
    /// A PSD with every slot null (erts_psd_set_init).
    pub fn new() -> Self {
        Self {
            data: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
        }
    }
}

impl Default for ErtsPSD {
    fn default() -> Self {
        Self::new()
    }
}
