//! Searching for a needle of 2 to 32 bytes, for `bm_find_first_match` and
//! `bm_find_all_non_overlapping`.
//!
//! Boyer-Moore moves by at most the length of the needle and must read a byte and two tables
//! before it knows how far, so a short needle costs a dependent chain of loads every few bytes.
//! Here a block of positions is compared with the first and the last byte of the needle at once
//! and only positions that have both are looked at (docs/runtime/binary-search.md). The compiler
//! makes SSE2 or NEON code of the loop over words.

/// Longest needle searched this way. A longer one moves further per step than a block.
pub(super) const LONGEST: usize = 32;
/// Positions compared at once, in a haystack that has that many.
const BLOCK: usize = 32;

/// Why [`search`] stopped.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Search {
    /// `on_match` asked for it.
    Stopped,
    /// There is no further needle.
    Done,
    /// The reductions ran out; the search goes on at this position.
    Restart(usize),
}

/// Calls `on_match` with the position of every `needle` in `haystack` at or after `from` that
/// does not overlap the one before, until it returns `false`.
///
/// A block with another behind it costs one of `reds`, which is not 0. Boyer-Moore pays at least
/// that: for one it moves by at most the length of the needle, and `memchr` by eight bytes.
#[inline(always)]
pub(super) fn search(
    haystack: &[u8],
    from: usize,
    needle: &[u8],
    reds: &mut usize,
    on_match: impl FnMut(usize) -> bool,
) -> Search {
    debug_assert!((2..=LONGEST).contains(&needle.len()));
    let end = (haystack.len() + 1).saturating_sub(needle.len());
    match end {
        BLOCK.. => blocks::<{ BLOCK / 8 }>(haystack, from, end, needle, reds, on_match),
        8.. => blocks::<1>(haystack, from, end, needle, reds, on_match),
        _ => singly(haystack, from, end, needle, on_match),
    }
}

/// [`search`] over the positions below `end`, `WORDS` times eight at once. The last block ends at
/// `end` and may overlap the one before.
#[inline(always)]
fn blocks<const WORDS: usize>(
    haystack: &[u8],
    mut from: usize,
    end: usize,
    needle: &[u8],
    reds: &mut usize,
    mut on_match: impl FnMut(usize) -> bool,
) -> Search {
    while from < end {
        let base = from.min(end - 8 * WORDS);
        let candidates = candidates::<WORDS>(&haystack[base..], needle);
        if candidates.iter().fold(0, |any, word| any | word) != 0 {
            for (word, &bits) in candidates.iter().enumerate() {
                let mut bits = bits;
                while bits != 0 {
                    let at = base + 8 * word + bits.trailing_zeros() as usize / 8;
                    bits &= bits - 1;
                    if at >= from && is_inside(&haystack[at..], needle) {
                        from = at + needle.len();
                        if !on_match(at) {
                            return Search::Stopped;
                        }
                    }
                }
            }
        }
        from = from.max(base + 8 * WORDS);
        // At least one block a call, and at least one reduction left for the result.
        if from < end {
            *reds -= 1;
            if *reds == 0 {
                return Search::Restart(from);
            }
        }
    }
    Search::Done
}

/// [`search`] over the positions below `end`, fewer than a block.
#[inline(always)]
fn singly(
    haystack: &[u8],
    mut from: usize,
    end: usize,
    needle: &[u8],
    mut on_match: impl FnMut(usize) -> bool,
) -> Search {
    while from < end {
        if haystack[from] == needle[0] && haystack[from..].starts_with(needle) {
            if !on_match(from) {
                return Search::Stopped;
            }
            from += needle.len();
        } else {
            from += 1;
        }
    }
    Search::Done
}

/// Which of the first `8 * WORDS` positions have the first and the last byte of the needle: the
/// top bit of byte `n` of a word is set for its position `n`, all other bits are clear.
#[inline(always)]
fn candidates<const WORDS: usize>(haystack: &[u8], needle: &[u8]) -> [u64; WORDS] {
    const EACH: u64 = 0x0101_0101_0101_0101;
    const LOW_7: u64 = 0x7f * EACH;
    let last = needle.len() - 1;
    let words = |bytes: &[u8]| -> [[u8; 8]; WORDS] {
        *bytes.as_chunks().0.first_chunk().expect("a whole block")
    };
    let (starts, ends) = (words(haystack), words(&haystack[last..]));
    let first_byte = u64::from(needle[0]) * EACH;
    let last_byte = u64::from(needle[last]) * EACH;
    let mut candidates = [0; WORDS];
    for ((found, start), end) in candidates.iter_mut().zip(starts).zip(ends) {
        // A byte is 0 where both are equal. Adding to seven bits carries into no other byte.
        let other =
            (u64::from_le_bytes(start) ^ first_byte) | (u64::from_le_bytes(end) ^ last_byte);
        *found = !(((other & LOW_7) + LOW_7) | other | LOW_7);
    }
    candidates
}

/// Whether the bytes between the first and the last one are the needle's.
#[inline(always)]
fn is_inside(haystack: &[u8], needle: &[u8]) -> bool {
    let last = needle.len() - 1;
    last == 1 || haystack[1..last] == needle[1..last]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every length of haystack and needle around the block sizes, over alphabets small enough
    /// for false first and last bytes and for overlaps, against the plain search.
    #[test]
    fn matches_are_those_of_a_plain_search() {
        let mut state = 0x9e37_79b9_u32;
        let mut byte = |letters: u32| {
            state = state.wrapping_mul(0x0019_660d).wrapping_add(0x3c6e_f35f);
            b'a' + ((state >> 16) % letters) as u8
        };
        for letters in [1, 2, 3, 20] {
            for len in 0..140_usize {
                let haystack: Vec<u8> = (0..len).map(|_| byte(letters)).collect();
                for size in [2, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32] {
                    let from = len / 7;
                    let mut needle: Vec<u8> = (0..size).map(|_| byte(letters)).collect();
                    if len >= size && len % 2 == 0 {
                        needle.copy_from_slice(&haystack[len - size..]);
                    }
                    let (mut at, mut expected) = (from, Vec::new());
                    while at + size <= len {
                        if haystack[at..].starts_with(&needle) {
                            expected.push(at);
                            at += size;
                        } else {
                            at += 1;
                        }
                    }
                    let mut all = Vec::new();
                    let end = search(&haystack, from, &needle, &mut 1000, |at| {
                        all.push(at);
                        true
                    });
                    assert_eq!(
                        (end, &all),
                        (Search::Done, &expected),
                        "{haystack:?} {needle:?}"
                    );
                    let mut first = None;
                    let end = search(&haystack, from, &needle, &mut 1000, |at| {
                        first = Some(at);
                        false
                    });
                    assert_eq!(first, expected.first().copied());
                    assert_eq!(end == Search::Stopped, first.is_some());
                }
            }
        }
    }

    #[test]
    fn a_search_out_of_reductions_goes_on_where_it_stopped() {
        let mut haystack = vec![b'.'; 1000];
        haystack.extend_from_slice(b"needle");
        // The positions 3..=1000 are 32 blocks.
        for (budget, restarts) in [(1, 31), (4, 7), (32, 0)] {
            let (mut from, mut stops, mut found) = (3, 0, None);
            let mut reds = budget;
            while let Search::Restart(at) = search(&haystack, from, b"needle", &mut reds, |at| {
                found = Some(at);
                false
            }) {
                assert!(at > from, "no progress");
                (from, reds) = (at, budget);
                stops += 1;
            }
            assert_eq!((found, stops), (Some(1000), restarts), "{budget}");
            assert_ne!(reds, 0);
        }
    }
}
