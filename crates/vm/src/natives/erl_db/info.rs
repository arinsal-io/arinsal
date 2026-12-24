//! ets:info/1 and ets:info/2.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::{
    DbLockKind, db_bif_fail, db_get_table, db_switch_cret, db_unlock, ets_info_binary_export,
};
use crate::bif_table::bif_args;
use crate::db::{DB_INFO, EtsError};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::Tuple2;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, atoms};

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
    crate::erts_proc_sched_data(p, |p, esdp| {
        // After the trap of a decentralized table the argument is `{SnapshotResult, Table}`.
        let (table, snapshot) = match Tuple2::try_from(arg1) {
            Ok(pair) => {
                let (snapshot, table) = pair.pair();
                match crate::raw::ets::snapshot_result_of(snapshot) {
                    Some(counters) => (table, Some(counters)),
                    None => (arg1, None),
                }
            }
            _ => (arg1, None),
        };
        let mut freason: u64 = 0;
        let Some(tb) = db_get_table(p, table, DB_INFO, DbLockKind::Read, &mut freason) else {
            if ets::fvalue_is_exi_id(p.heap()) {
                // The table no longer exists.
                return Term::atom(atoms::UNDEFINED);
            }
            // TRAP or invalid table identifier (not atom or magic reference).
            return db_bif_fail(c_p, freason, BIF_IX);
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
                    );
                }
                FlxctrSnapshot::TryAgainAfterTrap => {
                    db_unlock(tb);
                    return crate::natives::bif::erts_bif_prep_trap_ret(
                        p,
                        crate::bif_table::trap_export(BIF_IX),
                        &[table],
                    );
                }
            },
        };
        let mut heap = ProcessHeapHandle(p.heap_mut());
        let cret = tb.info_list_with_counters(tb.common(), &mut heap, Some(counters));
        db_unlock(tb);
        db_switch_cret(c_p, cret, BIF_IX)
    })
    .expect("native code runs inside an executor slice, which publishes its scheduler data")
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
            // `erts_make_integer` takes a `Uint`.
            counters.size as u64 as i128
        };
        // Port of erts/emulator/beam/big.c (erts_make_integer), OTP-29.1.1.
        let mut heap = ProcessHeapHandle(p.heap_mut());
        return TermBuilder::new(&mut heap).int_from_i128(value);
    }
    if item == Term::atom(atoms::BINARY) {
        return crate::natives::bif::bif_trap_export(p, ets_info_binary_export(), &[arg1]);
    }
    crate::erts_proc_sched_data(p, |p, esdp| {
        let mut freason: u64 = 0;
        let Some(tb) = db_get_table(p, arg1, DB_INFO, DbLockKind::Read, &mut freason) else {
            if ets::fvalue_is_exi_id(p.heap()) {
                return Term::atom(atoms::UNDEFINED);
            }
            return db_bif_fail(c_p, freason, BIF_IX);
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
                    );
                }
                FlxctrSnapshot::TryAgainAfterTrap => {
                    db_unlock(tb);
                    return crate::natives::bif::erts_bif_prep_trap_ret(
                        p,
                        crate::bif_table::trap_export(BIF_IX),
                        &[arg1, item],
                    );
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
        db_switch_cret(c_p, cret, BIF_IX)
    })
    .expect("native code runs inside an executor slice, which publishes its scheduler data")
}
