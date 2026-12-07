//! Port of erts/emulator/beam/bif.c (setelement_3), OTP-29.1.1.

use arinsal_term::ProcessHeap;

/// Validate `BIF_ARG_1..2`, reserve `arity + 1` words with `HAlloc`, copy the tuple with
/// non-overlapping `memcpy`, and overwrite slot `ix` with `BIF_ARG_3`. Calls `on_badarg`
/// before any allocation when an argument is invalid so `c_p` is never live across `HAlloc`
/// or `memcpy` and the error path stays cold.
// Port of erts/emulator/beam/bif.c:2976-3002 (setelement_3) and
// erts/emulator/beam/erl_term.h:203,530 (_is_not_boxed, is_tuple), OTP-29.1.1.
#[inline(always)]
pub(super) fn setelement_body(
    heap: &mut ProcessHeap,
    reg: *const u64,
    on_badarg: impl FnOnce() -> u64,
) -> u64 {
    // SAFETY: `reg` points to the 3 live BIF argument words (`BIF_ALIST_3`), which are valid
    // Erlang terms (never header words, so `word & 1 == 0` iff boxed per `erl_term.h:203`).
    // When boxed with an arityval header (`header & 63 == 0`), `ptr = tuple - 2` points to
    // `size = arity + 1` live words disjoint from `HAlloc`'s fresh `hp`, and `1 <= ix < size`.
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
        hp as u64 + 2
    }
}
