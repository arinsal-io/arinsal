//! ets:insert/2 and ets:insert_new/2, with the list insert that traps with a magic-binary state.
//! Port of erts/emulator/beam/erl_db.c (ets_insert_2, ets_insert_new_2, ets_insert_2_list), OTP-29.1.1.

use super::{
    DbLockKind, ITERATIONS_PER_RED, db_bif_fail, db_bif_get_table, db_get_table, db_switch_cret,
    db_switch_cret_exp, db_unlock,
};
use crate::bif_table::bif_args;
use crate::db::busy::{ets_insert_2_list_destroy_copied_dbterms, ycf_consume_iteration};
use crate::db::{DB_WRITE, DbTable, EtsError, InsertListInfo, TableType, TableWriteGuard, Tid};
use crate::natives::ets;
use crate::proc_create::EtsInsert;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, MagicBin, Term, TermBuilder, atoms};
use std::sync::atomic::Ordering as AtomicOrdering;

/// What [`ets_insert_2_list_check`] found.
enum ListCheck {
    Valid,
    /// The slice is used up; the check goes on at the cursor.
    Yield,
    /// The cursor is at an object the table cannot hold, or at an improper tail.
    Invalid,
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

/// Check the objects from `cursor` on and count them in `checked`. The cursor is part of the state
/// a trap saves, so the check never starts again at the head of the list. `consumed`: the slice
/// before has paid for the object at the cursor.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_check), OTP-29.1.1.
fn ets_insert_2_list_check(
    keypos: usize,
    cursor: &mut Term,
    checked: &mut usize,
    loops: &mut isize,
    mut consumed: bool,
) -> ListCheck {
    while let Some((object, tail)) = ets::list_next(*cursor) {
        // YCF consumes the automatic loop reduction before entering its body and yields
        // at that point when the counter reaches zero.
        if !ycf_consume_iteration(loops, &mut consumed) {
            return ListCheck::Yield;
        }
        if DbTable::check_object(keypos, object).is_err() {
            return ListCheck::Invalid;
        }
        *cursor = tail;
        *checked += 1;
    }
    match *cursor == Term::NIL {
        true => ListCheck::Valid,
        false => ListCheck::Invalid,
    }
}

/// Whether the table holds the key of one of `objects`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_new_2_list_has_member), OTP-29.1.1.
fn ets_insert_new_2_list_has_member(
    table: &crate::db::TableWriteGuard<'_>,
    objects: Term,
    loops: &mut isize,
) -> Result<bool, EtsError> {
    let mut cursor = objects;
    while let Some((object, tail)) = ets::list_next(cursor) {
        *loops -= 1;
        if table.member_object(object)? {
            return Ok(true);
        }
        cursor = tail;
    }
    Ok(false)
}

/// Insert straight from the heap, so an object whose key is in the table overwrites the stored one
/// in place. Lookups see none or all of the objects.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_from_p_heap), OTP-29.1.1.
fn ets_insert_2_list_from_p_heap(
    tb: &mut ets::TableGuard<'_>,
    objects: Term,
    loops: &mut isize,
) -> Result<(), EtsError> {
    let status = tb.common().hide_from_lookups();
    let mut cursor = objects;
    let mut inserted = Ok(true);
    while let Some((object, tail)) = ets::list_next(cursor)
        && inserted.is_ok()
    {
        // One iteration, then `YCF_CONSUME_REDS(consumed_reds)`: 1, plus one per object
        // a bag's key chain walk passes.
        *loops -= 1;
        let mut consumed_reds = 1;
        inserted = (tb.common().meth.db_put)(tb, object, false, &mut consumed_reds);
        *loops -= consumed_reds;
        cursor = tail;
    }
    tb.common().show_to_lookups(status);
    inserted.map(drop)
}

/// Help with an insert that is installed in the table, as every other user of the table does.
/// Returns its result once it is complete, else `None`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list, the ETS_INSERT_2_LIST_GLOBAL case),
// OTP-29.1.1.
fn help_global_insert(
    p: &mut crate::CP<'_>,
    btid: &crate::db::Tid,
    info: &InsertListInfo,
) -> Result<Option<Term>, EtsError> {
    let pending = crate::raw::ets::btid2tab(btid).map(|table| {
        table.with(|shared| {
            let mut table = shared.write();
            table.has_insert_continuation(info) && !ets::continue_busy_table(p, &mut table)
        })
    });
    if pending == Some(true) {
        return Ok(None);
    }
    // A helper may have completed the insert before the table was deleted. If not, the call fails like
    // one whose table was gone before. erts sets `EXF_HAS_EXT_INFO` without `p->fvalue` here, and
    // its stack trace has the reference of the trap state in place of the list.
    let result = info.return_value.load(AtomicOrdering::Acquire);
    if result == Term::NON_VALUE.tagged_word() {
        return Err(EtsError::BadArgCause(arinsal_term::atoms::ID));
    }
    Ok(Some(ets::boolean_term(
        result == ets::boolean_term(true).tagged_word(),
    )))
}

/// `ets:insert/2` and `ets:insert_new/2` with a list of two or more objects.
///
/// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list, ets_insert_2_list_driver),
/// OTP-29.1.1. A list that fits the reductions left and is not for a `bag` goes in directly. Any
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
    // BUMP_REDS(p, (init_reds - reds) / ITERATIONS_PER_RED), also for a call that fails.
    let charge = |p: &mut crate::CP<'_>, loops: isize| {
        let used = (initial * ITERATIONS_PER_RED - loops) / ITERATIONS_PER_RED;
        crate::natives::bif::bump_reds(p, used.clamp(0, i32::MAX as isize) as i32);
    };
    let done = |p: &mut crate::CP<'_>, loops, yes| {
        charge(p, loops);
        Ok(ListInsert::Value(ets::boolean_term(yes)))
    };
    let fail = |p: &mut crate::CP<'_>, loops, error| {
        charge(p, loops);
        Err(error)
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
    // The error is kept over the slices that release the copies, as erts restores `p->fvalue`.
    let destroy_and_fail =
        |p: &mut crate::CP<'_>, btid, mut copied, mut loops, mut consumed, error| {
            match ets_insert_2_list_destroy_copied_dbterms(&mut copied, &mut loops, &mut consumed) {
                true => fail(p, loops, error),
                false => trap(btid, EtsInsert::Destroy { copied, error }),
            }
        };
    let (mut cursor, mut checked, prepared) = match progress {
        EtsInsert::Check { cursor, count } => (cursor, count, None),
        EtsInsert::Copy { cursor, prepared } => (cursor, 0, Some(prepared)),
        EtsInsert::Destroy { copied, error } => {
            return destroy_and_fail(p, btid, copied, loops, true, error);
        }
        EtsInsert::Global => {
            let info = state
                .and_then(|owner| owner.downcast_ref::<InsertListInfo>())
                .expect("global list insert retains its magic payload");
            return match help_global_insert(p, &btid, info)? {
                Some(result) => Ok(ListInsert::Value(result)),
                None => trap(btid, EtsInsert::Global),
            };
        }
    };
    let check_failure = |p: &mut crate::CP<'_>, btid, cursor: Term, count: usize, loops| {
        match ets_insert_2_list_lock_tbl(p, &btid, target) {
            Ok(tb) => {
                tb.unlock();
                fail(p, loops, EtsError::BadArg)
            }
            Err(EtsError::Busy) => trap(btid, EtsInsert::Check { cursor, count }),
            Err(error) => fail(p, loops, error),
        }
    };
    if prepared.is_none() {
        let consumed = state.is_some();
        match ets_insert_2_list_check(keypos, &mut cursor, &mut checked, &mut loops, consumed) {
            ListCheck::Valid => {}
            ListCheck::Yield => {
                return trap(
                    btid,
                    EtsInsert::Check {
                        cursor,
                        count: checked,
                    },
                );
            }
            ListCheck::Invalid => return check_failure(p, btid, cursor, checked, loops),
        }
    }
    if prepared.is_none()
        // Port of erts/emulator/beam/erl_db.c (can_insert_without_yield), OTP-29.1.1.
        && table_type != TableType::Bag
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
            Err(error) => return fail(p, loops, error),
        };
        let member = match insert_new {
            true => ets_insert_new_2_list_has_member(&table, objects, &mut loops),
            false => Ok(false),
        };
        let mut tb = ets::TableGuard::Write(table);
        let inserted = member.and_then(|member| {
            if !member {
                ets_insert_2_list_from_p_heap(&mut tb, objects, &mut loops)?;
            }
            Ok(!member)
        });
        db_unlock(tb);
        return match inserted {
            Ok(yes) => done(p, loops, yes),
            Err(error) => fail(p, loops, error),
        };
    }
    // erts keeps the table identity alive while copying but releases the global table registry
    // lock. A concurrent delete must be able to detach the table during this yielding phase.
    // Copy the list into table form so that other processes can help.
    let mut consumed = prepared.is_some();
    let mut prepared = prepared.unwrap_or_else(|| Vec::with_capacity(checked.min(1 << 20)));
    if cursor == Term::NIL && prepared.is_empty() {
        cursor = objects;
    }
    // Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_copy_term_list), OTP-29.1.1: the
    // generated loop yields before copying the current object when this consumes the slice.
    while let Some((object, tail)) = ets::list_next(cursor) {
        if !ycf_consume_iteration(&mut loops, &mut consumed) {
            return trap(btid, EtsInsert::Copy { cursor, prepared });
        }
        prepared.push(DbTable::prepare_object(
            table_type, compressed, keypos, object,
        )?);
        cursor = tail;
    }
    let mut table = match ets_insert_2_list_lock_tbl(p, &btid, target) {
        Ok(table) => table,
        Err(EtsError::Busy) => return trap(btid, EtsInsert::Copy { cursor, prepared }),
        Err(error) => return destroy_and_fail(p, btid, prepared.into(), loops, false, error),
    };
    let mut member_cursor = None;
    let mut destroy_copied = false;
    // Whether the loop that gives the slice up has paid for its next iteration.
    let mut consumed = false;
    if insert_new {
        for (index, object) in prepared.iter().enumerate() {
            // ets_insert_new_2_dbterm_list_has_member consumes one iteration per object.
            loops -= 1;
            if loops <= 0 {
                member_cursor = Some(index);
                consumed = true;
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
        ets_insert_2_list_destroy_copied_dbterms(&mut pending, &mut loops, &mut consumed);
    } else if member_cursor.is_none() {
        let status = table.common().hide_from_lookups();
        consumed = table.insert_prepared_batch(&mut pending, &mut loops);
        // For the rest of the list the table becomes busy below, under the same lock.
        if pending.is_empty() && loops > 0 {
            table.common().show_to_lookups(status);
        }
    }
    if pending.is_empty() && loops > 0 {
        table.unlock();
        return done(p, loops, !destroy_copied);
    }
    let owner = save_state(btid.clone(), EtsInsert::Global);
    table.begin_busy_insert_list(
        pending,
        member_cursor,
        destroy_copied,
        consumed,
        owner.clone(),
    );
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
        && let Err(error) = ets::handle_lacking_permission(&guard, p.process(), DB_WRITE)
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

/// `ets_insert_2_list_driver`: start a list insert, or continue the one its state binary holds,
/// and trap to the BIF itself with `(tid, state_mref)` until it has finished.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
fn ets_insert_2_list_driver<const NEW: bool>(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    p: &mut crate::CP<'_>,
    x: [Term; 2],
) -> Term {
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
        Ok(ListInsert::Value(value)) => value,
        Ok(ListInsert::Trap(owner)) => trap_list(p, NEW, tid, owner, state.map(|_| list)),
        Err(error) => {
            // `ERTS_BIF_ERROR_TRAPPED2(p, freason, BIF_TRAP_EXPORT(bix), ctx->tid, ctx->list)`.
            crate::bif_table::set_bif_arg(reg, 1, objects);
            db_switch_cret_exp(c_p, Err(error), || {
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
) -> Term {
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
        let tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
        db_unlock(tb);
        return Term::atom(atoms::TRUE);
    }
    let cons = ets::list_next(objects);
    if cons.is_some_and(|(_, tail)| tail != Term::NIL) || objects.is_magic_ref() {
        return ets_insert_2_list_driver::<false>(c_p, reg, p, [tid, objects]);
    }
    let insert_term = cons.map_or(objects, |(head, _)| head);
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    if let Err(error) = DbTable::check_object(tb.keypos(), insert_term) {
        db_unlock(tb);
        return db_switch_cret(c_p, Err(error), BIF_IX);
    }
    let mut consumed_reds = 0;
    let cret = (tb.common().meth.db_put)(&mut tb, insert_term, false, &mut consumed_reds);
    db_unlock(tb);
    crate::natives::bif::bump_reds(p, (consumed_reds / ITERATIONS_PER_RED) as i32);
    db_switch_cret(c_p, cret.map(|_| Term::atom(atoms::TRUE)), BIF_IX)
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
            p,
            tid,
            DB_WRITE,
            DbLockKind::WriteRec,
            crate::bif_table::BIF_ETS_INSERT_2
        );
        db_unlock(tb);
        return Term::atom(atoms::TRUE);
    }
    let cons = ets::list_next(objects);
    if cons.is_some_and(|(_, tail)| tail != Term::NIL) || objects.is_magic_ref() {
        return ets_insert_2_list_driver::<true>(c_p, reg, p, [tid, objects]);
    }
    let obj = cons.map_or(objects, |(head, _)| head);
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    if let Err(error) = DbTable::check_object(tb.keypos(), obj) {
        db_unlock(tb);
        return db_switch_cret(c_p, Err(error), BIF_IX);
    }
    let mut consumed_reds = 0;
    let cret = (tb.common().meth.db_put)(&mut tb, obj, true, &mut consumed_reds);
    db_unlock(tb);
    crate::natives::bif::bump_reds(p, (consumed_reds / ITERATIONS_PER_RED) as i32);
    db_switch_cret(c_p, cret.map(ets::boolean_term), BIF_IX)
}
