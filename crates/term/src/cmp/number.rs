//! The order of numbers.
// Port of erts/emulator/beam/utils.c (erts_cmp_compound) and big.c (big_comp), OTP-29.1.1.

use crate::bignum::{BIG_ARITY_FLOAT_MAX, big_to_double, double_to_big};
use crate::raw::{boxed_word, with_bignum_digits};
use crate::{NEG_BIG, Term};

/// `x < y ? -1 : x > y ? 1 : 0`, the three-way result of erts' `I_comp`, `erts_float_comp` and
/// the `a < b ? -1 : 1` branches of `erts_cmp_compound`.
#[inline(always)]
pub(super) fn sign3<T: PartialOrd>(x: T, y: T) -> isize {
    (x > y) as isize - (x < y) as isize
}

/// -1 or 1 for two values that are not equal.
#[inline(always)]
pub(super) fn sign2<T: PartialOrd>(x: T, y: T) -> isize {
    if x < y { -1 } else { 1 }
}

// Port of erts/emulator/beam/big.c (I_comp), OTP-29.1.1: size first, then digits from the top.
fn i_comp(x: &[u64], y: &[u64]) -> isize {
    if x.len() != y.len() {
        return sign3(x.len(), y.len());
    }
    for (x, y) in x.iter().rev().zip(y.iter().rev()) {
        if x != y {
            return sign3(*x, *y);
        }
    }
    0
}

// Port of erts/emulator/beam/big.c (big_comp), OTP-29.1.1.
fn big_comp(x: &[u64], x_negative: bool, y: &[u64], y_negative: bool) -> isize {
    if x_negative != y_negative {
        return if x_negative { -1 } else { 1 };
    }
    let magnitude = i_comp(x, y);
    if x_negative { -magnitude } else { magnitude }
}

/// The order of two bignums: the sign, the number of digits, the digits from the top.
// Port of erts/emulator/beam/big.c (big_comp, I_comp), OTP-29.1.1.
fn big_cmp(a: Term, b: Term) -> isize {
    let (header, other) = (boxed_word(a, 0), boxed_word(b, 0));
    let negative = header & 63 == NEG_BIG;
    let magnitude = if header != other {
        if (other & 63 == NEG_BIG) != negative {
            return if negative { -1 } else { 1 };
        }
        sign2(header, other)
    } else {
        (1..=(header >> 6) as usize)
            .rev()
            .map(|digit| (boxed_word(a, digit), boxed_word(b, digit)))
            .find(|(x, y)| x != y)
            .map_or(0, |(x, y)| sign2(x, y))
    };
    if negative { -magnitude } else { magnitude }
}

/// Compare integer magnitudes without considering signs.
///
/// Port of erts/emulator/beam/erl_arith.c:1208 (`big_ucomp`), OTP-29.1.1.
pub fn integer_magnitude_cmp(a: Term, b: Term) -> Option<isize> {
    fn with_magnitude<R>(term: Term, f: impl FnOnce(&[u64]) -> R) -> Option<R> {
        if let Some(small) = term.as_small() {
            let digit = [small.unsigned_abs()];
            return Some(f(&digit[..usize::from(small != 0)]));
        }
        with_bignum_digits(term, |digits, _| f(digits))
    }
    with_magnitude(a, |x| with_magnitude(b, |y| i_comp(x, y)))?
}

// Port of erts/emulator/beam/erl_utils.h (erts_float_exact_sortable, erts_float_comp),
// OTP-29.1.1: exact order sorts the IEEE bits as unsigned (-0.0 < 0.0), loose order is `<`/`==`.
#[inline(always)]
pub(super) fn float_cmp(a: f64, b: f64, exact: bool) -> isize {
    if exact {
        let sortable = |f: f64| {
            let bits = f.to_bits();
            if bits >> 63 != 0 {
                !bits
            } else {
                bits ^ (1 << 63)
            }
        };
        sign3(sortable(a), sortable(b))
    } else {
        sign3(a, b)
    }
}

