//! OTP 29 bignum storage, arithmetic, and conversion routines.
// Port of `erts/emulator/beam/big.c` and `big.h`, OTP-29.1.1.

mod decimal;
#[allow(unsafe_code)]
mod raw;
pub(crate) use raw::mixed_plus;
pub use raw::sint_to_buf;

use arinsal_term::{HeapAlloc, MAX_SMALL, MIN_SMALL, ProcessHeap, Term, atoms, exc};
use std::cmp::Ordering;

use crate::{ArithError, ArithResult};

pub(crate) const POS_BIG: u64 = 0x08;
pub(crate) const NEG_BIG: u64 = 0x0c;

const DIGITS_PER_SMALL: [u8; 35] = [
    59, 37, 29, 25, 22, 21, 19, 18, 17, 17, 16, 15, 15, 15, 14, 14, 14, 13, 13, 13, 13, 13, 12, 12,
    12, 12, 12, 12, 12, 11, 11, 11, 11, 11, 11,
];

const DIGITS_PER_SIGNED_INT: [u8; 35] = [
    62, 38, 30, 26, 23, 21, 20, 18, 17, 17, 16, 16, 15, 15, 14, 14, 14, 13, 13, 13, 13, 12, 12, 12,
    12, 12, 12, 11, 11, 11, 11, 11, 11, 11, 11,
];

const LARGEST_POWER_OF_BASE: [u64; 35] = [
    4_611_686_018_427_387_904,
    1_350_851_717_672_992_089,
    1_152_921_504_606_846_976,
    1_490_116_119_384_765_625,
    789_730_223_053_602_816,
    558_545_864_083_284_007,
    1_152_921_504_606_846_976,
    150_094_635_296_999_121,
    100_000_000_000_000_000,
    505_447_028_499_293_771,
    184_884_258_895_036_416,
    665_416_609_183_179_841,
    155_568_095_557_812_224,
    437_893_890_380_859_375,
    72_057_594_037_927_936,
    168_377_826_559_400_929,
    374_813_367_582_081_024,
    42_052_983_462_257_059,
    81_920_000_000_000_000,
    154_472_377_739_119_461,
    282_810_057_883_082_752,
    21_914_624_432_020_321,
    36_520_347_436_056_576,
    59_604_644_775_390_625,
    95_428_956_661_682_176,
    150_094_635_296_999_121,
    232_218_265_089_212_416,
    12_200_509_765_705_829,
    17_714_700_000_000_000,
    25_408_476_896_404_831,
    36_028_797_018_963_968,
    50_542_106_513_726_817,
    70_188_843_638_032_384,
    96_549_157_373_046_875,
    131_621_703_842_267_136,
];

// OTP stores this lookup table rounded to six decimal places.
#[allow(clippy::approx_constant)]
pub(super) const LOG2_BASE: [f64; 35] = [
    1.0, 1.58496, 2.0, 2.32193, 2.58496, 2.80735, 3.0, 3.16993, 3.32193, 3.45943, 3.58496, 3.70044,
    3.80735, 3.90689, 4.0, 4.08746, 4.16993, 4.24793, 4.32193, 4.39232, 4.45943, 4.52356, 4.58496,
    4.64386, 4.70044, 4.75489, 4.80735, 4.85798, 4.90689, 4.9542, 5.0, 5.04439, 5.08746, 5.12928,
    5.16993,
];

/// Return OTP's maximum small integer digit count for a validated base (2 through 36).
// Port of erts/emulator/beam/big.c (get_digits_per_small), OTP-29.1.1.
#[inline]
pub fn digits_per_small(base: usize) -> usize {
    DIGITS_PER_SMALL[base - 2] as usize
}

/// Return whether an ASCII byte is a valid digit in `base`.
// Port of erts/emulator/beam/big.c:4065 (c2int_is_valid_char), OTP-29.1.1.
#[inline]
pub fn c2int_is_valid_char(ch: u8, base: usize) -> bool {
    let ch = usize::from(ch);
    if base <= 10 {
        ch >= usize::from(b'0') && ch < usize::from(b'0') + base
    } else {
        (usize::from(b'0')..=usize::from(b'9')).contains(&ch)
            || (ch >= usize::from(b'A') && ch < usize::from(b'A') + base - 10)
            || (ch >= usize::from(b'a') && ch < usize::from(b'a') + base - 10)
    }
}

