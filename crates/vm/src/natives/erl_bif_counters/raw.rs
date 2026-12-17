//! Port of erts/emulator/beam/erl_bif_counters.c (CountersRef), OTP-29.1.1.

use arinsal_alloc::typed::{ERTS_CACHE_LINE_SIZE, ErtsAlcType};
use arinsal_arith::big::{term_to_uword, to_i64};
use arinsal_term::{MAGIC_BIN_DATA_OFFSET, MagicBin, MagicRef, Term};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI64, Ordering};

const ATOMICS_PER_CACHE_LINE: usize = ERTS_CACHE_LINE_SIZE / size_of::<AtomicI64>();
type CacheLine = [AtomicI64; ATOMICS_PER_CACHE_LINE];

/// Inline cache-line strides, one for the base row and one per scheduler in each group.
#[repr(C)]
struct CountersRef {
    arity: usize,
    u: [CacheLine; 0],
}

arinsal_term::magic_payload!(CountersRef => counters_destructor);

/// `ATOMICS_PER_COUNTER`, fixed by scheduler initialization.
pub(super) fn atomics_per_counter() -> usize {
    crate::erts_no_schedulers() + 1
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_new_1), OTP-29.1.1.
pub(super) fn new_counters_ref(arity: usize) -> MagicBin {
    let rows = atomics_per_counter() * arity.div_ceil(ATOMICS_PER_CACHE_LINE);
    let trailing = rows * ERTS_CACHE_LINE_SIZE;
    let orig_size = MAGIC_BIN_DATA_OFFSET + size_of::<CountersRef>() + trailing;
    let bin = MagicBin::with_uninit_trailing_x_and_refn(
        ErtsAlcType::ATOMICS,
        CountersRef { arity, u: [] },
        trailing,
        align_of::<CacheLine>(),
        orig_size,
        crate::unique::next_ref_words(),
    );
    let u = bin
        .trailing_ptr::<CountersRef>(align_of::<CacheLine>())
        .expect("inline CountersRef rows")
        .cast::<CacheLine>();
    for row in 0..rows {
        // SAFETY: this unpublished binary has rows aligned slots for the initialized cache lines.
        unsafe {
            u.add(row)
                .write([const { AtomicI64::new(0) }; ATOMICS_PER_CACHE_LINE])
        };
    }
    bin
}

// Port of erts/emulator/beam/erl_bif_counters.c (get_ref), OTP-29.1.1.
fn get_ref<R>(
    reference: Term,
    visit: impl FnOnce(NonNull<CountersRef>, &MagicRef) -> R,
) -> Option<R> {
    // SAFETY: the live BIF argument roots its binary throughout visit.
    unsafe {
        let bin = reference.magic_ref2bin()?;
        Some(visit(MagicRef::data_ptr(bin)?, bin.as_ref()))
    }
}

// Port of erts/emulator/beam/erl_bif_counters.c (get_ref_cnt), OTP-29.1.1.
fn get_ref_cnt<R>(
    reference: Term,
    index: Term,
    sched_ix: usize,
    visit: impl FnOnce(*const CacheLine, usize, usize) -> R,
) -> Option<R> {
    get_ref(reference, |p, _| {
        let ix = (term_to_uword(index).ok()? as usize).wrapping_sub(1);
        // SAFETY: get_ref matched the CountersRef destructor and the argument roots its binary.
        let arity = unsafe { p.as_ref().arity };
        if ix >= arity {
            return None;
        }
        let slots = atomics_per_counter();
        debug_assert!(sched_ix < slots);
        let ui = (ix / ATOMICS_PER_CACHE_LINE) * slots + sched_ix;
        let vi = ix % ATOMICS_PER_CACHE_LINE;
        // SAFETY: arity bounds the group, sched_ix selects one of its rows, and new_counters_ref
        // initialized every row in the same allocation.
        let row = unsafe { (&raw const (*p.as_ptr()).u).cast::<CacheLine>().add(ui) };
        Some(visit(row, vi, slots))
    })
    .flatten()
}

