//! ets:select_count, ets:select_delete and ets:select_replace and the traps they continue in.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::fixation::{fix_table_locked, local_fix_table, local_unfix_table, unfix_table_locked};
use super::select::{did_trap, ets_select_fixed, ets_select_trap};
use super::{
    DbLockKind, db_bif_fail, db_bif_fail_exp, db_bif_get_table, db_get_table, db_switch_cret,
    db_switch_cret_exp, db_trap_get_table, db_unlock, ets_count_trap_export,
    ets_replace_trap_export, ets_select_delete_trap_export,
};
use crate::bif_table::bif_args;
use crate::db::IterSafety;
use crate::db::match_spec::erts_match_set_release_result;
use crate::db::{DB_READ, DB_WRITE, EtsError};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term, atoms};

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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX).into_read();
    let cret = ets_select_fixed(p, &tb, |p, tb, safety| {
        (tb.common().meth.db_select_count)(p, tb, tid, spec, safety)
    });
    tb.unlock();
    let result = db_switch_cret(c_p, cret, BIF_IX);
    erts_match_set_release_result(Some(p.process()));
    result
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let select = tb.common().meth.db_select_delete;
    let cret = ets_select_modify_fixed(p, &mut tb, tid, spec, select);
    db_unlock(tb);
    let result = db_switch_cret(c_p, cret, BIF_IX);
    erts_match_set_release_result(Some(p.process()));
    result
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    if tb.table_type() == crate::db::TableType::Bag {
        db_unlock(tb);
        return db_switch_cret(c_p, Err(EtsError::BadArgCause(atoms::TABLE_TYPE)), BIF_IX);
    }
    let select = tb.common().meth.db_select_replace;
    let cret = ets_select_modify_fixed(p, &mut tb, tid, spec, select);
    db_unlock(tb);
    let result = db_switch_cret(c_p, cret, BIF_IX);
    erts_match_set_release_result(Some(p.process()));
    result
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
        return crate::natives::bif::bif_badarg(c_p);
    };
    let mut tb = db_trap_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, exp);
    let mut safety = IterSafety::Safe;
    let cret = (select_continue(tb.common().meth))(p, &mut tb, a1, &mut safety);
    if !did_trap(p, &cret) && safety != IterSafety::Safe {
        debug_assert!(tb.is_fixed());
        tb = unfix_table_locked(p, tb);
    }
    db_unlock(tb);
    let result = db_switch_cret_exp(c_p, cret, exp);
    erts_match_set_release_result(Some(p.process()));
    result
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
