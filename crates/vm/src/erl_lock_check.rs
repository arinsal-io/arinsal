//! Debug ownership checks for process and port locks.
// Port of erts/emulator/beam/erl_lock_check.c, OTP-29.1.1.

mod raw;

pub(crate) use raw::{
    erts_lc_have_locks, erts_lc_init, erts_lc_late_init, erts_lc_lock, erts_lc_unlock,
};

/// Lock IDs in the order of the process and port entries in `erts_lock_order`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LockId {
    DriverLock,
    PortLock,
    ProcMain,
    ProcMsgq,
    ProcBtm,
    ProcStatus,
    ProcTrace,
    PortSchedLock,
}

/// The `id` and `extra` fields of the checker descriptor identify a held lock.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ErtsLcLock {
    id: LockId,
    extra: u64,
}

impl ErtsLcLock {
    /// `erts_proc_lc_*` uses the lock bit's ID and `p->common.id`.
    // Port of erts/emulator/beam/erl_process_lock.c:1185, OTP-29.1.1.
    pub(crate) fn process(bit: crate::process_lock::ErtsProcLocks, pid: u64) -> Self {
        use crate::process_lock::*;
        let id = match bit {
            ERTS_PROC_LOCK_MAIN => LockId::ProcMain,
            ERTS_PROC_LOCK_MSGQ => LockId::ProcMsgq,
            ERTS_PROC_LOCK_BTM => LockId::ProcBtm,
            ERTS_PROC_LOCK_STATUS => LockId::ProcStatus,
            ERTS_PROC_LOCK_TRACE => LockId::ProcTrace,
            _ => unreachable!("process lock bit"),
        };
        Self { id, extra: pid }
    }
}

/// A checked mutex's descriptor, initialized before the mutex is published.
pub(crate) struct ErtsLcMtx {
    id: LockId,
    extra: std::sync::atomic::AtomicU64,
}

impl ErtsLcMtx {
    /// The lock class of `prt->lock` before `port_init_instr` assigns its ID.
    // Port of erts/emulator/beam/io.c:241 (port_init_instr), OTP-29.1.1.
    pub(crate) fn port() -> Self {
        Self {
            id: LockId::PortLock,
            extra: arinsal_term::Term::NON_VALUE.tagged_word().into(),
        }
    }

    /// The lock class of `prt->sched.mtx` before `erts_port_task_init_sched` assigns its ID.
    // Port of erts/emulator/beam/erl_port_task.h (erts_port_task_init_sched), OTP-29.1.1.
    pub(crate) fn port_sched() -> Self {
        Self {
            id: LockId::PortSchedLock,
            extra: arinsal_term::Term::NON_VALUE.tagged_word().into(),
        }
    }

    /// Set `extra` (the port id) before the port mutex or the port's `sched.mtx` is first
    /// acquired and published.
    // Port of erts/emulator/beam/io.c:241 (port_init_instr), OTP-29.1.1.
    pub(crate) fn init_port(&self, id: arinsal_term::Term) {
        self.extra
            .store(id.tagged_word(), std::sync::atomic::Ordering::Relaxed);
    }

    /// `init_driver` initializes the shared mutex's checker with its driver name.
    // Port of erts/emulator/beam/io.c (init_driver), OTP-29.1.1.
    pub(crate) fn driver(name: arinsal_term::Atom) -> Self {
        Self {
            id: LockId::DriverLock,
            extra: arinsal_term::Term::atom(name).tagged_word().into(),
        }
    }

    /// Copy the descriptor for a mutex ownership query or transition.
    // Port of erts/emulator/beam/erl_threads.h (erts_lc_mtx_is_locked), OTP-29.1.1.
    pub(crate) fn get(&self) -> ErtsLcLock {
        ErtsLcLock {
            id: self.id,
            extra: self.extra.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}
