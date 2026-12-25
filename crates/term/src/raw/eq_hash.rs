//! The `eq` entry the JIT calls and the continuation helpers shared by `eq` and `make_hash2`.
//!
//! Port of erts/emulator/beam/utils.c (`eq`) and erl_term_hashing.c (`make_hash2` array continuation), OTP-29.1.1.

use super::boxed::boxed_word;
use super::boxed::boxed_words_at;
use super::erl_map::HashMapNode;
use crate::{Header, Term};

/// `int eq(Eterm a, Eterm b)`: non-zero when the terms are exactly equal. BeamAsm calls this
/// symbol directly after its inline `is_same` / both-immediate tests, as erts' JIT calls utils.c.
// Port of erts/emulator/beam/utils.c:1125-1530 (eq), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn eq(a: Term, b: Term) -> i32 {
    i32::from(crate::ops::eq_walk(a, b))
}

/// Recovers the two unfinished arrays from `eq`'s WSTACK continuation.
// Port of erts/emulator/beam/utils.c:1511-1519 (eq, pop_next), OTP-29.1.1.
#[inline(always)]
pub(crate) fn eq_array_words<'a>(left: u64, right: u64, count: usize) -> (&'a [u64], &'a [u64]) {
    // SAFETY: eq saves the suffixes of two live term arrays of one length, which cannot move
    // during the walk.
    let suffix = |words: u64| unsafe { std::slice::from_raw_parts(words as *const u64, count) };
    (suffix(left), suffix(right))
}

/// `(half + other) * 5`, the end of `IHASH_MIX_ALPHA` and `IHASH_MIX_BETA`. Each mix waits for
/// `other`, the result of the one before, so the length of a hash is the time from `other` to the
/// result. The compiler would move the constant in `half` behind the multiplication, into that
/// path.
// Port of erts/emulator/beam/erl_term_hashing.c (IHASH_MIX_ALPHA, IHASH_MIX_BETA), OTP-29.1.1.
#[inline(always)]
pub(crate) fn ihash_mix_end(half: u64, other: u64) -> u64 {
    let mixed: u64;
    // SAFETY: two instructions on registers; no memory, stack or flags are assumed or kept.
    unsafe {
        core::arch::asm!(
            #[cfg(target_arch = "x86_64")]
            "add {mixed}, {other}",
            #[cfg(target_arch = "x86_64")]
            "lea {mixed}, [{mixed} + {mixed} * 4]",
            #[cfg(target_arch = "aarch64")]
            "add {mixed}, {mixed}, {other}",
            #[cfg(target_arch = "aarch64")]
            "add {mixed}, {mixed}, {mixed}, lsl #2",
            mixed = inlateout(reg) half => mixed,
            other = in(reg) other,
            options(pure, nomem, nostack),
        );
    }
    mixed
}

/// Selects the term array of two map objects after matching their headers and sizes.
// Port of erts/emulator/beam/utils.c:1446-1486 (eq, MAP_SUBTAG), OTP-29.1.1.
#[inline(always)]
pub(crate) fn eq_map_arrays<'h>(
    left: Term,
    right: Term,
    header: Header,
) -> Option<(&'h [u64], &'h [u64])> {
    if header.map_kind() == crate::MAP_HEADER_TAG_FLATMAP_HEAD {
        let size = usize::try_from(boxed_word(left, 1)).unwrap();
        if size != usize::try_from(boxed_word(right, 1)).unwrap() {
            return None;
        }
        let count = if size == 0 { 0 } else { size + 1 };
        Some((
            boxed_words_at(left, 2, count),
            boxed_words_at(right, 2, count),
        ))
    } else {
        let a = HashMapNode::from_header(left, header);
        let b = HashMapNode::from_header(right, header);
        if a.map_size() != b.map_size() {
            return None;
        }
        let range = a.child_range();
        Some((
            boxed_words_at(left, range.start, range.len()),
            boxed_words_at(right, range.start, range.len()),
        ))
    }
}
