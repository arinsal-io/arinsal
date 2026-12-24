//! Fixation of tables: ets:safe_fixtable and the fixations that a process holds.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::{DbLockKind, db_bif_fail, db_bif_get_table, db_get_table, db_unlock};
use crate::bif_table::bif_args;
use crate::db::{DB_READ, TableWriteGuard, Tid};
use crate::erl_time_sup;
use crate::natives::ets;
use crate::{ErtsSchedulerData, Pid};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term, atoms};
use std::sync::atomic::Ordering as AtomicOrdering;

/// Do a fast fixation of a hash table. Must be matched by a local unfix before releasing the
/// table lock.
// Port of erts/emulator/beam/erl_db.c (local_fix_table), OTP-29.1.1.
#[inline(always)]
pub(crate) fn local_fix_table(tb: &crate::db::TableReadGuard<'_>) {
    tb.common().fix_count.fetch_add(1, AtomicOrdering::AcqRel);
}

// Port of erts/emulator/beam/erl_db.c (local_unfix_table), OTP-29.1.1.
#[inline(always)]
pub(crate) fn local_unfix_table(tb: &crate::db::TableReadGuard<'_>) {
    if tb.common().fix_count.fetch_sub(1, AtomicOrdering::AcqRel) == 1 {
        tb.db_unfix_table_hash();
    }
}

/// `SMP note: table only need to be LCK_READ locked`.
// Port of erts/emulator/beam/erl_db.c (fix_table_locked), OTP-29.1.1.
pub(crate) fn fix_table_locked(p: &mut crate::CP<'_>, tb: &crate::db::TableReadGuard<'_>) {
    use crate::db::raw::DbFixation;
    let common = tb.common();
    let me = ets::c_p_id(p.process());
    let mut state = common.lock_fixation();
    common.fix_count.fetch_add(1, AtomicOrdering::AcqRel);
    if state.fixing_procs.is_empty() {
        crate::erts_proc_sched_data_ref(p.process(), |esdp| {
            state.time.monotonic = erl_time_sup::erts_get_monotonic_time(esdp) as i64;
        })
        .expect("ETS fixation runs on a scheduler");
        state.time.offset = erl_time_sup::erts_get_time_offset();
    } else if let Some(fix) = state.fixing_procs.fixing_procs_rbt_lookup(me) {
        DbFixation::counter_inc(fix);
        return;
    }
    let fix = DbFixation::alloc(common, me);
    state.fixing_procs.fixing_procs_rbt_insert(fix);
    drop(state);

    p.heap_mut()
        .set_flag(arinsal_term::pflags::F_USING_DB, true);

    ets::with_current_fixed_tables(p.process().psd(), |fixations| {
        fixations.fixed_tabs_insert(fix);
    });
}

/// `SMP note: May re-lock table`: `tb` is replaced by the write-locked guard when a table
/// read-locked with `LCK_READ` has to purge pseudo-deleted objects (OTP-8166).
// Port of erts/emulator/beam/erl_db.c (unfix_table_locked), OTP-29.1.1.
pub(crate) fn unfix_table_locked<'a>(
    p: &mut crate::CP<'_>,
    mut tb: ets::TableGuard<'a>,
) -> ets::TableGuard<'a> {
    use crate::db::raw::DbFixation;
    let common = tb.common();
    let me = ets::c_p_id(p.process());
    let mut state = common.lock_fixation();
    if let Some(fix) = state.fixing_procs.fixing_procs_rbt_lookup(me) {
        common.fix_count.fetch_sub(1, AtomicOrdering::AcqRel);
        if DbFixation::counter_dec(fix) == 0 {
            state.fixing_procs.fixing_procs_rbt_delete(fix);
            drop(state);
            ets::with_current_fixed_tables(p.process().psd(), |fixations| {
                fixations.fixed_tabs_delete(fix);
            });
            DbFixation::db_free(common, fix);
        }
    }
    // unlocked:
    if !tb.is_fixed() && tb.has_fixdel() {
        tb = match tb {
            // `*kind_p == LCK_READ && tb->common.is_thread_safe`: a table that is not fine
            // locked, read-locked by `LCK_READ`. Purging needs the write lock.
            ets::TableGuard::Read(read) if common.is_thread_safe.get() => {
                let write = read.unlock_and_write();
                if write.is_busy() || write.is_detached() {
                    return ets::TableGuard::Write(write);
                }
                ets::TableGuard::Write(write)
            }
            tb => tb,
        };
        match &mut tb {
            ets::TableGuard::Read(read) => read.db_unfix_table_hash(),
            ets::TableGuard::Write(write) => write.db_unfix_table_hash(),
        };
    }
    tb
}

