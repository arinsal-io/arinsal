//! Port of erts/emulator/beam/erl_bif_atomics.c and erl_bif_counters.c, OTP-29.1.1.
//!
//! The arrays live in the payload of their magic-reference binary, and each BIF is a
//! `bif_table[].f` body called with `(c_p, reg, I)`.

use super::bif::{bif_badarg, bif_error, bif_system_limit, erts_bif_prep_error};
use crate::utils::{sint_words, uint_words};
use arinsal_arith::big::{term_to_uword, to_i64, to_u64};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, HeapAlloc, HeapReservation, ProcessHeapHandle};
use arinsal_term::{Term, TermBuilder, atoms, exc, map2_at};
use raw::{
    ATOMICS_PER_CACHE_LINE, AtomicsRef, CountersRef, ERTS_ATOMIC64_SIZE, atomics_per_counter,
};
use std::sync::atomic::{AtomicI64, Ordering};

const OPT_SIGNED: u64 = 1;

// Port of erts/emulator/beam/erl_bif_atomics.c (get_ref_ix), OTP-29.1.1.
fn get_ref_ix<R>(
    reference: Term,
    index: Term,
    visit: impl FnOnce(&AtomicsRef, &AtomicI64) -> R,
) -> Option<R> {
    raw::get_atomics_ref(reference, |p, v, _| {
        let ix = usize::try_from(term_to_uword(index).ok()?.checked_sub(1)?).ok()?;
        v.get(ix).map(|cell| visit(p, cell))
    })
    .flatten()
}

/// The 64-bit pattern of a new cell value, read by the array's signedness.
// Port of erts/emulator/beam/erl_bif_atomics.c (get_value), OTP-29.1.1.
fn get_value(p: &AtomicsRef, term: Term) -> Option<i64> {
    if p.is_signed() {
        to_i64(term)
    } else {
        to_u64(term).map(|value| value as i64)
    }
}

/// `term_to_Sint64(term) || term_to_Uint64(term)`, retaining the 64-bit pattern.
// Port of erts/emulator/beam/erl_bif_atomics.c (get_incr) and erl_bif_counters.c (get_incr),
// OTP-29.1.1.
fn get_incr(term: Term) -> Option<i64> {
    to_i64(term).or_else(|| to_u64(term).map(|value| value as i64))
}

