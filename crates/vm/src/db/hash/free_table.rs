//! Deleting every object and freeing the table in steps limited by reductions.
//! Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash, db_delete_all_objects_hash), OTP-29.1.1.

use super::HashStorage;
use crate::db::EtsError;
use crate::db::dbterm::raw_lockless::HashWriter;
use crate::db::raw::hash_table::{EXT_SEGSZ as EXT_SEGMENT, HashLocks, RESIZE_NORMAL};
use arinsal_term::Term;
use arinsal_term::{ProcessHeapHandle, TermBuilder};
use std::sync::atomic::{AtomicUsize, Ordering};

// Port of erts/emulator/beam/erl_db_hash.c
// (db_delete_all_objects_get_nitems_from_holder_hash), OTP-29.1.1.
pub(in crate::db) fn db_delete_all_objects_get_nitems_from_holder_hash(
    nitems_holder: Term,
    _ret: &mut ProcessHeapHandle<'_>,
) -> Result<Term, EtsError> {
    Ok(nitems_holder)
}

// Port of erts/emulator/beam/erl_db_hash.c (db_free_empty_table_hash), OTP-29.1.1.
pub(in crate::db) fn db_free_empty_table_hash(tb: &mut crate::db::TableWriteGuard<'_>) {
    debug_assert_eq!(tb.hash().count_items_exclusive(&tb.common().counters), 0);
    loop {
        let mut reds = isize::MAX;
        db_free_table_continue_hash(tb, &mut reds);
        if reds >= 0 {
            break;
        }
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
pub(in crate::db) fn db_free_table_continue_hash(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
) {
    let counters = HashWriter::new(tb.common());
    tb.hash_mut().free_table_continue(counters, reds);
    if *reds >= 0 {
        crate::db::debug_assert_table_memory(tb, &[0]);
    }
}

// Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash), OTP-29.1.1.
pub(in crate::db) fn db_delete_all_objects_hash(
    tb: &mut crate::db::TableWriteGuard<'_>,
    reds: &mut isize,
    nitems_holder_wb: Option<(&mut ProcessHeapHandle<'_>, &mut Term)>,
) {
    let counters = HashWriter::new(tb.common());
    if let Some((p, holder)) = nitems_holder_wb {
        let nitems = tb.hash().count_items_exclusive(&counters);
        *holder = TermBuilder::new(p).int_from_i128(nitems as i128);
    }
    let fixed = tb.is_fixed();
    let r#type = tb.common().r#type;
    let resize_state = tb.hash_resize_state();
    tb.hash_mut()
        .delete_all_objects_continue(counters, reds, fixed, r#type, resize_state);
}

impl HashStorage {
    // Port of erts/emulator/beam/erl_db_hash.c (db_free_table_continue_hash), OTP-29.1.1.
    ///
    /// The section stays open until `delete_all_objects_continue` has made the table again, and
    /// for ever when the table is deleted.
    pub(in crate::db) fn free_table_continue(
        &mut self,
        counters: HashWriter<'_>,
        reds: &mut isize,
    ) {
        if !self.sections.is_open() {
            self.sections.open();
        }
        let mut fixdel = self.fixdel.detach(&counters);
        while fixdel.pop_head().is_some() {
            *reds -= 1;
            if *reds < 0 {
                self.fixdel.restore(fixdel);
                return;
            }
        }
        loop {
            let nslots = self.nslots.load(Ordering::Relaxed);
            if nslots == 0 {
                break;
            }
            let nactive = self.nactive.load(Ordering::Relaxed);
            let (slots, records) = self.segtab.free_seg(nslots, nactive, counters);
            self.set_nslots(&counters, nslots - slots);
            *reds -= (EXT_SEGMENT / 64) as isize + records;
            if *reds < 0 {
                return;
            }
        }
        std::mem::replace(&mut self.locks, HashLocks::none()).free(&counters);
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_delete_all_objects_hash), OTP-29.1.1.
    pub(in crate::db) fn delete_all_objects_continue(
        &mut self,
        counters: HashWriter<'_>,
        reds: &mut isize,
        fixed: bool,
        r#type: u32,
        resize_state: Option<&AtomicUsize>,
    ) {
        if fixed {
            const LOOPS_PER_REDUCTION: isize = 8;
            let mut loops = (*reds).max(0) * LOOPS_PER_REDUCTION;
            *reds = if self.mark_deleted_from(&counters, &mut loops) {
                loops.max(0) / LOOPS_PER_REDUCTION
            } else {
                -1
            };
            return;
        }
        self.free_table_continue(counters, reds);
        if *reds >= 0 {
            let nlocks = self.lock_count();
            self.db_create_hash(&counters, r#type, nlocks);
            self.reset_nitems(&counters);
            if let Some(state) = resize_state {
                state.store(RESIZE_NORMAL, Ordering::Relaxed);
            }
            self.sections.close();
        }
    }
}