/// Auto-release the fixation of an exiting process, whose PSD list entry was already unlinked
/// by `fixed_tabs_delete`. Returns the work done, in reductions.
// Port of erts/emulator/beam/erl_db.c (proc_cleanup_fixed_table), OTP-29.1.1.
pub(crate) fn proc_cleanup_fixed_table(
    fix: std::ptr::NonNull<crate::db::raw::DbFixation>,
) -> usize {
    use crate::db::raw::DbFixation;
    let tid = Tid::from_magic(DbFixation::btid(fix));
    let mut work = 0;
    if let Some(ptr) = crate::raw::ets::btid2tab(&tid) {
        let mut tb = ets::db_lock_write_rec(ptr.table());
        if !tb.is_detached() {
            let common = tb.common();
            {
                let mut state = common.lock_fixation();
                let diff = DbFixation::counter_clear(fix);
                common.fix_count.fetch_sub(diff, AtomicOrdering::AcqRel);
                state.fixing_procs.fixing_procs_rbt_delete(fix);
            }
            if !tb.is_fixed() && tb.db_table().is_hash_table() {
                work += match &mut tb {
                    ets::TableGuard::Read(read) => read.db_unfix_table_hash(),
                    ets::TableGuard::Write(write) => write.db_unfix_table_hash(),
                } as usize;
            }
            DbFixation::mem_update_free(common);
        }
        db_unlock(tb);
    }
    DbFixation::free_detached(fix);
    work + 1
}

/// Remove every table-side fixation of the write-locked, deleted table. A fixation of the
/// calling process is freed here; another process's is left to its `ERTS_PSTT_ETS_FREE_FIXATION`
/// system task (or to its exit cleanup), after the table's memory is accounted for.
// Port of erts/emulator/beam/erl_db.c (free_fixations_locked, free_fixations_op), OTP-29.1.1.
pub(crate) fn free_fixations_locked(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    esdp: &ErtsSchedulerData,
    current: Pid,
    tb: &mut TableWriteGuard<'_>,
) -> usize {
    use crate::db::raw::DbFixation;
    let common = tb.common();
    let mut fixing_procs = std::mem::take(&mut tb.fixation_mut().fixing_procs);
    let mut cnt = 0;
    fixing_procs.fixing_procs_rbt_foreach_destroy(|fix| {
        let diff = DbFixation::counter_clear(fix);
        common.fix_count.fetch_sub(diff, AtomicOrdering::AcqRel);
        let pid =
            Pid::from_term(DbFixation::pid(fix)).expect("DbFixation stores a local process id");
        if pid != current {
            // Fixated by other process. Fake memory stats for table.
            DbFixation::mem_update_free(common);
            crate::signals::erts_schedule_ets_free_fixation(esdp, pid, fix.as_ptr() as usize);
        } else {
            ets::with_current_fixed_tables(psd, |fixations| fixations.fixed_tabs_delete(fix));
            DbFixation::db_free(common, fix);
        }
        cnt += 1;
    });
    debug_assert_eq!(common.fix_count.load(AtomicOrdering::Relaxed), 0);
    cnt
}

/// Release a detached fixation from the target's MAIN-owned fixation list.
// Port of erts/emulator/beam/erl_db.c (erts_db_execute_free_fixation), OTP-29.1.1.
pub(crate) fn erts_db_execute_free_fixation(
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    address: usize,
) -> i32 {
    let fix = std::ptr::NonNull::new(address as *mut crate::db::raw::DbFixation)
        .expect("the free-fixation task carries a DbFixation");
    ets::with_current_fixed_tables(psd, |fixations| fixations.fixed_tabs_delete(fix));
    crate::db::raw::DbFixation::free_detached(fix);
    1
}

/// `ets:safe_fixtable/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_safe_fixtable_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_safe_fixtable_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_SAFE_FIXTABLE_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, how] = bif_args::<2>(reg);
    let kind = if how == Term::atom(atoms::TRUE) {
        DbLockKind::Read
    } else {
        DbLockKind::WriteRec
    };
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_READ, kind, BIF_IX);
    if how == Term::atom(atoms::TRUE) {
        fix_table_locked(p, &tb);
    } else if how == Term::atom(atoms::FALSE) {
        if tb.is_fixed() {
            tb = unfix_table_locked(p, tb);
        }
    } else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    }
    db_unlock(tb);
    Term::atom(atoms::TRUE)
}
