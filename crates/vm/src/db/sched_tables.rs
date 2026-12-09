//! Port of erts/emulator/beam/erl_db.c (scheduler table lists), OTP-29.1.1.

use super::{DbTable, SharedTable, count_external_identities, raw};
use arinsal_term::{Atom, HeapAlloc, Term, TermBuilder};
use std::cell::Cell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `esdp->u.ets_tables`. Only the creating scheduler changes its list.
pub struct SchedulerTables {
    first: raw::TablePointer,
    count: AtomicUsize,
    scheduler_owned: PhantomData<Cell<()>>,
}

impl Default for SchedulerTables {
    // Port of erts/emulator/beam/erl_db.c (erts_ets_sched_spec_data_init), OTP-29.1.1.
    fn default() -> Self {
        Self {
            first: raw::TablePointer::new(),
            count: AtomicUsize::new(0),
            scheduler_owned: PhantomData,
        }
    }
}

/// `ErtsEtsAllYieldData.tab`. The scheduler repairs the cursor when it unlinks a table.
pub struct EtsAllCursor(raw::TablePointer);

impl Default for EtsAllCursor {
    fn default() -> Self {
        Self(raw::TablePointer::new())
    }
}

impl SchedulerTables {
    /// Count this scheduler's linked tables, including removals enqueued from other schedulers.
    pub fn table_count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    // Port of erts/emulator/beam/erl_db.c (save_sched_table), OTP-29.1.1.
    pub(in crate::db) fn save_sched_table(&self, table: &DbTable) {
        self.count.fetch_add(1, Ordering::Relaxed);
        raw::table_inc_refc(table);
        if let Some(first) = self.first.read() {
            let last = first
                .common()
                .all
                .prev()
                .expect("scheduler table list is circular");
            table.common().all.set_prev(Some(last));
            table.common().all.set_next(Some(first));
            last.common().all.set_next(Some(table));
            first.common().all.set_prev(Some(table));
        } else {
            table.common().all.set_prev(Some(table));
            table.common().all.set_next(Some(table));
            self.first.store(Some(table));
        }
    }

    /// Drop the list's table reference, advancing a yielded listing if it points at this entry.
    // Port of erts/emulator/beam/erl_db.c (remove_sched_table), OTP-29.1.1.
    pub fn remove_sched_table(&self, table: &DbTable, cursor: &mut EtsAllCursor) {
        self.unlink_sched_table(table, cursor);
        raw::table_dec_refc(table, 0);
    }

    fn unlink_sched_table(&self, table: &DbTable, cursor: &mut EtsAllCursor) {
        self.count.fetch_sub(1, Ordering::Relaxed);
        let prev = table
            .common()
            .all
            .prev()
            .expect("scheduler table list is circular");
        let next = table
            .common()
            .all
            .next()
            .expect("scheduler table list is circular");
        let first = self
            .first
            .read()
            .expect("the table list contains this table");
        let is_first = std::ptr::eq(first, table);

        if cursor
            .0
            .read()
            .is_some_and(|current| std::ptr::eq(current, table))
        {
            cursor.0.store((!is_first).then_some(prev));
        }

        if std::ptr::eq(next, table) {
            debug_assert!(is_first);
            self.first.store(None);
        } else {
            prev.common().all.set_next(Some(next));
            next.common().all.set_prev(Some(prev));
            if is_first {
                self.first.store(Some(next));
            }
        }
        table.common().all.clear();
    }

    /// Begin `ets_all_reply` at the tail so inserts during a yield do not extend the scan.
    pub fn last(&self) -> EtsAllCursor {
        let cursor = EtsAllCursor::default();
        if let Some(first) = self.first.read() {
            cursor.0.store(first.common().all.prev());
        }
        cursor
    }

    /// Build one slice of the ETS listing on the reply's own heap fragment.
    // Port of erts/emulator/beam/erl_db.c (ets_all_reply), OTP-29.1.1.
    pub fn all_reply<H: HeapAlloc>(
        &self,
        cursor: &mut EtsAllCursor,
        heap: &mut H,
        list: &mut Term,
        yield_count: &mut usize,
    ) -> bool {
        let Some(mut table) = cursor.0.read() else {
            return false;
        };
        let first = self.first.read().expect("cursor points to a linked table");
        loop {
            let shared = SharedTable::from_magic(table.common().btid.clone());
            if shared.is_live() {
                let id = if table.is_named() {
                    Term::atom(table.name())
                } else {
                    shared.to_term(heap)
                };
                *list = TermBuilder::new(heap).cons(id, *list);
            }
            if std::ptr::eq(first, table) {
                return false;
            }
            let prev = table
                .common()
                .all
                .prev()
                .expect("scheduler table list is circular");
            cursor.0.store(Some(prev));
            *yield_count -= 1;
            if *yield_count == 0 {
                return true;
            }
            table = cursor.0.read().expect("previous table is linked");
        }
    }

