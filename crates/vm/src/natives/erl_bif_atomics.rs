//! Port of erts/emulator/beam/erl_bif_atomics.c and erl_bif_counters.c, OTP-29.1.1.
//!
//! The arrays live in the payload of their magic-reference binary, and each BIF is a
//! `bif_table[].f` body called with `(c_p, reg, I)`.

use super::bif::{bif_badarg, bif_error, bif_system_limit, erts_bif_prep_error};
use crate::Process;
use crate::natives::sys::schedulers_total;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{
    MAGIC_BIN_DATA_OFFSET, MagicBin, MagicRef, Term, TermBuilder, atoms, exc, global_atoms,
};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

const ERTS_ATOMIC64_SIZE: usize = 8;
const ERTS_CACHE_LINE_SIZE: usize = 64;
const ATOMICS_PER_CACHE_LINE: usize = ERTS_CACHE_LINE_SIZE / ERTS_ATOMIC64_SIZE;
const OPT_SIGNED: usize = 1;

enum AtomicCells {
    Signed(Vec<AtomicI64>),
    Unsigned(Vec<AtomicU64>),
}

/// `AtomicsRef { int is_signed; UWord vlen; erts_atomic64_t v[]; }`.
// Port of erts/emulator/beam/erl_bif_atomics.c (AtomicsRef), OTP-29.1.1.
struct AtomicsArray {
    cells: AtomicCells,
    signed: bool,
    len: usize,
    memory: usize,
    #[cfg(test)]
    dropped: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

#[cfg(test)]
impl Drop for AtomicsArray {
    fn drop(&mut self) {
        if let Some(dropped) = &self.dropped {
            dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Fixed `CountersRef` header; `u[1]` and the remaining lines occupy the magic binary tail.
// Port of erts/emulator/beam/erl_bif_counters.c (CountersRef), OTP-29.1.1.
#[repr(C)]
struct CountersArray {
    arity: usize,
}

fn integer(term: Term) -> Option<arinsal_etf::BigInt> {
    crate::natives::raw::integer(term)
}

fn unsigned_word(term: Term) -> Option<usize> {
    usize::try_from(integer(term)?.to_u64()?).ok()
}

// Port of erts/emulator/beam/big.c (term_to_UWord), OTP-29.1.1.
fn term_to_uword(term: Term) -> Result<usize, u64> {
    let value = integer(term).ok_or(exc::EXC_BADARG)?;
    if value.is_negative() {
        return Err(exc::EXC_BADARG);
    }
    usize::try_from(value.to_u64().ok_or(exc::EXC_SYSTEM_LIMIT)?).map_err(|_| exc::EXC_SYSTEM_LIMIT)
}

fn signed_value(term: Term) -> Option<i64> {
    integer(term)?.to_i64()
}

fn unsigned_value(term: Term) -> Option<u64> {
    integer(term)?.to_u64()
}

/// `term_to_Sint64(term) || term_to_Uint64(term)`, retaining the 64-bit pattern.
// Port of erts/emulator/beam/erl_bif_atomics.c (get_incr) and erl_bif_counters.c (get_incr),
// OTP-29.1.1.
fn arithmetic_value(term: Term) -> Option<i64> {
    let value = integer(term)?;
    value.to_i64().or_else(|| value.to_u64().map(|v| v as i64))
}

fn new_magic_ref<T: arinsal_term::MagicPayload>(
    process: &mut Process,
    payload: T,
    payload_size: usize,
) -> Term {
    let owner = MagicBin::with_erts_payload_size_and_refn(
        payload,
        payload_size,
        arinsal_sched::unique::next_ref_words(),
    );
    let mut heap = ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap).magic_ref(owner)
}

/// `erts_internal:atomics_new/2`.
// Port of erts/emulator/beam/erl_bif_atomics.c (erts_internal_atomics_new_2), OTP-29.1.1.
pub(crate) extern "C" fn atomics_new_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [count, opts] = crate::bif_table::bif_args::<2>(reg);
    let count = match term_to_uword(count) {
        Ok(count) => count,
        Err(reason) => return bif_error(c_p, reason),
    };
    if count == 0 {
        return bif_badarg(c_p);
    }
    let opts = match term_to_uword(opts) {
        Ok(opts) => opts,
        Err(reason) => return bif_error(c_p, reason),
    };
    let signed = opts & OPT_SIGNED != 0;
    let Some(payload_size) = count
        .checked_mul(ERTS_ATOMIC64_SIZE)
        .and_then(|bytes| bytes.checked_add(16))
    else {
        return bif_system_limit(c_p);
    };
    let cells = if signed {
        let mut cells = Vec::new();
        if cells.try_reserve_exact(count).is_err() {
            return bif_system_limit(c_p);
        }
        cells.extend((0..count).map(|_| AtomicI64::new(0)));
        AtomicCells::Signed(cells)
    } else {
        let mut cells = Vec::new();
        if cells.try_reserve_exact(count).is_err() {
            return bif_system_limit(c_p);
        }
        cells.extend((0..count).map(|_| AtomicU64::new(0)));
        AtomicCells::Unsigned(cells)
    };
    let array = AtomicsArray {
        cells,
        signed,
        len: count,
        memory: MAGIC_BIN_DATA_OFFSET + payload_size,
        #[cfg(test)]
        dropped: None,
    };
    new_magic_ref(process, array, payload_size).word()
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_get_2), OTP-29.1.1.
fn atomics_get(process: &mut Process, x: &[Term]) -> Term {
    let (reference, index_term) = (x[0], x[1]);
    reference
        .with_magic_payload::<AtomicsArray, _>(|array| {
            let index =
                unsigned_word(index_term).filter(|&index| index != 0 && index <= array.len)? - 1;
            let value = match &array.cells {
                AtomicCells::Signed(cells) => cells[index].load(Ordering::SeqCst),
                AtomicCells::Unsigned(cells) => cells[index].load(Ordering::SeqCst) as i64,
            };
            Some(atomic_term(process, array.signed, value))
        })
        .flatten()
        .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_put_3), OTP-29.1.1.
fn atomics_put(process: &mut Process, x: &[Term]) -> Term {
    let (reference, index_term, value_term) = (x[0], x[1], x[2]);
    reference
        .with_magic_payload::<AtomicsArray, _>(|array| {
            let index =
                unsigned_word(index_term).filter(|&index| index != 0 && index <= array.len)? - 1;
            match &array.cells {
                AtomicCells::Signed(cells) => {
                    cells[index].store(signed_value(value_term)?, Ordering::SeqCst)
                }
                AtomicCells::Unsigned(cells) => {
                    cells[index].store(unsigned_value(value_term)?, Ordering::SeqCst)
                }
            }
            Some(Term::atom(atoms::OK))
        })
        .flatten()
        .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_add_3, atomics_add_get_3), OTP-29.1.1.
fn atomics_add(process: &mut Process, x: &[Term], return_value: bool) -> Term {
    let (reference, index_term, increment_term) = (x[0], x[1], x[2]);
    reference
        .with_magic_payload::<AtomicsArray, _>(|array| {
            let index =
                unsigned_word(index_term).filter(|&index| index != 0 && index <= array.len)? - 1;
            let increment = arithmetic_value(increment_term)?;
            let value = match &array.cells {
                AtomicCells::Signed(cells) => cells[index]
                    .fetch_add(increment, Ordering::SeqCst)
                    .wrapping_add(increment),
                AtomicCells::Unsigned(cells) => cells[index]
                    .fetch_add(increment as u64, Ordering::SeqCst)
                    .wrapping_add(increment as u64)
                    as i64,
            };
            Some(if return_value {
                atomic_term(process, array.signed, value)
            } else {
                Term::atom(atoms::OK)
            })
        })
        .flatten()
        .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_exchange_3), OTP-29.1.1.
fn atomics_exchange(process: &mut Process, x: &[Term]) -> Term {
    let (reference, index_term, value_term) = (x[0], x[1], x[2]);
    reference
        .with_magic_payload::<AtomicsArray, _>(|array| {
            let index =
                unsigned_word(index_term).filter(|&index| index != 0 && index <= array.len)? - 1;
            let was = match &array.cells {
                AtomicCells::Signed(cells) => {
                    cells[index].swap(signed_value(value_term)?, Ordering::SeqCst)
                }
                AtomicCells::Unsigned(cells) => {
                    cells[index].swap(unsigned_value(value_term)?, Ordering::SeqCst) as i64
                }
            };
            Some(atomic_term(process, array.signed, was))
        })
        .flatten()
        .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_compare_exchange_4), OTP-29.1.1.
fn atomics_compare_exchange(process: &mut Process, x: &[Term]) -> Term {
    let (reference, index_term, expected_term, desired_term) = (x[0], x[1], x[2], x[3]);
    reference
        .with_magic_payload::<AtomicsArray, _>(|array| {
            let index =
                unsigned_word(index_term).filter(|&index| index != 0 && index <= array.len)? - 1;
            Some(match &array.cells {
                AtomicCells::Signed(cells) => match cells[index].compare_exchange(
                    signed_value(expected_term)?,
                    signed_value(desired_term)?,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => Term::atom(atoms::OK),
                    Err(was) => atomic_term(process, array.signed, was),
                },
                AtomicCells::Unsigned(cells) => match cells[index].compare_exchange(
                    unsigned_value(expected_term)?,
                    unsigned_value(desired_term)?,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => Term::atom(atoms::OK),
                    Err(was) => atomic_term(process, array.signed, was as i64),
                },
            })
        })
        .flatten()
        .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_info_1), OTP-29.1.1.
fn atomics_info(process: &mut Process, x: &[Term]) -> Term {
    let reference = x[0];
    reference
        .with_magic_payload::<AtomicsArray, _>(|array| {
            let maximum = if array.signed {
                signed_term(process, i64::MAX)
            } else {
                integer_term(process, u64::MAX)
            };
            let minimum = if array.signed {
                signed_term(process, i64::MIN)
            } else {
                integer_term(process, 0)
            };
            let size = integer_term(process, array.len as u64);
            let memory = integer_term(process, array.memory as u64);
            let mut heap = ProcessHeapHandle(&mut process.heap);
            arinsal_maps::from_list(
                &[
                    (
                        Term::atom(global_atoms().intern("max").expect("OTP atom")),
                        maximum,
                    ),
                    (
                        Term::atom(global_atoms().intern("min").expect("OTP atom")),
                        minimum,
                    ),
                    (
                        Term::atom(global_atoms().intern("size").expect("OTP atom")),
                        size,
                    ),
                    (
                        Term::atom(global_atoms().intern("memory").expect("OTP atom")),
                        memory,
                    ),
                ],
                &mut heap,
            )
            .expect("four distinct atom keys form a map")
        })
        .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_new_1), OTP-29.1.1.
fn counters_layout(arity: usize, slots: usize) -> Option<(usize, usize, usize)> {
    let cache_lines = slots.checked_mul(arity.div_ceil(ATOMICS_PER_CACHE_LINE))?;
    let cell_count = cache_lines.checked_mul(ATOMICS_PER_CACHE_LINE)?;
    let trailing_bytes = cache_lines.checked_mul(ERTS_CACHE_LINE_SIZE)?;
    let payload_size = std::mem::size_of::<CountersArray>().checked_add(trailing_bytes)?;
    let orig_size = MAGIC_BIN_DATA_OFFSET.checked_add(payload_size)?;
    Some((cell_count, trailing_bytes, orig_size))
}

// Port of erts/emulator/beam/erl_bif_counters.c (`ATOMICS_PER_COUNTER`), OTP-29.1.1.
fn scheduler_slots(process: &Process) -> usize {
    schedulers_total(process.runtime()) + 1
}

mod raw {
    use super::{
        CountersArray, ERTS_ATOMIC64_SIZE, MAGIC_BIN_DATA_OFFSET, MagicBin, MagicRef, Term,
    };
    use std::sync::atomic::AtomicI64;

    // Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_new_1), OTP-29.1.1.
    pub(super) fn initialize_counter_cells(owner: &MagicBin, cell_count: usize) {
        let cells = owner
            .trailing_ptr::<CountersArray>(std::mem::align_of::<AtomicI64>())
            .expect("counter payload trailing cells");
        for index in 0..cell_count {
            // SAFETY: `counters_new` allocated exactly `cell_count` aligned trailing slots; this
            // owner has not escaped or been cloned, so each zeroed slot is initialized once.
            unsafe {
                cells
                    .cast::<AtomicI64>()
                    .add(index)
                    .write(AtomicI64::new(0));
            }
        }
    }

    // Port of erts/emulator/beam/erl_bif_counters.c (`get_ref`, `get_ref_cnt`), OTP-29.1.1.
    pub(super) fn with_counter_reference<R>(
        reference: Term,
        slots: usize,
        visit: impl FnOnce(&CountersArray, &[AtomicI64]) -> R,
    ) -> Option<R> {
        // SAFETY: callers pass a live BIF argument, which roots its magic binary for this call.
        let magic = unsafe { reference.magic_ref() }?;
        let array = magic.downcast_ref::<CountersArray>()?;
        let (cell_count, _, memory) = super::counters_layout(array.arity, slots)?;
        with_counter_cells(magic, cell_count, memory, |cells| visit(array, cells))
    }

