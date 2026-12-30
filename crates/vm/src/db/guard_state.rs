//! The owner, heir, protection and deletion state of a table behind its guard.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::dbterm;
use super::dbterm::raw_lockless::HashWriter;
use super::hash;
use super::{DB_BUSY, DB_DELETE, DB_PROTECTION, Protection};
use super::{TableReadGuard, TableWriteGuard};
use arinsal_term::Term;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

impl TableWriteGuard<'_> {
    /// `tb->common.status &= ~(DB_PRIVATE|DB_PROTECTED|DB_PUBLIC); tb->common.status |= protection`.
    // Port of erts/emulator/beam/erl_db.c (ets_setopts_2), OTP-29.1.1.
    pub(crate) fn set_protection(&mut self, protection: Protection) {
        let common = self.common();
        common.open_private_lookups();
        common
            .status
            .set((common.status.get() & !DB_PROTECTION) | protection.status_bits());
        common.access_changed();
    }

    /// `tb->common.heir = heir`.
    // Port of erts/emulator/beam/erl_db.c (set_heir, ets_delete_1), OTP-29.1.1.
    pub(crate) fn set_heir_term(&mut self, heir: Term) {
        self.common().heir.set(heir);
    }

    /// `tb->common.heir_started_interval = started_interval`.
    // Port of erts/emulator/beam/erl_db.c (set_heir), OTP-29.1.1.
    pub(crate) fn set_heir_started_interval(&mut self, started_interval: u64) {
        self.common().heir_started_interval.set(started_interval);
    }

    /// `tb->common.heir_data = heir_data`, a non-immediate value first copied into a
    /// `DbTerm` one-tuple of `ERTS_ALC_T_DB_HEIR_DATA` counted on the table. The previous
    /// value was released by `free_heir_data` (or the table is new).
    // Port of erts/emulator/beam/erl_db.c (set_heir), OTP-29.1.1.
    pub(crate) fn set_heir_data(&mut self, heir_data: Term) {
        let heir_data = dbterm::HeirData::new(self.counters(), heir_data);
        drop(self.common().heir_data.replace(heir_data));
    }

    /// Release the heir's gift copy. As erts, only while an heir is named: a gift copied by
    /// `set_heir` for a heir that was not alive (`tb->common.heir = am_none`) is never
    /// released and stays in the table's memory counter (`ets:info(T, memory)` of erl
    /// 29.1.1 shows it).
    // Port of erts/emulator/beam/erl_db.c (free_heir_data), OTP-29.1.1.
    pub fn free_heir_data(&mut self) {
        let common = self.common();
        // `#ifdef DEBUG tb->common.heir_data = am_undefined`: the cell keeps no owner of the
        // released block.
        let undefined =
            dbterm::HeirData::new(self.counters(), Term::atom(arinsal_term::atoms::UNDEFINED));
        let heir_data = common.heir_data.replace(undefined);
        if common.heir.get() != Term::atom(arinsal_term::atoms::NONE) {
            heir_data.free(self.counters());
        } else {
            std::mem::forget(heir_data);
        }
    }

    /// Set `DB_DELETE` before changing ownership or identity.
    // Port of erts/emulator/beam/erl_db.c (ets_delete_1), OTP-29.1.1.
    pub fn mark_deleted(&mut self) {
        let common = self.common();
        common
            .status
            .set((common.status.get() & !(DB_PROTECTION | DB_BUSY)) | DB_DELETE);
        common.continuation_ctx.clear();
    }

    /// Replace the owner while both the table and recipient are locked.
    // Port of erts/emulator/beam/erl_db.c (ets_give_away_3), OTP-29.1.1.
    pub fn set_owner(&mut self, pid: Term) {
        self.common().owner.set(pid);
    }

    /// Remove pseudo-deleted objects of a hash table under its write lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(crate) fn db_unfix_table_hash(&mut self) -> isize {
        let common = self.common();
        let counters = HashWriter::unfixing(common);
        let fixed = &common.fix_count;
        self.hash_mut()
            .unfix(counters, || fixed.load(AtomicOrdering::Acquire) != 0)
    }
}

impl<'a> TableWriteGuard<'a> {
    pub(super) fn hash_resize_state(&self) -> Option<&'a AtomicUsize> {
        self.db_table().hash_resize_state()
    }

    /// Release the backend of an empty table whose name was already in use.
    // Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
    pub(crate) fn db_free_empty_table(&mut self) {
        (self.common().meth.db_free_empty_table)(self)
    }

    /// Continue releasing objects, recreating the backend before restoring access.
    // Port of erts/emulator/beam/erl_db.c (delete_all_objects_continue), OTP-29.1.1.
    pub fn delete_all_objects_continue(&mut self, reds: &mut isize) {
        (self.common().meth.db_delete_all_objects)(self, reds, None)
    }
}

impl TableReadGuard<'_> {
    pub(super) fn hash_resize_state(&self) -> Option<&AtomicUsize> {
        self.db_table().hash_resize_state()
    }

    /// Remove pseudo-deleted objects of a fine-locked hash table under its read lock.
    // Port of erts/emulator/beam/erl_db_hash.c (db_unfix_table_hash), OTP-29.1.1.
    pub(crate) fn db_unfix_table_hash(&self) -> isize {
        hash::HashTableWrite::FineLocked(
            self.hash(),
            HashWriter::unfixing(self.common()),
            self.hash_resize_state(),
        )
        .unfix(|| self.is_fixed())
    }

    /// `IS_HASH_TABLE(tb->common.status) && erts_atomic_read_nob(&tb->hash.fixdel) != NULL`.
    pub(crate) fn has_fixdel(&self) -> bool {
        self.db_table().is_hash_table() && self.hash().has_fixed_deletions()
    }
}