    /// Visit live tables on the owning scheduler, or while thread progress is blocked.
    // Port of erts/emulator/beam/erl_db.c (erts_db_foreach_table), OTP-29.1.1.
    pub fn foreach_table(&self, mut f: impl FnMut(&DbTable)) {
        let Some(first) = self.first.read() else {
            return;
        };
        let mut table = first;
        loop {
            if SharedTable::from_magic(table.common().btid.clone()).is_live() {
                f(table);
            }
            table = table
                .common()
                .all
                .next()
                .expect("scheduler table list is circular");
            if std::ptr::eq(table, first) {
                break;
            }
        }
    }

    /// Free the ring's tables after the scheduler has stopped executing processes and
    /// auxiliary work, so no owner list or deletion can reach them any more.
    pub fn shutdown(&self) {
        let mut cursor = EtsAllCursor::default();
        while let Some(table) = self.first.read() {
            let shared = SharedTable::from_magic(table.common().btid.clone());
            // A live named table still owns its `meta_name_tab` entry; a deleting one has
            // already removed it. Retire removed bucket vectors through thread progress.
            if shared.is_live() && table.is_named() {
                assert!(raw::remove_named_tab(table.name()));
            }
            shared.clear_table_pointer();
            table.common().owned.clear();
            self.unlink_sched_table(table, &mut cursor);
            raw::free_stopped_table(table);
        }
    }
}

impl Drop for SchedulerTables {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl DbTable {
    /// The referrer id of this table in the node reference table: its name when it is named,
    /// else its tid.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_ets_table), OTP-29.1.1.
    pub(crate) fn reference_owner(&self) -> Result<Atom, super::Tid> {
        if self.is_named() {
            Ok(self.name())
        } else {
            Err(self.common().tid())
        }
    }

    /// Count the external pid, port, and reference terms (`counts`) and the dist entry magic
    /// references (`dists`, by entry address) retained by this table's objects.
    // Port of erts/emulator/beam/erl_db.c (erts_db_foreach_offheap), OTP-29.1.1.
    pub(crate) fn count_external_identities(
        &self,
        counts: &mut HashMap<(Atom, u32), usize>,
        dists: &mut HashMap<usize, usize>,
    ) {
        let table = self.read();
        let keypos = table.keypos();
        let offset = if self.is_tree_table() || self.is_catree_table() {
            super::TREE_DBTERM_OFFSET
        } else {
            super::HASH_DBTERM_OFFSET
        };
        (self.common().meth.db_foreach_offheap)(&table, &mut |object| {
            let _ = object.with_term_for_filter(keypos, offset, |term, _| {
                count_external_identities(term, counts, dists);
                Ok(())
            });
        });
    }
}

/// `erts_db_foreach_table(func, arg, true)`: every live table of every normal scheduler's
/// list, which may be walked only while every managed thread is blocked.
// Port of erts/emulator/beam/erl_db.c (erts_db_foreach_table), OTP-29.1.1.
pub(crate) fn erts_db_foreach_table(mut f: impl FnMut(&DbTable)) {
    debug_assert!(
        arinsal_thr_progress::erts_thr_progress_is_blocking()
            || crate::erl_crash_dump::erts_is_crash_dumping()
    );
    for tables in crate::erl_process::raw::erts_sched_ets_tables() {
        tables.foreach_table(&mut f);
    }
}

/// `func(off_heap)` for the off-heap list of every term a table keeps alive only through a
/// pending thread-progress operation. The caller blocks thread progress.
// Port of erts/emulator/beam/erl_db.c (erts_db_foreach_thr_prgr_offheap), OTP-29.1.1.
// `erts_db_foreach_thr_prgr_offheap_hash` and `..._tree` have empty bodies there.
pub(crate) fn erts_db_foreach_thr_prgr_offheap(func: impl FnMut(usize)) {
    super::catree::erts_db_foreach_thr_prgr_offheap_catree(func);
}
