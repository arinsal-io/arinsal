//! Process-specific data: `p->psd`, the `ErtsPSD` slot array and the locks each slot needs.
//!
//! Port of erts/emulator/beam/erl_process.h:883-950 (`ErtsPSD`, `ERTS_PSD_*`,
//! `ERTS_PSD_*_GET_LOCKS` / `_SET_LOCKS`) and erl_process.c:694-751 (`erts_psd_required_locks`),
//! OTP-29.1.1.
//!
//! The struct and its lock table live with the process locks, so a thread holding another
//! process's ERTS_PROC_LOCK_STATUS (and not its main lock) reaches that process's STATUS slots,
//! as erl_db.c `save_owned_table` / `delete_owned_table` do. The typed accessors of each slot
//! are in the VM, which owns the values.

use crate::process_lock::{
    ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCKS_ALL, ErtsProcLocks,
};
use std::ffi::c_void;
use std::sync::atomic::AtomicPtr;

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

/// `ERTS_LC_PSD_ANY_LOCK`: any one process lock (or blocked thread progress) suffices.
pub const ERTS_LC_PSD_ANY_LOCK: ErtsProcLocks = !ERTS_PROC_LOCKS_ALL;

/// `ErtsLcPSDLocks`: the locks a reader and a writer of one slot must hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ErtsLcPSDLocks {
    /// `get_locks`.
    pub get_locks: ErtsProcLocks,
    /// `set_locks`.
    pub set_locks: ErtsProcLocks,
}

const fn locks(get_locks: ErtsProcLocks, set_locks: ErtsProcLocks) -> ErtsLcPSDLocks {
    ErtsLcPSDLocks {
        get_locks,
        set_locks,
    }
}

/// `erts_psd_required_locks`, filled from the `ERTS_PSD_*_GET_LOCKS` / `_SET_LOCKS` macros.
// Port of erts/emulator/beam/erl_process.h:913-950 and erl_process.c:694-751, OTP-29.1.1.
// `ERTS_PSD_TS_EVENT` and `ERTS_PSD_SYSMON_MSGQ_LEN_LOW` have no table entry in erts (zero);
// their macros name the main lock, which is what their users hold.
pub const fn erts_psd_required_locks(ix: usize) -> ErtsLcPSDLocks {
    match ix {
        ERTS_PSD_ERROR_HANDLER => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_SAVED_CALLS_BUF => locks(0, 0),
        ERTS_PSD_SCHED_ID => locks(ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCK_STATUS),
        ERTS_PSD_CALL_TIME_BP => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_DELAYED_GC_TASK_QS => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_NFUNC_TRAP_WRAPPER => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_ETS_OWNED_TABLES => locks(ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCK_STATUS),
        ERTS_PSD_ETS_FIXED_TABLES => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_DIST_ENTRY => locks(ERTS_LC_PSD_ANY_LOCK, ERTS_PROC_LOCKS_ALL),
        ERTS_PSD_CALL_MEMORY_BP => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_TS_EVENT => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_SYSMON_MSGQ_LEN_LOW => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_PRIO_Q_INFO => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        ERTS_PSD_PENDING_SUSPEND => locks(ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MAIN),
        _ => panic!("ix is an ERTS_PSD_* index"),
    }
}

/// The lock check of erts_psd_get / erts_psd_set (`ERTS_ENABLE_LOCK_CHECK`): `held` must
/// include every lock `required` names, or be any lock for `ERTS_LC_PSD_ANY_LOCK`.
// Port of erts/emulator/beam/erl_process.h:2310-2320 and 2336-2347, OTP-29.1.1.
#[cfg(any(debug_assertions, test))]
pub(crate) fn erts_psd_lc_check(required: ErtsProcLocks, held: ErtsProcLocks) -> bool {
    if required == ERTS_LC_PSD_ANY_LOCK {
        held != 0
    } else {
        held & required == required
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ets_owned_tables_slot_is_under_status_and_fixed_tables_under_main() {
        let owned = erts_psd_required_locks(ERTS_PSD_ETS_OWNED_TABLES);
        assert_eq!(owned.get_locks, ERTS_PROC_LOCK_STATUS);
        assert_eq!(owned.set_locks, ERTS_PROC_LOCK_STATUS);
        let fixed = erts_psd_required_locks(ERTS_PSD_ETS_FIXED_TABLES);
        assert_eq!(fixed.get_locks, ERTS_PROC_LOCK_MAIN);
        assert_eq!(fixed.set_locks, ERTS_PROC_LOCK_MAIN);
        assert!(erts_psd_lc_check(
            ERTS_PROC_LOCK_STATUS,
            ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS
        ));
        assert!(!erts_psd_lc_check(
            ERTS_PROC_LOCK_STATUS,
            ERTS_PROC_LOCK_MAIN
        ));
        assert!(erts_psd_lc_check(ERTS_LC_PSD_ANY_LOCK, ERTS_PROC_LOCK_MAIN));
        assert!(!erts_psd_lc_check(ERTS_LC_PSD_ANY_LOCK, 0));
    }
}