/// Convert an ASCII digit byte to its numeric value after validation.
// Port of erts/emulator/beam/big.c:4078 (c2int_digit_from_base), OTP-29.1.1.
#[inline]
pub fn c2int_digit_from_base(ch: u8) -> u8 {
    if ch <= b'9' {
        ch - b'0'
    } else if ch <= b'Z' {
        10 + (ch - b'A')
    } else {
        10 + (ch - b'a')
    }
}

/// Parse a byte string in a validated base (2 through 36), returning a small, `big`, or `badarg`.
// Port of erts/emulator/beam/big.c:4162 (chars_to_integer), OTP-29.1.1.
#[inline(always)]
pub fn chars_to_integer(mut bytes: &[u8], base: usize) -> Term {
    let Some((&first, rest)) = bytes.split_first() else {
        return Term::atom(atoms::BADARG);
    };
    let negative = first == b'-';
    if negative || first == b'+' {
        bytes = rest;
    }
    if bytes.is_empty() {
        return Term::atom(atoms::BADARG);
    }

    while let Some((b'0', rest)) = bytes.split_first() {
        bytes = rest;
        if bytes.is_empty() {
            return Term::make_small(0);
        }
    }
    if bytes.len() > digits_per_small(base) {
        return Term::atom(atoms::BIG);
    }

    let mut value = 0_usize;
    if base <= 10 {
        for &byte in bytes {
            let digit = usize::from(byte).wrapping_sub(usize::from(b'0'));
            if digit >= base {
                return Term::atom(atoms::BADARG);
            }
            value = value * base + digit;
        }
    } else {
        for &byte in bytes {
            if !c2int_is_valid_char(byte, base) {
                return Term::atom(atoms::BADARG);
            }
            value = value * base + usize::from(c2int_digit_from_base(byte));
        }
    }
    let mut value = value as i64;
    if negative {
        value = -value;
    }
    debug_assert!((MIN_SMALL..=MAX_SMALL).contains(&value));
    Term::make_small(value)
}

/// Add two integer terms using OTP's bignum digit representation.
// Port of erts/emulator/beam/big.c (big_plus / big_minus), OTP-29.1.1.
pub fn add<H: HeapAlloc + ?Sized>(x: Term, y: Term, heap: &mut H) -> ArithResult {
    raw::plus_minus(x, y, false, heap)
}

/// Subtract two integer terms using OTP's bignum digit representation.
// Port of erts/emulator/beam/big.c (big_minus), OTP-29.1.1.
pub fn sub<H: HeapAlloc + ?Sized>(x: Term, y: Term, heap: &mut H) -> ArithResult {
    raw::plus_minus(x, y, true, heap)
}

/// Multiply two integer terms using OTP's bignum digit representation.
// Port of erts/emulator/beam/big.c (small_times / big_times), OTP-29.1.1.
pub fn mul(x: Term, y: Term, heap: &mut ProcessHeap) -> ArithResult {
    if !super::is_integer(x) || !super::is_integer(y) {
        return Err(ArithError::Badarith);
    }
    super::mul(x, y, heap)
}

pub(crate) use raw::mixed_times;

/// Compute `x * y + z` in one result allocation.
// Port of erts/emulator/beam/big.c (big_mul_add), OTP-29.1.1.
pub fn mul_add(x: Term, y: Term, z: Term, heap: &mut ProcessHeap) -> ArithResult {
    raw::mul_add(x, y, z, heap)
}

/// Add a nonnegative machine word to an integer term.
// Port of erts/emulator/beam/big.c (big_plus_small), OTP-29.1.1.
pub fn plus_small<H: HeapAlloc + ?Sized>(x: Term, small: u64, heap: &mut H) -> ArithResult {
    raw::plus_small(x, small, heap)
}

