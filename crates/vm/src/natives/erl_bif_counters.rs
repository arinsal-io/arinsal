//! Port of erts/emulator/beam/erl_bif_counters.c, OTP-29.1.1.

mod raw;

use super::bif::{bif_badarg, bif_error, bif_system_limit};
use crate::bif_table::bif_args;
use crate::utils::uint_words;
use arinsal_arith::big::{term_to_uword, to_i64, to_u64};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, HeapReservation, ProcessHeapHandle, Term, TermBuilder, atoms};
use std::sync::atomic::{AtomicI64, Ordering};

// Port of erts/emulator/beam/erl_bif_counters.c (get_incr), OTP-29.1.1.
fn get_incr(term: Term) -> Option<i64> {
    to_i64(term).or_else(|| to_u64(term).map(|value| value as i64))
}

/// `erts_internal:counters_new/1`.
// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_new_1), OTP-29.1.1.
pub(crate) extern "C" fn counters_new_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [count] = bif_args::<1>(reg);
    let count = match term_to_uword(count) {
        Ok(0) => return bif_badarg(c_p),
        Ok(count) => count as usize,
        Err(freason) => return bif_error(c_p, freason),
    };
    if count > usize::MAX / (size_of::<AtomicI64>() * 2 * raw::atomics_per_counter()) {
        return bif_system_limit(c_p);
    }
    let owner = raw::new_counters_ref(count);
    let p = &mut crate::CP::bif_p(c_p);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).magic_ref(owner)
}

/// `erts_internal:counters_get/2`.
// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_get_2, bld_counter), OTP-29.1.1.
pub(crate) extern "C" fn counters_get_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index] = bif_args::<2>(reg);
    let Some(value) = raw::get(reference, index) else {
        return bif_badarg(c_p);
    };
    let p = &mut crate::CP::bif_p(c_p);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).int_from_i64(value)
}

/// `erts_internal:counters_add/3`.
// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_add_3), OTP-29.1.1.
pub(crate) extern "C" fn counters_add_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index, increment] = bif_args::<3>(reg);
    raw::get_ref_my_cnt(reference, index, |cell| {
        let increment = get_incr(increment)?;
        let sum = cell.load(Ordering::Relaxed).wrapping_add(increment);
        cell.store(sum, Ordering::Relaxed);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `erts_internal:counters_put/3`.
// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_put_3), OTP-29.1.1.
pub(crate) extern "C" fn counters_put_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index, value] = bif_args::<3>(reg);
    raw::put(reference, index, value).map_or_else(|| bif_badarg(c_p), |()| Term::atom(atoms::OK))
}

/// `erts_internal:counters_info/1`.
// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_info_1), OTP-29.1.1.
pub(crate) extern "C" fn counters_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const MAP2_SZ: usize = 8;
    let [reference] = bif_args::<1>(reg);
    let Some((arity, memory)) = raw::get_info(reference) else {
        return bif_badarg(c_p);
    };
    let (arity, memory) = (arity as u64, memory as u64);
    let hsz = MAP2_SZ + uint_words(arity) + uint_words(memory);
    let p = &mut crate::CP::bif_p(c_p);
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut bld = TermBuilder::new(&mut hp);
    let size_value = bld.int_from_u64(arity);
    let memory_value = bld.int_from_u64(memory);
    bld.map2(
        (Term::atom(atoms::MEMORY), memory_value),
        (Term::atom(atoms::SIZE), size_value),
    )
}
