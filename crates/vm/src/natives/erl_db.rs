//! The ETS BIFs of erl_db.c that are `bif_table[].f` bodies.
//!
//! Each is called with `(c_p, reg, I)` by `call_light_bif_shared`. A value returns in x0, a
//! failure is `BIF_ERROR`. A list insert traps to its own BIF with a magic-binary state.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

mod access;
mod all;
mod fixation;
mod info;
mod insert;
mod match_spec_bifs;
mod select;
mod select_modify;
mod table;
mod traversal;
mod update;
pub(crate) use self::access::{
    ets_delete_2, ets_delete_object_2, ets_lookup_2, ets_lookup_binary_info_2,
    ets_lookup_element_3, ets_lookup_element_4, ets_member_2, ets_raw_first_1, ets_raw_next_2,
    ets_super_user_1, ets_take_2, ets_whereis_1,
};
pub(crate) use self::all::{
    EtsAllYieldData, erts_handle_yielded_ets_all_request, ets_internal_request_all_0,
    scheduled_ets_all_request,
};
pub(crate) use self::fixation::{
    erts_db_execute_free_fixation, ets_safe_fixtable_2, free_fixations_locked,
    proc_cleanup_fixed_table,
};
pub(crate) use self::info::{ets_info_1, ets_info_2};
pub(crate) use self::insert::{ListInsertState, ets_insert_2, ets_insert_new_2};
pub(crate) use self::match_spec_bifs::{
    ets_is_compiled_ms_1, ets_match_spec_compile_1, ets_match_spec_run_r_3, match_spec_test_3,
};
use self::select::ets_select_trap_1;
pub(crate) use self::select::{
    ets_match_1, ets_match_2, ets_match_3, ets_match_object_1, ets_match_object_2,
    ets_match_object_3, ets_reverse_3, ets_select_1, ets_select_2, ets_select_3,
    ets_select_reverse_1, ets_select_reverse_2, ets_select_reverse_3,
};
pub(crate) use self::select_modify::{
    ets_internal_select_delete_2, ets_select_count_2, ets_select_replace_2,
};
use self::table::ets_delete_trap_1;
pub(crate) use self::table::{
    ets_delete_1, ets_give_away_3, ets_internal_delete_all_2, ets_new_2, ets_rename_2,
    ets_setopts_2, scheduled_remove_sched_table, tid_clear,
};
pub(crate) use self::traversal::{
    ets_first_1, ets_first_lookup_1, ets_last_1, ets_last_lookup_1, ets_next_2, ets_next_lookup_2,
    ets_prev_2, ets_prev_lookup_2, ets_slot_2,
};
pub(crate) use self::update::{
    ets_update_counter_3, ets_update_counter_4, ets_update_element_3, ets_update_element_4,
};

use self::select_modify::{ets_count_trap_1, ets_replace_trap_1, ets_select_delete_trap_1};
use crate::db::{DbTable, EtsError};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::Term;

static ETS_DELETE_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static ETS_SELECT_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static ETS_COUNT_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static ETS_SELECT_DELETE_TRAP_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static ETS_REPLACE_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static ETS_INFO_BINARY_EXPORT: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// Initialize the hidden ETS continuation exports and the binary information result export.
// Port of erts/emulator/beam/erl_db.c:4817-4846 (erts_db_init), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &ETS_SELECT_TRAP_EXPORT,
        "ets",
        "select_trap",
        1,
        crate::bif_table::bif!(ets_select_trap_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &ETS_COUNT_TRAP_EXPORT,
        "ets",
        "count_trap",
        1,
        crate::bif_table::bif!(ets_count_trap_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &ETS_SELECT_DELETE_TRAP_EXPORT,
        "ets",
        "select_delete_trap",
        1,
        crate::bif_table::bif!(ets_select_delete_trap_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &ETS_REPLACE_TRAP_EXPORT,
        "ets",
        "replace_trap",
        1,
        crate::bif_table::bif!(ets_replace_trap_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &ETS_DELETE_TRAP_EXPORT,
        "ets",
        "delete_trap",
        1,
        crate::bif_table::bif!(ets_delete_trap_1),
    );
    crate::export::export_put_into(
        &ETS_INFO_BINARY_EXPORT,
        "erts_internal",
        "ets_info_binary",
        1,
    );
}

pub(crate) fn ets_delete_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_DELETE_TRAP_EXPORT.get()
}

pub(crate) fn ets_select_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_SELECT_TRAP_EXPORT.get()
}

pub(crate) fn ets_count_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_COUNT_TRAP_EXPORT.get()
}

pub(crate) fn ets_select_delete_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_SELECT_DELETE_TRAP_EXPORT.get()
}

pub(crate) fn ets_replace_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_REPLACE_TRAP_EXPORT.get()
}

fn ets_info_binary_export() -> &'static arinsal_term::ExportEntry {
    ETS_INFO_BINARY_EXPORT.get()
}

