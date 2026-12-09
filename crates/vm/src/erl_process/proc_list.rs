//! `ErtsProcList` of this crate's processes: elements created from a process
//! (`proclist_create`), compared with one (`erts_proclist_same`), and resumed
//! (`erts_resume_processes`). The list itself is `arinsal_erts_process::proc_list`, below the
//! process struct, where the port code that owns `prt->suspended` reaches it too.
// Port of erts/emulator/beam/erl_process.c (`proclist_create`, `erts_resume_processes`) and
// erl_process.h (`erts_proclist_same`), OTP-29.1.1.

use super::{Pid, ProcRef, Process, erts_proc};
pub use arinsal_erts_process::proc_list::{ErtsProcListU, ProcPtr};

/// An `ErtsProcList` whose `u.p` is a counted process reference.
pub type ErtsProcList = arinsal_erts_process::proc_list::ErtsProcList<ProcRef>;
/// One element of an [`ErtsProcList`].
pub type ErtsProcListEntry = arinsal_erts_process::proc_list::ErtsProcListEntry<ProcRef>;
/// `prt->suspended`: the list the port code below the process struct owns.
pub type PortProcList = arinsal_erts_process::proc_list::ErtsProcList<ProcPtr>;
/// One element of a [`PortProcList`].
pub type PortProcListEntry = arinsal_erts_process::proc_list::ErtsProcListEntry<ProcPtr>;

/// `u.p` of an element: the process it names.
pub trait ProcListP {
    /// The process, with the reference the element kept.
    fn into_proc_ref(self) -> ProcRef;
    /// Whether this is the process struct `p`.
    fn is(&self, p: &Process) -> bool;
    /// The process's pid.
    fn pid(&self) -> Pid;
}

impl ProcListP for ProcRef {
    fn into_proc_ref(self) -> ProcRef {
        self
    }

    fn is(&self, p: &Process) -> bool {
        std::ptr::eq(&**self, p)
    }

    fn pid(&self) -> Pid {
        Process::pid(self)
    }
}

impl ProcListP for ProcPtr {
    fn into_proc_ref(self) -> ProcRef {
        // SAFETY: a `ProcPtr` element is made only by `erts_proclist_to_port` from
        // `ProcRef::into_raw`, and the element is consumed here, once.
        unsafe { ProcRef::from_raw(self.into_raw().as_ptr()) }
    }

    fn is(&self, p: &Process) -> bool {
        std::ptr::eq(self.as_ptr().cast_const().cast(), p)
    }

    fn pid(&self) -> Pid {
        // SAFETY: the element keeps the reference `erts_proclist_to_port` gave it, so the
        // process is alive while it is borrowed here.
        unsafe { ProcRef::with_borrowed(self.as_ptr(), |p| p.pid()) }
    }
}

/// `erts_proclist_same(plp, p)`: the element names this incarnation of `p`.
// Port of erts/emulator/beam/erl_process.h (erts_proclist_same), OTP-29.1.1.
pub fn erts_proclist_same<P: ProcListP>(
    plp: &arinsal_erts_process::proc_list::ErtsProcListEntry<P>,
    p: &Process,
) -> bool {
    let named = match &plp.u {
        ErtsProcListU::Pid(pid) => *pid == p.pid().data(),
        ErtsProcListU::P(q) => q.is(p),
    };
    named && plp.started_interval == p.started_interval()
}

/// The pid an element names.
pub fn erts_proclist_pid<P: ProcListP>(
    plp: &arinsal_erts_process::proc_list::ErtsProcListEntry<P>,
) -> Pid {
    match &plp.u {
        ErtsProcListU::Pid(pid) => Pid::from_data(*pid),
        ErtsProcListU::P(p) => p.pid(),
    }
}

/// Hand an element to `prt->suspended`: `u.p` keeps its reference as a bare address.
pub fn erts_proclist_to_port(plp: ErtsProcListEntry) -> PortProcListEntry {
    plp.map_p(|p| ProcPtr::new(std::ptr::NonNull::new(p.into_raw()).expect("process address")))
}

/// `proclist_create(p)`: an element naming `p`, by its pid while `p` is in the process
/// table and by the process itself once it is FREE. The process table interval is moved
/// past `p`'s, so a later incarnation of the same pid never matches the element.
// Port of erts/emulator/beam/erl_process.c:1489 (proclist_create), OTP-29.1.1.
pub fn erts_proclist_create(p: &super::ProcRef) -> ErtsProcListEntry {
    let started_interval = p.started_interval();
    erts_proc().ensure_later_interval_nob(started_interval);
    let free = p.proc_state().load(std::sync::atomic::Ordering::Acquire) & super::psflg::FREE;
    let u = if free != 0 {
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
    pub fn erts_resume_processes<P: ProcListP>(
        &self,
        mut list: arinsal_erts_process::proc_list::ErtsProcList<P>,
    ) -> usize {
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
                ErtsProcListU::P(p) => {
                    // `proc = plp->u.p; erts_proc_lock(proc, ERTS_PROC_LOCK_STATUS)`.
                    let proc = p.into_proc_ref();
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
