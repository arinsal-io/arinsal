use arinsal_etf::{OwnedTerm, decode};
use arinsal_term::{VecHeap, from_owned};

pub fn owned_integer(negative: bool, words: &[u64]) -> OwnedTerm {
    let mut words = words.to_vec();
    while words.last() == Some(&0) {
        words.pop();
    }
    let mut bytes = Vec::with_capacity(words.len() * 8);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    let mut external = vec![131];
    if bytes.len() <= u8::MAX as usize {
        external.push(110); // SMALL_BIG_EXT
        external.push(bytes.len() as u8);
    } else {
        external.push(111); // LARGE_BIG_EXT
        external.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    }
    external.push(u8::from(negative));
    external.extend_from_slice(&bytes);
    decode(&external).unwrap()
}

pub fn words_pow2(bit: usize) -> Vec<u64> {
    let mut words = vec![0; bit / 64 + 1];
    words[bit / 64] = 1_u64 << (bit % 64);
    words
}

pub fn words_add(left: &[u64], right: &[u64]) -> Vec<u64> {
    let mut result = vec![0; left.len().max(right.len()) + 1];
    let mut carry = 0_u128;
    for index in 0..result.len() - 1 {
        let sum = u128::from(left.get(index).copied().unwrap_or(0))
            + u128::from(right.get(index).copied().unwrap_or(0))
            + carry;
        result[index] = sum as u64;
        carry = sum >> 64;
    }
    let carry_index = result.len() - 1;
    result[carry_index] = carry as u64;
    while result.last() == Some(&0) {
        result.pop();
    }
    result
}

pub fn words_sub(left: &[u64], right: &[u64]) -> Vec<u64> {
    let mut result = vec![0; left.len()];
    let mut borrow = false;
    for (index, digit) in result.iter_mut().enumerate() {
        let (difference, underflow) =
            left[index].overflowing_sub(right.get(index).copied().unwrap_or(0));
        let (difference, borrow_in) = difference.overflowing_sub(u64::from(borrow));
        *digit = difference;
        borrow = underflow || borrow_in;
    }
    assert!(!borrow, "test magnitude subtraction underflowed");
    while result.last() == Some(&0) {
        result.pop();
    }
    result
}

pub fn add_shifted(words: &[u64], value: u64, shift: usize) -> Vec<u64> {
    words_add(words, &{
        let mut shifted = vec![0; shift / 64 + 1];
        shifted[shift / 64] = value << (shift % 64);
        if !shift.is_multiple_of(64) {
            let high = value >> (64 - shift % 64);
            if high != 0 {
                shifted.push(high);
            }
        }
        shifted
    })
}

pub fn from_signed_i128(value: i128) -> OwnedTerm {
    let magnitude = value.unsigned_abs();
    owned_integer(value < 0, &[magnitude as u64, (magnitude >> 64) as u64])
}

pub fn radix_string(value: &OwnedTerm, base: usize) -> String {
    let mut heap = VecHeap::new();
    let term = from_owned(value, &mut heap).unwrap();
    if let Some(value) = value_int(value) {
        return small_radix(value, base);
    }
    String::from_utf8(big_text(term, base)).unwrap()
}

/// The characters of bignum `term` in `base`, as `integer_to_binary` builds them:
/// `big_integer_estimate` bytes of `ERTS_ALC_T_TMP`, `erts_big_to_binary_bytes` at their end.
// Port of erts/emulator/beam/binary.c:94-113 (integer_to_binary, bignum branch), OTP-29.1.1.
pub fn big_text(term: arinsal_term::Term, base: usize) -> Vec<u8> {
    // erts_alloc's allocators exist before any BIF runs (erl_start).
    arinsal_difftest::start_test_allocators();
    let digits = arinsal_arith::big::big_integer_estimate(term, base);
    let mut bytes = arinsal_arith::big::TmpBuf::filled(digits, 0_u8);
    let n = arinsal_arith::big::erts_big_to_binary_bytes(term, base, &mut bytes);
    bytes[digits - n..].to_vec()
}

fn value_int(value: &OwnedTerm) -> Option<i64> {
    match value {
        OwnedTerm::Int(value) => Some(*value),
        _ => None,
    }
}

fn small_radix(value: i64, base: usize) -> String {
    let mut magnitude = value.unsigned_abs();
    let mut bytes = Vec::new();
    if magnitude == 0 {
        bytes.push(b'0');
    }
    while magnitude != 0 {
        let digit = (magnitude % base as u64) as u8;
        bytes.push(if digit < 10 {
            b'0' + digit
        } else {
            b'A' + digit - 10
        });
        magnitude /= base as u64;
    }
    if value < 0 {
        bytes.push(b'-');
    }
    bytes.reverse();
    String::from_utf8(bytes).unwrap()
}

pub fn int_string(value: &OwnedTerm) -> String {
    match value {
        OwnedTerm::Int(value) => value.to_string(),
        OwnedTerm::BigInt(value) => value.to_string(),
        other => panic!("expected integer, got {other:?}"),
    }
}

pub fn init_test_runtime() {
    arinsal_difftest::start_test_allocators();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
}
