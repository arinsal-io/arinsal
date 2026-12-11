//! The ETS BIFs of erl_db.c that are `bif_table[].f` bodies.
//!
//! Each is called with `(c_p, reg, I)` by `call_light_bif_shared`. A value returns in x0, a
//! failure is `BIF_ERROR`. A list insert traps to its own BIF with a magic-binary state.
// Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use crate::ERTS_PROC_LOCK_MAIN;
use crate::bif_table::bif_args;
use crate::db::IterSafety;
use crate::db::match_spec::{MatchDialect, MatchProgram};
use crate::db::{
    DB_INFO, DB_READ, DB_WRITE, DbTable, EtsError, Heir, HeirUpdate, InsertListInfo, Protection,
    TableOptions, TableType, TableWriteGuard, Tid, WriteConcurrency,
};
use crate::erl_time_sup;
use crate::natives::ets;
use crate::proc_create::EtsInsert;
use crate::{ErtsSchedulerData, Pid};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, MagicBin, Term, TermBuilder, TermKind, atoms};
use std::sync::atomic::Ordering as AtomicOrdering;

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
fn db_bif_fail(c_p: *mut ProcessHeader, reg: *mut Term, freason: u64, bif_ix: usize) -> Term {
    db_bif_fail_exp(c_p, reg, freason, || crate::bif_table::trap_export(bif_ix))
}

/// `db_bif_fail(p, freason__, bif_ix, exp)` with the `exp` of a hidden trap export
/// (`ets_select_continue_exp`, ...).
// Port of erts/emulator/beam/erl_db.c (db_bif_fail), OTP-29.1.1.
#[cold]
#[inline(never)]
fn db_bif_fail_exp(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    freason: u64,
    exp: impl FnOnce() -> &'static arinsal_term::ExportEntry,
) -> Term {
    if freason == arinsal_term::exc::TRAP {
        return db_bif_fail_trap(c_p, reg, exp());
    }
    crate::native_hooks::from_raw(crate::natives::bif::bif_error(c_p, freason))
}

/// `db_bif_fail` with `freason == TRAP`: `ERTS_BIF_PREP_TRAP(BIF_TRAP_EXPORT(bix), p, arity)`.
/// The BIF retries itself with the arguments it was called with, still in `reg`.
// Port of erts/emulator/beam/erl_db.c:102-115 (db_bif_fail), OTP-29.1.1.
#[cold]
#[inline(never)]
fn db_bif_fail_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    export: &'static arinsal_term::ExportEntry,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    // BIF_TRAP_EXPORT(bix) takes the BIF's own `arity` argument registers.
    crate::native_hooks::from_raw(match export.arity() {
        1 => crate::natives::bif::bif_trap_export(p, export, &bif_args::<1>(reg)),
        2 => crate::natives::bif::bif_trap_export(p, export, &bif_args::<2>(reg)),
        3 => crate::natives::bif::bif_trap_export(p, export, &bif_args::<3>(reg)),
        4 => crate::natives::bif::bif_trap_export(p, export, &bif_args::<4>(reg)),
        arity => unreachable!("ETS BIF of arity {arity}"),
    })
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
    let tb = ptr.table();
    tb.adapt_hash_locks();
    let guard = db_lock(tb, kind);
    // The name <-> id mapping is re-checked under the lock (ABA of a rename).
    if name.is_some_and(|name| tb.name() != name) {
        db_unlock(guard);
        *freason_p = ets::db_error_freason(p.heap_mut(), EtsError::NoTable);
        return None;
    }
    if !guard.permits_access(what) {
        return handle_lacking_permission(p, tb, guard, freason_p);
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
    freason_p: &mut u64,
) -> Option<ets::TableGuard<'a>> {
    match ets::handle_lacking_permission(&guard, p.process()) {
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
    ($c_p:expr, $reg:expr, $p:expr, $tid:expr, $what:expr, $kind:expr, $bif_ix:expr) => {{
        let mut freason__: u64 = 0;
        match db_get_table($p, $tid, $what, $kind, &mut freason__) {
            Some(tb) => tb,
            None => return db_bif_fail($c_p, $reg, freason__, $bif_ix),
        }
    }};
}

/// `DB_TRAP_GET_TABLE(TB, TID, WHAT, KIND, EXP)`: `return db_bif_fail(.., exp)` from the calling
/// BIF when `db_get_table` returns NULL.
// Port of erts/emulator/beam/erl_db.c (DB_TRAP_GET_TABLE), OTP-29.1.1.
macro_rules! db_trap_get_table {
    ($c_p:expr, $reg:expr, $p:expr, $tid:expr, $what:expr, $kind:expr, $exp:expr) => {{
        let mut freason__: u64 = 0;
        match db_get_table($p, $tid, $what, $kind, &mut freason__) {
            Some(tb) => tb,
            None => return db_bif_fail_exp($c_p, $reg, freason__, $exp),
        }
    }};
}

// Port of erts/emulator/beam/erl_db.c (ITERATIONS_PER_RED), OTP-29.1.1.
const ITERATIONS_PER_RED: isize = 8;

/// `BIF_RET(ret)`.
#[inline(always)]
fn bif_ret(ret: Term) -> u64 {
    crate::native_hooks::raw(ret)
}

/// `switch (cret)` of an erl_db.c BIF: `DB_ERROR_NONE` returns `ret`, otherwise the typed
/// `DB_ERROR_*` is the `freason__` of `db_bif_fail`.
#[inline(always)]
fn db_switch_cret(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    cret: Result<Term, EtsError>,
    bif_ix: usize,
) -> u64 {
    db_switch_cret_exp(c_p, reg, cret, || crate::bif_table::trap_export(bif_ix))
}

/// `switch (cret)` of a BIF that traps to a hidden export.
#[inline(always)]
fn db_switch_cret_exp(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    cret: Result<Term, EtsError>,
    exp: impl FnOnce() -> &'static arinsal_term::ExportEntry,
) -> u64 {
    match cret {
        Ok(ret) => bif_ret(ret),
        Err(error) => {
            let freason = ets::db_error_freason(crate::CP::bif_p(c_p).heap_mut(), error);
            db_bif_fail_exp(c_p, reg, freason, exp).tagged_word()
        }
    }
}

