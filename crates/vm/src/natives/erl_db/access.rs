//! Access by key: ets:lookup, member, lookup_element, delete/2, delete_object, take, whereis and the raw access of erts_internal.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::{
    DbLockKind, db_bif_fail, db_bif_get_table, db_bif_lookup_table, db_find_table, db_get_table,
    db_lock_table, db_switch_cret, db_unlock,
};
use crate::bif_table::{bif_args, set_bif_arg};
use crate::db::{DB_INFO, DB_READ, DB_WRITE, EtsError, LockedHeap, LocklessHeap};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Incoming, ProcessHeapHandle, Term, VecHeap, atoms, copy_term};

/// The arguments of a lookup, copied from the heap of the process.
struct KeptArgs {
    args: [Term; 2],
    /// What `args` point to.
    _heap: VecHeap,
}

impl KeptArgs {
    fn copy(reg: *mut Term) -> Self {
        let mut heap = VecHeap::with_initial_chunk_words(16);
        let args = bif_args::<2>(reg).map(|arg| copy_term(arg, &mut heap));
        Self { args, _heap: heap }
    }
}

/// Collect to make room for `incoming`, the rows that a lookup has found, so that it copies them
/// once: a heap fragment is copied again by the collection after the BIF
/// (docs/runtime/ets-collect-first.md). The lookup holds nothing of the table any more; it is made
/// again with the arguments that this returns, and uses whatever it finds then, also when the table
/// or the rows changed meanwhile. `None` if there was no collection, see
/// `erts_garbage_collect_for_copy`; the registers are as before then.
///
/// The arguments are no roots of the collection: they are dead when the caller of the BIF collects
/// in OTP, and would make the heap larger here.
// Port of the collection inside a BIF in erts/emulator/beam/erl_process_dict.c (pd_hash_put),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn make_room(c_p: *mut ProcessHeader, reg: *mut Term, incoming: Incoming) -> Option<KeptArgs> {
    let kept = KeptArgs::copy(reg);
    crate::CP::bif_p(c_p)
        .erts_garbage_collect_for_copy(incoming)
        .then_some(kept)
}

/// `ets:lookup/2`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_lookup_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let mut no_room = Incoming::default();
    let ret = ets_lookup(c_p, reg, Some(&mut no_room));
    if ret.is_non_value() {
        return ets_lookup_without_value(c_p, reg, &no_room);
    }
    ret
}

/// The first lookup has failed, or there is no room for its rows.
#[cold]
#[inline(never)]
fn ets_lookup_without_value(c_p: *mut ProcessHeader, reg: *mut Term, no_room: &Incoming) -> Term {
    if no_room.words == 0 {
        return Term::NON_VALUE;
    }
    if let Some(kept) = make_room(c_p, reg, *no_room) {
        return ets_lookup_collected(c_p, reg, kept);
    }
    if crate::CP::bif_p(c_p).process().erts_c_p_state_exiting() {
        // `freason` of the exit is set, and an error of the lookup would replace it.
        return Term::NON_VALUE;
    }
    // The collection waits for a dirty scheduler. The rows go to a fragment, as in OTP.
    ets_lookup(c_p, reg, None)
}

/// The lookup after the collection of [`make_room`].
fn ets_lookup_collected(c_p: *mut ProcessHeader, reg: *mut Term, mut kept: KeptArgs) -> Term {
    let ret = ets_lookup(c_p, kept.args.as_mut_ptr(), None);
    let p = &mut crate::CP::bif_p(c_p);
    if ret.is_non_value() {
        // handle_error reads the arguments from the registers.
        for (index, arg) in kept.args.into_iter().enumerate() {
            let arg = copy_term(arg, &mut ProcessHeapHandle(p.heap_mut()));
            set_bif_arg(reg, index, arg);
        }
        return ret;
    }
    if p.heap().abi.mbuf.is_empty() {
        p.copied_by_collection();
    }
    // The rows have grown. The caller of the BIF cannot collect them: the first collection freed the
    // fragment that the caller takes for `live_hf_end`. All that is on `mbuf` now is of this BIF.
    if crate::raw::gc_ffi::gc_after_bif_desired(c_p) {
        return crate::raw::gc_ffi::erts_gc_after_bif_call_lhf(c_p, 0, ret, reg, 2);
    }
    ret
}