/// `db_bif_fail(p, freason__, bif_ix, NULL)`: `TRAP` is `ERTS_BIF_PREP_TRAP(BIF_TRAP_EXPORT(bif_ix),
/// p, arity)`, any other `freason` is `BIF_ERROR`.
// Port of erts/emulator/beam/erl_db.c (db_bif_fail), OTP-29.1.1.
#[cold]
#[inline(never)]
fn db_bif_fail(c_p: *mut ProcessHeader, freason: u64, bif_ix: usize) -> Term {
    db_bif_fail_exp(c_p, freason, || crate::bif_table::trap_export(bif_ix))
}

/// `db_bif_fail(p, freason__, bif_ix, exp)` with the `exp` of a hidden trap export
/// (`ets_select_continue_exp`, ...).
// Port of erts/emulator/beam/erl_db.c (db_bif_fail), OTP-29.1.1.
#[cold]
#[inline(never)]
fn db_bif_fail_exp(
    c_p: *mut ProcessHeader,
    freason: u64,
    exp: impl FnOnce() -> &'static arinsal_term::ExportEntry,
) -> Term {
    if freason == arinsal_term::exc::TRAP {
        let export = exp();
        let p = &mut crate::CP::bif_p(c_p);
        crate::natives::bif::erts_bif_prep_trap_export(p, export, export.arity() as u8);
    }
    crate::natives::bif::bif_error(c_p, freason)
}

/// `db_lock_kind_t` of erl_db.c (`LCK_READ`, `LCK_WRITE`, `LCK_WRITE_REC`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DbLockKind {
    Read,
    Write,
    WriteRec,
}

/// `db_lock(tb, kind)`.
// Port of erts/emulator/beam/erl_db.c (db_lock), OTP-29.1.1.
#[inline(always)]
fn db_lock(tb: &DbTable, kind: DbLockKind) -> ets::TableGuard<'_> {
    match kind {
        DbLockKind::Read => ets::TableGuard::Read(tb.read()),
        DbLockKind::Write => ets::TableGuard::Write(tb.write()),
        DbLockKind::WriteRec => ets::db_lock_write_rec(tb),
    }
}

/// `db_unlock(tb, kind)`: the unlock of the rwmutex mode `db_lock` took.
// Port of erts/emulator/beam/erl_db.c (db_unlock), OTP-29.1.1.
#[inline(always)]
pub(crate) fn db_unlock(tb: ets::TableGuard<'_>) {
    match tb {
        ets::TableGuard::Read(table) => table.unlock(),
        ets::TableGuard::Write(table) => table.unlock(),
    }
}

/// `db_get_table_aux(p, id, what, kind, 0, freason_p)`: resolve `id`, take the lock `kind`,
/// re-check the name and the access `what`. `None` is NULL: `*freason_p` is the `freason` and
/// `p->fvalue` the extended-info cause.
// Port of erts/emulator/beam/erl_db.c (db_get_table, db_get_table_aux,
// handle_lacking_permission), OTP-29.1.1.
#[inline(always)]
fn db_get_table<'a>(
    p: &mut crate::CP<'_>,
    id: Term,
    what: u32,
    kind: DbLockKind,
    freason_p: &mut u64,
) -> Option<ets::TableGuard<'a>> {
    let (tb, name) = db_find_table(p, id, freason_p)?;
    db_lock_table(p, tb, name, what, kind, freason_p)
}

/// The part of `db_get_table_aux` before the lock: the table of `id`, and the name it was found
/// by.
// Port of erts/emulator/beam/erl_db.c (db_get_table_aux), OTP-29.1.1.
#[inline(always)]
fn db_find_table<'a>(
    p: &mut crate::CP<'_>,
    id: Term,
    freason_p: &mut u64,
) -> Option<(&'a DbTable, Option<arinsal_term::Atom>)> {
    debug_assert_ne!(crate::erts_get_scheduler_id(), 0);
    let (ptr, name) = if let Some(name) = id.as_atom() {
        let Some(ptr) = crate::raw::ets::name_tab_lookup(name) else {
            *freason_p = ets::db_error_freason(p.heap_mut(), EtsError::NoTable);
            return None;
        };
        (ptr, Some(name))
    } else {
        match crate::raw::ets::tid2tab(id) {
            Ok(ptr) => (ptr, None),
            Err(error) => {
                *freason_p = ets::db_error_freason(p.heap_mut(), error);
                return None;
            }
        }
    };
    Some((ptr.table(), name))
}

/// The part of `db_get_table_aux` from the lock on.
// Port of erts/emulator/beam/erl_db.c (db_get_table_aux), OTP-29.1.1.
#[inline(always)]
fn db_lock_table<'a>(
    p: &mut crate::CP<'_>,
    tb: &'a DbTable,
    name: Option<arinsal_term::Atom>,
    what: u32,
    kind: DbLockKind,
    freason_p: &mut u64,
) -> Option<ets::TableGuard<'a>> {
    tb.adapt_hash_locks();
    let guard = db_lock(tb, kind);
    // The name <-> id mapping is re-checked under the lock (ABA of a rename).
    if name.is_some_and(|name| tb.name() != name) {
        db_unlock(guard);
        *freason_p = ets::db_error_freason(p.heap_mut(), EtsError::NoTable);
        return None;
    }
    if !guard.permits_access(what) {
        return handle_lacking_permission(p, tb, guard, what, freason_p);
    }
    Some(guard)
}