/// `ets:insert/2` and `ets:insert_new/2` with a list of two or more objects.
///
/// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list, ets_insert_2_list_driver),
/// OTP-29.1.1. A list that fits the reductions left and is not for a bag goes in directly. Any
/// other list is first copied into table form without the table lock, then locked in and
/// inserted a slice at a time; when it does not finish, the rest is installed in the table, which
/// turns busy so that every other user helps and this process collects the result.
fn insert_list(
    p: &mut crate::CP<'_>,
    insert_new: bool,
    target: Term,
    objects: Term,
    state: Option<&MagicBin>,
) -> Result<ListInsert, EtsError> {
    let initial = p.heap().abi.fcalls.max(0) as isize;
    let mut loops = initial * ITERATIONS_PER_RED;
    let done = |p: &mut crate::CP<'_>, loops: isize, yes: bool| {
        let used = (initial * ITERATIONS_PER_RED - loops) / ITERATIONS_PER_RED;
        crate::natives::bif::bump_reds(p, used.clamp(0, i32::MAX as isize) as i32);
        Ok(ListInsert::Value(ets::boolean_term(yes)))
    };
    let ListInsertState {
        btid,
        table_type,
        compressed,
        keypos,
        progress,
    } = match state {
        Some(state) => state
            .downcast_ref::<InsertListInfo>()
            .expect("list insert magic payload")
            .local
            .take()
            .expect("trapped list insert state"),
        // DB_READ_TBL_STRUCT / LCK_NOLOCK_ACCESS: keep btid and the object-copy inputs for
        // the check and copy phases, which may yield before taking the table lock.
        None => {
            let tb = db_get_table_struct(target)?;
            ListInsertState {
                btid: tb.tid(),
                table_type: tb.table_type(),
                compressed: tb.is_compressed(),
                keypos: tb.keypos(),
                progress: EtsInsert::Check {
                    cursor: objects,
                    count: 0,
                },
            }
        }
    };
    let save_state = |btid, progress| {
        // Port of erl_db.c (ets_insert_2_list_driver): make the trap binary once.
        let owner = state.cloned().unwrap_or_else(|| {
            MagicBin::with_erts_payload_size_and_refn(
                InsertListInfo::new(objects),
                ERTS_LIST_STATE_SIZE,
                crate::unique::next_ref_words(),
            )
        });
        let info = owner
            .downcast_ref::<InsertListInfo>()
            .expect("list insert magic payload");
        info.local.set(Some(ListInsertState {
            btid,
            table_type,
            compressed,
            keypos,
            progress,
        }));
        owner
    };
    let trap = |btid, progress| Ok(ListInsert::Trap(save_state(btid, progress)));
    let (mut cursor, mut checked, prepared) = match progress {
        EtsInsert::Check { cursor, count } => (cursor, count, None),
        EtsInsert::Copy { cursor, prepared } => (cursor, 0, Some(prepared)),
        EtsInsert::Global => {
            let info = state
                .and_then(|owner| owner.downcast_ref::<InsertListInfo>())
                .expect("global list insert retains its magic payload");
            let pending = crate::raw::ets::btid2tab(&btid).map(|table| {
                table.with(|shared| {
                    let mut table = shared.write();
                    table.has_insert_continuation(info) && !ets::continue_busy_table(p, &mut table)
                })
            });
            if pending == Some(true) {
                return trap(btid, EtsInsert::Global);
            }
            // A helper may have completed the insert before the table was deleted.
            let result = info.return_value.load(AtomicOrdering::Acquire);
            if result == Term::NON_VALUE.tagged_word() {
                return Err(EtsError::BadArgCause(arinsal_term::atoms::ID));
            }
            return Ok(ListInsert::Value(ets::boolean_term(
                result == ets::boolean_term(true).tagged_word(),
            )));
        }
    };
    let check_failure =
        |p: &mut crate::CP<'_>, btid, cursor: Term, count: usize| match ets_insert_2_list_lock_tbl(
            p, &btid, target,
        ) {
            Ok(tb) => {
                tb.unlock();
                Err(EtsError::BadArg)
            }
            Err(EtsError::Busy) => trap(btid, EtsInsert::Check { cursor, count }),
            Err(error) => Err(error),
        };
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_check), OTP-29.1.1: the
    // check pass advances a saved list cursor, so a trap never rescans its prefix.
    if prepared.is_none() {
        while let Some((object, tail)) = ets::list_next(cursor) {
            // YCF consumes the automatic loop reduction before entering its body and yields
            // at that point when the counter reaches zero.
            loops -= 1;
            if loops <= 0 {
                return trap(
                    btid,
                    EtsInsert::Check {
                        cursor,
                        count: checked,
                    },
                );
            }
            if DbTable::check_object(keypos, object).is_err() {
                return check_failure(p, btid, cursor, checked);
            }
            cursor = tail;
            checked += 1;
        }
        if cursor != Term::NIL {
            return check_failure(p, btid, cursor, checked);
        }
    }
    if prepared.is_none()
        && table_type != TableType::Bag
        && table_type != TableType::DuplicateBag
        // Port of erts/emulator/beam/erl_db.c (can_insert_without_yield), OTP-29.1.1.
        && checked as isize <= loops
    {
        // Enough reductions to insert straight from the heap.
        let table = match ets_insert_2_list_lock_tbl(p, &btid, target) {
            Ok(table) => table,
            Err(EtsError::Busy) => {
                return trap(
                    btid,
                    EtsInsert::Check {
                        cursor,
                        count: checked,
                    },
                );
            }
            Err(error) => return Err(error),
        };
        // A failure leaves through `?`, where the guard's drop is `db_unlock`.
        let mut yes = true;
        if insert_new {
            let mut check_cursor = objects;
            while let Some((object, tail)) = ets::list_next(check_cursor) {
                loops -= 1;
                if table.member_object(object)? {
                    yes = false;
                    break;
                }
                check_cursor = tail;
            }
        }
        let mut tb = ets::TableGuard::Write(table);
        if yes {
            // ets_insert_2_list_from_p_heap: db_put straight from the heap, so an object whose key
            // is in the table overwrites the stored one in place.
            let mut insert_cursor = objects;
            while let Some((object, tail)) = ets::list_next(insert_cursor) {
                // One iteration, then `YCF_CONSUME_REDS(consumed_reds)`: 1, plus one per object
                // a bag's key chain walk passes.
                loops -= 1;
                let mut consumed_reds = 1;
                (tb.common().meth.db_put)(&mut tb, object, false, &mut consumed_reds)?;
                loops -= consumed_reds;
                insert_cursor = tail;
            }
        }
        db_unlock(tb);
        return done(p, loops, yes);
    }
    // erts keeps the table identity alive while copying but releases the global table registry
    // lock. A concurrent delete must be able to detach the table during this yielding phase.
    // Copy the list into table form so that other processes can help.
    let mut prepared = prepared.unwrap_or_else(|| Vec::with_capacity(checked.min(1 << 20)));
    if cursor == Term::NIL && prepared.is_empty() {
        cursor = objects;
    }
    while let Some((object, tail)) = ets::list_next(cursor) {
        // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_copy_term_list): the
        // generated loop yields before copying the current object when this consumes the slice.
        loops -= 1;
        if loops <= 0 {
            return trap(btid, EtsInsert::Copy { cursor, prepared });
        }
        let object = DbTable::prepare_object(table_type, compressed, keypos, object)?;
        prepared.push(object);
        cursor = tail;
    }
    let mut table = match ets_insert_2_list_lock_tbl(p, &btid, target) {
        Ok(table) => table,
        Err(EtsError::Busy) => return trap(btid, EtsInsert::Copy { cursor, prepared }),
        Err(error) => return Err(error),
    };
    let mut member_cursor = None;
    let mut destroy_copied = false;
    if insert_new {
        for (index, object) in prepared.iter().enumerate() {
            // ets_insert_new_2_dbterm_list_has_member consumes one iteration per object.
            loops -= 1;
            if loops <= 0 {
                member_cursor = Some(index);
                break;
            }
            if table.member_prepared(object) {
                destroy_copied = true;
                break;
            }
        }
    }
    let mut pending = std::collections::VecDeque::from(std::mem::take(&mut prepared));
    if destroy_copied {
        // ets_insert_2_list_destroy_copied_dbterms can yield while releasing the copies.
        table.destroy_prepared_batch(&mut pending, &mut loops);
    } else if member_cursor.is_none() {
        table.insert_prepared_batch(&mut pending, &mut loops);
    }
    if pending.is_empty() && loops > 0 {
        table.unlock();
        return done(p, loops, !destroy_copied);
    }
    let owner = save_state(btid.clone(), EtsInsert::Global);
    table.begin_busy_insert_list(pending, member_cursor, destroy_copied, owner.clone());
    table.unlock();
    Ok(ListInsert::Trap(owner))
}

/// `db_get_table(.., DB_READ_TBL_STRUCT, LCK_NOLOCK)`: the table the id names, without its lock.
// Port of erts/emulator/beam/erl_db.c (db_get_table_aux), OTP-29.1.1.
fn db_get_table_struct<'a>(target: Term) -> Result<&'a DbTable, EtsError> {
    let (ptr, name) = if let Some(name) = target.as_atom() {
        let ptr = crate::raw::ets::name_tab_lookup(name).ok_or(EtsError::NoTable)?;
        (ptr, Some(name))
    } else {
        (crate::raw::ets::tid2tab(target)?, None)
    };
    let tb = ptr.table();
    if name.is_some_and(|name| tb.name() != name) {
        return Err(EtsError::NoTable);
    }
    Ok(tb)
}

/// `db_get_table_or_fail_return(btid, DB_WRITE, LCK_WRITE, bif_ix, p)` and the rename check of
/// `ets_insert_2_list_lock_tbl`: `Err(Busy)` is `p->freason == TRAP`, where the driver yields.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_lock_tbl, db_get_table_or_fail_return,
// handle_lacking_permission), OTP-29.1.1.
fn ets_insert_2_list_lock_tbl<'a>(
    p: &mut crate::CP<'_>,
    btid: &Tid,
    target: Term,
) -> Result<TableWriteGuard<'a>, EtsError> {
    let ptr = crate::raw::ets::btid2tab(btid).ok_or(EtsError::NoTable)?;
    let tb = ptr.table();
    let mut guard = tb.write();
    if !guard.permits_access(DB_WRITE)
        && let Err(error) = ets::handle_lacking_permission(&guard, p.process())
    {
        if error == EtsError::Busy {
            ets::continue_busy_table(p, &mut guard);
        }
        guard.unlock();
        return Err(error);
    }
    // The table has been renamed: a named insert op might otherwise be observable as if it
    // happened after the rename.
    if guard.is_detached()
        || target
            .as_atom()
            .is_some_and(|name| !tb.is_named() || tb.name() != name)
    {
        guard.unlock();
        return Err(EtsError::NoTable);
    }
    Ok(guard)
}

/// The btid and local variables saved by `ets_insert_2_list_info` across a yield.
pub(crate) struct ListInsertState {
    btid: Tid,
    table_type: TableType,
    compressed: bool,
    keypos: usize,
    progress: EtsInsert,
}

/// The end of one `ets_insert_2_list_driver` slice: the result, or the state to trap with.
enum ListInsert {
    Value(Term),
    Trap(MagicBin),
}

/// `sizeof(ets_insert_2_list_info)`: the payload size the magic binary reports.
const ERTS_LIST_STATE_SIZE: usize = 88;

/// `ets_insert_2_list_driver`: start a list insert, or continue the one its state binary holds,
/// and trap to the BIF itself with `(tid, state_mref)` until it has finished.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
fn ets_insert_2_list_driver<const NEW: bool>(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    p: &mut crate::CP<'_>,
    x: [Term; 2],
) -> u64 {
    let [tid, list] = x;
    let state = list.magic_bin();
    let objects = if list.is_magic_ref() {
        // `ERTS_MAGIC_BIN_DESTRUCTOR(state_bin) != ets_insert_2_list_yield_dtor`: BADARG.
        let Some(info) = state
            .as_ref()
            .and_then(|owner| owner.downcast_ref::<InsertListInfo>())
        else {
            return crate::natives::bif::bif_badarg(c_p);
        };
        // erts_set_gc_state(p, 1)
        p.set_gc_enabled(true);
        info.list
    } else {
        list
    };
    match insert_list(p, NEW, tid, objects, state.as_ref()) {
        Ok(ListInsert::Value(value)) => crate::native_hooks::raw(value),
        Ok(ListInsert::Trap(owner)) => trap_list(p, NEW, tid, owner, state.map(|_| list)),
        Err(error) => {
            // `ERTS_BIF_ERROR_TRAPPED2(p, freason, BIF_TRAP_EXPORT(bix), ctx->tid, ctx->list)`.
            crate::bif_table::set_bif_arg(reg, 1, objects);
            db_switch_cret_exp(c_p, reg, Err(error), || {
                crate::bif_table::trap_export(insert_bif_number(NEW))
            })
        }
    }
}

/// `erts_create_magic_binary` and `erts_mk_magic_ref` of the first trap, then
/// `erts_set_gc_state(p, 0)` and `BIF_TRAP2(BIF_TRAP_EXPORT(bix), p, tid, state_mref)`.
#[cold]
#[inline(never)]
fn trap_list(
    p: &mut crate::CP<'_>,
    insert_new: bool,
    tid: Term,
    owner: MagicBin,
    state_mref: Option<Term>,
) -> u64 {
    let state_mref = state_mref.unwrap_or_else(|| {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        TermBuilder::new(&mut heap).magic_ref(owner)
    });
    p.set_gc_enabled(false);
    // The slice is spent: BUMP_REDS to the end.
    crate::natives::bif::bump_all_reds(p);
    crate::natives::bif::bif_trap_export(
        p,
        crate::bif_table::trap_export(insert_bif_number(insert_new)),
        &[tid, state_mref],
    )
}

const fn insert_bif_number(insert_new: bool) -> usize {
    if insert_new {
        crate::bif_table::BIF_ETS_INSERT_NEW_2
    } else {
        crate::bif_table::BIF_ETS_INSERT_2
    }
}

