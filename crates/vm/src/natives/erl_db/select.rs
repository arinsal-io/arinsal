//! ets:select, ets:match, ets:match_object and their reverse variants, and ets:reverse/3.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::fixation::{fix_table_locked, local_fix_table, local_unfix_table, unfix_table_locked};
use super::{
    DbLockKind, db_bif_fail, db_bif_fail_exp, db_bif_get_table, db_get_table, db_switch_cret,
    db_switch_cret_exp, db_trap_get_table, db_unlock, ets_select_trap_export,
};
use crate::bif_table::bif_args;
use crate::db::IterSafety;
use crate::db::match_spec::erts_match_set_release_result;
use crate::db::{DB_READ, EtsError};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::Cons;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, atoms};

/// `CONTEXT_REDS * 10` list cells per pass of `ets:reverse/3`.
const REVERSE_CELLS: i64 = 40_000;

pub(super) const CONTEXT_REDS: i64 = 4_000;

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
pub(super) fn did_trap(p: &crate::CP<'_>, ret: &Result<Term, EtsError>) -> bool {
    *ret == Ok(Term::NON_VALUE) && p.heap().abi.exc.freason == arinsal_term::exc::TRAP
}

/// The frame of a select that starts a traversal: `ITERATION_SAFETY`, `local_fix_table`
/// around the backend call and `fix_table_locked` when the call traps.
// Port of erts/emulator/beam/erl_db.c (ets_select2, ets_select3, ets_select1,
// ets_select_count_2, ets_select_reverse_2, ets_select_reverse_3), OTP-29.1.1.
pub(super) fn ets_select_fixed(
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
    let result = ets_select_fixed(p, &tb, |p, tb, safety| {
        (tb.common().meth.db_select)(p, tb, tid, ms, reverse, safety)
    });
    tb.unlock();
    erts_match_set_release_result(Some(p.process()));
    result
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
    let result = ets_select_fixed(p, &tb, |p, tb, safety| {
        (tb.common().meth.db_select_chunk)(p, tb, tid, ms, chunk_size, reverse, safety)
    });
    tb.unlock();
    erts_match_set_release_result(Some(p.process()));
    result
}

/// `ets_select1(p, bif_ix, arg1)`: select/1, select_reverse/1, match/1 and match_object/1 with
/// a page continuation.
// Port of erts/emulator/beam/erl_db.c (ets_select1), OTP-29.1.1.
fn ets_select1(c_p: *mut ProcessHeader, bif_ix: usize, arg1: Term) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    if ets::end_of_table(arg1) {
        return Term::atom(atoms::EOT);
    }
    let Some(tid) = ets::select_continuation_tid(arg1) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, bif_ix).into_read();
    let cret = ets_select_fixed(p, &tb, |p, tb, safety| {
        let mut safety_copy = safety;
        (tb.common().meth.db_select_continue)(p, tb, arg1, &mut safety_copy)
    });
    tb.unlock();
    let result = db_switch_cret(c_p, cret, bif_ix);
    erts_match_set_release_result(Some(p.process()));
    result
}

/// `ets_select_trap_1` and `ets_select_count_1`: resume a trapped select, and release the
/// fixation of an unsafe traversal once it no longer traps.
// Port of erts/emulator/beam/erl_db.c (ets_select_trap_1, ets_select_count_1), OTP-29.1.1.
pub(super) fn ets_select_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    exp: fn() -> &'static arinsal_term::ExportEntry,
    select_continue: impl FnOnce(&crate::db::DbTableMethod) -> crate::db::DbSelectContinue,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [a1] = bif_args::<1>(reg);
    let Some(tid) = ets::select_continuation_tid(a1) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let mut tb = db_trap_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, exp);
    let mut safety = IterSafety::Safe;
    let cret = (select_continue(tb.common().meth))(p, &tb, a1, &mut safety);
    if !did_trap(p, &cret) && safety != IterSafety::Safe {
        debug_assert!(tb.is_fixed());
        tb = unfix_table_locked(p, tb);
    }
    db_unlock(tb);
    let result = db_switch_cret_exp(c_p, cret, exp);
    erts_match_set_release_result(Some(p.process()));
    result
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
    ets_select1(c_p, BIF_IX, arg1)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let cret = ets_select2(p, tb.into_read(), tid, spec, false);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let cret = ets_select3(p, tb.into_read(), tid, spec, chunk, false);
    db_switch_cret(c_p, cret, BIF_IX)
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
    ets_select1(c_p, BIF_IX, arg1)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let cret = ets_select2(p, tb.into_read(), tid, spec, true);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let cret = ets_select3(p, tb.into_read(), tid, spec, chunk, true);
    db_switch_cret(c_p, cret, BIF_IX)
}

/// `[{Pattern, [], [Result]}]` in the BIF's temporary heap: the match specification of
/// `ets:match/2,3` (`'$$'`) and `ets:match_object/2,3` (`'$_'`).
// Port of erts/emulator/beam/erl_db.c (ets_match_2, ets_match_object_2), OTP-29.1.1.
fn match_ms(buff: &mut [u64; 8], pattern: Term, result: arinsal_term::Atom) -> Term {
    let mut hp = arinsal_term::raw::Uninit::from(&mut buff[..]);
    let body = hp.take(2).cons_at(Term::atom(result), Term::NIL);
    let clause = hp.take(4).tuple3_at(pattern, Term::NIL, body);
    hp.cons_at(clause, Term::NIL)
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
    ets_select1(c_p, BIF_IX, arg1)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARDOLLAR);
    let cret = ets_select2(p, tb.into_read(), tid, ms, false);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARDOLLAR);
    let cret = ets_select3(p, tb.into_read(), tid, ms, chunk, false);
    db_switch_cret(c_p, cret, BIF_IX)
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
    ets_select1(c_p, BIF_IX, arg1)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARUNDERSCORE);
    let cret = ets_select2(p, tb.into_read(), tid, ms, false);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(chunk) = chunk_size(limit) else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let mut buff = [0; 8];
    let ms = match_ms(&mut buff, pattern, atoms::DOLLARUNDERSCORE);
    let cret = ets_select3(p, tb.into_read(), tid, ms, chunk, false);
    db_switch_cret(c_p, cret, BIF_IX)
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
        return TermBuilder::new(&mut heap).tuple2(a2, a3);
    }
    let mut max_iter = REVERSE_CELLS;
    let mut list = a1;
    let mut result = a2;
    while let Ok(cell) = Cons::try_from(list) {
        let (head, tail) = cell.pair();
        max_iter -= 1;
        if max_iter == 0 {
            crate::natives::bif::bump_all_reds(p);
            return crate::natives::bif::bif_trap_export(
                p,
                crate::natives::ets::ets_reverse_export(),
                &[list, result, a3],
            );
        }
        result = TermBuilder::new(&mut heap).cons(head, result);
        list = tail;
    }
    if list != Term::NIL {
        return crate::natives::bif::bif_badarg(c_p);
    }
    crate::natives::bif::bump_reds(
        p,
        (CONTEXT_REDS - max_iter / 10).clamp(0, i64::from(i32::MAX)) as i32,
    );
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).tuple2(result, a3)
}
