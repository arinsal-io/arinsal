//! Raw bit copies of the iolist BIFs.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy_bitstring), OTP-29.1.1.

use arinsal_term::Term;
use arinsal_term::raw::copy_binary_to_buffer;

/// Append bits to a binary result at the next write position.
#[inline]
pub(crate) fn copy_bits(
    target: &mut [u8],
    target_bit: usize,
    source: &[u8],
    source_bit: usize,
    bits: usize,
) {
    assert!(
        target_bit
            .checked_add(bits)
            .is_some_and(|end| end.div_ceil(8) <= target.len())
    );
    // SAFETY: the target has sufficient space, the prefix is initialized, and the borrows
    // guarantee disjoint ranges.
    unsafe { copy_binary_to_buffer(target.as_mut_ptr(), target_bit, source, source_bit, bits) };
}

/// `is_bitstring` and `ERTS_GET_BITSTRING` while walking the process's input iolist.
// Port of erts/emulator/beam/erl_iolist.c:176-180 and :213-217, OTP-29.1.1.
#[inline(always)]
pub(super) fn get_bitstring(obj: Term) -> Option<(*const u8, usize, usize)> {
    // SAFETY: obj is a live Erlang argument or one of its list cells' terms. Volatile
    // bitstrings are private to the process running this BIF.
    unsafe { arinsal_term::raw::get_bitstring(obj) }
}
