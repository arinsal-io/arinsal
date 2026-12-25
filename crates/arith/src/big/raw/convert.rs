//! Comparison of bignums and conversion between bignums and `i64`, `i128`, `f64` and byte strings.
//!
//! Port of erts/emulator/beam/big.c (`big_comp`, `big_ucomp`, `big_to_double`, `double_to_big`, `big_to_bytes`,
//! `bytes_to_big`) and the integer conversions in erts/emulator/beam/utils.c, OTP-29.1.1.

use super::{ArithError, ArithResult};
use super::{Output, i_comp, integer_size, with_integer, with_pair};
use arinsal_term::raw::with_bignum_digits;
use arinsal_term::{HeapAlloc, MAX_SMALL, Term, TermBuilder};
use std::cmp::Ordering;

// Port of erts/emulator/beam/big.c (big_comp), OTP-29.1.1.
pub(in super::super) fn compare(x: Term, y: Term) -> Option<Ordering> {
    with_pair(x, y, |xd, xs, yd, ys| match (xs, ys) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => i_comp(xd, yd),
        (true, true) => i_comp(yd, xd),
    })
}

// Port of erts/emulator/beam/big.c (big_ucomp), OTP-29.1.1.
pub(in super::super) fn ucompare(x: Term, y: Term) -> Option<Ordering> {
    with_pair(x, y, |xd, _, yd, _| i_comp(xd, yd))
}

// Port of erts/emulator/beam/big.c (term_to_Sint), OTP-29.1.1.
pub(in super::super) fn to_i64(term: Term) -> Option<i64> {
    with_integer(term, |digits, negative| {
        if digits.len() > 1 && digits[1..].iter().any(|digit| *digit != 0) {
            return None;
        }
        let magnitude = digits[0];
        if negative {
            if magnitude > (i64::MAX as u64) + 1 {
                None
            } else if magnitude == (i64::MAX as u64) + 1 {
                Some(i64::MIN)
            } else {
                Some(-(magnitude as i64))
            }
        } else {
            i64::try_from(magnitude).ok()
        }
    })?
}

// Port of erts/emulator/beam/big.c (term_to_Sint128), OTP-29.1.1.
pub(in super::super) fn to_i128(term: Term) -> Option<i128> {
    if let Some(small) = term.as_small() {
        return Some(i128::from(small));
    }
    arinsal_term::raw::bignum_to_i128(term)
}

// Port of erts/emulator/beam/big.c (uint_to_big), OTP-29.1.1.
pub(in super::super) fn from_u64<H: HeapAlloc + ?Sized>(value: u64, heap: &mut H) -> ArithResult {
    if value <= MAX_SMALL as u64 {
        return Ok(Term::small(value as i64).unwrap());
    }
    let mut output = Output::allocate(heap, 1)?;
    output.write(0, value);
    output.finish(heap, 1, false)
}

// Port of erts/emulator/beam/big.c (erts_sint64_to_big), OTP-29.1.1.
pub(in super::super) fn from_i64<H: HeapAlloc + ?Sized>(value: i64, heap: &mut H) -> ArithResult {
    if let Some(term) = Term::small(value) {
        return Ok(term);
    }
    let negative = value < 0;
    let mut output = Output::allocate(heap, 1)?;
    output.write(0, value.unsigned_abs());
    output.finish(heap, 1, negative)
}

// Port of erts/emulator/beam/big.c (big_norm and sign header construction), OTP-29.1.1.
pub(in super::super) fn copy_sign<H: HeapAlloc + ?Sized>(
    term: Term,
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    let Some(size) = integer_size(term) else {
        return Err(ArithError::Badarith);
    };
    let mut output = Output::allocate(heap, size)?;
    let copied = with_integer(term, |digits, _| {
        for (index, digit) in digits.iter().copied().enumerate() {
            output.write(index, digit);
        }
    });
    if copied.is_none() {
        output.discard(heap);
        return Err(ArithError::Badarith);
    }
    output.finish(heap, size, negative)
}

// Port of erts/emulator/beam/big.c (big_to_double) and its callers' `signed_val` case for a
// small integer, OTP-29.1.1.
pub(in super::super) fn to_double(term: Term) -> Option<f64> {
    if let Some(small) = term.as_small() {
        return Some(small as f64);
    }
    with_bignum_digits(term, arinsal_term::big_to_double)?
}

// Port of erts/emulator/beam/big.c (double_to_big), OTP-29.1.1.
pub(in super::super) fn from_double<H: HeapAlloc + ?Sized>(
    value: f64,
    heap: &mut H,
) -> ArithResult {
    if !value.is_finite() {
        return Err(ArithError::Badarg);
    }
    let mut digits = [0; arinsal_term::BIG_ARITY_FLOAT_MAX];
    let size = arinsal_term::double_to_big(value, &mut digits);
    if size == 0 {
        return Ok(Term::small(0).unwrap());
    }
    let mut output = Output::allocate(heap, size)?;
    for (index, digit) in digits[..size].iter().enumerate() {
        output.write(index, *digit);
    }
    output.finish(heap, size, value.is_sign_negative())
}

// Port of erts/emulator/beam/big.c (big_bytes), OTP-29.1.1.
pub(in super::super) fn byte_count(term: Term) -> Option<usize> {
    with_integer(term, |digits, _| {
        let mut size = (digits.len() - 1) * 8;
        let mut digit = *digits.last().unwrap();
        while digit != 0 {
            size += 1;
            digit >>= 8;
        }
        size
    })
}

// Port of erts/emulator/beam/big.c (bytes_to_big), OTP-29.1.1.
pub(in super::super) fn from_bytes<H: HeapAlloc + ?Sized>(
    bytes: &[u8],
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    TermBuilder::new(heap)
        .int_from_bytes(bytes, negative)
        .map_err(crate::construction_error)
}

// Port of erts/emulator/beam/big.c (big_norm / bytes_to_big), OTP-29.1.1.
pub(in super::super) fn from_digits<H: HeapAlloc + ?Sized>(
    digits: &[u64],
    negative: bool,
    heap: &mut H,
) -> ArithResult {
    TermBuilder::new(heap)
        .int_from_digits(digits, negative)
        .map_err(crate::construction_error)
}

// Port of erts/emulator/beam/big.c (big_to_bytes), OTP-29.1.1.
pub(in super::super) fn to_bytes(term: Term) -> Option<Vec<u8>> {
    with_integer(term, |digits, _| {
        let mut bytes = Vec::with_capacity((digits.len() - 1) * 8 + 8);
        for &digit in &digits[..digits.len() - 1] {
            bytes.extend_from_slice(&digit.to_le_bytes());
        }
        let mut last = *digits.last().unwrap();
        while last != 0 {
            bytes.push(last as u8);
            last >>= 8;
        }
        bytes
    })
}