pub(crate) use raw::{BIG_ARITY_MAX, lshift, unary_minus};

/// Apply two's-complement bitwise complement to an integer term.
// Port of erts/emulator/beam/big.c (big_bnot), OTP-29.1.1.
pub fn bnot(x: Term, heap: &mut ProcessHeap) -> ArithResult {
    raw::bnot(x, heap)
}

/// Apply integer bitwise AND.
// Port of erts/emulator/beam/big.c (big_band), OTP-29.1.1.
pub fn band(x: Term, y: Term, heap: &mut ProcessHeap) -> ArithResult {
    raw::bitwise(x, y, raw::BitOp::And, heap)
}

/// Apply integer bitwise OR.
// Port of erts/emulator/beam/big.c (big_bor), OTP-29.1.1.
pub fn bor(x: Term, y: Term, heap: &mut ProcessHeap) -> ArithResult {
    raw::bitwise(x, y, raw::BitOp::Or, heap)
}

/// Apply integer bitwise XOR.
// Port of erts/emulator/beam/big.c (big_bxor), OTP-29.1.1.
pub fn bxor(x: Term, y: Term, heap: &mut ProcessHeap) -> ArithResult {
    raw::bitwise(x, y, raw::BitOp::Xor, heap)
}

/// Compute truncating integer quotient and remainder.
// Port of erts/emulator/beam/big.c (big_div_rem), OTP-29.1.1.
pub fn div_rem(x: Term, y: Term, heap: &mut ProcessHeap) -> Result<(Term, Term), ArithError> {
    raw::div_rem(x, y, heap)
}

/// Compare integer terms by signed numeric value.
// Port of erts/emulator/beam/big.c (big_comp), OTP-29.1.1.
pub fn compare(x: Term, y: Term) -> Option<Ordering> {
    raw::compare(x, y)
}

/// Compare integer magnitudes without considering their signs.
// Port of erts/emulator/beam/big.c (big_ucomp), OTP-29.1.1.
pub fn ucompare(x: Term, y: Term) -> Option<Ordering> {
    raw::ucompare(x, y)
}

/// Convert an integer term to a signed 64-bit value when it fits.
// Port of erts/emulator/beam/big.c (term_to_Sint / term_to_Sint64), OTP-29.1.1.
pub fn to_i64(term: Term) -> Option<i64> {
    raw::to_i64(term)
}

/// Convert an integer term to a signed 128-bit value when it fits.
// Port of erts/emulator/beam/big.c (term_to_Sint128), OTP-29.1.1.
pub fn to_i128(term: Term) -> Option<i128> {
    raw::to_i128(term)
}

/// Convert a nonnegative integer term to an unsigned 64-bit value when it fits.
// Port of erts/emulator/beam/big.c (term_to_Uint64), OTP-29.1.1: `term_to_UWord` on a 64-bit
// build.
pub fn to_u64(term: Term) -> Option<u64> {
    term_to_uword(term).ok()
}

/// The unsigned word of an integer term, read from its heap digits. `Err` is the `freason` C
/// leaves in `*up`: `SYSTEM_LIMIT` for a positive bignum wider than a word, else `BADARG`.
// Port of erts/emulator/beam/big.c (term_to_UWord, term_to_Uint), OTP-29.1.1.
#[inline(always)]
pub fn term_to_uword(term: Term) -> Result<u64, u64> {
    if let Some(value) = term.as_small() {
        return u64::try_from(value).map_err(|_| exc::EXC_BADARG);
    }
    arinsal_term::raw::with_bignum_digits(term, |digits, negative| match digits {
        _ if negative => Err(exc::EXC_BADARG),
        [digit] => Ok(*digit),
        _ => Err(exc::EXC_SYSTEM_LIMIT),
    })
    .unwrap_or(Err(exc::EXC_BADARG))
}

/// `term_to_Uint` where the caller does not report the `freason`.
// Port of erts/emulator/beam/big.c (term_to_Uint), OTP-29.1.1.
#[inline(always)]
pub fn term_to_uint(term: Term) -> Option<u64> {
    term_to_uword(term).ok()
}

