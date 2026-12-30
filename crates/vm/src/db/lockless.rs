//! The table side of lookups without the table lock (docs/runtime/ets-lock-free-reads.md): when a lookup may skip the lock and how a table is hidden from it.

use super::hash;
use super::{
    DB_PRIVATE, DB_PROTECTED, DB_PROTECTION, DB_PUBLIC, DbTable, DbTableCommon, EtsError,
    LocklessHeap,
};
use arinsal_term::{Atom, ProcessHeapHandle, Term};
use std::sync::atomic::Ordering as AtomicOrdering;

/// Every scheduler can look up without the table lock.
const LOOKUPS_ALL: u16 = 0;

/// Lookups of this table always take the table lock. This and the greater values are no
/// scheduler number, and no lookup runs beside a write.
pub(super) const LOOKUPS_LOCKED: u16 = u16::MAX - 2;

/// A table that has been private since its creation: only its owner looks up, and only its owner
/// writes, so a write never runs beside a lookup.
pub(super) const LOOKUPS_OWNER: u16 = u16::MAX - 1;

/// No lookup without the table lock has been made yet.
pub(in crate::db) const LOOKUPS_NONE: u16 = u16::MAX;

impl DbTable {
    /// Begin a lookup without the table lock, if the process `pid` can do that: the checks of
    /// `db_get_table_aux` hold. What it finds is only valid if [`Self::end_lockless`] is true for
    /// the returned value.
    // Port of erts/emulator/beam/erl_db.c (db_get_table_aux: the access and name checks),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn begin_lockless(&self, pid: Term, name: Option<Atom>) -> Option<u32> {
        let common = self.common();
        if common.lookups.load(AtomicOrdering::Relaxed) == LOOKUPS_LOCKED {
            return None;
        }
        let changes = common.access_changes.load(AtomicOrdering::Acquire);
        if !self.permits_lockless(pid) || name.is_some_and(|name| self.name() != name) {
            return None;
        }
        Some(changes)
    }

    /// Whether the checks of [`Self::begin_lockless`] still held when the lookup was over.
    #[inline(always)]
    pub(crate) fn end_lockless(&self, changes: u32) -> bool {
        std::sync::atomic::fence(AtomicOrdering::Acquire);
        self.common().access_changes.load(AtomicOrdering::Relaxed) == changes
    }

    /// The access check of [`Self::begin_lockless`], and whether this scheduler can look up.
    #[inline(always)]
    fn permits_lockless(&self, pid: Term) -> bool {
        let common = self.common();
        let status = common.status.acquire();
        // Until now writers may have changed and freed rows in place, without a word that a
        // lookup checks. The acquire makes all of that older than the first load of a row.
        let lookups = common.lookups.load(AtomicOrdering::Acquire);
        if lookups != LOOKUPS_ALL
            && lookups != LOOKUPS_OWNER
            && usize::from(lookups) != crate::erts_get_scheduler_id()
        {
            if status & (DB_PUBLIC | DB_PROTECTED) != 0 {
                self.share_lookups();
            }
            return false;
        }
        status & (DB_PUBLIC | DB_PROTECTED) != 0
            || status & DB_PRIVATE != 0 && common.owner.get() == pid
    }

    /// The first lookup from this scheduler: one scheduler looks up without the lock, then all.
    /// The write lock waits for the writers that still assume that no lookup runs beside them.
    /// The one that frees a deleted table holds no lock, so a table without access stays as it is.
    #[cold]
    #[inline(never)]
    pub(super) fn share_lookups(&self) {
        let table = self.write();
        let common = self.common();
        if common.status.get() & DB_PROTECTION != 0 {
            let first = common.lookups.load(AtomicOrdering::Relaxed) == LOOKUPS_NONE;
            let scheduler = crate::erts_get_scheduler_id() as u16;
            common.lookups.store(
                if first { scheduler } else { LOOKUPS_ALL },
                AtomicOrdering::Release,
            );
        }
        table.unlock();
    }

    /// `db_get` of a hash table without a lock; `None` sends the caller to the locked lookup.
    #[inline(always)]
    pub(crate) fn lookup_lockless(&self, key: Term, ret: LocklessHeap<'_>) -> Option<Term> {
        hash::db_get_hash_lockless(self, key, ret)
    }

    /// `db_get_element` of a hash table without a lock.
    #[inline(always)]
    pub(crate) fn lookup_element_lockless(
        &self,
        key: Term,
        ndex: usize,
        ret: &mut ProcessHeapHandle<'_>,
    ) -> Option<Result<Term, EtsError>> {
        hash::db_get_element_hash_lockless(self, key, ndex, ret)
    }

    /// `db_member` of a hash table without a lock.
    #[inline(always)]
    pub(crate) fn member_lockless(&self, key: Term) -> Option<bool> {
        hash::db_member_hash_lockless(self, key)
    }
}

impl DbTableCommon {
    /// Whether a lookup without the table lock can run beside the caller, a writer that holds
    /// the lock.
    #[inline(always)]
    pub(in crate::db) fn lookups_run_beside(&self) -> bool {
        let lookups = self.lookups.load(AtomicOrdering::Relaxed);
        lookups < LOOKUPS_LOCKED
            && (lookups == LOOKUPS_ALL || usize::from(lookups) != crate::erts_get_scheduler_id())
    }

    /// Whether the caller, who holds the lock, is not the owner of a table that only its owner
    /// looks up in, so that such a lookup can run beside it.
    pub(in crate::db) fn owner_looks_up_elsewhere(&self) -> bool {
        self.lookups.load(AtomicOrdering::Relaxed) == LOOKUPS_OWNER
            && !crate::erl_process::sched_data_key::erts_get_scheduler_data_ref()
                .and_then(|esdp| esdp.current_process())
                .is_some_and(|process| process.process().id() == self.owner.get())
    }

    /// Other processes write to a private table from now on, under the table lock: its protection
    /// changes, or a super user got access. A later `private` cannot stop a lookup that has
    /// already begun, so this is for good.
    pub(crate) fn open_private_lookups(&self) {
        if self.lookups.load(AtomicOrdering::Relaxed) == LOOKUPS_OWNER {
            self.lookups.store(LOOKUPS_ALL, AtomicOrdering::Release);
        }
    }

    /// The status or the name was changed under the write lock. What is written to the table
    /// from now on is not returned by a lookup that checked the old ones.
    pub(super) fn access_changed(&self) {
        let changes = self.access_changes.load(AtomicOrdering::Relaxed);
        self.access_changes
            .store(changes.wrapping_add(1), AtomicOrdering::Release);
        // A release store does not order the stores after it.
        std::sync::atomic::fence(AtomicOrdering::Release);
    }

    /// Send lookups to the table lock until the returned status is stored back, also those that
    /// have begun and see a part of what follows. A change of several objects that is atomic to
    /// other processes runs like this; the caller holds the write lock.
    pub(crate) fn hide_from_lookups(&self) -> u32 {
        let status = self.status.get();
        self.status.set(status & !DB_PROTECTION);
        self.access_changed();
        status
    }

    /// End [`Self::hide_from_lookups`].
    pub(crate) fn show_to_lookups(&self, status: u32) {
        self.status.set(status);
    }
}
