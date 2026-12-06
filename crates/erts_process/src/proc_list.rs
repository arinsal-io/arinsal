//! `ErtsProcList`: lists of processes waiting on something (a busy port, a busy distribution
//! entry, a multi-scheduling block), resumed later through the element that names the process.
//! The list lives below the process struct, as erl_process.h declares it for io.c, dist.c and
//! erl_process.c alike; the element's `u.p` is the process type of the owner of the list.
// Port of erts/emulator/beam/erl_process.h (`ErtsProcList`, `erts_proclist_store_last`,
// `erts_proclist_remove`, `erts_proclist_fetch_first`, `erts_proclist_is_empty`) and
// erl_process.c (`proclist_copy`), OTP-29.1.1.

mod raw;

use std::ptr::NonNull;

/// `ErtsProcList.u`: the pid of a process still in the process table, or the process itself
/// once it is FREE (it left the table, so a pid lookup cannot reach it any more).
// Port of erts/emulator/beam/erl_process.h (`union { Eterm pid; Process *p; } u`), OTP-29.1.1.
pub enum ErtsProcListU<P> {
    /// `u.pid`: the pid's data word.
    Pid(u64),
    /// `u.p`.
    P(P),
}

/// One `ErtsProcList` element.
// Port of erts/emulator/beam/erl_process.h (`struct ErtsProcList_`), OTP-29.1.1.
pub struct ErtsProcListEntry<P> {
    /// `u`.
    pub u: ErtsProcListU<P>,
    /// `started_interval`.
    pub started_interval: u64,
}

impl<P> ErtsProcListEntry<P> {
    /// The same element with `u.p` turned into another representation of the process.
    pub fn map_p<Q>(self, f: impl FnOnce(P) -> Q) -> ErtsProcListEntry<Q> {
        let u = match self.u {
            ErtsProcListU::Pid(pid) => ErtsProcListU::Pid(pid),
            ErtsProcListU::P(p) => ErtsProcListU::P(f(p)),
        };
        ErtsProcListEntry {
            u,
            started_interval: self.started_interval,
        }
    }
}

impl<P: Clone> ErtsProcListEntry<P> {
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
}

/// `Process *` held by a list whose owner sits below the process struct (`prt->suspended`):
/// the address of a process reference, given back to the process code that resumes it.
pub struct ProcPtr(NonNull<()>);

// SAFETY: it is the bare address of a process struct, which is `Send + Sync`; this crate never
// dereferences it.
unsafe impl Send for ProcPtr {}

impl ProcPtr {
    /// Wrap a process address.
    pub fn new(process: NonNull<()>) -> Self {
        Self(process)
    }

    /// The process address, still held by this value.
    pub fn as_ptr(&self) -> *mut () {
        self.0.as_ptr()
    }

    /// The process address.
    pub fn into_raw(self) -> NonNull<()> {
        self.0
    }
}

/// An `ErtsProcList`, owned by the structure the processes wait on.
pub struct ErtsProcList<P>(raw::ErtsProcList<ErtsProcListEntry<P>>);

impl<P> Default for ErtsProcList<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P> ErtsProcList<P> {
    /// An empty list (`NULL`), usable in a static initializer.
    pub const fn new() -> Self {
        Self(raw::ErtsProcList::new())
    }

    /// `erts_proclist_is_empty`.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `erts_proclist_peek_first` / `erts_proclist_peek_next`.
    pub fn iter(&self) -> impl Iterator<Item = &ErtsProcListEntry<P>> + '_ {
        self.0.iter()
    }

    /// `erts_proclist_store_last`.
    pub fn store_last(&mut self, entry: ErtsProcListEntry<P>) {
        self.0.push_last(entry);
    }

    /// `erts_proclist_remove` + `proclist_destroy` of the first element `same` accepts, or of
    /// every such element when `all`.
    pub fn remove(&mut self, same: impl FnMut(&ErtsProcListEntry<P>) -> bool, all: bool) {
        self.0.remove(same, all);
    }

    /// `erts_proclist_fetch_first`.
    pub fn fetch_first(&mut self) -> Option<ErtsProcListEntry<P>> {
        self.0.pop_first()
    }

    /// Move every element of `other` to the end of this list.
    pub fn append(&mut self, other: &mut Self) {
        self.0.append(&mut other.0);
    }

    /// `erts_proclist_fetch(&list)`: take the whole list, leaving it empty.
    pub fn fetch(&mut self) -> Self {
        std::mem::take(self)
    }
}

impl<P> std::fmt::Debug for ErtsProcList<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.iter().map(|plp| match plp.u {
                ErtsProcListU::Pid(pid) => Some(pid),
                ErtsProcListU::P(_) => None,
            }))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{ErtsProcList, ErtsProcListEntry, ErtsProcListU};

    fn entry(pid: u64) -> ErtsProcListEntry<()> {
        ErtsProcListEntry {
            u: ErtsProcListU::Pid(pid),
            started_interval: 0,
        }
    }

    fn pids(list: &ErtsProcList<()>) -> Vec<u64> {
        list.iter()
            .map(|plp| match plp.u {
                ErtsProcListU::Pid(pid) => pid,
                ErtsProcListU::P(()) => u64::MAX,
            })
            .collect()
    }

    fn is_pid(pid: u64) -> impl FnMut(&ErtsProcListEntry<()>) -> bool {
        move |plp| matches!(plp.u, ErtsProcListU::Pid(p) if p == pid)
    }

    #[test]
    fn ring_store_fetch_remove_append() {
        let mut list = ErtsProcList::default();
        assert!(list.is_empty());
        for pid in [1, 2, 3, 2, 4] {
            list.store_last(entry(pid));
        }
        assert_eq!(pids(&list), [1, 2, 3, 2, 4]);
        list.remove(is_pid(2), false);
        assert_eq!(pids(&list), [1, 3, 2, 4]);
        list.store_last(entry(2));
        list.remove(is_pid(2), true);
        assert_eq!(pids(&list), [1, 3, 4]);
        list.remove(is_pid(1), true);
        list.remove(is_pid(4), true);
        assert_eq!(pids(&list), [3]);
        let mut other = ErtsProcList::default();
        other.store_last(entry(5));
        other.store_last(entry(6));
        list.append(&mut other);
        assert!(other.is_empty());
        assert_eq!(pids(&list), [3, 5, 6]);
        let mut fetched = list.fetch();
        assert!(list.is_empty());
        assert!(matches!(
            fetched.fetch_first().map(|e| e.u),
            Some(ErtsProcListU::Pid(3))
        ));
        fetched.remove(is_pid(5), true);
        fetched.remove(is_pid(6), true);
        assert!(fetched.is_empty());
        assert!(fetched.fetch_first().is_none());
        list.append(&mut fetched);
        assert!(list.is_empty());
        fetched.store_last(entry(7));
        list.append(&mut fetched);
        assert_eq!(pids(&list), [7]);
    }
}