/// `ets:insert/2`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_insert_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_INSERT_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, objects] = bif_args::<2>(reg);
    if objects == Term::NIL {
        // Check that the table exists.
        let tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
        db_unlock(tb);
        return crate::native_hooks::from_raw(bif_ret(Term::atom(atoms::TRUE)));
    }
    let cons = ets::list_next(objects);
    if cons.is_some_and(|(_, tail)| tail != Term::NIL) || objects.is_magic_ref() {
        return crate::native_hooks::from_raw(ets_insert_2_list_driver::<false>(
            c_p,
            reg,
            p,
            [tid, objects],
        ));
    }
    let insert_term = cons.map_or(objects, |(head, _)| head);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let mut consumed_reds = 0;
    let cret = (tb.common().meth.db_put)(&mut tb, insert_term, false, &mut consumed_reds);
    db_unlock(tb);
    crate::natives::bif::bump_reds(p, (consumed_reds / ITERATIONS_PER_RED) as i32);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|_| Term::atom(atoms::TRUE)),
        BIF_IX,
    ))
}

/// `ets:insert_new/2`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_new_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_insert_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_INSERT_NEW_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, objects] = bif_args::<2>(reg);
    if objects == Term::NIL {
        // Check that the table exists; erts traps through `BIF_ets_insert_2` here.
        let tb = db_bif_get_table!(
            c_p,
            reg,
            p,
            tid,
            DB_WRITE,
            DbLockKind::WriteRec,
            crate::bif_table::BIF_ETS_INSERT_2
        );
        db_unlock(tb);
        return crate::native_hooks::from_raw(bif_ret(Term::atom(atoms::TRUE)));
    }
    let cons = ets::list_next(objects);
    if cons.is_some_and(|(_, tail)| tail != Term::NIL) || objects.is_magic_ref() {
        return crate::native_hooks::from_raw(ets_insert_2_list_driver::<true>(
            c_p,
            reg,
            p,
            [tid, objects],
        ));
    }
    let obj = cons.map_or(objects, |(head, _)| head);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let mut consumed_reds = 0;
    let cret = (tb.common().meth.db_put)(&mut tb, obj, true, &mut consumed_reds);
    db_unlock(tb);
    crate::natives::bif::bump_reds(p, (consumed_reds / ITERATIONS_PER_RED) as i32);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(ets::boolean_term),
        BIF_IX,
    ))
}

/// `ets:lookup/2`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_lookup_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_LOOKUP_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_get)(&tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:member/2`.
// Port of erts/emulator/beam/erl_db.c (ets_member_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_member_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_MEMBER_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let ret = ets::boolean_term((tb.common().meth.db_member)(&tb, key));
    db_unlock(tb);
    crate::native_hooks::from_raw(bif_ret(ret))
}

/// `ets:lookup_element/3`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_element_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_lookup_element_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_LOOKUP_ELEMENT_3;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key, pos] = bif_args::<3>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(index) = pos.as_small().filter(|&index| index >= 1) else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let cret = (tb.common().meth.db_get_element)(
        &tb,
        key,
        index as usize,
        &mut ProcessHeapHandle(p.heap_mut()),
    );
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:lookup_element/4`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_element_4), OTP-29.1.1.
pub(crate) extern "C" fn ets_lookup_element_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_LOOKUP_ELEMENT_4;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key, pos, default] = bif_args::<4>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(index) = pos.as_small().filter(|&index| index >= 1) else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let cret = (tb.common().meth.db_get_element)(
        &tb,
        key,
        index as usize,
        &mut ProcessHeapHandle(p.heap_mut()),
    );
    db_unlock(tb);
    crate::native_hooks::from_raw(match cret {
        // DB_ERROR_BADKEY
        Err(EtsError::BadArgCause(atoms::BADKEY)) => bif_ret(default),
        cret => db_switch_cret(c_p, reg, cret, BIF_IX),
    })
}

/// `ets:delete/2`.
// Port of erts/emulator/beam/erl_db.c (ets_delete_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_delete_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_DELETE_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    (tb.common().meth.db_erase)(&mut tb, key);
    db_unlock(tb);
    crate::native_hooks::from_raw(bif_ret(Term::atom(atoms::TRUE)))
}

/// `ets:delete_object/2`.
// Port of erts/emulator/beam/erl_db.c (ets_delete_object_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_delete_object_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_DELETE_OBJECT_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, object] = bif_args::<2>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = (tb.common().meth.db_erase_object)(&mut tb, object);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|()| Term::atom(atoms::TRUE)),
        BIF_IX,
    ))
}

/// `ets:take/2`.
// Port of erts/emulator/beam/erl_db.c (ets_take_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_take_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_TAKE_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_take)(&mut tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `erts_internal:ets_lookup_binary_info/2`.
// Port of erts/emulator/beam/erl_db.c (`erts_internal_ets_lookup_binary_info_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_lookup_binary_info_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ERTS_INTERNAL_ETS_LOOKUP_BINARY_INFO_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_get_binary_info)(&tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `erts_internal:ets_raw_first/1`.
// Port of erts/emulator/beam/erl_db.c (`erts_internal_ets_raw_first_1`), OTP-29.1.1.
pub(crate) extern "C" fn ets_raw_first_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ERTS_INTERNAL_ETS_RAW_FIRST_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid] = bif_args::<1>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_raw_first)(&tb, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|first| first.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    ))
}

/// `erts_internal:ets_raw_next/2`.
// Port of erts/emulator/beam/erl_db.c (`erts_internal_ets_raw_next_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_raw_next_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ERTS_INTERNAL_ETS_RAW_NEXT_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_raw_next)(&tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|next| next.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    ))
}

/// `ets:whereis/1`.
// Port of erts/emulator/beam/erl_db.c (`ets_whereis_1`), OTP-29.1.1.
pub(crate) extern "C" fn ets_whereis_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_WHEREIS_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [name] = bif_args::<1>(reg);
    if name.as_atom().is_none() {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let mut freason: u64 = 0;
    let Some(tb) = db_get_table(p, name, DB_INFO, DbLockKind::Read, &mut freason) else {
        if ets::fvalue_is_exi_id(p.heap()) {
            return crate::native_hooks::from_raw(bif_ret(Term::atom(atoms::UNDEFINED)));
        }
        return db_bif_fail(c_p, reg, freason, BIF_IX);
    };
    let res = tb.common().tid_term(&mut ProcessHeapHandle(p.heap_mut()));
    db_unlock(tb);
    crate::native_hooks::from_raw(bif_ret(res))
}

/// `ets:slot/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_slot_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_slot_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_SLOT_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, slot] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(slot) = slot.as_small().and_then(|slot| usize::try_from(slot).ok()) else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_slot)(&tb, slot, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|found| found.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    ))
}

/// `ets:first/1`.
// Port of erts/emulator/beam/erl_db.c (`ets_first_1`), OTP-29.1.1.
pub(crate) extern "C" fn ets_first_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_FIRST_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid] = bif_args::<1>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_first)(&tb, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|first| first.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    ))
}

/// `ets:last/1`.
// Port of erts/emulator/beam/erl_db.c (`ets_last_1`), OTP-29.1.1.
pub(crate) extern "C" fn ets_last_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_LAST_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid] = bif_args::<1>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_last)(&tb, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|last| last.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    ))
}

/// `ets:next/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_next_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_next_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_NEXT_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_next)(&tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|next| next.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    ))
}

/// `ets:prev/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_prev_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_prev_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_PREV_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_prev)(&tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|prev| prev.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    ))
}