    fn with_counter_cells<R>(
        magic: &MagicRef,
        cell_count: usize,
        memory: usize,
        visit: impl FnOnce(&[AtomicI64]) -> R,
    ) -> Option<R> {
        let cells_bytes = cell_count.checked_mul(ERTS_ATOMIC64_SIZE)?;
        let expected_memory = MAGIC_BIN_DATA_OFFSET
            .checked_add(std::mem::size_of::<CountersArray>())?
            .checked_add(cells_bytes)?;
        if expected_memory != memory || magic.orig_size() != memory {
            return None;
        }
        let cells = magic.trailing_ptr::<CountersArray>(std::mem::align_of::<AtomicI64>())?;
        // SAFETY: the destructor identity, original size, and aligned trailing offset prove the
        // allocation contains `cell_count` initialized AtomicI64 values, and `magic` keeps it
        // alive until the callback returns.
        Some(visit(unsafe {
            std::slice::from_raw_parts(cells.cast::<AtomicI64>(), cell_count)
        }))
    }
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_new_1), OTP-29.1.1.
fn new_counter_array(arity: usize, slots: usize) -> Option<MagicBin> {
    let (cell_count, trailing_bytes, memory) = counters_layout(arity, slots)?;
    let owner = MagicBin::with_trailing_and_refn(
        CountersArray { arity },
        trailing_bytes,
        std::mem::align_of::<AtomicI64>(),
        memory,
        arinsal_sched::unique::next_ref_words(),
    );
    raw::initialize_counter_cells(&owner, cell_count);
    Some(owner)
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_new_1), OTP-29.1.1.
fn counters_new(process: &mut Process, x: &[Term]) -> Term {
    let count = match term_to_uword(x[0]) {
        Ok(count) => count,
        Err(reason) => return erts_bif_prep_error(process, reason),
    };
    if count == 0 {
        return erts_bif_prep_error(process, exc::EXC_BADARG);
    }
    let slots = scheduler_slots(process);
    if count > usize::MAX / (ERTS_ATOMIC64_SIZE * 2 * slots) {
        return erts_bif_prep_error(process, exc::EXC_SYSTEM_LIMIT);
    }
    let owner = new_counter_array(count, slots).expect("validated counter layout");
    let mut heap = ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap).magic_ref(owner)
}

fn counter_cell(cells: &[AtomicI64], index: usize, scheduler: usize, slots: usize) -> &AtomicI64 {
    // Port of erts/emulator/beam/erl_bif_counters.c (get_ref_cnt), OTP-29.1.1.
    let cache_line = (index / ATOMICS_PER_CACHE_LINE) * slots + scheduler;
    &cells[cache_line * ATOMICS_PER_CACHE_LINE + index % ATOMICS_PER_CACHE_LINE]
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_get_2), OTP-29.1.1.
fn counters_get(process: &mut Process, x: &[Term]) -> Term {
    let (reference, index_term) = (x[0], x[1]);
    let slots = scheduler_slots(process);
    raw::with_counter_reference(reference, slots, |array, cells| {
        let index =
            unsigned_word(index_term).filter(|&index| index != 0 && index <= array.arity)? - 1;
        let mut sum = 0_i64;
        for slot in 0..slots {
            sum = sum.wrapping_add(counter_cell(cells, index, slot, slots).load(Ordering::Relaxed));
        }
        Some(signed_term(process, sum))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_add_3), OTP-29.1.1.
fn counters_add(process: &mut Process, x: &[Term]) -> Term {
    let (reference, index_term, increment_term) = (x[0], x[1], x[2]);
    let slots = scheduler_slots(process);
    raw::with_counter_reference(reference, slots, |array, cells| {
        let index =
            unsigned_word(index_term).filter(|&index| index != 0 && index <= array.arity)? - 1;
        let increment = arithmetic_value(increment_term)?;
        // Port of erts/emulator/beam/erl_bif_counters.c:149-152 (`esdp->no`).
        let slot = arinsal_erts_process::current_normal_scheduler()
            .map(|worker| worker + 1)
            .unwrap_or(0);
        let cell = counter_cell(cells, index, slot, slots);
        let value = cell.load(Ordering::Relaxed).wrapping_add(increment);
        cell.store(value, Ordering::Relaxed);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_put_3), OTP-29.1.1.
fn counters_put(process: &mut Process, x: &[Term]) -> Term {
    let (reference, index_term, value_term) = (x[0], x[1], x[2]);
    let slots = scheduler_slots(process);
    raw::with_counter_reference(reference, slots, |array, cells| {
        let index =
            unsigned_word(index_term).filter(|&index| index != 0 && index <= array.arity)? - 1;
        let value = signed_value(value_term)?;
        let mut others = 0_i64;
        for slot in 1..slots {
            others = others
                .wrapping_add(counter_cell(cells, index, slot, slots).load(Ordering::Relaxed));
        }
        counter_cell(cells, index, 0, slots).store(value.wrapping_sub(others), Ordering::Relaxed);
        Some(Term::atom(atoms::OK))
    })
    .flatten()
    .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

// Port of erts/emulator/beam/erl_bif_counters.c (erts_internal_counters_info_1), OTP-29.1.1.
fn counters_info(process: &mut Process, x: &[Term]) -> Term {
    let reference = x[0];
    let slots = scheduler_slots(process);
    reference
        .with_magic_payload::<CountersArray, _>(|array| {
            let size = integer_term(process, array.arity as u64);
            let memory = integer_term(
                process,
                counters_layout(array.arity, slots)
                    .expect("validated counter layout")
                    .2 as u64,
            );
            let mut heap = ProcessHeapHandle(&mut process.heap);
            arinsal_maps::from_list(
                &[
                    (
                        Term::atom(global_atoms().intern("size").expect("OTP atom")),
                        size,
                    ),
                    (
                        Term::atom(global_atoms().intern("memory").expect("OTP atom")),
                        memory,
                    ),
                ],
                &mut heap,
            )
            .expect("two distinct atom keys form a map")
        })
        .unwrap_or_else(|| erts_bif_prep_error(process, exc::EXC_BADARG))
}

fn integer_term(process: &mut Process, value: u64) -> Term {
    let mut heap = ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap).int_from_u64(value)
}

fn signed_term(process: &mut Process, value: i64) -> Term {
    let mut heap = ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap).int_from_i64(value)
}

fn atomic_term(process: &mut Process, signed: bool, value: i64) -> Term {
    if signed {
        signed_term(process, value)
    } else {
        integer_term(process, value as u64)
    }
}

macro_rules! native_bif {
    ($name:ident, $body:ident, $arity:literal) => {
        /// Native BIF body.
        // Port of erts/emulator/beam/erl_bif_atomics.c / erl_bif_counters.c, OTP-29.1.1.
        pub(crate) extern "C" fn $name(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
            let Some(process) = crate::native_hooks::process_from_header(c_p) else {
                return 0;
            };
            let x = crate::bif_table::bif_args::<$arity>(reg);
            $body(process, &x).word()
        }
    };
}

native_bif!(atomics_get_2, atomics_get, 2);
native_bif!(atomics_put_3, atomics_put, 3);
fn atomics_add_only(process: &mut Process, x: &[Term]) -> Term {
    atomics_add(process, x, false)
}
native_bif!(atomics_add_3, atomics_add_only, 3);

fn atomics_add_get(process: &mut Process, x: &[Term]) -> Term {
    atomics_add(process, x, true)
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
    use arinsal_term::ProcessHeap;
    use std::sync::Arc;

    #[test]
    fn atomics_array_lifetime_follows_its_magic_ref_heap_owner() {
        arinsal_difftest::start_test_allocators();
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut heap = ProcessHeap::with_words(64);
        let reference = {
            let payload = AtomicsArray {
                cells: AtomicCells::Signed(vec![AtomicI64::new(0)]),
                signed: true,
                len: 1,
                memory: MAGIC_BIN_DATA_OFFSET + 24,
                dropped: Some(Arc::clone(&dropped)),
            };
            TermBuilder::new(&mut heap).magic_ref(MagicBin::with_erts_payload_size_and_refn(
                payload,
                24,
                arinsal_sched::unique::next_ref_words(),
            ))
        };
        assert!(reference.is_magic_ref());
        similar_asserts::assert_eq!(dropped.load(Ordering::SeqCst), 0);
        heap.collect(&mut [], &mut [], 0);
        similar_asserts::assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn counters_rows_share_the_magic_allocation_until_its_last_release() {
        arinsal_difftest::start_test_allocators();
        let (cell_count, _, memory) = counters_layout(9, 3).unwrap();
        let owner = new_counter_array(9, 3).unwrap();
        similar_asserts::assert_eq!(cell_count, 3 * 2 * ATOMICS_PER_CACHE_LINE);
        similar_asserts::assert_eq!(
            owner.orig_size(),
            MAGIC_BIN_DATA_OFFSET + std::mem::size_of::<usize>() + 3 * 2 * ERTS_CACHE_LINE_SIZE
        );
        similar_asserts::assert_eq!(owner.orig_size(), memory);

        let probe = owner.clone();
        let mut heap = ProcessHeap::with_words(64);
        let reference = TermBuilder::new(&mut heap).magic_ref(owner);
        let sum = raw::with_counter_reference(reference, 3, |array, cells| {
            similar_asserts::assert_eq!(array.arity, 9);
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

// erl_bif_atomics.c: atomics_destructor.
arinsal_term::magic_payload!(AtomicsArray => atomics_destructor);

// erl_bif_counters.c: counters_destructor.
arinsal_term::magic_payload!(CountersArray => counters_destructor);
