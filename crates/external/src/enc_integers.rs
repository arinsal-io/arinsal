//! Integers in the external format: the `SMALL_INTEGER_EXT` / `INTEGER_EXT` / `SMALL_BIG_EXT`
//! forms of a small, and the bytes and sizes of a bignum, for both passes.
//!
//! Port of erts/emulator/beam/external.c (enc_term_int SMALL_DEF/BIG_DEF, encode_small_size)
//! and big.c (big_bytes, big_to_bytes), OTP-29.1.1.

use arinsal_term::Term;
use arinsal_term::raw::with_bignum_digits;

use crate::encode_error::EncodeError;
use crate::ext_format::DFLAG_LOCAL_EXT;
use crate::local_hash::local_term_hash;
use crate::raw::Ep;

// Port of erts/emulator/beam/external.c (enc_term_int, BIG_DEF) and big.c (big_bytes,
// big_to_bytes), OTP-29.1.1.
pub(super) fn big_to_bytes(digits: &[u64], negative: bool, mut ep: Ep) -> Ep {
    let last = digits[digits.len() - 1];
    let byte_count = (digits.len() - 1) * 8 + (64 - last.leading_zeros() as usize).div_ceil(8);
    ep = if byte_count < 256 {
        ep.put(&[110, byte_count as u8])
    } else {
        ep.put_int8(111).put_int32(byte_count as u32)
    };
    ep = ep.put_int8(u8::from(negative));
    for index in 0..byte_count {
        ep = ep.put_int8((digits[index / 8] >> ((index % 8) * 8)) as u8);
    }
    ep
}

// Port of erts/emulator/beam/external.c:encode_small_size, OTP-29.1.1.
pub(super) fn small_size(value: i64) -> usize {
    if (0..256).contains(&value) {
        2
    } else if i32::try_from(value).is_ok() {
        5
    } else {
        let magnitude = value.unsigned_abs();
        big_size((64 - magnitude.leading_zeros() as usize).div_ceil(8))
    }
}

fn big_size(digits: usize) -> usize {
    1 + if digits < 256 { 1 } else { 4 } + 1 + digits
}

pub(super) fn bignum_size(term: Term) -> Result<usize, EncodeError> {
    with_bignum_digits(term, |digits, _| {
        let Some(last) = digits.last() else {
            return 0;
        };
        let significant = (64 - last.leading_zeros() as usize).div_ceil(8);
        (digits.len() - 1) * 8 + significant
    })
    .filter(|size| *size > 0)
    .map(big_size)
    .ok_or(EncodeError::BadArg)
}

// Port of erts/emulator/beam/external.c (enc_term_int, SMALL_DEF), OTP-29.1.1.
#[inline(always)]
pub(super) fn enc_small(n: i64, ep: Ep) -> Ep {
    if (0..256).contains(&n) {
        ep.put(&[97, n as u8])
    } else if let Ok(word) = i32::try_from(n) {
        ep.put_int8(98).put_int32(word as u32)
    } else {
        big_to_bytes(&[n.unsigned_abs()], n < 0, ep)
    }
}

/// The nested `enc_term(acmp, make_small(n), ep, dflags, off_heap)` of funs, which has a
/// `LOCAL_EXT` header of its own.
// Port of erts/emulator/beam/external.c (enc_term_int, FUN_DEF), OTP-29.1.1.
pub(super) fn enc_term_small(n: i64, ep: Ep, dflags: u64) -> Ep {
    if dflags & DFLAG_LOCAL_EXT == 0 {
        return enc_small(n, ep);
    }
    let lext_hash = ep.put_int8(121);
    let start = lext_hash.add(4);
    let end = enc_small(n, start);
    lext_hash.put_int32(local_term_hash(start.bytes(end.offset_from(start))));
    end
}
