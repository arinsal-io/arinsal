//! Port of erts/emulator/beam/bif.c (setelement_3, list_to_tuple_1), OTP-29.1.1.

use arinsal_term::{HeapAlloc, ProcessHeap, Term};

/// Check the list length before building its tuple.
// Port of erts/emulator/beam/bif.c (list_to_tuple_1), OTP-29.1.1.
#[inline(always)]
pub(super) fn list_to_tuple_body(
    heap: &mut ProcessHeap,
    list: Term,
    on_badarg: impl FnOnce() -> Term,
) -> Term {
    let len = arinsal_term::raw::proper_list_len(list);
    if !(0..=super::ERTS_MAX_TUPLE_SIZE as isize).contains(&len) {
        return on_badarg();
    }
    // SAFETY: the count proves the arity and the BIF keeps the list's heap stable.
    unsafe { arinsal_term::raw::list_to_tuple(list, len as usize, heap) }
}

/// Validate `BIF_ARG_1..2`, reserve `arity + 1` words with `HAlloc`, copy the tuple with
/// non-overlapping `memcpy`, and overwrite slot `ix` with `BIF_ARG_3`. Calls `on_badarg`
/// before any allocation when an argument is invalid so `c_p` is never live across `HAlloc`
/// or `memcpy` and the error path stays cold.
// Port of erts/emulator/beam/bif.c:2976-3002 (setelement_3) and
// erts/emulator/beam/erl_term.h:203,530 (_is_not_boxed, is_tuple), OTP-29.1.1.
#[inline(always)]
pub(super) fn setelement_body(
    heap: &mut ProcessHeap,
    reg: *const Term,
    on_badarg: impl FnOnce() -> Term,
) -> Term {
    let reg = reg.cast::<u64>();
    // SAFETY: `reg` points to the 3 live BIF argument words (`BIF_ALIST_3`), which are valid
    // Erlang terms (never header words, so `word & 1 == 0` iff boxed per `erl_term.h:203`).
    // When boxed with an arityval header (`header & 63 == 0`), `ptr = tuple - 2` points to
    // `size = arity + 1` live words disjoint from `HAlloc`'s fresh `hp`, and `1 <= ix < size`.
    // The full copy followed by the slot write leaves a valid tuple at `hp`.
    unsafe {
        let index = reg.read();
        if index & 15 != 15 {
            return on_badarg();
        }
        let tuple = reg.add(1).read();
        if tuple & 1 != 0 {
            return on_badarg();
        }
        let ptr = tuple.wrapping_sub(2) as *const u64;
        let header = ptr.read();
        if header & 63 != 0 {
            return on_badarg();
        }
        let ix = ((index as i64) >> 4) as usize;
        let size = (header >> 6) as usize + 1;
        if ix == 0 || ix >= size {
            return on_badarg();
        }
        let hp = heap.alloc_halloc(size);
        std::ptr::copy_nonoverlapping(ptr, hp, size);
        hp.add(ix).write(reg.add(2).read());
        Term::from_raw_bits(hp as u64 + 2)
    }
}
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD), OTP-29.1.1.
// SAFETY: the trapping process owns the magic binary context through its private trap
// argument. It runs on one scheduler at a time, so payload accesses cannot overlap.
unsafe impl<T> arinsal_term::ExclusiveMagicPayload for crate::bif_traps::TrapContext<T> where
    Self: arinsal_term::MagicPayload
{
}