/// `ets:first_lookup/1`.
// Port of erts/emulator/beam/erl_db.c (`ets_first_lookup_1`), OTP-29.1.1.
pub(crate) extern "C" fn ets_first_lookup_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_FIRST_LOOKUP_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid] = bif_args::<1>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_first_lookup)(&tb, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:last_lookup/1`.
// Port of erts/emulator/beam/erl_db.c (`ets_last_lookup_1`), OTP-29.1.1.
pub(crate) extern "C" fn ets_last_lookup_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_LAST_LOOKUP_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid] = bif_args::<1>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_last_lookup)(&tb, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:next_lookup/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_next_lookup_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_next_lookup_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_NEXT_LOOKUP_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_next_lookup)(&tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:prev_lookup/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_prev_lookup_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_prev_lookup_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_PREV_LOOKUP_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_prev_lookup)(&tb, key, &mut heap);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `erts_internal:ets_super_user/1`.
// Port of erts/emulator/beam/erl_db.c (erts_internal_ets_super_user_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_super_user_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [flag] = bif_args::<1>(reg);
    let enabled = match flag.as_atom() {
        Some(atoms::TRUE) => true,
        Some(atoms::FALSE) => false,
        _ => return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p)),
    };
    p.heap_mut()
        .set_flag(arinsal_term::pflags::F_ETS_SUPER_USER, enabled);
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::OK)))
}

/// `ets:new/2`.
// Port of erts/emulator/beam/erl_db.c (ets_new_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_NEW_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [name, mut options] = bif_args::<2>(reg);
    // `goto badarg`: leave the block with the typed `freason__`.
    macro_rules! badarg {
        ($l:lifetime) => {
            break $l Err(EtsError::BadArg)
        };
    }
    macro_rules! some {
        ($l:lifetime, $value:expr) => {
            match $value {
                Some(value) => value,
                None => badarg!($l),
            }
        };
    }
    macro_rules! boolean {
        ($l:lifetime, $value:expr) => {
            match $value.as_atom() {
                Some(atoms::TRUE) => true,
                Some(atoms::FALSE) => false,
                _ => badarg!($l),
            }
        };
    }
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| {
            let cret: Result<Term, EtsError> = 'new: {
                let owner = ets::c_p_id(p.process());
                let mut opts = TableOptions {
                    name: some!('new, name.as_atom()),
                    named_table: false,
                    table_type: TableType::Set,
                    keypos: 1,
                    protection: Protection::Protected,
                    owner,
                    heir: None,
                    read_concurrency: false,
                    write_concurrency: WriteConcurrency::Disabled,
                    decentralized_counters: false,
                    compressed: crate::db::ERTS_ETS_ALWAYS_COMPRESS
                        .load(std::sync::atomic::Ordering::Relaxed),
                };
                let mut decentralized_counters = None;
                let mut heir = None;
                while let Some((option, tail)) = ets::list_next(options) {
                    match option.as_atom() {
                        Some(atoms::NAMED_TABLE) => opts.named_table = true,
                        Some(atoms::SET | atoms::PROTECTED) => {}
                        Some(atoms::ORDERED_SET) => {
                            opts.table_type = TableType::OrderedSet;
                            opts.decentralized_counters = true;
                        }
                        Some(atoms::BAG) => opts.table_type = TableType::Bag,
                        Some(atoms::DUPLICATE_BAG) => opts.table_type = TableType::DuplicateBag,
                        Some(atoms::PRIVATE) => opts.protection = Protection::Private,
                        Some(atoms::PUBLIC) => opts.protection = Protection::Public,
                        Some(atoms::COMPRESSED) => opts.compressed = true,
                        _ => {
                            let pair = some!('new, ets::tuple_items(option));
                            match pair.as_slice() {
                                [key, value] if key.as_atom() == Some(atoms::KEYPOS) => {
                                    let position = some!('new, value.as_small());
                                    if position < 1 {
                                        badarg!('new);
                                    }
                                    opts.keypos = position as usize;
                                }
                                [key, value] if key.as_atom() == Some(atoms::READ_CONCURRENCY) => {
                                    opts.read_concurrency = boolean!('new, value);
                                }
                                [key, value] if key.as_atom() == Some(atoms::WRITE_CONCURRENCY) => {
                                    opts.write_concurrency = match value.as_atom() {
                                        Some(atoms::TRUE) => {
                                            if opts.table_type != TableType::OrderedSet {
                                                opts.decentralized_counters = false;
                                            }
                                            WriteConcurrency::Enabled
                                        }
                                        Some(atoms::FALSE) => WriteConcurrency::Disabled,
                                        Some(atoms::AUTO) => {
                                            opts.decentralized_counters = true;
                                            WriteConcurrency::Auto
                                        }
                                        _ => {
                                            let fixed = some!('new, ets::tuple_items(*value));
                                            let [option, count] = fixed.as_slice() else {
                                                badarg!('new);
                                            };
                                            if option.as_atom()
                                                != Some(atoms::DEBUG_HASH_FIXED_NUMBER_OF_LOCKS)
                                            {
                                                badarg!('new);
                                            }
                                            let count = some!(
                                                'new,
                                                count
                                                    .as_small()
                                                    .filter(|count| (1..=32_768).contains(count))
                                            )
                                                as usize;
                                            opts.decentralized_counters = true;
                                            // erl_db_hash.c rounds the lock array down to a power
                                            // of two.
                                            WriteConcurrency::Fixed(
                                                1 << (usize::BITS - 1 - count.leading_zeros()),
                                            )
                                        }
                                    };
                                }
                                [key, value] if key.as_atom() == Some(atoms::HEIR) => {
                                    heir = if *value == Term::atom(atoms::NONE) {
                                        None
                                    } else {
                                        Some((
                                            some!('new, crate::Pid::from_term(*value)),
                                            *value,
                                            None,
                                        ))
                                    };
                                }
                                [key, value, gift] if key.as_atom() == Some(atoms::HEIR) => {
                                    heir = Some((
                                        some!('new, crate::Pid::from_term(*value)),
                                        *value,
                                        Some(*gift),
                                    ));
                                }
                                [key, value]
                                    if key.as_atom() == Some(atoms::DECENTRALIZED_COUNTERS) =>
                                {
                                    decentralized_counters = Some(boolean!('new, value));
                                }
                                _ => badarg!('new),
                            }
                        }
                    }
                    options = tail;
                }
                if options != Term::NIL {
                    badarg!('new);
                }
                if let Some(enabled) = decentralized_counters {
                    opts.decentralized_counters = enabled;
                }
                if let Some((heir_pid, pid, gift)) = heir
                    && let Some(started_interval) =
                        crate::erl_process::erts_scheduler().heir_started_interval(heir_pid)
                {
                    opts.heir = Some(Heir {
                        started_interval,
                        pid,
                        data: gift.unwrap_or(Term::atom(atoms::UNDEFINED)),
                        transfer: gift.is_some(),
                    });
                }

                let data = crate::erts_sched_registers(esdp);
                let mut state = data.ets_all.borrow_mut();
                let mut refn = [0; 3];
                esdp.erts_sched_make_magic_ref_in_array(&mut refn);
                let owner = p.process();
                let created = crate::raw::ets::db_create_table(
                    &data.ets_tables,
                    &mut state.tab,
                    opts,
                    refn,
                    |table, save| {
                        ets::with_owned_tables(owner, |first| {
                            if save {
                                crate::db::Db::save_owned_table(first, table)
                            } else {
                                crate::db::Db::delete_owned_table(first, table)
                            }
                        })
                    },
                );
                let tid = match created {
                    Ok(tid) => tid,
                    Err(EtsError::NameTaken) => {
                        break 'new Err(EtsError::BadArgCause(atoms::ALREADY_EXISTS));
                    }
                    Err(error) => break 'new Err(error),
                };
                p.heap_mut()
                    .set_flag(arinsal_term::pflags::F_USING_DB, true);
                if opts.named_table {
                    Ok(name)
                } else {
                    Ok(tid.to_term(&mut ProcessHeapHandle(p.heap_mut())))
                }
            };
            db_switch_cret(c_p, reg, cret, BIF_IX)
        })
        .expect("ets:new runs on a normal scheduler"),
    )
}

/// `ets:delete/1`.
// Port of erts/emulator/beam/erl_db.c (ets_delete_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_delete_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_DELETE_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid] = bif_args::<1>(reg);
    crate::erts_proc_sched_data(p, |p, esdp| {
        let caller = ets::c_p_id(p.process());
        let caller_pid = p.process().pid();
        let initial = p.heap().abi.fcalls.max(0) as isize;
        let mut reds = initial;
        let tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::Write, BIF_IX);
        let shared = tb.db_table();
        let mut table = tb.into_write();
        table.mark_deleted();
        let owner = crate::Pid::from_term(table.owner()).expect("a table owner is a local pid");
        if owner != caller_pid {
            crate::erts_proc_lookup_raw(esdp, owner, |owner| {
                ets::with_owned_tables(owner.proc_ref(), |first| {
                    crate::db::Db::delete_owned_table(first, shared)
                })
            })
            .expect("the owner stays in the process table while its table is locked")
            .expect("the table is linked to its owner");
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_USING_DB, true);
            table.set_owner(caller);
            ets::with_owned_tables(p.process(), |first| {
                crate::db::Db::save_owned_table(first, shared)
            })
            .expect("the deleting process can link the table");
        }
        let mut table = crate::db::Db::remove_named_tab(shared, table);
        table.free_heir_data();
        reds -= free_fixations_locked(p.process().psd(), esdp, caller_pid, &mut table) as isize;
        tid_clear(esdp, shared);
        let deleting = shared.deleting_table();
        table.unlock();
        ets::free_table_continue(p.process(), &deleting, &mut reds);
        if reds < 0 {
            let state = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .pos_bignum_prefix(1, [deleting.address() as u64]);
            crate::natives::bif::bump_all_reds(p);
            return crate::natives::bif::erts_bif_prep_trap_ret(
                p,
                ets_delete_trap_export(),
                &[state],
            );
        }
        crate::natives::bif::bump_reds(p, (initial - reds).clamp(0, i32::MAX as isize) as i32);
        Term::atom(atoms::TRUE)
    })
    .expect("ets:delete runs on a normal scheduler")
}

/// `ets:internal_delete_all/2`.
// Port of erts/emulator/beam/erl_db.c (ets_internal_delete_all_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_internal_delete_all_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_INTERNAL_DELETE_ALL_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, count] = bif_args::<2>(reg);
    let initial = p.heap().abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::Write, BIF_IX);
    let mut table = tb.into_write();
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let (holder, continued_tid) = 'cret: {
        let get_nitems = table
            .common()
            .meth
            .db_delete_all_objects_get_nitems_from_holder;
        if count != Term::atom(atoms::UNDEFINED) {
            break 'cret (get_nitems(count, &mut heap), None);
        }
        let mut holder = Term::NON_VALUE;
        (table.common().meth.db_delete_all_objects)(
            &mut table,
            &mut reds,
            Some((&mut heap, &mut holder)),
        );
        if reds >= 0 {
            break 'cret (get_nitems(holder, &mut heap), None);
        }
        table.begin_busy_delete_all();
        let tid = if tid.as_atom().is_some() {
            table.common().tid_term(&mut heap)
        } else {
            tid
        };
        (Ok(holder), Some(tid))
    };
    table.unlock();
    let holder = match holder {
        Ok(holder) => holder,
        Err(error) => {
            return crate::native_hooks::from_raw(db_switch_cret(c_p, reg, Err(error), BIF_IX));
        }
    };
    if let Some(tid) = continued_tid {
        crate::natives::bif::bump_all_reds(p);
        return crate::native_hooks::from_raw(
            crate::natives::bif::erts_bif_prep_trap_ret(
                p,
                crate::bif_table::trap_export(BIF_IX),
                &[tid, holder],
            )
            .word(),
        );
    }
    crate::natives::bif::bump_reds(p, (initial - reds).clamp(0, i32::MAX as isize) as i32);
    crate::native_hooks::from_raw(bif_ret(holder))
}

/// `do_update_element`: the `Default` object of `update_element/4` must hold the key.
// Port of erts/emulator/beam/erl_db.c (do_update_element, ets_update_element_4), OTP-29.1.1.
#[inline(always)]
fn do_update_element(
    p: &mut crate::CP<'_>,
    tb: &mut ets::TableGuard<'_>,
    key: Term,
    ops: Term,
    default: Option<Term>,
) -> Result<Term, EtsError> {
    let default = ets::default_object(tb, default)?;
    if !tb.is_set_status() {
        // DB_ERROR_BADPARAM reaches the plain `BIF_ERROR(p, BADARG)` here.
        return Err(EtsError::BadArg);
    }
    let meth = tb.common().meth;
    let mut handle = std::mem::MaybeUninit::uninit();
    let Some(handle) = (meth.db_lookup_dbterm)(tb, key, default, p.heap_mut(), &mut handle)? else {
        return Ok(ets::boolean_term(false));
    };
    let cret = handle.do_update_element(ops);
    (meth.db_finalize_dbterm)(cret.is_ok(), handle);
    cret.map(|()| ets::boolean_term(true))
}

/// `ets:update_element/3`.
// Port of erts/emulator/beam/erl_db.c (ets_update_element_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_update_element_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_UPDATE_ELEMENT_3;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key, ops] = bif_args::<3>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_element(p, &mut tb, key, ops, None);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:update_element/4`.
// Port of erts/emulator/beam/erl_db.c (ets_update_element_4), OTP-29.1.1.
pub(crate) extern "C" fn ets_update_element_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_UPDATE_ELEMENT_4;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key, ops, default] = bif_args::<4>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_element(p, &mut tb, key, ops, Some(default));
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `do_update_counter`: verify and apply counter operations through the write-record lock.
// Port of erts/emulator/beam/erl_db.c (do_update_counter), OTP-29.1.1.
#[inline(always)]
fn do_update_counter(
    p: &mut crate::CP<'_>,
    tb: &mut ets::TableGuard<'_>,
    key: Term,
    operation: Term,
    default: Option<Term>,
) -> Result<Term, EtsError> {
    let default = ets::default_object(tb, default)?;
    if !tb.is_set_status() {
        return Err(EtsError::BadArgCause(atoms::TABLE_TYPE));
    }
    let mut cell = std::mem::MaybeUninit::<[u64; 5]>::uninit();
    let cell = cell.as_mut_ptr().cast::<u64>();
    let (operations, return_list) =
        if operation.as_small().is_some() || operation.bignum_digit_count().is_some() {
            let position = Term::small((tb.keypos() + 1) as i64)
                .expect("the counter position is a small integer");
            let tuple = arinsal_term::tuple2_at(cell.wrapping_add(2), position, operation);
            (arinsal_term::cons_at(cell, tuple, Term::NIL), false)
        } else if operation.classify() == TermKind::Tuple {
            (arinsal_term::cons_at(cell, operation, Term::NIL), false)
        } else {
            (operation, true)
        };
    let meth = tb.common().meth;
    let mut handle = std::mem::MaybeUninit::uninit();
    let Some(handle) = (meth.db_lookup_dbterm)(tb, key, default, p.heap_mut(), &mut handle)? else {
        return Err(EtsError::BadArgCause(atoms::BADKEY));
    };
    // HAlloc(p, ...) in do_update_counter: the process heap itself, no handle.
    let cret = handle.do_update_counter(operations, return_list, p.heap_mut());
    (meth.db_finalize_dbterm)(cret.is_ok(), handle);
    cret
}