/// A table without the access the BIF needs: `DB_BUSY` continues the busy operation and traps,
/// a foreign caller fails with `access` (`id` for a deleted table).
// Port of erts/emulator/beam/erl_db.c (handle_lacking_permission), OTP-29.1.1.
#[cold]
fn handle_lacking_permission<'a>(
    p: &mut crate::CP<'_>,
    tb: &'a DbTable,
    guard: ets::TableGuard<'a>,
    what: u32,
    freason_p: &mut u64,
) -> Option<ets::TableGuard<'a>> {
    match ets::handle_lacking_permission(&guard, p.process(), what) {
        Ok(()) => Some(guard),
        Err(error) => {
            if error == EtsError::Busy {
                ets::handle_busy_table(p, tb, guard);
            } else {
                db_unlock(guard);
            }
            *freason_p = ets::db_error_freason(p.heap_mut(), error);
            None
        }
    }
}

/// `DB_GET_TABLE(TB, TID, WHAT, KIND, BIF_IX, BIF_EXP, PROC)`: `return db_bif_fail(..)` from
/// the calling BIF when `db_get_table` returns NULL.
// Port of erts/emulator/beam/erl_db.c (DB_BIF_GET_TABLE, DB_GET_TABLE), OTP-29.1.1.
macro_rules! db_bif_get_table {
    ($c_p:expr, $p:expr, $tid:expr, $what:expr, $kind:expr, $bif_ix:expr) => {{
        let mut freason__: u64 = 0;
        match db_get_table($p, $tid, $what, $kind, &mut freason__) {
            Some(tb) => tb,
            None => return db_bif_fail($c_p, freason__, $bif_ix),
        }
    }};
}
use db_bif_get_table;

/// `DB_TRAP_GET_TABLE(TB, TID, WHAT, KIND, EXP)`: `return db_bif_fail(.., exp)` from the calling
/// BIF when `db_get_table` returns NULL.
// Port of erts/emulator/beam/erl_db.c (DB_TRAP_GET_TABLE), OTP-29.1.1.
macro_rules! db_trap_get_table {
    ($c_p:expr, $p:expr, $tid:expr, $what:expr, $kind:expr, $exp:expr) => {{
        let mut freason__: u64 = 0;
        match db_get_table($p, $tid, $what, $kind, &mut freason__) {
            Some(tb) => tb,
            None => return db_bif_fail_exp($c_p, freason__, $exp),
        }
    }};
}
use db_trap_get_table;

/// `DB_BIF_GET_TABLE(tb, DB_READ, LCK_READ, bif_ix)` of a lookup of one key. `$lookup` is first
/// tried without the lock (docs/runtime/ets-lock-free-reads.md) and its value returned; the
/// locked table is for every lookup that it could not answer.
macro_rules! db_bif_lookup_table {
    ($c_p:expr, $p:expr, $tid:expr, $bif_ix:expr, |$tb:ident| $lookup:expr) => {{
        let mut freason__: u64 = 0;
        let Some((tb, name)) = db_find_table($p, $tid, &mut freason__) else {
            return db_bif_fail($c_p, freason__, $bif_ix);
        };
        let pid = $p.process().id();
        if let Some(changes) = tb.begin_lockless(pid, name) {
            let $tb = tb;
            if let Some(ret) = $lookup
                && tb.end_lockless(changes)
            {
                return ret;
            }
        }
        match db_lock_table($p, tb, name, DB_READ, DbLockKind::Read, &mut freason__) {
            Some(tb) => tb,
            None => return db_bif_fail($c_p, freason__, $bif_ix),
        }
    }};
}
use db_bif_lookup_table;

// Port of erts/emulator/beam/erl_db.c (ITERATIONS_PER_RED), OTP-29.1.1.
const ITERATIONS_PER_RED: isize = 8;

/// `switch (cret)` of an erl_db.c BIF: `DB_ERROR_NONE` returns `ret`, otherwise the typed
/// `DB_ERROR_*` is the `freason__` of `db_bif_fail`.
#[inline(always)]
fn db_switch_cret(c_p: *mut ProcessHeader, cret: Result<Term, EtsError>, bif_ix: usize) -> Term {
    db_switch_cret_exp(c_p, cret, || crate::bif_table::trap_export(bif_ix))
}

/// `switch (cret)` of a BIF that traps to a hidden export.
#[inline(always)]
fn db_switch_cret_exp(
    c_p: *mut ProcessHeader,
    cret: Result<Term, EtsError>,
    exp: impl FnOnce() -> &'static arinsal_term::ExportEntry,
) -> Term {
    match cret {
        Ok(ret) => ret,
        Err(error) => {
            let freason = ets::db_error_freason(crate::CP::bif_p(c_p).heap_mut(), error);
            db_bif_fail_exp(c_p, freason, exp)
        }
    }
}

// Port of erts/emulator/beam/erl_db.c (ets_update_element_3/4), OTP-29.1.1.

// Port of erts/emulator/beam/erl_db.c (ets_update_counter_3/4), OTP-29.1.1.
