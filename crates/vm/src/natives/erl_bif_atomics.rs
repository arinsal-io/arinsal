//! Port of erts/emulator/beam/erl_bif_atomics.c, OTP-29.1.1.

mod raw;

use super::bif::{bif_badarg, bif_error, bif_system_limit};
use crate::bif_table::bif_args;
use crate::utils::{sint_words, uint_words};
use arinsal_arith::big::{term_to_uword, to_i64, to_u64};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, HeapReservation, ProcessHeapHandle, Term, TermBuilder, atoms};
use raw::{AtomicsRef, get_ref_ix};
use std::sync::atomic::Ordering;

const OPT_SIGNED: u64 = 1;

// Port of erts/emulator/beam/erl_bif_atomics.c (get_value), OTP-29.1.1.
fn get_value(p: &AtomicsRef, term: Term) -> Option<i64> {
    if p.is_signed() {
        to_i64(term)
    } else {
        to_u64(term).map(|value| value as i64)
    }
}

// Port of erts/emulator/beam/erl_bif_atomics.c (get_incr), OTP-29.1.1.
fn get_incr(term: Term) -> Option<i64> {
    to_i64(term).or_else(|| to_u64(term).map(|value| value as i64))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (bld_atomic), OTP-29.1.1.
fn bld_atomic(c_p: *mut ProcessHeader, array: &AtomicsRef, value: i64) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut bld = TermBuilder::new(&mut heap);
    if array.is_signed() {
        bld.int_from_i64(value)
    } else {
        bld.int_from_u64(value as u64)
    }
}

/// `erts_internal:atomics_new/2`.
// Port of erts/emulator/beam/erl_bif_atomics.c (erts_internal_atomics_new_2), OTP-29.1.1.
pub(crate) extern "C" fn atomics_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [count, opts] = bif_args::<2>(reg);
    let count = match term_to_uword(count) {
        Ok(0) => return bif_badarg(c_p),
        Ok(count) => count,
        Err(freason) => return bif_error(c_p, freason),
    };
    let opts = match term_to_uword(opts) {
        Ok(opts) => opts,
        Err(freason) => return bif_error(c_p, freason),
    };
    let Some(owner) = raw::new_atomics_ref(opts & OPT_SIGNED != 0, count as usize) else {
        return bif_system_limit(c_p);
    };
    let p = &mut crate::CP::bif_p(c_p);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).magic_ref(owner)
}

/// `atomics:get/2`.
// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_get_2), OTP-29.1.1.
pub(crate) extern "C" fn atomics_get_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index] = bif_args::<2>(reg);
    get_ref_ix(reference, index, |array, cell| {
        bld_atomic(c_p, array, cell.load(Ordering::SeqCst))
    })
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `atomics:put/3`.
// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_put_3), OTP-29.1.1.
pub(crate) extern "C" fn atomics_put_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index, value] = bif_args::<3>(reg);
    get_ref_ix(reference, index, |array, cell| {
        cell.store(get_value(array, value)?, Ordering::SeqCst);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `atomics:add/3`.
// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_add_3), OTP-29.1.1.
pub(crate) extern "C" fn atomics_add_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index, increment] = bif_args::<3>(reg);
    get_ref_ix(reference, index, |_, cell| {
        cell.fetch_add(get_incr(increment)?, Ordering::SeqCst);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `atomics:add_get/3`.
// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_add_get_3), OTP-29.1.1.
pub(crate) extern "C" fn atomics_add_get_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index, increment] = bif_args::<3>(reg);
    get_ref_ix(reference, index, |array, cell| {
        let increment = get_incr(increment)?;
        let was = cell.fetch_add(increment, Ordering::SeqCst);
        Some(bld_atomic(c_p, array, was.wrapping_add(increment)))
    })
    .flatten()
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `atomics:exchange/3`.
// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_exchange_3), OTP-29.1.1.
pub(crate) extern "C" fn atomics_exchange_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index, desired] = bif_args::<3>(reg);
    get_ref_ix(reference, index, |array, cell| {
        let was = cell.swap(get_value(array, desired)?, Ordering::SeqCst);
        Some(bld_atomic(c_p, array, was))
    })
    .flatten()
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `atomics:compare_exchange/4`.
// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_compare_exchange_4), OTP-29.1.1.
pub(crate) extern "C" fn atomics_compare_exchange_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference, index, expected, desired] = bif_args::<4>(reg);
    get_ref_ix(reference, index, |array, cell| {
        let expected = get_value(array, expected)?;
        let desired = get_value(array, desired)?;
        Some(
            match cell.compare_exchange(expected, desired, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => Term::atom(atoms::OK),
                Err(was) => bld_atomic(c_p, array, was),
            },
        )
    })
    .flatten()
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `atomics:info/1`.
// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_info_1), OTP-29.1.1.
pub(crate) extern "C" fn atomics_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const MAP4_SZ: usize = 12;
    let [reference] = bif_args::<1>(reg);
    raw::get_info(reference, |array, memory| {
        let p = &mut crate::CP::bif_p(c_p);
        let max = if array.is_signed() {
            i64::MAX as u64
        } else {
            u64::MAX
        };
        let min = if array.is_signed() { i64::MIN } else { 0 };
        let (vlen, memory) = (array.vlen() as u64, memory as u64);
        let hsz = uint_words(max) + sint_words(min) + uint_words(vlen) + uint_words(memory);
        // `erts_produce_heap(&factory, hsz, MAP4_SZ)`: the map goes in the same factory.
        let mut factory = HeapReservation::with_extra(p.heap_mut(), hsz, MAP4_SZ);
        let mut bld = TermBuilder::new(&mut factory);
        let keys = [atoms::MAX, atoms::MIN, atoms::SIZE, atoms::MEMORY].map(Term::atom);
        let values = [
            bld.int_from_u64(max),
            bld.int_from_i64(min),
            bld.int_from_u64(vlen),
            bld.int_from_u64(memory),
        ];
        bld.flatmap_from_arrays(&keys, &values)
            .expect("the keys are distinct")
    })
    .unwrap_or_else(|| bif_badarg(c_p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::{MAGIC_BIN_DATA_OFFSET, ProcessHeap};
    use similar_asserts::assert_eq;
    use std::sync::atomic::AtomicI64;

    #[test]
    fn atomics_cells_share_the_magic_allocation_until_its_last_release() {
        let _ = crate::boot::test_scheduler_unstarted(1);
        let owner = raw::new_atomics_ref(true, 3).unwrap();
        assert_eq!(size_of::<AtomicsRef>(), 16);
        assert_eq!(
            owner.orig_size(),
            MAGIC_BIN_DATA_OFFSET + 16 + 3 * size_of::<AtomicI64>()
        );
        let probe = owner.clone();
        let mut heap = ProcessHeap::with_words(64);
        let reference = TermBuilder::new(&mut heap).magic_ref(owner);
        let seen = get_ref_ix(reference, Term::small(3).unwrap(), |p, cell| {
            cell.store(7, Ordering::SeqCst);
            (p.is_signed(), p.vlen(), cell.load(Ordering::SeqCst))
        });
        assert_eq!(seen, Some((true, 3, 7)));
        assert_eq!(
            raw::get_info(reference, |_, bytes| bytes),
            Some(probe.orig_size())
        );
        assert_eq!(probe.refc(), 2);
        heap.collect(&mut [], &mut [], 0);
        // Sweeping the heap drops its count and leaves the probe as the sole owner.
        assert_eq!(probe.refc(), 1);
    }
}
