//! Heap-independent bignum payload for [`OwnedTerm`](crate::OwnedTerm).
//!
//! Port of erts/emulator/beam/erl_term.h (`BIG_ARITY_MAX`) and erts/emulator/beam/big.c
//! (`chars_to_integer`, `write_big`), OTP-29.1.1.

use std::cmp::Ordering;
use std::str::FromStr;

/// The most `ErtsDigit` words a bignum has.
// Port of erts/emulator/beam/erl_term.h (BIG_ARITY_MAX, ARCH_64), OTP-29.1.1.
pub const BIG_ARITY_MAX: usize = (1 << 16) - 1;

/// Heap-independent copy of an OTP bignum payload for [`OwnedTerm`].
///
/// The sign and little-endian `ErtsDigit` words match a `POS_BIG` or `NEG_BIG` payload. Runtime
/// arithmetic operates on heap `Term`s; this type carries integers across ETF and loader APIs.
#[derive(Debug, Clone, Eq)]
pub struct BigInt {
    negative: bool,
    digits: Vec<u64>,
}

impl BigInt {
    /// Build a canonical owned integer from little-endian 64-bit digits.
    pub fn from_digits(mut digits: Vec<u64>, negative: bool) -> Self {
        while digits.last() == Some(&0) {
            digits.pop();
        }
        if digits.is_empty() {
            digits.push(0);
        }
        let negative = negative && digits.iter().any(|digit| *digit != 0);
        Self { negative, digits }
    }

    /// Build an owned integer from little-endian magnitude bytes.
    // Port of erts/emulator/beam/big.c (bytes_to_big), OTP-29.1.1.
    pub fn from_bytes_le(negative: bool, bytes: &[u8]) -> Self {
        let mut digits = vec![0_u64; bytes.len().div_ceil(8)];
        for (index, byte) in bytes.iter().copied().enumerate() {
            digits[index / 8] |= u64::from(byte) << ((index % 8) * 8);
        }
        Self::from_digits(digits, negative)
    }

    /// Build an owned integer from big-endian magnitude bytes.
    pub fn from_bytes_be(negative: bool, bytes: &[u8]) -> Self {
        Self::from_bytes_le(negative, &bytes.iter().rev().copied().collect::<Vec<_>>())
    }

    /// Decode a two's-complement, big-endian integer.
    pub fn from_signed_bytes_be(bytes: &[u8]) -> Self {
        let negative = bytes.first().is_some_and(|byte| byte & 0x80 != 0);
        if !negative {
            return Self::from_bytes_be(false, bytes);
        }
        let mut magnitude = bytes.to_vec();
        let mut carry = 1_u8;
        for byte in magnitude.iter_mut().rev() {
            let (value, overflow) = (!*byte).overflowing_add(carry);
            *byte = value;
            carry = u8::from(overflow);
        }
        Self::from_bytes_be(true, &magnitude)
    }

    /// Little-endian `ErtsDigit` words, least significant first.
    pub fn digits(&self) -> &[u64] {
        &self.digits
    }

    /// Whether this integer is negative.
    pub fn is_negative(&self) -> bool {
        self.negative
    }

    /// Whether this integer is zero.
    pub fn is_zero(&self) -> bool {
        self.digits.len() == 1 && self.digits[0] == 0
    }

    /// The number of significant magnitude bits.
    pub fn bits(&self) -> u64 {
        let last = *self.digits.last().unwrap();
        if last == 0 {
            0
        } else {
            ((self.digits.len() - 1) * 64 + 64 - last.leading_zeros() as usize) as u64
        }
    }

    /// The minimum number of magnitude bytes.
    pub fn byte_len(&self) -> usize {
        let last = *self.digits.last().unwrap();
        if last == 0 {
            1
        } else {
            (self.digits.len() - 1) * 8 + (64 - last.leading_zeros() as usize).div_ceil(8)
        }
    }