/// `ets:update_counter/3`.
// Port of erts/emulator/beam/erl_db.c (ets_update_counter_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_update_counter_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_UPDATE_COUNTER_3;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key, incr] = bif_args::<3>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_counter(p, &mut tb, key, incr, None);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:update_counter/4`.
// Port of erts/emulator/beam/erl_db.c (ets_update_counter_4), OTP-29.1.1.
pub(crate) extern "C" fn ets_update_counter_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_UPDATE_COUNTER_4;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key, incr, default] = bif_args::<4>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_counter(p, &mut tb, key, incr, Some(default));
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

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
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, kind, BIF_IX);
    if how == Term::atom(atoms::TRUE) {
        fix_table_locked(p, &tb);
    } else if how == Term::atom(atoms::FALSE) {
        if tb.is_fixed() {
            tb = unfix_table_locked(p, tb);
        }
    } else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    db_unlock(tb);
    crate::native_hooks::from_raw(bif_ret(Term::atom(atoms::TRUE)))
}

/// `ets:rename/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_rename_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_rename_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_RENAME_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, new_name_term] = bif_args::<2>(reg);
    let Some(new_name) = new_name_term.as_atom() else {
        // Do lookup to report bad table identifier or table name.
        let tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::Read, BIF_IX);
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    loop {
        // retry:
        let old_name = if let Some(name) = tid.as_atom() {
            Some(name)
        } else {
            match crate::raw::ets::tid2tab(tid) {
                Ok(ptr) => {
                    let tb = ptr.table();
                    tb.is_named().then(|| tb.name())
                }
                Err(error) => {
                    let freason = ets::db_error_freason(p.heap_mut(), error);
                    return db_bif_fail(c_p, reg, freason, BIF_IX);
                }
            }
        };
        let names = crate::raw::ets::lock_rename_names(old_name, new_name);
        let mut freason: u64 = 0;
        let Some(mut tb) = db_get_table(p, tid, DB_WRITE, DbLockKind::Write, &mut freason) else {
            return db_bif_fail(c_p, reg, freason, BIF_IX);
        };
        let table = tb.db_table();
        let cret = table.rename_locked(tb.write_guard(), old_name, new_name, &names);
        db_unlock(tb);
        match cret {
            // Racing rename op: unlock all and retry.
            Ok(None) => continue,
            Ok(Some(named)) => {
                return crate::native_hooks::from_raw(bif_ret(if named {
                    new_name_term
                } else {
                    tid
                }));
            }
            Err(error) => {
                let freason = ets::db_error_freason(p.heap_mut(), error);
                return db_bif_fail(c_p, reg, freason, BIF_IX);
            }
        }
    }
}

/// `ets:setopts/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_setopts_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_setopts_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_SETOPTS_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, options] = bif_args::<2>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::Write, BIF_IX);
    let mut fakelist = [0_u64; 2];
    let mut tail = if options.classify() == TermKind::Tuple {
        arinsal_term::cons_at(fakelist.as_mut_ptr(), options, Term::NIL)
    } else {
        options
    };
    let mut protection = None;
    let mut heir = HeirUpdate::Unchanged;
    let cret: Result<(), EtsError> = 'parse: {
        while let Some((option, rest)) = ets::list_next(tail) {
            tail = rest;
            let Ok(tuple) = arinsal_term::raw::Tuple::try_from(option) else {
                break 'parse Err(EtsError::BadArg);
            };
            let Some(name) = tuple.get(0).and_then(Term::as_atom) else {
                break 'parse Err(EtsError::BadArg);
            };
            let Some(value) = tuple.get(1) else {
                break 'parse Err(EtsError::BadArg);
            };
            if name == atoms::PROTECTION {
                if tuple.arity() != 2 || protection.is_some() {
                    break 'parse Err(EtsError::BadArg);
                }
                protection = Some(match value.as_atom() {
                    Some(atoms::PRIVATE) => Protection::Private,
                    Some(atoms::PROTECTED) => Protection::Protected,
                    Some(atoms::PUBLIC) => Protection::Public,
                    _ => break 'parse Err(EtsError::BadArg),
                });
            } else if name == atoms::HEIR {
                if !matches!(heir, HeirUpdate::Unchanged) {
                    break 'parse Err(EtsError::BadArg);
                }
                if tuple.arity() == 2 && value.as_atom() == Some(atoms::NONE) {
                    heir = HeirUpdate::Clear;
                } else if (2..=3).contains(&tuple.arity()) {
                    let Some(pid) = crate::Pid::from_term(value) else {
                        break 'parse Err(EtsError::BadArg);
                    };
                    heir = HeirUpdate::Set {
                        pid,
                        data: tuple.get(2).unwrap_or(Term::NON_VALUE),
                    };
                } else {
                    break 'parse Err(EtsError::BadArg);
                }
            } else {
                break 'parse Err(EtsError::BadArg);
            }
        }
        if tail != Term::NIL || ets::direct_caller(p.process()) != Some(tb.owner()) {
            break 'parse Err(EtsError::BadArg);
        }
        tb.write_guard().set_access_options(protection, heir);
        Ok(())
    };
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(
        c_p,
        reg,
        cret.map(|()| Term::atom(atoms::TRUE)),
        BIF_IX,
    ))
}

/// The `ErtsFlxCtrSnapshotResult` of `erts_flxctr_snapshot(&tb->common.counters, ..)`: the
/// counters at hand, or the suspension a decentralized table needs first.
// Port of erts/emulator/beam/erl_flxctr.c (erts_flxctr_snapshot), OTP-29.1.1.
enum FlxctrSnapshot {
    /// `ERTS_FLXCTR_DONE`
    Done(crate::db::CounterValues),
    /// `ERTS_FLXCTR_GET_RESULT_AFTER_TRAP`: the result comes in a magic reference.
    GetResultAfterTrap(Term),
    /// `ERTS_FLXCTR_TRY_AGAIN_AFTER_TRAP`
    TryAgainAfterTrap,
}

#[inline(always)]
fn flxctr_snapshot(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    tb: &ets::TableGuard<'_>,
) -> FlxctrSnapshot {
    let counters = tb.counters();
    if !counters.is_decentralized() {
        return FlxctrSnapshot::Done(crate::db::CounterValues {
            size: counters.read_centralized(crate::db::NITEMS_COUNTER_ID),
            memory_bytes: counters.read_centralized(crate::db::MEM_COUNTER_ID),
        });
    }
    match counters.try_begin_snapshot() {
        Some(work) => {
            FlxctrSnapshot::GetResultAfterTrap(crate::raw::ets::schedule_snapshot(p, esdp, work))
        }
        None => {
            crate::raw::ets::suspend_until_thr_prg(p, esdp);
            FlxctrSnapshot::TryAgainAfterTrap
        }
    }
}

/// `ets:info/1`.
// Port of erts/emulator/beam/erl_db.c (`ets_info_1`), OTP-29.1.1.
pub(crate) extern "C" fn ets_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_INFO_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [arg1] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| {
            // After the trap of a decentralized table the argument is `{SnapshotResult, Table}`.
            // SAFETY: the argument is in the caller's live process heap.
            let (table, snapshot) = match unsafe { arg1.tuple_ref() } {
                Some(pair) if pair.len() == 2 => {
                    match crate::raw::ets::snapshot_result_of(pair.get(0).unwrap()) {
                        Some(counters) => (pair.get(1).unwrap(), Some(counters)),
                        None => (arg1, None),
                    }
                }
                _ => (arg1, None),
            };
            let mut freason: u64 = 0;
            let Some(tb) = db_get_table(p, table, DB_INFO, DbLockKind::Read, &mut freason) else {
                if ets::fvalue_is_exi_id(p.heap()) {
                    // The table no longer exists.
                    return bif_ret(Term::atom(atoms::UNDEFINED));
                }
                // TRAP or invalid table identifier (not atom or magic reference).
                return db_bif_fail(c_p, reg, freason, BIF_IX).tagged_word();
            };
            let counters = match snapshot {
                Some(counters) => counters,
                None => match flxctr_snapshot(p, esdp, &tb) {
                    FlxctrSnapshot::Done(counters) => counters,
                    FlxctrSnapshot::GetResultAfterTrap(state) => {
                        db_unlock(tb);
                        let mut heap = ProcessHeapHandle(p.heap_mut());
                        let arg = TermBuilder::new(&mut heap).tuple2(state, table);
                        return crate::natives::bif::erts_bif_prep_trap_ret(
                            p,
                            crate::bif_table::trap_export(BIF_IX),
                            &[arg],
                        )
                        .word();
                    }
                    FlxctrSnapshot::TryAgainAfterTrap => {
                        db_unlock(tb);
                        return crate::natives::bif::erts_bif_prep_trap_ret(
                            p,
                            crate::bif_table::trap_export(BIF_IX),
                            &[table],
                        )
                        .word();
                    }
                },
            };
            let mut heap = ProcessHeapHandle(p.heap_mut());
            let cret = tb.info_list_with_counters(tb.common(), &mut heap, Some(counters));
            db_unlock(tb);
            db_switch_cret(c_p, reg, cret, BIF_IX)
        })
        .expect("native code runs inside an executor slice, which publishes its scheduler data"),
    )
}