/// `erts_internal:atomics_new/2`.
// Port of erts/emulator/beam/erl_bif_atomics.c (erts_internal_atomics_new_2), OTP-29.1.1.
pub(crate) extern "C" fn atomics_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [count, opts] = crate::bif_table::bif_args::<2>(reg);
    let count = match term_to_uword(count) {
        Ok(0) => return crate::native_hooks::from_raw(bif_badarg(c_p)),
        Ok(count) => count,
        Err(freason) => return crate::native_hooks::from_raw(bif_error(c_p, freason)),
    };
    let opts = match term_to_uword(opts) {
        Ok(opts) => opts,
        Err(freason) => return crate::native_hooks::from_raw(bif_error(c_p, freason)),
    };
    let Some(owner) = usize::try_from(count)
        .ok()
        .and_then(|count| raw::new_atomics_ref(opts & OPT_SIGNED != 0, count))
    else {
        return crate::native_hooks::from_raw(bif_system_limit(c_p));
    };
    let mut heap = ProcessHeapHandle(p.heap_mut());
    crate::native_hooks::from_raw(TermBuilder::new(&mut heap).magic_ref(owner).word())
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_get_2), OTP-29.1.1.
fn atomics_get(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    get_ref_ix(x[0], x[1], |array, cell| {
        atomic_term(p, array.is_signed(), cell.load(Ordering::SeqCst))
    })
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_put_3), OTP-29.1.1.
fn atomics_put(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    get_ref_ix(x[0], x[1], |array, cell| {
        cell.store(get_value(array, x[2])?, Ordering::SeqCst);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_add_3, atomics_add_get_3), OTP-29.1.1.
fn atomics_add(p: &mut crate::CP<'_>, x: &[Term], return_value: bool) -> Term {
    get_ref_ix(x[0], x[1], |array, cell| {
        let increment = get_incr(x[2])?;
        let was = cell.fetch_add(increment, Ordering::SeqCst);
        Some(if return_value {
            atomic_term(p, array.is_signed(), was.wrapping_add(increment))
        } else {
            Term::atom(atoms::OK)
        })
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_exchange_3), OTP-29.1.1.
fn atomics_exchange(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    get_ref_ix(x[0], x[1], |array, cell| {
        let was = cell.swap(get_value(array, x[2])?, Ordering::SeqCst);
        Some(atomic_term(p, array.is_signed(), was))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_compare_exchange_4), OTP-29.1.1.
fn atomics_compare_exchange(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    get_ref_ix(x[0], x[1], |array, cell| {
        let expected = get_value(array, x[2])?;
        let desired = get_value(array, x[3])?;
        Some(
            match cell.compare_exchange(expected, desired, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => Term::atom(atoms::OK),
                Err(was) => atomic_term(p, array.is_signed(), was),
            },
        )
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_info_1), OTP-29.1.1.
fn atomics_info(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    const MAP4_SZ: usize = 12;
    raw::get_atomics_ref(x[0], |array, _, memory| {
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
        // erts_map_from_ks_and_vs sorts the keys with their values.
        bld.flatmap_from_arrays(&keys, &values)
            .expect("the keys are distinct")
    })
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

/// The two array headers, their cells and every raw access to them. A header is built only
/// here, in a magic binary that holds exactly the cells its fields name, so `get_ref` can
/// hand out the cell array without further checks.
// Port of erts/emulator/beam/erl_bif_atomics.c (AtomicsRef, erts_internal_atomics_new_2,
// get_ref) and erl_bif_counters.c (CountersRef, erts_internal_counters_new_1, get_ref),
// OTP-29.1.1.
mod raw {
    use arinsal_alloc::typed::ErtsAlcType;
    use arinsal_term::{MAGIC_BIN_DATA_OFFSET, MagicBin, MagicPayload, Term};
    use std::sync::atomic::AtomicI64;

    pub(super) const ERTS_ATOMIC64_SIZE: usize = 8;
    pub(super) const ERTS_CACHE_LINE_SIZE: usize = 64;
    pub(super) const ATOMICS_PER_CACHE_LINE: usize = ERTS_CACHE_LINE_SIZE / ERTS_ATOMIC64_SIZE;

    /// `AtomicsRef { int is_signed; UWord vlen; erts_atomic64_t v[]; }`: the header of the
    /// magic binary payload; `v` follows it in the same block.
    #[repr(C)]
    pub(super) struct AtomicsRef {
        is_signed: bool,
        vlen: usize,
    }

    /// `CountersRef { UWord arity; union { v[8]; cache_line__ } u[]; }`: `u` follows the
    /// header in the same block.
    #[repr(C)]
    pub(super) struct CountersRef {
        arity: usize,
    }

    // erl_bif_atomics.c: atomics_destructor.
    arinsal_term::magic_payload!(AtomicsRef => atomics_destructor);

    // erl_bif_counters.c: counters_destructor.
    arinsal_term::magic_payload!(CountersRef => counters_destructor);

    /// `ATOMICS_PER_COUNTER`: `erts_no_schedulers + 1`, fixed by `erl_init`.
    pub(super) fn atomics_per_counter() -> usize {
        crate::erts_no_schedulers() + 1
    }

    /// The number of atomics behind a header.
    trait Cells: MagicPayload {
        fn cells(&self) -> usize;
    }

    impl Cells for AtomicsRef {
        fn cells(&self) -> usize {
            self.vlen
        }
    }

    impl Cells for CountersRef {
        fn cells(&self) -> usize {
            // `new_counters_ref` computed this product without overflow.
            atomics_per_counter()
                * self.arity.div_ceil(ATOMICS_PER_CACHE_LINE)
                * ATOMICS_PER_CACHE_LINE
        }
    }

    impl AtomicsRef {
        pub(super) fn is_signed(&self) -> bool {
            self.is_signed
        }

        pub(super) fn vlen(&self) -> usize {
            self.vlen
        }
    }

    impl CountersRef {
        pub(super) fn arity(&self) -> usize {
            self.arity
        }
    }

    /// The magic binary of `header` and its `cell_count` cells, each `erts_atomic64_init_nob`
    /// to zero. `None` when the size does not fit a word.
    fn new_ref<T: Cells>(header: T, cell_count: usize) -> Option<MagicBin> {
        let trailing = cell_count.checked_mul(ERTS_ATOMIC64_SIZE)?;
        let orig_size = (MAGIC_BIN_DATA_OFFSET + std::mem::size_of::<T>()).checked_add(trailing)?;
        debug_assert_eq!(header.cells(), cell_count);
        let owner = MagicBin::with_uninit_trailing_x_and_refn(
            ErtsAlcType::ATOMICS,
            header,
            trailing,
            std::mem::align_of::<AtomicI64>(),
            orig_size,
            crate::unique::next_ref_words(),
        );
        let cells = owner
            .trailing_ptr::<T>(std::mem::align_of::<AtomicI64>())
            .expect("atomic array trailing cells");
        for index in 0..cell_count {
            // SAFETY: the constructor allocated exactly `cell_count` aligned trailing slots; this
            // owner has not escaped or been cloned, so each slot is initialized once, before any
            // reader sees it.
            unsafe {
                cells
                    .cast::<AtomicI64>()
                    .add(index)
                    .write(AtomicI64::new(0));
            }
        }
        Some(owner)
    }

    pub(super) fn new_atomics_ref(is_signed: bool, vlen: usize) -> Option<MagicBin> {
        new_ref(AtomicsRef { is_signed, vlen }, vlen)
    }

    pub(super) fn new_counters_ref(arity: usize) -> Option<MagicBin> {
        let cell_count = atomics_per_counter()
            .checked_mul(arity.div_ceil(ATOMICS_PER_CACHE_LINE))?
            .checked_mul(ATOMICS_PER_CACHE_LINE)?;
        new_ref(CountersRef { arity }, cell_count)
    }

    /// `get_ref`: the header, if `reference` is a magic reference whose destructor is `T`'s,
    /// with its cell array and the binary's `orig_size`.
    fn get_ref<T: Cells, R>(
        reference: Term,
        visit: impl FnOnce(&T, &[AtomicI64], usize) -> R,
    ) -> Option<R> {
        // SAFETY: callers pass a live BIF argument, which roots its magic binary for this call.
        let magic = unsafe { reference.magic_ref() }?;
        let header = magic.downcast_ref::<T>()?;
        let cells = magic.trailing_ptr::<T>(std::mem::align_of::<AtomicI64>())?;
        // SAFETY: a `T` is built only by `new_ref` (its fields are private to this module),
        // which initialized `header.cells()` aligned atomics behind it; the count cannot
        // change afterwards, and `magic` keeps the block alive until `visit` returns.
        let v = unsafe { std::slice::from_raw_parts(cells.cast::<AtomicI64>(), header.cells()) };
        Some(visit(header, v, magic.orig_size()))
    }

    pub(super) fn get_atomics_ref<R>(
        reference: Term,
        visit: impl FnOnce(&AtomicsRef, &[AtomicI64], usize) -> R,
    ) -> Option<R> {
        get_ref(reference, visit)
    }

    pub(super) fn get_counters_ref<R>(
        reference: Term,
        visit: impl FnOnce(&CountersRef, &[AtomicI64], usize) -> R,
    ) -> Option<R> {
        get_ref(reference, visit)
    }
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_new_1), OTP-29.1.1.
fn counters_new(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    let count_word = match term_to_uword(x[0]) {
        Ok(count) => count,
        Err(freason) => return erts_bif_prep_error(p, freason),
    };
    let Ok(count) = usize::try_from(count_word) else {
        return erts_bif_prep_error(p, exc::EXC_SYSTEM_LIMIT);
    };
    if count == 0 {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    }
    if count > usize::MAX / (ERTS_ATOMIC64_SIZE * 2 * atomics_per_counter()) {
        return erts_bif_prep_error(p, exc::EXC_SYSTEM_LIMIT);
    }
    let owner = raw::new_counters_ref(count).expect("validated counter layout");
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).magic_ref(owner)
}

/// The zero-based counter: `term_to_UWord(index, &ix) && --ix < p->arity`.
// Port of erts/emulator/beam/erl_bif_counters.c (get_ref_cnt), OTP-29.1.1.
fn get_ref_cnt(p: &CountersRef, index: Term) -> Option<usize> {
    let ix = usize::try_from(term_to_uword(index).ok()?.checked_sub(1)?).ok()?;
    (ix < p.arity()).then_some(ix)
}

fn counter_cell(cells: &[AtomicI64], index: usize, scheduler: usize, slots: usize) -> &AtomicI64 {
    // Port of erts/emulator/beam/erl_bif_counters.c (get_ref_cnt), OTP-29.1.1.
    let cache_line = (index / ATOMICS_PER_CACHE_LINE) * slots + scheduler;
    &cells[cache_line * ATOMICS_PER_CACHE_LINE + index % ATOMICS_PER_CACHE_LINE]
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_get_2), OTP-29.1.1.
fn counters_get(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    let (reference, index_term) = (x[0], x[1]);
    let slots = atomics_per_counter();
    raw::get_counters_ref(reference, |array, cells, _| {
        let index = get_ref_cnt(array, index_term)?;
        let mut sum = 0_i64;
        for slot in 0..slots {
            sum = sum.wrapping_add(counter_cell(cells, index, slot, slots).load(Ordering::Relaxed));
        }
        Some(signed_term(p, sum))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_add_3), OTP-29.1.1.
fn counters_add(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    let (reference, index_term, increment_term) = (x[0], x[1], x[2]);
    let slots = atomics_per_counter();
    raw::get_counters_ref(reference, |array, cells, _| {
        let index = get_ref_cnt(array, index_term)?;
        let increment = get_incr(increment_term)?;
        // Port of erts/emulator/beam/erl_bif_counters.c (get_ref_my_cnt: `esdp->no`).
        let slot = crate::erts_get_scheduler_id();
        debug_assert!(slot > 0 && slot < slots);
        let cell = counter_cell(cells, index, slot, slots);
        let value = cell.load(Ordering::Relaxed).wrapping_add(increment);
        cell.store(value, Ordering::Relaxed);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_put_3), OTP-29.1.1.
fn counters_put(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    let (reference, index_term, value_term) = (x[0], x[1], x[2]);
    let slots = atomics_per_counter();
    raw::get_counters_ref(reference, |array, cells, _| {
        let index = get_ref_cnt(array, index_term)?;
        let value = to_i64(value_term)?;
        let mut others = 0_i64;
        for slot in 1..slots {
            others = others
                .wrapping_add(counter_cell(cells, index, slot, slots).load(Ordering::Relaxed));
        }
        counter_cell(cells, index, 0, slots).store(value.wrapping_sub(others), Ordering::Relaxed);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_info_1), OTP-29.1.1.
fn counters_info(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    const MAP2_SZ: usize = 8;
    raw::get_counters_ref(x[0], |array, _, memory| {
        let (arity, memory) = (array.arity() as u64, memory as u64);
        let hsz = MAP2_SZ + uint_words(arity) + uint_words(memory);
        let mut hp = HeapReservation::new(p.heap_mut(), hsz);
        let mut bld = TermBuilder::new(&mut hp);
        let size_value = bld.int_from_u64(arity);
        let memory_value = bld.int_from_u64(memory);
        map2_at(
            hp.alloc_halloc(MAP2_SZ),
            Term::atom(atoms::MEMORY),
            memory_value,
            Term::atom(atoms::SIZE),
            size_value,
        )
    })
    .unwrap_or_else(|| erts_bif_prep_error(p, exc::EXC_BADARG))
}

fn integer_term(p: &mut crate::CP<'_>, value: u64) -> Term {
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).int_from_u64(value)
}

fn signed_term(p: &mut crate::CP<'_>, value: i64) -> Term {
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).int_from_i64(value)
}

fn atomic_term(p: &mut crate::CP<'_>, signed: bool, value: i64) -> Term {
    if signed {
        signed_term(p, value)
    } else {
        integer_term(p, value as u64)
    }
}

macro_rules! native_bif {
    ($name:ident, $body:ident, $arity:literal) => {
        /// Native BIF body.
        // Port of erts/emulator/beam/erl_bif_atomics.c / erl_bif_counters.c, OTP-29.1.1.
        pub(crate) extern "C" fn $name(
            c_p: *mut ProcessHeader,
            reg: *mut Term,
            _i: arinsal_term::ErtsCodePtr,
        ) -> Term {
            let p = &mut crate::CP::bif_p(c_p);
            let x = crate::bif_table::bif_args::<$arity>(reg);
            $body(p, &x)
        }
    };
}

native_bif!(atomics_get_2, atomics_get, 2);
native_bif!(atomics_put_3, atomics_put, 3);
fn atomics_add_only(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    atomics_add(p, x, false)
}
native_bif!(atomics_add_3, atomics_add_only, 3);

fn atomics_add_get(p: &mut crate::CP<'_>, x: &[Term]) -> Term {
    atomics_add(p, x, true)
}
native_bif!(atomics_add_get_3, atomics_add_get, 3);
native_bif!(atomics_exchange_3, atomics_exchange, 3);
native_bif!(atomics_compare_exchange_4, atomics_compare_exchange, 4);
native_bif!(atomics_info_1, atomics_info, 1);
native_bif!(counters_new_1, counters_new, 1);
native_bif!(counters_get_2, counters_get, 2);
native_bif!(counters_add_3, counters_add, 3);
native_bif!(counters_put_3, counters_put, 3);
native_bif!(counters_info_1, counters_info, 1);

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::{MAGIC_BIN_DATA_OFFSET, ProcessHeap};
    use raw::ERTS_CACHE_LINE_SIZE;

    #[test]
    fn atomics_cells_share_the_magic_allocation_until_its_last_release() {
        let _ = crate::boot::test_scheduler_unstarted(1);
        let owner = raw::new_atomics_ref(true, 3).unwrap();
        similar_asserts::assert_eq!(std::mem::size_of::<raw::AtomicsRef>(), 16);
        similar_asserts::assert_eq!(
            owner.orig_size(),
            MAGIC_BIN_DATA_OFFSET + 16 + 3 * ERTS_ATOMIC64_SIZE
        );
        let probe = owner.clone();
        let mut heap = ProcessHeap::with_words(64);
        let reference = TermBuilder::new(&mut heap).magic_ref(owner);
        let seen = raw::get_atomics_ref(reference, |p, v, memory| {
            v[2].store(7, Ordering::SeqCst);
            (p.is_signed(), v.len(), v[2].load(Ordering::SeqCst), memory)
        });
        similar_asserts::assert_eq!(seen, Some((true, 3, 7, probe.orig_size())));
        similar_asserts::assert_eq!(probe.refc(), 2);
        heap.collect(&mut [], &mut [], 0);
        // The heap's reference is released by the sweep; only `probe` holds the block.
        similar_asserts::assert_eq!(probe.refc(), 1);
    }

    #[test]
    fn counters_rows_share_the_magic_allocation_until_its_last_release() {
        // Two schedulers: ATOMICS_PER_COUNTER is 3.
        let _ = crate::boot::test_scheduler_unstarted(2);
        let owner = raw::new_counters_ref(9).unwrap();
        let memory =
            MAGIC_BIN_DATA_OFFSET + std::mem::size_of::<usize>() + 3 * 2 * ERTS_CACHE_LINE_SIZE;
        similar_asserts::assert_eq!(owner.orig_size(), memory);

        let probe = owner.clone();
        let mut heap = ProcessHeap::with_words(64);
        let reference = TermBuilder::new(&mut heap).magic_ref(owner);
        let sum = raw::get_counters_ref(reference, |array, cells, _| {
            similar_asserts::assert_eq!(array.arity(), 9);
            similar_asserts::assert_eq!(cells.len(), 3 * 2 * ATOMICS_PER_CACHE_LINE);
            for slot in 0..3 {
                counter_cell(cells, 8, slot, 3).store((slot + 1) as i64, Ordering::Relaxed);
            }
            (0..3)
                .map(|slot| counter_cell(cells, 8, slot, 3).load(Ordering::Relaxed))
                .sum::<i64>()
        })
        .unwrap();
        similar_asserts::assert_eq!(sum, 6);
        heap.collect(&mut [], &mut [], 0);
        // The heap's reference is released by the sweep; only `probe` holds the block.
        similar_asserts::assert_eq!(probe.refc(), 1);
    }
}