// Port of erts/emulator/beam/erl_bif_counters.c (get_ref_my_cnt), OTP-29.1.1.
pub(super) fn get_ref_my_cnt<R>(
    reference: Term,
    index: Term,
    visit: impl FnOnce(&AtomicI64) -> R,
) -> Option<R> {
    let sched_ix = crate::erts_get_scheduler_data(|esdp| {
        debug_assert!(!esdp.sched_type.is_dirty() && esdp.no > 0);
        esdp.no
    });
    // SAFETY: erts_internal:counters_add/3 runs as a normal scheduler BIF.
    let sched_ix = unsafe { sched_ix.unwrap_unchecked() };
    get_ref_cnt(reference, index, sched_ix, |row, vi, _| {
        // SAFETY: get_ref_cnt selected a live, initialized row in the rooted binary.
        visit(unsafe { &(*row)[vi] })
    })
}

// Port of erts/emulator/beam/erl_bif_counters.c (get_ref_first_cnt), OTP-29.1.1.
fn get_ref_first_cnt<R>(
    reference: Term,
    index: Term,
    visit: impl FnOnce(&CacheLine, &[CacheLine], usize) -> R,
) -> Option<R> {
    get_ref_cnt(reference, index, 0, |row, vi, slots| {
        // SAFETY: sched_ix zero selects the base of a group containing slots initialized rows.
        unsafe { visit(&*row, std::slice::from_raw_parts(row.add(1), slots - 1), vi) }
    })
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_get_2), OTP-29.1.1.
pub(super) fn get(reference: Term, index: Term) -> Option<i64> {
    get_ref_first_cnt(reference, index, |base, rows, vi| {
        let mut acc = base[vi].load(Ordering::Relaxed);
        for row in rows {
            acc = acc.wrapping_add(row[vi].load(Ordering::Relaxed));
        }
        acc
    })
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_put_3), OTP-29.1.1.
pub(super) fn put(reference: Term, index: Term, value: Term) -> Option<()> {
    get_ref_first_cnt(reference, index, |base, rows, vi| {
        let value = to_i64(value)?;
        let mut acc = 0_i64;
        for row in rows {
            acc = acc.wrapping_add(row[vi].load(Ordering::Relaxed));
        }
        base[vi].store(value.wrapping_sub(acc), Ordering::Relaxed);
        Some(())
    })
    .flatten()
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_info_1), OTP-29.1.1.
pub(super) fn get_info(reference: Term) -> Option<(usize, usize)> {
    get_ref(reference, |p, bin| {
        // SAFETY: get_ref matched the CountersRef destructor and the argument roots its binary.
        (unsafe { p.as_ref() }.arity, bin.orig_size())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::{ProcessHeap, TermBuilder};
    use similar_asserts::assert_eq;

    #[test]
    fn counters_rows_share_the_magic_allocation_until_its_last_release() {
        // Two schedulers: ATOMICS_PER_COUNTER is 3.
        let _ = crate::boot::test_scheduler_unstarted(2);
        let owner = new_counters_ref(9);
        let memory = MAGIC_BIN_DATA_OFFSET + size_of::<usize>() + 3 * 2 * ERTS_CACHE_LINE_SIZE;
        assert_eq!(owner.orig_size(), memory);

        let probe = owner.clone();
        let mut heap = ProcessHeap::with_words(64);
        let reference = TermBuilder::new(&mut heap).magic_ref(owner);
        let index = Term::small(9).unwrap();
        get_ref_first_cnt(reference, index, |base, rows, vi| {
            assert_eq!(vi, 0);
            assert_eq!(rows.len(), 2);
            let mut last = base.as_ptr().addr();
            base[vi].store(1, Ordering::Relaxed);
            for (ix, row) in rows.iter().enumerate() {
                assert_eq!(row.as_ptr().addr() - last, ERTS_CACHE_LINE_SIZE);
                row[vi].store((ix + 2) as i64, Ordering::Relaxed);
                last = row.as_ptr().addr();
            }
        })
        .unwrap();
        assert_eq!(get_info(reference), Some((9, memory)));
        assert_eq!(get(reference, index), Some(6));
        heap.collect(&mut [], &mut [], 0);
        assert_eq!(probe.refc(), 1);
    }
}
