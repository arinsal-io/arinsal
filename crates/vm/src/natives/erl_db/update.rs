//! ets:update_element and ets:update_counter.
//! Port of erts/emulator/beam/erl_db.c (ets_update_element_3/4, ets_update_counter_3/4), OTP-29.1.1.

use super::{DbLockKind, db_bif_fail, db_bif_get_table, db_get_table, db_switch_cret, db_unlock};
use crate::bif_table::bif_args;
use crate::db::{DB_WRITE, EtsError};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term, TermKind, atoms};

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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_element(p, &mut tb, key, ops, None);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_element(p, &mut tb, key, ops, Some(default));
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let mut cell = [std::mem::MaybeUninit::<u64>::uninit(); 5];
    let (operations, return_list) =
        if operation.as_small().is_some() || operation.bignum_digit_count().is_some() {
            let position = Term::small((tb.keypos() + 1) as i64)
                .expect("the counter position is a small integer");
            let (cell, tuple) = arinsal_term::raw::Uninit::from(&mut cell[..]).split_at(2);
            let tuple = tuple.tuple2_at(position, operation);
            (cell.cons_at(tuple, Term::NIL), false)
        } else if operation.classify() == TermKind::Tuple {
            (
                arinsal_term::raw::Uninit::from(&mut cell[..2]).cons_at(operation, Term::NIL),
                false,
            )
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_counter(p, &mut tb, key, incr, None);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = do_update_counter(p, &mut tb, key, incr, Some(default));
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
}
