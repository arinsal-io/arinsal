//! Active index invariant of erts/emulator/beam/code_ix.c and code_ix.h, OTP-29.1.1.

use super::{Ordering, the_active_code_index};

#[inline(always)]
pub(super) fn active(ordering: Ordering) -> usize {
    let ix = the_active_code_index.load(ordering) as usize;
    // SAFETY: the global starts at zero and set_active_code_ix only publishes real indexes.
    unsafe { std::hint::assert_unchecked(ix < crate::ERTS_NUM_CODE_IX) };
    ix
}