/// Two numbers: the `_NUMBER_CODE` switch, and the same-type bignum and float cases.
/// Exact order puts every integer before every float without reading the values.
// Port of erts/emulator/beam/utils.c (erts_cmp_compound: mixed_types, `_NUMBER_CODE`),
// OTP-29.1.1.
pub(super) fn number_cmp(a: Term, b: Term, exact: bool) -> isize {
    match (a.as_small(), b.as_small()) {
        (Some(x), Some(y)) => sign3(x, y),
        (Some(x), None) => match b.float_value() {
            // SMALL_FLOAT
            Some(_) if exact => -1,
            Some(f) => small_float_cmp(x, f),
            // SMALL_BIG: a bignum is outside the small range, so its sign decides.
            None => {
                if b.is_negative_bignum() {
                    1
                } else {
                    -1
                }
            }
        },
        (None, Some(y)) => match a.float_value() {
            // FLOAT_SMALL
            Some(_) if exact => 1,
            Some(f) => -small_float_cmp(y, f),
            // BIG_SMALL
            None => {
                if a.is_negative_bignum() {
                    -1
                } else {
                    1
                }
            }
        },
        (None, None) => match (a.float_value(), b.float_value()) {
            (Some(x), Some(y)) => float_cmp(x, y, exact),
            (Some(_), None) if exact => 1,
            (None, Some(_)) if exact => -1,
            // FLOAT_BIG
            (Some(f), None) => -big_float_cmp(b, f),
            // BIG_FLOAT
            (None, Some(f)) => big_float_cmp(a, f),
            (None, None) => big_cmp(a, b),
        },
    }
}

const MAX_LOSSLESS_FLOAT: f64 = ((1_i64 << 53) - 2) as f64;
const MIN_LOSSLESS_FLOAT: f64 = -MAX_LOSSLESS_FLOAT;

// Port of erts/emulator/beam/utils.c (erts_cmp_compound: SMALL_FLOAT, 64-bit words),
// OTP-29.1.1. FLOAT_SMALL is its mirror image.
fn small_float_cmp(small: i64, f: f64) -> isize {
    if f < MAX_LOSSLESS_FLOAT && f > MIN_LOSSLESS_FLOAT {
        // The float is within the no loss limit.
        float_cmp(small as f64, f, false)
    } else if f > (crate::MAX_SMALL + 1) as f64 {
        -1
    } else if f < (crate::MIN_SMALL - 1) as f64 {
        1
    } else {
        // The float is an integer of a word, but less precise.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "utils.c erts_cmp_compound SMALL_FLOAT converts the float to Sint"
        )]
        let integer = f as i64;
        isize::try_from(small - integer).unwrap()
    }
}

// Port of erts/emulator/beam/utils.c (erts_cmp_compound: BIG_FLOAT), OTP-29.1.1.
fn big_float_cmp(big: Term, f: f64) -> isize {
    with_bignum_digits(big, |x, negative| {
        let sign = if negative { -1 } else { 1 };
        let arity = x.len();
        let pow2 = |digits: usize| 2f64.powf((digits * 64) as f64);
        if f < (crate::MAX_SMALL + 1) as f64 && f > (crate::MIN_SMALL - 1) as f64 {
            // The float is within the small range.
            sign
        } else if arity > BIG_ARITY_FLOAT_MAX || pow2(arity - 1) > f.abs() {
            // The size of the bignum shows that it is bigger than the absolute float.
            sign
        } else if arity < BIG_ARITY_FLOAT_MAX && pow2(arity) - 1.0 < f.abs() {
            // The size of the bignum shows that it is smaller than the absolute float.
            if f < 0.0 { 1 } else { -1 }
        } else if f < MAX_LOSSLESS_FLOAT && f > MIN_LOSSLESS_FLOAT {
            match big_to_double(x, negative) {
                Some(d) => float_cmp(d, f, false),
                None => sign,
            }
        } else {
            let mut big_buf = [0; BIG_ARITY_FLOAT_MAX];
            let ds = double_to_big(f, &mut big_buf);
            big_comp(x, negative, &big_buf[..ds], f < 0.0)
        }
    })
    .expect("BIG_FLOAT has a bignum")
}