/// `ets:info/2`.
// Port of erts/emulator/beam/erl_db.c (`ets_info_2`), OTP-29.1.1.
pub(crate) extern "C" fn ets_info_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_INFO_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [arg1, item] = bif_args::<2>(reg);
    if let Some(counters) = crate::raw::ets::snapshot_result_of(arg1) {
        let value = if item == Term::atom(atoms::MEMORY) {
            crate::db::memory_words_of(counters.memory_bytes) as i128
        } else {
            counters.size as i128
        };
        // Port of erts/emulator/beam/big.c (erts_make_integer), OTP-29.1.1.
        let mut heap = ProcessHeapHandle(p.heap_mut());
        return crate::native_hooks::from_raw(bif_ret(
            TermBuilder::new(&mut heap).int_from_i128(value),
        ));
    }
    if item == Term::atom(atoms::BINARY) {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_trap_export(
            p,
            ets_info_binary_export(),
            &[arg1],
        ));
    }
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| {
            let mut freason: u64 = 0;
            let Some(tb) = db_get_table(p, arg1, DB_INFO, DbLockKind::Read, &mut freason) else {
                if ets::fvalue_is_exi_id(p.heap()) {
                    return bif_ret(Term::atom(atoms::UNDEFINED));
                }
                return db_bif_fail(c_p, reg, freason, BIF_IX).tagged_word();
            };
            let cret = if item == Term::atom(atoms::SIZE) || item == Term::atom(atoms::MEMORY) {
                match flxctr_snapshot(p, esdp, &tb) {
                    FlxctrSnapshot::Done(counters) => {
                        let mut heap = ProcessHeapHandle(p.heap_mut());
                        let key = item.as_atom().expect("size or memory");
                        tb.info_item_with_counters(tb.common(), key, &mut heap, Some(counters))
                    }
                    FlxctrSnapshot::GetResultAfterTrap(state) => {
                        db_unlock(tb);
                        return crate::natives::bif::erts_bif_prep_trap_ret(
                            p,
                            crate::bif_table::trap_export(BIF_IX),
                            &[state, item],
                        )
                        .word();
                    }
                    FlxctrSnapshot::TryAgainAfterTrap => {
                        db_unlock(tb);
                        return crate::natives::bif::erts_bif_prep_trap_ret(
                            p,
                            crate::bif_table::trap_export(BIF_IX),
                            &[arg1, item],
                        )
                        .word();
                    }
                }
            } else {
                match item.as_atom() {
                    Some(key) => {
                        let mut heap = ProcessHeapHandle(p.heap_mut());
                        tb.info_item(tb.common(), key, &mut heap)
                    }
                    None => Err(EtsError::BadArg),
                }
            };
            db_unlock(tb);
            db_switch_cret(c_p, reg, cret, BIF_IX)
        })
        .expect("native code runs inside an executor slice, which publishes its scheduler data"),
    )
}

/// `ets:give_away/3`.
// Port of erts/emulator/beam/erl_db.c (ets_give_away_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_give_away_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let esdp = p.process().scheduler_data().addr();
    let [tid, to_pid, gift] = bif_args::<3>(reg);
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data_addr(esdp, |esdp| {
            // The lock of the process must be taken before the lock of the table.
            let current = p.proc_ptr();
            let to_proc = crate::Pid::from_term(to_pid).and_then(|to| {
                crate::erts_pid2proc(Some(current), ERTS_PROC_LOCK_MAIN, to, ERTS_PROC_LOCK_MAIN)
            });
            let result = ets_give_away_3_locked(
                c_p,
                reg,
                p,
                esdp,
                [tid, to_pid, gift],
                to_proc.as_deref().map(|proc| &**proc),
            );
            if let Some(to_proc) = to_proc.filter(|&to_proc| to_proc != current) {
                to_proc.erts_proc_unlock(ERTS_PROC_LOCK_MAIN);
            }
            result
        })
        .expect("ets:give_away runs on a normal scheduler"),
    )
}

/// The body of `ets_give_away_3` after `erts_pid2proc(BIF_P, MAIN, to_pid, MAIN)`.
// Port of erts/emulator/beam/erl_db.c (ets_give_away_3), OTP-29.1.1.
fn ets_give_away_3_locked(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    [tid, to_pid, gift]: [Term; 3],
    to_proc: Option<&crate::Process>,
) -> u64 {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_GIVE_AWAY_3;
    let mut freason: u64 = 0;
    let Some(tb) = db_get_table(p, tid, DB_WRITE, DbLockKind::Write, &mut freason) else {
        return db_bif_fail(c_p, reg, freason, BIF_IX).tagged_word();
    };
    let Some(to_proc) = to_proc else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let caller = ets::c_p_id(p.process());
    let from_pid = tb.owner();
    if from_pid != caller {
        let freason = ets::badarg_cause(p.heap_mut(), atoms::NOT_OWNER);
        db_unlock(tb);
        return db_bif_fail(c_p, reg, freason, BIF_IX).tagged_word();
    }
    if to_pid == from_pid {
        let freason = ets::badarg_cause(p.heap_mut(), atoms::OWNER);
        db_unlock(tb);
        return db_bif_fail(c_p, reg, freason, BIF_IX).tagged_word();
    }
    let shared = tb.db_table();
    let mut table = tb.into_write();
    ets::transfer_owned_table_locked(p.process(), to_proc, shared, &mut table, to_pid);
    table.unlock();
    match ets::send_ets_transfer_message(esdp, to_proc, shared, caller, gift) {
        Ok(()) => bif_ret(Term::atom(atoms::TRUE)),
        Err(error) => db_switch_cret(c_p, reg, Err(error), BIF_IX),
    }
}

/// `Sint chunk_size` of `ets_select_3`, `ets_match_3` and friends: a small integer strictly
/// greater than 0.
#[inline(always)]
fn chunk_size(chunk: Term) -> Option<usize> {
    chunk
        .as_small()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
}

/// `DID_TRAP(P, Ret)`: the backend prepared a trap.
// Port of erts/emulator/beam/erl_db.c (DID_TRAP), OTP-29.1.1.
fn did_trap(p: &crate::CP<'_>, ret: &Result<Term, EtsError>) -> bool {
    *ret == Ok(Term::NON_VALUE) && p.heap().abi.exc.freason == arinsal_term::exc::TRAP
}

/// The frame of a select that starts a traversal: `ITERATION_SAFETY`, `local_fix_table`
/// around the backend call and `fix_table_locked` when the call traps.
// Port of erts/emulator/beam/erl_db.c (ets_select2, ets_select3, ets_select1,
// ets_select_count_2, ets_select_reverse_2, ets_select_reverse_3), OTP-29.1.1.
fn ets_select_fixed(
    p: &mut crate::CP<'_>,
    tb: &ets::TableReadGuard<'_>,
    select: impl FnOnce(
        &mut crate::CP<'_>,
        &ets::TableReadGuard<'_>,
        IterSafety,
    ) -> Result<Term, EtsError>,
) -> Result<Term, EtsError> {
    let caller = ets::c_p_id(p.process());
    let safety = tb.iteration_safety(caller);
    if safety == IterSafety::Unsafe {
        local_fix_table(tb);
    }
    let ret = select(p, tb, safety);
    if did_trap(p, &ret) && safety != IterSafety::Safe {
        fix_table_locked(p, tb);
    }
    if safety == IterSafety::Unsafe {
        local_unfix_table(tb);
    }
    ret
}

/// `ets_select2(p, tb, tid, ms)`.
// Port of erts/emulator/beam/erl_db.c (ets_select2), OTP-29.1.1.
fn ets_select2(
    p: &mut crate::CP<'_>,
    tb: ets::TableReadGuard<'_>,
    tid: Term,
    ms: Term,
    reverse: bool,
) -> Result<Term, EtsError> {
    ets_select_fixed(p, &tb, |p, tb, safety| {
        (tb.common().meth.db_select)(p, tb, tid, ms, reverse, safety)
    })
}

/// `ets_select3(p, tb, tid, ms, chunk_size)`.
// Port of erts/emulator/beam/erl_db.c (ets_select3), OTP-29.1.1.
fn ets_select3(
    p: &mut crate::CP<'_>,
    tb: ets::TableReadGuard<'_>,
    tid: Term,
    ms: Term,
    chunk_size: usize,
    reverse: bool,
) -> Result<Term, EtsError> {
    ets_select_fixed(p, &tb, |p, tb, safety| {
        (tb.common().meth.db_select_chunk)(p, tb, tid, ms, chunk_size, reverse, safety)
    })
}

/// `ets_select1(p, bif_ix, arg1)`: select/1, select_reverse/1, match/1 and match_object/1 with
/// a page continuation.
// Port of erts/emulator/beam/erl_db.c (ets_select1), OTP-29.1.1.
fn ets_select1(c_p: *mut ProcessHeader, reg: *mut Term, bif_ix: usize, arg1: Term) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    if ets::end_of_table(arg1) {
        return Term::atom(atoms::EOT);
    }
    let Some(tid) = ets::select_continuation_tid(arg1) else {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, bif_ix).into_read();
    let cret = ets_select_fixed(p, &tb, |p, tb, safety| {
        let mut safety_copy = safety;
        (tb.common().meth.db_select_continue)(p, tb, arg1, &mut safety_copy)
    });
    tb.unlock();
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, bif_ix))
}

