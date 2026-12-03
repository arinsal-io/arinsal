//! `ErtsProcList` of this crate's processes: elements created from a process
//! (`proclist_create`), compared with one (`erts_proclist_same`), and resumed
//! (`erts_resume_processes`). The list itself is `arinsal_erts_process::proc_list`, below the
//! process struct, where the port code that owns `prt->suspended` reaches it too.
// Port of erts/emulator/beam/erl_process.c (`proclist_create`, `erts_resume_processes`) and
// erl_process.h (`erts_proclist_same`), OTP-29.1.1.

use super::{Pid, ProcRef, Process, Task};
pub use arinsal_erts_process::proc_list::{ErtsProcListU, ProcPtr};

/// An `ErtsProcList` whose `u.p` is a counted process reference.
pub type ErtsProcList<T> = arinsal_erts_process::proc_list::ErtsProcList<ProcRef<T>>;
/// One element of an [`ErtsProcList`].
pub type ErtsProcListEntry<T> = arinsal_erts_process::proc_list::ErtsProcListEntry<ProcRef<T>>;
/// `prt->suspended`: the list the port code below the process struct owns.
pub type PortProcList = arinsal_erts_process::proc_list::ErtsProcList<ProcPtr>;
/// One element of a [`PortProcList`].
pub type PortProcListEntry = arinsal_erts_process::proc_list::ErtsProcListEntry<ProcPtr>;

/// `u.p` of an element: the process it names.
pub trait ProcListP<T: Task> {
    /// The process, with the reference the element kept.
    fn into_proc_ref(self) -> ProcRef<T>;
    /// Whether this is the process struct `p`.
    fn is(&self, p: &Process<T>) -> bool;
    /// The process's pid.
    fn pid(&self) -> Pid;
}

impl<T: Task> ProcListP<T> for ProcRef<T> {
    fn into_proc_ref(self) -> ProcRef<T> {
        self
    }

    fn is(&self, p: &Process<T>) -> bool {
        std::ptr::eq(&**self, p)
    }

    fn pid(&self) -> Pid {
        Process::pid(self)
    }
}

impl<T: Task> ProcListP<T> for ProcPtr {
    fn into_proc_ref(self) -> ProcRef<T> {
        // SAFETY: a `ProcPtr` element is made only by `erts_proclist_to_port` from
        // `ProcRef::<T>::into_raw`, and the element is consumed here, once.
        unsafe { ProcRef::from_raw(self.into_raw().as_ptr()) }
    }

    fn is(&self, p: &Process<T>) -> bool {
        std::ptr::eq(self.as_ptr().cast_const().cast(), p)
    }

    fn pid(&self) -> Pid {
        // SAFETY: the element keeps the reference `erts_proclist_to_port` gave it, so the
        // process is alive while it is borrowed here.
        unsafe { ProcRef::<T>::with_borrowed(self.as_ptr(), |p| p.pid()) }
    }
}

/// `erts_proclist_same(plp, p)`: the element names this incarnation of `p`.
// Port of erts/emulator/beam/erl_process.h (erts_proclist_same), OTP-29.1.1.
pub fn erts_proclist_same<T: Task, P: ProcListP<T>>(
    plp: &arinsal_erts_process::proc_list::ErtsProcListEntry<P>,
    p: &Process<T>,
) -> bool {
    let named = match &plp.u {
        ErtsProcListU::Pid(pid) => *pid == p.pid().data(),
        ErtsProcListU::P(q) => q.is(p),
    };
    named && plp.started_interval == p.started_interval()
}

/// The pid an element names.
pub fn erts_proclist_pid<T: Task, P: ProcListP<T>>(
    plp: &arinsal_erts_process::proc_list::ErtsProcListEntry<P>,
) -> Pid {
    match &plp.u {
        ErtsProcListU::Pid(pid) => Pid::from_data(*pid),
        ErtsProcListU::P(p) => p.pid(),
    }
}

/// Hand an element to `prt->suspended`: `u.p` keeps its reference as a bare address.
pub fn erts_proclist_to_port<T: Task>(plp: ErtsProcListEntry<T>) -> PortProcListEntry {
    plp.map_p(|p| ProcPtr::new(std::ptr::NonNull::new(p.into_raw()).expect("process address")))
}

impl<T: Task> super::Scheduler<T> {
    /// `proclist_create(p)`: an element naming `p`, by its pid while `p` is in the process
    /// table and by the process itself once it is FREE. The process table interval is moved
    /// past `p`'s, so a later incarnation of the same pid never matches the element.
    // Port of erts/emulator/beam/erl_process.c:1489 (proclist_create), OTP-29.1.1.
    pub fn erts_proclist_create(&self, p: ProcRef<T>) -> ErtsProcListEntry<T> {
        let started_interval = p.started_interval();
        self.inner.table.ensure_later_interval_nob(started_interval);
        let free = p.proc_state().load(std::sync::atomic::Ordering::Acquire) & super::psflg::FREE;
        let u = if free != 0 {
            ErtsProcListU::P(p)
        } else {
            ErtsProcListU::Pid(p.pid().data())
        };
        arinsal_erts_process::proc_list::ErtsProcListEntry {
            u,
            started_interval,
        }
    }

    /// `erts_resume_processes(list)`: release one suspend of every process the list still
    /// names (`resume_process` under its STATUS lock), destroying the elements. Returns how
    /// many were resumed.
    // Port of erts/emulator/beam/erl_process.c:9413 (erts_resume_processes), OTP-29.1.1.
    pub fn erts_resume_processes<P: ProcListP<T>>(
        &self,
        mut list: arinsal_erts_process::proc_list::ErtsProcList<P>,
    ) -> usize {
        let mut nresumed = 0;
        while let Some(plp) = list.fetch_first() {
            let started_interval = plp.started_interval;
            let proc = match plp.u {
                ErtsProcListU::Pid(pid) => self.inner.table.lookup(Pid::from_data(pid)),
                ErtsProcListU::P(p) => Some(p.into_proc_ref()),
            };
            if let Some(proc) = proc {
                let mut status = proc.lock_status();
                // `erts_proclist_same`: the pid named this incarnation, or `u.p` is `proc`.
                if started_interval == proc.started_interval() {
                    self.inner.resume_process_locked(&proc, &mut status);
                    nresumed += 1;
                }
            }
        }
        nresumed
    }
}