/// `term_equals_2pow32` on a 64-bit build.
// Port of erts/emulator/beam/big.c (term_equals_2pow32), OTP-29.1.1.
#[inline(always)]
pub fn term_equals_2pow32(term: Term) -> bool {
    term_to_uint(term) == Some(1_u64 << 32)
}

/// Construct an integer term from an unsigned 64-bit value.
// Port of erts/emulator/beam/big.c (uint_to_big / erts_uint64_to_big), OTP-29.1.1.
pub fn from_u64<H: HeapAlloc + ?Sized>(value: u64, heap: &mut H) -> ArithResult {
    raw::from_u64(value, heap)
}

/// Construct an integer term from a signed 64-bit value.
// Port of erts/emulator/beam/big.c (small_to_big / erts_sint64_to_big), OTP-29.1.1.
pub fn from_i64<H: HeapAlloc + ?Sized>(value: i64, heap: &mut H) -> ArithResult {
    raw::from_i64(value, heap)
}

/// Copy an integer's magnitude with the requested sign.
// Port of erts/emulator/beam/big.c (big_norm), OTP-29.1.1.
pub fn copy_sign<H: HeapAlloc + ?Sized>(term: Term, negative: bool, heap: &mut H) -> ArithResult {
    raw::copy_sign(term, negative, heap)
}

/// Convert an integer term to a finite `f64` when representable.
// Port of erts/emulator/beam/big.c (big_to_double), OTP-29.1.1.
pub fn to_double(term: Term) -> Option<f64> {
    raw::to_double(term)
}

/// Convert a finite `f64` to its truncated integer value.
// Port of erts/emulator/beam/big.c (double_to_big), OTP-29.1.1.
pub fn from_double<H: HeapAlloc + ?Sized>(value: f64, heap: &mut H) -> ArithResult {
    raw::from_double(value, heap)
}

/// Return the minimum number of magnitude bytes in an integer term.
// Port of erts/emulator/beam/big.c (big_bytes), OTP-29.1.1.
pub fn byte_count(term: Term) -> Option<usize> {
    raw::byte_count(term)
}

/// Construct an integer term from little-endian magnitude bytes.
// Port of erts/emulator/beam/big.c (bytes_to_big), OTP-29.1.1.
pub fn from_bytes<H: HeapAlloc + ?Sized>(
    bytes: &[u8],
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    raw::from_bytes(bytes, negative, heap)
}

/// Copy an integer term's magnitude to little-endian bytes.
// Port of erts/emulator/beam/big.c (big_bytes), OTP-29.1.1.
pub fn to_bytes(term: Term) -> Option<Vec<u8>> {
    raw::to_bytes(term)
}

/// Construct an integer term from little-endian `ErtsDigit` words.
// Port of erts/emulator/beam/big.c (big_norm), OTP-29.1.1.
pub fn from_digits<H: HeapAlloc + ?Sized>(
    digits: &[u64],
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    raw::from_digits(digits, negative, heap)
}

/// Parse an integer's ASCII digits in bases 2 through 36.
// Port of erts/emulator/beam/big.c (chars_to_integer), OTP-29.1.1.
pub fn parse_bytes<H: HeapAlloc + ?Sized>(bytes: &[u8], base: usize, heap: &mut H) -> ArithResult {
    if !(2..=36).contains(&base) {
        return Err(ArithError::Badarg);
    }
    let small = chars_to_integer(bytes, base);
    if small != Term::atom(atoms::BIG) {
        return if small == Term::atom(atoms::BADARG) {
            Err(ArithError::Badarg)
        } else {
            Ok(small)
        };
    }
    let Some((&sign, rest)) = bytes.split_first() else {
        return Err(ArithError::Badarg);
    };
    let (negative, mut chars) = match sign {
        b'-' => (true, rest),
        b'+' => (false, rest),
        _ => (false, bytes),
    };
    if chars.is_empty() {
        return Err(ArithError::Badarg);
    }
    while chars.first() == Some(&b'0') {
        chars = &chars[1..];
    }
    if chars.is_empty() {
        return Ok(Term::small(0).unwrap());
    }
    let mut digits = Vec::with_capacity(chars.len().div_ceil(64).max(1));
    digits.push(0_u64);
    for byte in chars {
        if !c2int_is_valid_char(*byte, base) {
            return Err(ArithError::Badarg);
        }
        let digit = usize::from(c2int_digit_from_base(*byte));
        let mut carry = digit as u64;
        for word in &mut digits {
            let value = *word as u128 * base as u128 + carry as u128;
            *word = value as u64;
            carry = (value >> 64) as u64;
        }
        if carry != 0 {
            digits.push(carry);
        }
    }
    while digits.len() > 1 && digits.last() == Some(&0) {
        digits.pop();
    }
    from_digits(&digits, negative, heap)
}

