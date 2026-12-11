//! `ErtsProcList` of this crate's processes: elements created from a process
//! (`proclist_create`), compared with one (`erts_proclist_same`), and resumed
//! (`erts_resume_processes`). The list itself is `arinsal_erts_process::proc_list`, below the
//! process struct, where the port code that owns `prt->suspended` reaches it too.
// Port of erts/emulator/beam/erl_process.c (`proclist_create`, `erts_resume_processes`) and
// erl_process.h (`erts_proclist_same`), OTP-29.1.1.

use super::{Pid, ProcRef, Process, erts_proc};
pub use arinsal_erts_process::proc_list::ErtsProcListU;

/// An `ErtsProcList` whose `u.p` is a counted process reference.
pub type ErtsProcList = arinsal_erts_process::proc_list::ErtsProcList<ProcRef>;
/// One element of an [`ErtsProcList`].
pub type ErtsProcListEntry = arinsal_erts_process::proc_list::ErtsProcListEntry<ProcRef>;
/// `erts_proclist_same(plp, p)`: the element names this incarnation of `p`.
// Port of erts/emulator/beam/erl_process.h (erts_proclist_same), OTP-29.1.1.
pub fn erts_proclist_same(plp: &ErtsProcListEntry, p: &Process) -> bool {
    let named = match &plp.u {
        ErtsProcListU::Pid(pid) => *pid == p.pid().data(),
        ErtsProcListU::P(q) => std::ptr::eq(&**q, p),
    };
    named && plp.started_interval == p.started_interval()
}

/// The pid an element names.
pub fn erts_proclist_pid(plp: &ErtsProcListEntry) -> Pid {
    match &plp.u {
        ErtsProcListU::Pid(pid) => Pid::from_data(*pid),
        ErtsProcListU::P(p) => p.pid(),
    }
}

/// `proclist_create(p)`: an element naming `p`, by its pid while `p` is in the process
/// table and by the process itself once it is FREE. The process table interval is moved
/// past `p`'s, so a later incarnation of the same pid never matches the element.
// Port of erts/emulator/beam/erl_process.c:1489 (proclist_create), OTP-29.1.1.
pub fn erts_proclist_create(p: &super::ProcRef) -> ErtsProcListEntry {
    let started_interval = p.started_interval();
    erts_proc().ensure_later_interval_nob(started_interval);
    let free = p.proc_state().read_acqb() & super::psflg::FREE;
    let u = if !free.is_empty() {
        ErtsProcListU::P(p.clone())
    } else {
        ErtsProcListU::Pid(p.pid().data())
    };
    arinsal_erts_process::proc_list::ErtsProcListEntry {
        u,
        started_interval,
    }
}

impl super::Scheduler {
    /// `erts_resume_processes(list)`: release one suspend of every process the list still
    /// names (`resume_process` under its STATUS lock), destroying the elements. Returns how
    /// many were resumed. An element naming a pid finds its process with
    /// `erts_pid2proc(NULL, 0, pid, ERTS_PROC_LOCK_STATUS)`, which gives no process once it is
    /// exiting: its suspends are then dropped by the exit (`p->rcount = 0`), and resuming it
    /// here would release a suspend the exit takes later, in its distribution send.
    // Port of erts/emulator/beam/erl_process.c:9413 (erts_resume_processes), OTP-29.1.1.
    pub fn erts_resume_processes(&self, mut list: ErtsProcList) -> usize {
        let mut nresumed = 0;
        while let Some(plp) = list.fetch_first() {
            let started_interval = plp.started_interval;
            // `if (erts_proclist_same(plp, proc)) resume_process(proc, ERTS_PROC_LOCK_STATUS)`:
            // the pid named this incarnation, or `u.p` is `proc`.
            let resume = |proc: &ProcRef, status: &mut super::StatusLock<'_>| {
                let same = started_interval == proc.started_interval();
                if same {
                    proc.erts_resume_locked(status);
                }
                same
            };
            let resumed = match plp.u {
                ErtsProcListU::Pid(pid) => {
                    super::process_lock::erts_pid2proc_status(Pid::from_data(pid), resume)
                        .unwrap_or(false)
                }
                ErtsProcListU::P(proc) => {
                    // `proc = plp->u.p; erts_proc_lock(proc, ERTS_PROC_LOCK_STATUS)`.
                    let mut status = proc.lock_status();
                    resume(&proc, &mut status)
                }
            };
            if resumed {
                nresumed += 1;
            }
        }
        nresumed
    }
}