/// `ets_select_trap_1` and `ets_select_count_1`: resume a trapped select, and release the
/// fixation of an unsafe traversal once it no longer traps.
// Port of erts/emulator/beam/erl_db.c (ets_select_trap_1, ets_select_count_1), OTP-29.1.1.
fn ets_select_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    exp: fn() -> &'static arinsal_term::ExportEntry,
    select_continue: impl FnOnce(&crate::db::DbTableMethod) -> crate::db::DbSelectContinue,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [a1] = bif_args::<1>(reg);
    let Some(tid) = ets::select_continuation_tid(a1) else {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let mut tb = db_trap_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, exp);
    let mut safety = IterSafety::Safe;
    let cret = (select_continue(tb.common().meth))(p, &tb, a1, &mut safety);
    if !did_trap(p, &cret) && safety != IterSafety::Safe {
        debug_assert!(tb.is_fixed());
        tb = unfix_table_locked(p, tb);
    }
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret_exp(c_p, reg, cret, exp))
}

/// `ets:select/1`.
// Port of erts/emulator/beam/erl_db.c (ets_select_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select", 1);
    let [arg1] = bif_args::<1>(reg);
    ets_select1(c_p, reg, BIF_IX, arg1)
}

/// `ets:select/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select", 2);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, spec] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let cret = ets_select2(p, tb.into_read(), tid, spec, false);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:select/3`.
// Port of erts/emulator/beam/erl_db.c (ets_select_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select", 3);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, spec, limit] = bif_args::<3>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let cret = ets_select3(p, tb.into_read(), tid, spec, chunk, false);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:select_reverse/1`.
// Port of erts/emulator/beam/erl_db.c (ets_select_reverse_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_reverse_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select_reverse", 1);
    let [arg1] = bif_args::<1>(reg);
    ets_select1(c_p, reg, BIF_IX, arg1)
}

/// `ets:select_reverse/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_reverse_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_reverse_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select_reverse", 2);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, spec] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let cret = ets_select2(p, tb.into_read(), tid, spec, true);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:select_reverse/3`.
// Port of erts/emulator/beam/erl_db.c (ets_select_reverse_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_reverse_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select_reverse", 3);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, spec, limit] = bif_args::<3>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let cret = ets_select3(p, tb.into_read(), tid, spec, chunk, true);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `[{Pattern, [], [Result]}]` in the BIF's temporary heap: the match specification of
/// `ets:match/2,3` (`'$$'`) and `ets:match_object/2,3` (`'$_'`).
// Port of erts/emulator/beam/erl_db.c (ets_match_2, ets_match_object_2), OTP-29.1.1.
fn match_ms(buff: &mut [u64; 8], pattern: Term, result: arinsal_term::Atom) -> Term {
    let hp = buff.as_mut_ptr();
    let body = arinsal_term::cons_at(hp, Term::atom(result), Term::NIL);
    let clause = arinsal_term::tuple3_at(hp.wrapping_add(2), pattern, Term::NIL, body);
    arinsal_term::cons_at(hp.wrapping_add(6), clause, Term::NIL)
}

/// `ets:match/1`.
// Port of erts/emulator/beam/erl_db.c (ets_match_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "match", 1);
    let [arg1] = bif_args::<1>(reg);
    ets_select1(c_p, reg, BIF_IX, arg1)
}

/// `ets:match/2`.
// Port of erts/emulator/beam/erl_db.c (ets_match_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "match", 2);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, pattern] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARDOLLAR);
    let cret = ets_select2(p, tb.into_read(), tid, ms, false);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:match/3`.
// Port of erts/emulator/beam/erl_db.c (ets_match_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "match", 3);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, pattern, limit] = bif_args::<3>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARDOLLAR);
    let cret = ets_select3(p, tb.into_read(), tid, ms, chunk, false);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:match_object/1`.
// Port of erts/emulator/beam/erl_db.c (ets_match_object_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_object_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "match_object", 1);
    let [arg1] = bif_args::<1>(reg);
    ets_select1(c_p, reg, BIF_IX, arg1)
}

/// `ets:match_object/2`.
// Port of erts/emulator/beam/erl_db.c (ets_match_object_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_object_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "match_object", 2);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, pattern] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARUNDERSCORE);
    let cret = ets_select2(p, tb.into_read(), tid, ms, false);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:match_object/3`.
// Port of erts/emulator/beam/erl_db.c (ets_match_object_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_object_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "match_object", 3);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, pattern, limit] = bif_args::<3>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARUNDERSCORE);
    let cret = ets_select3(p, tb.into_read(), tid, ms, chunk, false);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `erlang:match_spec_test/3`.
// Port of erts/emulator/beam/erl_db_util.c (match_spec_test_3, match_spec_test), OTP-29.1.1.
pub(crate) extern "C" fn match_spec_test_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_MATCH_SPEC_TEST_3;
    let p = &mut crate::CP::bif_p(c_p);
    let [against, specification, dialect] = bif_args::<3>(reg);
    let dialect = match dialect.as_atom() {
        Some(atoms::TABLE) => MatchDialect::Table,
        Some(atoms::TRACE) => MatchDialect::Trace,
        _ => return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p)),
    };
    let cret = crate::db::match_spec::match_spec_test(p, against, specification, dialect);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:match_spec_compile/1`.
// Port of erts/emulator/beam/erl_db.c (ets_match_spec_compile_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_spec_compile_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_MATCH_SPEC_COMPILE_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [spec] = bif_args::<1>(reg);
    let cret = MatchProgram::compile(spec)
        .map(|program| program.reference(&mut ProcessHeapHandle(p.heap_mut())));
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:match_spec_run_r/3`: run a compiled program, consing each match onto the accumulator
/// and trapping with the tail when the reductions are used.
// Port of erts/emulator/beam/erl_db.c (ets_match_spec_run_r_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_spec_run_r_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_MATCH_SPEC_RUN_R_3;
    let p = &mut crate::CP::bif_p(c_p);
    let [mut lst, compiled, mut ret] = bif_args::<3>(reg);
    if lst != Term::NIL && lst.classify() != TermKind::List {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    let Some(mp) = MatchProgram::from_reference(compiled) else {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let mut i: isize = 0;
    while let Some((object, tail)) = ets::list_next(lst) {
        if i == crate::process::CONTEXT_REDS as isize {
            crate::natives::bif::bump_all_reds(p);
            return crate::native_hooks::from_raw(
                crate::natives::bif::erts_bif_prep_trap_ret(
                    p,
                    crate::bif_table::trap_export(BIF_IX),
                    &[lst, compiled, ret],
                )
                .word(),
            );
        }
        match mp.run(p, object) {
            Ok(Some(value)) => {
                ret = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).cons(value, ret);
            }
            Ok(None) => {}
            Err(error) => {
                return crate::native_hooks::from_raw(db_switch_cret(c_p, reg, Err(error), BIF_IX));
            }
        }
        lst = tail;
        i += 1;
    }
    if lst != Term::NIL {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    crate::natives::bif::bump_reds(p, i.clamp(0, i32::MAX as isize) as i32);
    crate::native_hooks::from_raw(bif_ret(ret))
}

/// `ets:is_compiled_ms/1`.
// Port of erts/emulator/beam/erl_db.c (ets_is_compiled_ms_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_is_compiled_ms_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(bif_ret(ets::boolean_term(
        MatchProgram::from_reference(reference).is_some(),
    )))
}

/// Scheduler-owned continuation state for `ets:all/0`.
// Port of erts/emulator/beam/erl_db.c (ErtsEtsAllYieldData), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct EtsAllYieldData {
    ongoing: Option<std::sync::Arc<crate::raw::ets::EtsAllRequest>>,
    hfrag: Option<arinsal_term::message::MessageHeapBlock>,
    pub(crate) tab: crate::db::EtsAllCursor,
    queue: crate::raw::ets::EtsAllRequests,
}

const ETS_ALL_TB_YCNT: usize = 200;
const ETS_ALL_TB_YCNT_START: usize = 10;

// Port of erts/emulator/beam/erl_db.c (ets_all_reply), OTP-29.1.1.
fn ets_all_reply(
    esdp: &crate::ErtsSchedulerData,
    state: &mut EtsAllYieldData,
    yield_count: &mut usize,
) -> bool {
    let tables = &crate::erts_sched_registers(esdp).ets_tables;
    let (mut heap, mut list) = if let Some(heap) = state.hfrag.take() {
        let list = heap.yielded_term();
        (heap, list)
    } else {
        state.tab = tables.last();
        // One boxed reference and one cons per table, plus the reference and reply tuple.
        let words = tables.table_count() * (3 + 2) + 3 + 3;
        (
            arinsal_term::message::MessageHeapBlock::with_words(words),
            Term::NIL,
        )
    };
    if tables.all_reply(&mut state.tab, &mut heap, &mut list, yield_count) {
        heap.store_yielded_term(list);
        state.hfrag = Some(heap);
        return true;
    }

    let request = state.ongoing.take().expect("an active ETS all request");
    let reference = Term::local_ref(&mut heap, request.refn);
    let mut reply = TermBuilder::new(&mut heap).tuple2(reference, list);
    heap.resize_to_used(&mut reply);
    let recipient = request.take_recipient(esdp.no() - 1);
    crate::erts_queue_system_message(
        esdp,
        &recipient,
        crate::process::Message::from_heap_block(reply, heap),
    );
    state.tab = crate::db::EtsAllCursor::default();
    false
}

// Port of erts/emulator/beam/erl_db.c (handle_ets_all_request), OTP-29.1.1.
fn handle_ets_all_request(
    esdp: &crate::ErtsSchedulerData,
    request: std::sync::Arc<crate::raw::ets::EtsAllRequest>,
) {
    let mut state = crate::erts_sched_registers(esdp).ets_all.borrow_mut();
    if state.ongoing.is_none() && state.queue.is_empty() {
        state.ongoing = Some(request);
        let mut yield_count = ETS_ALL_TB_YCNT;
        if ets_all_reply(esdp, &mut state, &mut yield_count) {
            esdp.erts_more_yield_aux_work();
        }
    } else {
        state.queue.push(esdp.no() - 1, request);
    }
}

// Port of erts/emulator/beam/erl_db.c (handle_ets_all_request), OTP-29.1.1.
pub(crate) fn scheduled_ets_all_request(request: std::sync::Arc<crate::raw::ets::EtsAllRequest>) {
    crate::erts_get_scheduler_data(|esdp| handle_ets_all_request(esdp, request))
        .expect("ETS all request runs on a normal scheduler");
}

/// Continue yielded ETS listing requests within this scheduler's auxiliary work budget.
// Port of erts/emulator/beam/erl_db.c (erts_handle_yielded_ets_all_request), OTP-29.1.1.
pub(crate) fn erts_handle_yielded_ets_all_request(esdp: &crate::ErtsSchedulerData) -> bool {
    let data = crate::erts_sched_registers(esdp);
    let mut state = data.ets_all.borrow_mut();
    let mut yield_count = ETS_ALL_TB_YCNT;
    loop {
        if state.ongoing.is_none() {
            if state.queue.is_empty() {
                return false;
            }
            if yield_count < ETS_ALL_TB_YCNT_START && yield_count > data.ets_tables.table_count() {
                return true;
            }
            state.ongoing = state.queue.pop(esdp.no() - 1);
        }
        if ets_all_reply(esdp, &mut state, &mut yield_count) {
            return true;
        }
    }
}

/// Send each scheduler's table list to the calling process under a common reference.
// Port of erts/emulator/beam/erl_db.c (ets_internal_request_all_0), OTP-29.1.1.
pub(crate) extern "C" fn ets_internal_request_all_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let reference = crate::erts_proc_sched_data(p, |p, esdp| {
        // Port of erts/emulator/beam/erl_db.c:3716 (ets_internal_request_all_0), OTP-29.1.1.
        let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
        let refn = reference
            .local_ref_numbers()
            .expect("erts_make_ref returns an ordinary local reference");
        let request = crate::raw::ets::EtsAllRequest::new(
            crate::erts_current_proc_ref(esdp),
            refn,
            esdp.scheduler_count(),
        );
        if esdp.scheduler_count() > 1 {
            crate::raw::ets::schedule_ets_all_request(esdp.scheduler_count(), &request);
        }
        handle_ets_all_request(esdp, request);
        reference
    })
    .expect("ETS all request BIF runs on a normal scheduler");
    crate::native_hooks::from_raw(crate::native_hooks::raw(reference))
}

// Port of erts/emulator/beam/erl_db.c (scheduled_remove_sched_table), OTP-29.1.1.
pub(crate) fn scheduled_remove_sched_table(table: crate::db::DbTablePtr) {
    crate::erts_get_scheduler_data(|esdp| {
        let data = crate::erts_sched_registers(esdp);
        data.ets_tables
            .remove_sched_table(table.table(), &mut data.ets_all.borrow_mut().tab);
    })
    .expect("ETS list removal runs on the creating scheduler");
}

/// Clear the tid and unlink the table from its creating scheduler once.
// Port of erts/emulator/beam/erl_db.c (tid_clear, delete_sched_table), OTP-29.1.1.
pub(crate) fn tid_clear(esdp: &crate::ErtsSchedulerData, table: &crate::db::DbTable) {
    let Some((sid, table)) = table.tid_clear() else {
        return;
    };
    if sid == esdp.no() {
        let data = crate::erts_sched_registers(esdp);
        data.ets_tables
            .remove_sched_table(table.table(), &mut data.ets_all.borrow_mut().tab);
    } else {
        crate::raw::ets::schedule_remove_sched_table(sid, table);
    }
}

/// `ets:select_count/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_count_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_count_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select_count", 2);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, spec] = bif_args::<2>(reg);
    let tb = db_bif_get_table!(c_p, reg, p, tid, DB_READ, DbLockKind::Read, BIF_IX).into_read();
    let cret = ets_select_fixed(p, &tb, |p, tb, safety| {
        (tb.common().meth.db_select_count)(p, tb, tid, spec, safety)
    });
    tb.unlock();
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// The frame of `ets_internal_select_delete_2` and `ets_select_replace_2`: as
/// [`ets_select_fixed`] under `LCK_WRITE_REC`.
// Port of erts/emulator/beam/erl_db.c (ets_internal_select_delete_2, ets_select_replace_2),
// OTP-29.1.1.
fn ets_select_modify_fixed(
    p: &mut crate::CP<'_>,
    tb: &mut ets::TableGuard<'_>,
    tid: Term,
    pattern: Term,
    select: crate::db::DbSelectModify,
) -> Result<Term, EtsError> {
    let caller = ets::c_p_id(p.process());
    let safety = tb.iteration_safety(caller);
    if safety == IterSafety::Unsafe {
        local_fix_table(tb);
    }
    let ret = select(p, tb, tid, pattern, safety);
    if did_trap(p, &ret) && safety != IterSafety::Safe {
        fix_table_locked(p, tb);
    }
    if safety == IterSafety::Unsafe {
        local_unfix_table(tb);
    }
    ret
}

