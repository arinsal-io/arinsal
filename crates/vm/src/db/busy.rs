//! The busy state of a table: ets:delete_all_objects and a list insert that continue over several calls.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::{DB_BUSY, DB_DELETE, DB_PROTECTION, InsertListCtx, InsertListInfo, PreparedObject};
use super::{TableReadGuard, TableWriteGuard};
use arinsal_term::{MagicBin, Term, atoms};
use std::sync::atomic::Ordering as AtomicOrdering;

impl TableWriteGuard<'_> {
    /// Store one object and return extra reductions spent comparing same-key bag objects.
    // Port of erts/emulator/beam/erl_db_hash.c (db_put_dbterm_hash), OTP-29.1.1.
    pub fn insert_prepared_counted(&mut self, prepared: PreparedObject) -> usize {
        (self.common().meth.db_put_dbterm)(self, prepared)
    }

    /// Whether this table still owns the calling process's list-insert continuation.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
    pub(crate) fn has_insert_continuation(&self, info: &InsertListInfo) -> bool {
        self.common()
            .continuation_ctx
            .get()
            .is_some_and(|ctx| std::ptr::eq(ctx, info))
    }

    pub(super) fn set_busy(&mut self, busy: bool) {
        let common = self.common();
        let status = common.status.get();
        let status = if busy {
            (status & !DB_PROTECTION) | DB_BUSY
        } else {
            (status & !DB_BUSY) | (common.r#type & DB_PROTECTION)
        };
        common.status.set(status);
        if busy {
            common.access_changed();
        }
    }

    /// Make the next caller continue releasing the table's objects.
    // Port of erts/emulator/beam/erl_db.c (ets_internal_delete_all_2), OTP-29.1.1.
    pub fn begin_busy_delete_all(&mut self) {
        self.set_busy(true);
    }

    /// Install the remaining objects of a trapping list insert, which other processes then help
    /// insert. The trapped process retains the result in the same context.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver installs
    // `continuation_ctx`), OTP-29.1.1.
    pub(crate) fn begin_busy_insert_list(
        &mut self,
        pending: std::collections::VecDeque<PreparedObject>,
        member_cursor: Option<usize>,
        destroy_copied: bool,
        owner: MagicBin,
    ) {
        let info = owner
            .downcast_ref::<InsertListInfo>()
            .expect("list insert magic payload");
        info.continuation_state.set(Some(InsertListCtx {
            pending,
            member_cursor,
            destroy_copied,
        }));
        self.set_busy(true);
        self.common().continuation_ctx.install(owner);
    }

    /// Do a slice of the busy operation. `reds` counts down by the work done (a negative value
    /// on return means the slice ran out). Returns whether the table is usable again.
    // Port of erts/emulator/beam/erl_db.c (delete_all_objects_continue) and
    // :2161-2200 (ets_insert_2_list_continuation), OTP-29.1.1.
    pub fn continue_busy(&mut self, reds: &mut isize) -> bool {
        let common = self.common();
        if common.status.get() & (DB_DELETE | DB_BUSY) != DB_BUSY {
            return true;
        }
        let Some(info) = common.continuation_ctx.get() else {
            self.delete_all_objects_continue(reds);
            if *reds >= 0 {
                self.set_busy(false);
            }
            return *reds >= 0;
        };
        let mut ctx = info.continuation_state.take().expect("busy insert state");
        const ITERATIONS_PER_RED: isize = 8;
        let mut loops = (*reds).max(0) * ITERATIONS_PER_RED;
        if let Some(mut index) = ctx.member_cursor {
            while index < ctx.pending.len() {
                loops -= 1;
                if loops <= 0 {
                    ctx.member_cursor = Some(index);
                    *reds = loops / ITERATIONS_PER_RED;
                    info.continuation_state.set(Some(ctx));
                    return false;
                }
                if self.member_prepared(&ctx.pending[index]) {
                    ctx.member_cursor = None;
                    ctx.destroy_copied = true;
                    break;
                }
                index += 1;
            }
            if index == ctx.pending.len() {
                ctx.member_cursor = None;
            }
        }
        if ctx.destroy_copied {
            while !ctx.pending.is_empty() {
                loops -= 1;
                if loops <= 0 {
                    *reds = loops / ITERATIONS_PER_RED;
                    info.continuation_state.set(Some(ctx));
                    return false;
                }
                drop(ctx.pending.pop_front());
            }
            *reds = loops / ITERATIONS_PER_RED;
            info.return_value.store(
                Term::atom(atoms::FALSE).tagged_word(),
                AtomicOrdering::Release,
            );
            common.continuation_ctx.clear();
            self.set_busy(false);
            return true;
        }
        while !ctx.pending.is_empty() {
            loops -= 1;
            if loops <= 0 {
                *reds = loops / ITERATIONS_PER_RED;
                info.continuation_state.set(Some(ctx));
                return false;
            }
            let prepared = ctx.pending.pop_front().unwrap();
            let extra_reds = self.insert_prepared_counted(prepared);
            loops -= 1 + extra_reds as isize;
            if loops <= 0 {
                *reds = loops / ITERATIONS_PER_RED;
                info.continuation_state.set(Some(ctx));
                return false;
            }
        }
        *reds = loops / ITERATIONS_PER_RED;
        info.return_value.store(
            Term::atom(atoms::TRUE).tagged_word(),
            AtomicOrdering::Release,
        );
        common.continuation_ctx.clear();
        self.set_busy(false);
        true
    }

    /// Insert prepared objects in order while `loops` lasts.
    pub fn insert_prepared_batch(
        &mut self,
        pending: &mut std::collections::VecDeque<PreparedObject>,
        loops: &mut isize,
    ) {
        while !pending.is_empty() {
            // YCF consumes the loop reduction before removing the next dbterm.
            *loops -= 1;
            if *loops <= 0 {
                return;
            }
            let prepared = pending.pop_front().unwrap();
            let extra_reds = self.insert_prepared_counted(prepared);
            // db_put_dbterm starts with one consumed reduction. Hash bags add one for each
            // same-key object compared before the match or end of its key run.
            *loops -= 1 + extra_reds as isize;
            if *loops <= 0 {
                return;
            }
        }
    }

    /// Release copied list objects while charging the yieldable destroy loop.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_destroy_copied_dbterms), OTP-29.1.1.
    pub fn destroy_prepared_batch(
        &mut self,
        pending: &mut std::collections::VecDeque<PreparedObject>,
        loops: &mut isize,
    ) {
        while !pending.is_empty() {
            *loops -= 1;
            if *loops <= 0 {
                return;
            }
            drop(pending.pop_front());
        }
    }
}

impl TableReadGuard<'_> {
    /// Whether another operation must finish before this table may be used.
    pub fn is_busy(&self) -> bool {
        self.common().status.get() & DB_BUSY != 0
    }

    /// Look up one already prepared key without copying the object.
    // Port of erts/emulator/beam/erl_db.c (ets_insert_new_2_dbterm_list_has_member), OTP-29.1.1.
    pub fn member_prepared(&self, prepared: &PreparedObject) -> bool {
        (self.common().meth.db_member)(self, prepared.stored.key(self.keypos()))
    }
}
