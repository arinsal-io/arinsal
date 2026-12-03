//! `ErtsProcList`: lists of processes waiting on something (a multi-scheduling block, a busy
//! distribution entry), resumed later through the entry that names the process.
// Port of erts/emulator/beam/erl_process.c (`proclist_create`, `proclist_destroy`,
// `erts_resume_processes`) and erl_process.h (`ErtsProcList`, `erts_proclist_same`,
// `erts_proclist_store_last`, `erts_proclist_remove`, `erts_proclist_fetch_first`), OTP-29.1.1.

mod raw;

use super::{Pid, ProcRef, Process, Task};

/// `ErtsProcList.u`: the pid of a process still in the process table, or the process itself
/// once it is FREE (it left the table, so a pid lookup cannot reach it any more).
// Port of erts/emulator/beam/erl_process.h (`union { Eterm pid; Process *p; } u`), OTP-29.1.1.
pub enum ErtsProcListU<T: Task> {
    /// `u.pid`.
    Pid(Pid),
    /// `u.p`.
    P(ProcRef<T>),
}

/// One `ErtsProcList` element.
// Port of erts/emulator/beam/erl_process.h (`struct ErtsProcList_`), OTP-29.1.1.
pub struct ErtsProcListEntry<T: Task> {
    u: ErtsProcListU<T>,
    started_interval: u64,
}

impl<T: Task> ErtsProcListEntry<T> {
    /// `erts_proclist_same(plp, p)`: the entry names this incarnation of `p`.
    // Port of erts/emulator/beam/erl_process.h (erts_proclist_same), OTP-29.1.1.
    pub fn same(&self, p: &Process<T>) -> bool {
        let named = match &self.u {
            ErtsProcListU::Pid(pid) => *pid == p.pid(),
            ErtsProcListU::P(q) => std::ptr::eq(&**q, p),
        };
        named && self.started_interval == p.started_interval()
    }

    /// `proclist_copy(plp)`: a new element naming the same process.
    // Port of erts/emulator/beam/erl_process.c:1502 (proclist_copy), OTP-29.1.1.
    pub fn proclist_copy(&self) -> Self {
        let u = match &self.u {
            ErtsProcListU::Pid(pid) => ErtsProcListU::Pid(*pid),
            ErtsProcListU::P(p) => ErtsProcListU::P(p.clone()),
        };
        Self {
            u,
            started_interval: self.started_interval,
        }
    }

    /// The pid the entry names.
    pub fn pid(&self) -> Pid {
        match &self.u {
            ErtsProcListU::Pid(pid) => *pid,
            ErtsProcListU::P(p) => p.pid(),
        }
    }
}

/// An `ErtsProcList` ring, owned by the structure the processes wait on.
pub struct ErtsProcList<T: Task>(raw::ErtsProcList<ErtsProcListEntry<T>>);

impl<T: Task> std::fmt::Debug for ErtsProcList<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.iter().map(|plp| plp.pid()))
            .finish()
    }
}

impl<T: Task> Default for ErtsProcList<T> {
    fn default() -> Self {
        Self(raw::ErtsProcList::default())
    }
}

impl<T: Task> ErtsProcList<T> {
    /// `erts_proclist_is_empty`.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The number of elements.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// `erts_proclist_peek_first` / `erts_proclist_peek_next`.
    pub fn iter(&self) -> impl Iterator<Item = &ErtsProcListEntry<T>> + '_ {
        self.0.iter()
    }

    /// `erts_proclist_store_last`.
    pub fn store_last(&mut self, entry: ErtsProcListEntry<T>) {
        self.0.push_last(entry);
    }

    /// `erts_proclist_remove` + `proclist_destroy` of the first element `same` as `p`, or of
    /// every such element when `all`.
    pub fn remove_same(&mut self, p: &Process<T>, all: bool) {
        self.0.remove(|entry| entry.same(p), all);
    }

    /// `erts_proclist_fetch_first`.
    pub fn fetch_first(&mut self) -> Option<ErtsProcListEntry<T>> {
        self.0.pop_first()
    }

    /// Move every element of `other` to the end of this list.
    pub fn append(&mut self, other: &mut Self) {
        self.0.append(&mut other.0);
    }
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
            ErtsProcListU::Pid(p.pid())
        };
        ErtsProcListEntry {
            u,
            started_interval,
        }
    }

    /// `erts_resume_processes(list)`: release one suspend of every process the list still
    /// names (`resume_process` under its STATUS lock), destroying the elements. Returns how
    /// many were resumed.
    // Port of erts/emulator/beam/erl_process.c:9413 (erts_resume_processes), OTP-29.1.1.
    pub fn erts_resume_processes(&self, mut list: ErtsProcList<T>) -> usize {
        let mut nresumed = 0;
        while let Some(plp) = list.fetch_first() {
            let proc = match &plp.u {
                ErtsProcListU::Pid(pid) => self.inner.table.lookup(*pid),
                ErtsProcListU::P(p) => Some(p.clone()),
            };
            if let Some(proc) = proc {
                let mut status = proc.lock_status();
                if plp.same(&proc) {
                    self.inner.resume_process_locked(&proc, &mut status);
                    nresumed += 1;
                }
            }
        }
        nresumed
    }
}