/// `ets:internal_select_delete/2`.
// Port of erts/emulator/beam/erl_db.c (ets_internal_select_delete_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_internal_select_delete_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "internal_select_delete", 2);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, spec] = bif_args::<2>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let select = tb.common().meth.db_select_delete;
    let cret = ets_select_modify_fixed(p, &mut tb, tid, spec, select);
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets:select_replace/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_replace_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_replace_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::bif_index("ets", "select_replace", 2);
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, spec] = bif_args::<2>(reg);
    let mut tb = db_bif_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = if tb.table_type() == crate::db::TableType::Bag {
        Err(EtsError::BadArgCause(atoms::TABLE_TYPE))
    } else {
        let select = tb.common().meth.db_select_replace;
        ets_select_modify_fixed(p, &mut tb, tid, spec, select)
    };
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret(c_p, reg, cret, BIF_IX))
}

/// `ets_select_delete_trap_1` and `ets_select_replace_1`: resume a trapped
/// `ets:select_delete/2` or `ets:select_replace/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_delete_trap_1, ets_select_replace_1),
// OTP-29.1.1.
fn ets_select_modify_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    exp: fn() -> &'static arinsal_term::ExportEntry,
    select_continue: impl FnOnce(&crate::db::DbTableMethod) -> crate::db::DbSelectModifyContinue,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [a1] = bif_args::<1>(reg);
    let Some(tid) = ets::select_continuation_tid(a1) else {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let mut tb = db_trap_get_table!(c_p, reg, p, tid, DB_WRITE, DbLockKind::WriteRec, exp);
    let mut safety = IterSafety::Safe;
    let cret = (select_continue(tb.common().meth))(p, &mut tb, a1, &mut safety);
    if !did_trap(p, &cret) && safety != IterSafety::Safe {
        debug_assert!(tb.is_fixed());
        tb = unfix_table_locked(p, tb);
    }
    db_unlock(tb);
    crate::native_hooks::from_raw(db_switch_cret_exp(c_p, reg, cret, exp))
}

/// Continue a trapped `ets:select_delete/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_delete_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_delete_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    ets_select_modify_trap(c_p, reg, ets_select_delete_trap_export, |meth| {
        meth.db_select_delete_continue
    })
}

/// Continue a trapped `ets:select_replace/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_replace_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_replace_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    ets_select_modify_trap(c_p, reg, ets_replace_trap_export, |meth| {
        meth.db_select_replace_continue
    })
}
// Port of erts/emulator/beam/erl_db.c (ets_update_element_3/4), OTP-29.1.1.

// Port of erts/emulator/beam/erl_db.c (ets_update_counter_3/4), OTP-29.1.1.

/// `ets:delete_trap/1`, the hidden export `ets:delete/1` traps to.
// Port of erts/emulator/beam/erl_db.c (ets_delete_trap, free_table_continue), OTP-29.1.1.
pub(crate) extern "C" fn ets_delete_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [state] = bif_args::<1>(reg);
    let initial = p.heap().abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let deleting = crate::raw::ets::delete_trap_table(state);
    ets::free_table_continue(p.process(), &deleting, &mut reds);
    crate::native_hooks::from_raw(if reds < 0 {
        crate::natives::bif::bump_all_reds(p);
        crate::natives::bif::bif_trap_export(p, ets_delete_trap_export(), &[state])
    } else {
        crate::natives::bif::bump_reds(p, (initial - reds).clamp(0, i32::MAX as isize) as i32);
        crate::native_hooks::raw(Term::atom(atoms::TRUE))
    })
}

/// Continue a trapped hash `ets:select`.
// Port of erts/emulator/beam/erl_db.c (ets_select_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_select_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    ets_select_trap(c_p, reg, ets_select_trap_export, |meth| {
        meth.db_select_continue
    })
}

/// Continue a trapped `ets:select_count/2`.
// Port of erts/emulator/beam/erl_db.c (ets_select_count_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_count_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    ets_select_trap(c_p, reg, ets_count_trap_export, |meth| {
        meth.db_select_count_continue
    })
}

/// `CONTEXT_REDS * 10` list cells per pass of `ets:reverse/3`.
const REVERSE_CELLS: i64 = 40_000;
const CONTEXT_REDS: i64 = 4_000;

/// `ets:reverse/3`: move the cells of the first list onto the second, then return
/// `{Result, Continuation}`; trap to itself every 40000 cells.
// Port of erts/emulator/beam/erl_db_tree.c (ets_select_reverse), OTP-29.1.1.
pub(crate) extern "C" fn ets_reverse_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [a1, a2, a3] = bif_args::<3>(reg);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    if a1 == Term::NIL {
        return crate::native_hooks::from_raw(TermBuilder::new(&mut heap).tuple2(a2, a3).word());
    }
    let mut max_iter = REVERSE_CELLS;
    let mut list = a1;
    let mut result = a2;
    // SAFETY: the lists are terms of the running process's live heap.
    while let Some((head, tail)) = unsafe { list.cons_ref() } {
        max_iter -= 1;
        if max_iter == 0 {
            crate::natives::bif::bump_all_reds(p);
            return crate::native_hooks::from_raw(crate::natives::bif::bif_trap_export(
                p,
                crate::natives::ets::ets_reverse_export(),
                &[list, result, a3],
            ));
        }
        result = TermBuilder::new(&mut heap).cons(head, result);
        list = tail;
    }
    if list != Term::NIL {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    crate::natives::bif::bump_reds(
        p,
        (CONTEXT_REDS - max_iter / 10).clamp(0, i64::from(i32::MAX)) as i32,
    );
    let mut heap = ProcessHeapHandle(p.heap_mut());
    crate::native_hooks::from_raw(TermBuilder::new(&mut heap).tuple2(result, a3).word())
}