pub use raw::TmpBuf;

/// Run `body` on `len` bytes for the text of a bignum: the stack for the common short ones, an
/// `ERTS_ALC_T_TMP` block, as erts always takes, for the others.
// Port of erts/emulator/beam/binary.c:110-114 (integer_to_binary), OTP-29.1.1.
#[inline(always)]
pub fn with_text_buffer<R>(
    len: usize,
    body: impl FnOnce(&mut [std::mem::MaybeUninit<u8>]) -> R,
) -> R {
    let mut short = [std::mem::MaybeUninit::uninit(); 128];
    let mut long;
    let bytes = if len <= short.len() {
        &mut short[..len]
    } else {
        long = TmpBuf::uninit(len);
        &mut long[..]
    };
    body(bytes)
}

/// `erts_big_to_binary_bytes(x, base, buf, buf_sz)`: writes the characters of bignum `x` at the
/// end of `buf` (`big_integer_estimate(x, base)` bytes) and returns their count.
// Port of erts/emulator/beam/big.c:3326-3337 (erts_big_to_binary_bytes), OTP-29.1.1.
#[cold]
#[inline(never)]
pub fn erts_big_to_binary_bytes(
    term: Term,
    base: usize,
    buf: &mut [std::mem::MaybeUninit<u8>],
) -> &[u8] {
    raw::erts_big_to_binary_bytes(term, base, buf)
}

/// `erts_big_to_string(x, base, buf, buf_sz)`: writes the characters of bignum `x` at the end
/// of `buf` (at least `big_integer_estimate(x, base) + 1` bytes) and returns them; erts also
/// stores a terminating NUL in the last byte.
// Port of erts/emulator/beam/big.c:3317-3324 (erts_big_to_string), OTP-29.1.1.
#[cold]
#[inline(never)]
pub fn erts_big_to_string(term: Term, base: usize, buf: &mut [u8]) -> &[u8] {
    raw::erts_big_to_string(term, base, buf)
}

/// `big_integer_estimate(x, base)` of a bignum `x`: its maximum character count in `base`.
// Port of erts/emulator/beam/big.c:2589-2597 (big_integer_estimate), OTP-29.1.1.
pub fn big_integer_estimate(term: Term, base: usize) -> usize {
    raw::big_integer_estimate(term, base)
}

/// `erts_big_to_list(x, base, &hp)`: conses the characters of bignum `x` at heap address `*hpp`
/// (`2 * big_integer_estimate(x, base)` words reserved by the caller) and advances it.
// Port of erts/emulator/beam/big.c:3301-3309 (erts_big_to_list), OTP-29.1.1.
#[cold]
#[inline(never)]
pub fn erts_big_to_list(term: Term, base: usize, hpp: &mut usize) -> Term {
    raw::erts_big_to_list(term, base, hpp)
}

/// `buf_to_intlist(&hp, buf, len, tail)`: conses `buf` in front of `tail` at heap address
/// `*hpp` (`2 * buf.len()` words reserved by the caller) and advances it.
// Port of erts/emulator/beam/utils.c:3036-3050 (buf_to_intlist), OTP-29.1.1.
#[inline(always)]
pub fn buf_to_intlist(hpp: &mut usize, buf: &[u8], tail: Term) -> Term {
    raw::buf_to_intlist(hpp, buf, tail)
}