    /// Convert to a signed 64-bit integer when it fits.
    pub fn to_i64(&self) -> Option<i64> {
        if self.digits.len() != 1 {
            return None;
        }
        let magnitude = self.digits[0];
        if self.negative {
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
    }

    /// Convert to a nonnegative 64-bit integer when it fits.
    pub fn to_u64(&self) -> Option<u64> {
        (!self.negative && self.digits.len() == 1).then_some(self.digits[0])
    }

    /// Convert to a signed 128-bit integer when it fits.
    pub fn to_i128(&self) -> Option<i128> {
        if self.digits.len() > 2 {
            return None;
        }
        let magnitude =
            u128::from(self.digits[0]) | (u128::from(*self.digits.get(1).unwrap_or(&0)) << 64);
        if self.negative {
            if magnitude > (i128::MAX as u128) + 1 {
                None
            } else if magnitude == (i128::MAX as u128) + 1 {
                Some(i128::MIN)
            } else {
                Some(-(magnitude as i128))
            }
        } else {
            i128::try_from(magnitude).ok()
        }
    }

    /// Compare signed magnitude to an `i64` without materializing another integer.
    pub(super) fn cmp_i64(&self, other: i64) -> Ordering {
        let other_negative = other < 0;
        match self.negative.cmp(&other_negative) {
            Ordering::Equal => {}
            order => return order,
        }
        let magnitude = other.unsigned_abs();
        let order = if self.digits.len() != 1 {
            self.digits.len().cmp(&1)
        } else {
            self.digits[0].cmp(&magnitude)
        };
        if self.negative {
            order.reverse()
        } else {
            order
        }
    }
}

impl PartialEq for BigInt {
    fn eq(&self, other: &Self) -> bool {
        self.negative == other.negative && self.digits == other.digits
    }
}

impl Ord for BigInt {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.negative.cmp(&other.negative) {
            Ordering::Equal => {}
            order => return order,
        }
        let magnitude = self
            .digits
            .len()
            .cmp(&other.digits.len())
            .then_with(|| self.digits.iter().rev().cmp(other.digits.iter().rev()));
        if self.negative {
            magnitude.reverse()
        } else {
            magnitude
        }
    }
}

impl PartialOrd for BigInt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<i64> for BigInt {
    fn from(value: i64) -> Self {
        Self::from_digits(vec![value.unsigned_abs()], value < 0)
    }
}

impl From<i128> for BigInt {
    fn from(value: i128) -> Self {
        let magnitude = value.unsigned_abs();
        Self::from_digits(vec![magnitude as u64, (magnitude >> 64) as u64], value < 0)
    }
}

macro_rules! from_unsigned_bigint {
    ($($type:ty),+ $(,)?) => {$ (
        impl From<$type> for BigInt {
            fn from(value: $type) -> Self {
                Self::from_digits(vec![value as u64], false)
            }
        }
    )+ };
}

from_unsigned_bigint!(u8, u16, u32, u64, usize);

impl From<i8> for BigInt {
    fn from(value: i8) -> Self {
        Self::from(i64::from(value))
    }
}
impl From<i16> for BigInt {
    fn from(value: i16) -> Self {
        Self::from(i64::from(value))
    }
}
impl From<i32> for BigInt {
    fn from(value: i32) -> Self {
        Self::from(i64::from(value))
    }
}

impl FromStr for BigInt {
    type Err = String;

    // Port of erts/emulator/beam/big.c (chars_to_integer), OTP-29.1.1.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (negative, bytes) = match input.as_bytes().first() {
            Some(b'-') => (true, &input.as_bytes()[1..]),
            Some(b'+') => (false, &input.as_bytes()[1..]),
            _ => (false, input.as_bytes()),
        };
        if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
            return Err("invalid decimal integer".to_owned());
        }
        let mut digits = vec![0_u64];
        for byte in bytes {
            let mut carry = u64::from(byte - b'0');
            for digit in &mut digits {
                let product = u128::from(*digit) * 10 + u128::from(carry);
                *digit = product as u64;
                carry = (product >> 64) as u64;
            }
            if carry != 0 {
                digits.push(carry);
            }
        }
        Ok(Self::from_digits(digits, negative))
    }
}

impl std::fmt::Display for BigInt {
    // Port of erts/emulator/beam/big.c (write_big), OTP-29.1.1.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.negative {
            f.write_str("-")?;
        }
        let mut digits = self.digits.clone();
        let mut chunks = Vec::new();
        while digits.iter().any(|digit| *digit != 0) {
            let mut remainder = 0_u128;
            for digit in digits.iter_mut().rev() {
                let value = (remainder << 64) | u128::from(*digit);
                *digit = (value / 10_000_000_000_000_000_000) as u64;
                remainder = value % 10_000_000_000_000_000_000;
            }
            chunks.push(remainder as u64);
        }
        if chunks.is_empty() {
            return f.write_str("0");
        }
        write!(f, "{}", chunks.pop().unwrap())?;
        while let Some(chunk) = chunks.pop() {
            write!(f, "{chunk:019}")?;
        }
        Ok(())
    }
}
