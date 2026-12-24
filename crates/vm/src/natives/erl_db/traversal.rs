//! Traversal of a table in key order: slot, first, last, next, prev and their lookup variants.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::{DbLockKind, db_bif_fail, db_bif_get_table, db_get_table, db_switch_cret, db_unlock};
use crate::bif_table::bif_args;
use crate::db::DB_READ;
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, Term, atoms};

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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let Some(slot) = slot.as_small().and_then(|slot| usize::try_from(slot).ok()) else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_slot)(&tb, slot, &mut heap);
    db_unlock(tb);
    db_switch_cret(
        c_p,
        cret.map(|found| found.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    )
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_first)(&tb, &mut heap);
    db_unlock(tb);
    db_switch_cret(
        c_p,
        cret.map(|first| first.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    )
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_last)(&tb, &mut heap);
    db_unlock(tb);
    db_switch_cret(
        c_p,
        cret.map(|last| last.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    )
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_next)(&tb, key, &mut heap);
    db_unlock(tb);
    db_switch_cret(
        c_p,
        cret.map(|next| next.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    )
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_prev)(&tb, key, &mut heap);
    db_unlock(tb);
    db_switch_cret(
        c_p,
        cret.map(|prev| prev.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    )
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_first_lookup)(&tb, &mut heap);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_last_lookup)(&tb, &mut heap);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_next_lookup)(&tb, key, &mut heap);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    if ets::end_of_table(key) {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    }
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_prev_lookup)(&tb, key, &mut heap);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
}
