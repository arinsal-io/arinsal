//! Decimal digits of a bignum in chunks of nineteen, for `write_big_simple` in base ten.
//!
//! erts (big.c, write_big_simple) divides by 10^18 with a 128-bit division and then takes every
//! digit with a division by the base. Here the divisor is 10^19, whose top bit is set, so a
//! quotient digit needs two multiplications with a constant reciprocal, and eight digits are
//! formed in one word (docs/runtime/integer-to-text.md). The text is the same.

/// Digits of one chunk.
pub(super) const CHUNK_DIGITS: usize = 19;
const TEN19: u64 = 10_000_000_000_000_000_000;
/// `(2^128 - 1) / 10^19 - 2^64`: the reciprocal of Möller and Granlund, "Improved division by
/// invariant integers", for a divisor with its top bit set.
const RECIPROCAL: u64 = (u128::MAX / TEN19 as u128 - (1 << 64)) as u64;
const TEN8: u64 = 100_000_000;

/// `(high * 2^64 + low) / 10^19` and the remainder, for `high < 10^19` (algorithm 4 there).
#[inline(always)]
fn div_two_words(high: u64, low: u64) -> (u64, u64) {
    let estimate = (u128::from(RECIPROCAL) * u128::from(high))
        .wrapping_add((u128::from(high) << 64) | u128::from(low));
    let mut quotient = ((estimate >> 64) as u64).wrapping_add(1);
    let mut rest = low.wrapping_sub(quotient.wrapping_mul(TEN19));
    if rest > estimate as u64 {
        quotient = quotient.wrapping_sub(1);
        rest = rest.wrapping_add(TEN19);
    }
    if rest >= TEN19 {
        quotient += 1;
        rest -= TEN19;
    }
    (quotient, rest)
}

/// Divide `value` (least significant word first) by 10^19 in place; returns the remainder.
#[inline(always)]
pub(super) fn div_chunk(value: &mut [u64]) -> u64 {
    let mut rest = 0;
    for word in value.iter_mut().rev() {
        (*word, rest) = div_two_words(rest, *word);
    }
    rest
}

/// The eight decimal digits of `value < 10^8` as text, the first digit in the lowest byte.
#[inline(always)]
fn eight_digits(value: u64) -> u64 {
    const LOW_7: u64 = 0x0000_007f_0000_007f;
    const LOW_4: u64 = 0x000f_000f_000f_000f;
    // Two lanes of four digits, four lanes of two, eight of one.
    let fours = (value / 10_000) | ((value % 10_000) << 32);
    let hundreds = ((fours * 10_486) >> 20) & LOW_7;
    let twos = hundreds | ((fours - hundreds * 100) << 16);
    let tens = ((twos * 103) >> 10) & LOW_4;
    (tens | ((twos - tens * 10) << 8)) | 0x3030_3030_3030_3030
}

/// The text of a full chunk: three, eight and eight digits.
#[inline(always)]
pub(super) fn chunk_text(chunk: u64) -> ([u8; 3], [u8; 8], [u8; 8]) {
    let (high, low) = (chunk / TEN8, chunk % TEN8);
    let (top, middle) = (high / TEN8, high % TEN8);
    let [.., a, b, c] = eight_digits(top).to_le_bytes();
    (
        [a, b, c],
        eight_digits(middle).to_le_bytes(),
        eight_digits(low).to_le_bytes(),
    )
}

/// Split the last eight digits off a leading chunk that has more than eight.
#[inline(always)]
pub(super) fn split_eight(chunk: u64) -> Option<(u64, [u8; 8])> {
    (chunk >= TEN8).then(|| (chunk / TEN8, eight_digits(chunk % TEN8).to_le_bytes()))
}

/// The text of `value < 10^8` without leading zeros, right-aligned, and its length.
#[inline(always)]
pub(super) fn leading_text(value: u64) -> ([u8; 8], usize) {
    let text = eight_digits(value);
    let zeros = (text ^ 0x3030_3030_3030_3030).trailing_zeros() as usize / 8;
    (text.to_le_bytes(), 8 - zeros)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_digits_match_the_formatter() {
        let steps = (0..100_000_000_u64).step_by(9_973);
        for value in steps.chain([0, 9, 10, 99, 100, 9_999, 10_000, 99_999_999]) {
            assert_eq!(
                eight_digits(value).to_le_bytes(),
                *format!("{value:08}").as_bytes()
            );
            let (text, len) = leading_text(value);
            let plain = if value == 0 {
                String::new()
            } else {
                value.to_string()
            };
            assert_eq!(&text[8 - len..], plain.as_bytes());
        }
    }

    #[test]
    fn two_word_division_matches_u128() {
        let words = [
            0,
            1,
            2,
            TEN19 - 1,
            TEN19,
            TEN19 + 1,
            u64::MAX - 1,
            u64::MAX,
            1 << 63,
            (1 << 63) - 1,
            0x0123_4567_89ab_cdef,
            TEN19 / 2,
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let random = std::iter::repeat_with(|| {
            state = state.wrapping_mul(0xd1b5_4a32_d192_ed03).rotate_left(29) ^ 0x5555;
            (state % TEN19, state.rotate_left(17).wrapping_mul(state))
        });
        let edges = words
            .iter()
            .filter(|high| **high < TEN19)
            .flat_map(|&high| words.map(|low| (high, low)));
        for (high, low) in edges.chain(random.take(200_000)) {
            let whole = (u128::from(high) << 64) | u128::from(low);
            let expected = (whole / u128::from(TEN19), whole % u128::from(TEN19));
            let (quotient, rest) = div_two_words(high, low);
            assert_eq!((quotient.into(), rest.into()), expected, "{high} {low}");
        }
    }
}