/// One lookup. The non-value with `no_room` set is not an error: the caller has to collect.
#[inline(always)]
fn ets_lookup(c_p: *mut ProcessHeader, reg: *mut Term, mut no_room: Option<&mut Incoming>) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_LOOKUP_2;
    let p = &mut crate::CP::bif_p(c_p);
    let [tid, key] = bif_args::<2>(reg);
    let tb = db_bif_lookup_table!(c_p, p, tid, BIF_IX, |tb| tb.lookup_lockless(
        key,
        LocklessHeap::new(ProcessHeapHandle(p.heap_mut()), no_room.as_deref_mut())
    ));
    let heap = LockedHeap::new(ProcessHeapHandle(p.heap_mut()), no_room.as_deref_mut());
    let ret = (tb.common().meth.db_get)(&tb, key, heap);
    db_unlock(tb);
    if ret.is_non_value() {
        return db_get_without_value(c_p, no_room);
    }
    ret
}

/// `db_get` has failed, unless it has reported that there is no room.
#[cold]
#[inline(never)]
fn db_get_without_value(c_p: *mut ProcessHeader, no_room: Option<&mut Incoming>) -> Term {
    if no_room.is_some_and(|rows| rows.words != 0) {
        return Term::NON_VALUE;
    }
    crate::natives::bif::bif_badarg(c_p)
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
    let tb = db_bif_lookup_table!(c_p, p, tid, BIF_IX, |tb| tb
        .member_lockless(key)
        .map(ets::boolean_term));
    let ret = ets::boolean_term((tb.common().meth.db_member)(&tb, key));
    db_unlock(tb);
    ret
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
    let index = pos.as_small().filter(|&index| index >= 1);
    let tb = db_bif_lookup_table!(c_p, p, tid, BIF_IX, |tb| index
        .and_then(|index| tb.lookup_element_lockless(
            key,
            index as usize,
            &mut ProcessHeapHandle(p.heap_mut())
        ))
        .map(|cret| db_switch_cret(c_p, cret, BIF_IX)));
    let Some(index) = index else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let cret = (tb.common().meth.db_get_element)(
        &tb,
        key,
        index as usize,
        &mut ProcessHeapHandle(p.heap_mut()),
    );
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let index = pos.as_small().filter(|&index| index >= 1);
    let or_default = |cret| match cret {
        // DB_ERROR_BADKEY
        Err(EtsError::BadArgCause(atoms::BADKEY)) => default,
        cret => db_switch_cret(c_p, cret, BIF_IX),
    };
    let tb = db_bif_lookup_table!(c_p, p, tid, BIF_IX, |tb| index
        .and_then(|index| tb.lookup_element_lockless(
            key,
            index as usize,
            &mut ProcessHeapHandle(p.heap_mut())
        ))
        .map(or_default));
    let Some(index) = index else {
        db_unlock(tb);
        return crate::natives::bif::bif_badarg(c_p);
    };
    let cret = (tb.common().meth.db_get_element)(
        &tb,
        key,
        index as usize,
        &mut ProcessHeapHandle(p.heap_mut()),
    );
    db_unlock(tb);
    or_default(cret)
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    (tb.common().meth.db_erase)(&mut tb, key);
    db_unlock(tb);
    Term::atom(atoms::TRUE)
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let cret = (tb.common().meth.db_erase_object)(&mut tb, object);
    db_unlock(tb);
    db_switch_cret(c_p, cret.map(|()| Term::atom(atoms::TRUE)), BIF_IX)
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
    let mut tb = db_bif_get_table!(c_p, p, tid, DB_WRITE, DbLockKind::WriteRec, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_take)(&mut tb, key, &mut heap);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_get_binary_info)(&tb, key, &mut heap);
    db_unlock(tb);
    db_switch_cret(c_p, cret, BIF_IX)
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_raw_first)(&tb, &mut heap);
    db_unlock(tb);
    db_switch_cret(
        c_p,
        cret.map(|first| first.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    )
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
    let tb = db_bif_get_table!(c_p, p, tid, DB_READ, DbLockKind::Read, BIF_IX);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let cret = (tb.common().meth.db_raw_next)(&tb, key, &mut heap);
    db_unlock(tb);
    db_switch_cret(
        c_p,
        cret.map(|next| next.unwrap_or(Term::atom(atoms::EOT))),
        BIF_IX,
    )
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
        return crate::natives::bif::bif_badarg(c_p);
    }
    let mut freason: u64 = 0;
    let Some(tb) = db_get_table(p, name, DB_INFO, DbLockKind::Read, &mut freason) else {
        if ets::fvalue_is_exi_id(p.heap()) {
            return Term::atom(atoms::UNDEFINED);
        }
        return db_bif_fail(c_p, freason, BIF_IX);
    };
    let res = tb.common().tid_term(&mut ProcessHeapHandle(p.heap_mut()));
    db_unlock(tb);
    res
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
        _ => return crate::natives::bif::bif_badarg(c_p),
    };
    p.heap_mut()
        .set_flag(arinsal_term::pflags::F_ETS_SUPER_USER, enabled);
    Term::atom(atoms::OK)
}

#[cfg(test)]
mod tests;
