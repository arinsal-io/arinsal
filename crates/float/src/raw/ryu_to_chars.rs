//! Port of erts/emulator/ryu/to_chars.h, OTP-29.1.1.

use super::d2s::{FloatingDecimal64, decimal_length17};
use super::digit_table::DIGIT_TABLE;
use std::ptr;

/// Print the decimal mantissa in OTP's fixed or scientific layout.
// Port of erts/emulator/ryu/to_chars.h (to_chars), OTP-29.1.1.
#[inline]
pub(super) unsafe fn to_chars(value: FloatingDecimal64, sign: bool, result: *mut u8) -> usize {
    let mut output = value.mantissa;
    let exponent = value.exponent;
    let output_length = decimal_length17(output);
    let scientific_exponent = exponent + output_length as i32 - 1;
    let (lower, upper) = if output_length == 1 {
        (-4, 2)
    } else if scientific_exponent >= 10 {
        (-(output_length as i32 + 2), 2)
    } else {
        (-(output_length as i32 + 2), 1)
    };
    let fixed = lower <= exponent
        && exponent <= upper
        && !(output >= (1u64 << 53) && exponent == 0)
        && !(output > (1u64 << 52) / 5 && exponent == 1)
        && !(output > (1u64 << 51) / 25 && exponent == 2);

    // SAFETY: the caller supplies 256 writable bytes. Ryu produces 1–17 mantissa digits,
    // an exponent in -324..=308, and at most 26 bytes including sign, radix and padding.
    // The pair indices come from two-digit values; the fixed memmove reads written digits.
    unsafe {
        if sign {
            *result = b'-';
        }
        let start = result.add(usize::from(sign));
        let output_length = output_length as usize;

        if fixed {
            let whole_digits = output_length as i32 + exponent;
            let total_length = if exponent >= 0 {
                whole_digits as usize + 2
            } else if whole_digits > 0 {
                output_length + 1
            } else {
                (2 - exponent) as usize
            };
            let mut middle = start.add(if exponent >= 0 {
                output_length
            } else {
                total_length
            });
            if output >> 32 != 0 {
                let quotient = output / 100_000_000;
                let mut low = (output - 100_000_000 * quotient) as u32;
                output = quotient;
                let c = low % 10_000;
                low /= 10_000;
                let d = low % 10_000;
                middle = middle.sub(2);
                copy_pair(middle, c % 100);
                middle = middle.sub(2);
                copy_pair(middle, c / 100);
                middle = middle.sub(2);
                copy_pair(middle, d % 100);
                middle = middle.sub(2);
                copy_pair(middle, d / 100);
            }
            let mut low = output as u32;
            while low >= 10_000 {
                let c = low % 10_000;
                low /= 10_000;
                middle = middle.sub(2);
                copy_pair(middle, c % 100);
                middle = middle.sub(2);
                copy_pair(middle, c / 100);
            }
            if low >= 100 {
                let c = low % 100;
                low /= 100;
                middle = middle.sub(2);
                copy_pair(middle, c);
            }
            if low >= 10 {
                copy_pair(middle.sub(2), low);
            } else {
                *middle.sub(1) = b'0' + low as u8;
            }

            if exponent > 0 {
                start
                    .add(output_length)
                    .write_bytes(b'0', exponent as usize);
                *start.add(whole_digits as usize) = b'.';
                *start.add(whole_digits as usize + 1) = b'0';
            } else if exponent == 0 {
                *start.add(output_length) = b'.';
                *start.add(output_length + 1) = b'0';
            } else if whole_digits > 0 {
                ptr::copy(start.add(1), start, whole_digits as usize);
                *start.add(whole_digits as usize) = b'.';
            } else {
                *start = b'0';
                *start.add(1) = b'.';
                start.add(2).write_bytes(b'0', (-whole_digits) as usize);
            }
            return total_length + usize::from(sign);
        }

        let scientific_exponent_length = if scientific_exponent <= -100 {
            5
        } else if scientific_exponent <= -10 || scientific_exponent >= 100 {
            4
        } else if (-9..0).contains(&scientific_exponent) || scientific_exponent >= 10 {
            3
        } else {
            2
        };
        let total_scientific_length =
            output_length + 1 + usize::from(output_length == 1) + scientific_exponent_length;
        let mut index = 0;
        if output >> 32 != 0 {
            let quotient = output / 100_000_000;
            let mut low =
                (output as u32).wrapping_sub(100_000_000u32.wrapping_mul(quotient as u32));
            output = quotient;
            let c = low % 10_000;
            low /= 10_000;
            let d = low % 10_000;
            copy_pair(start.add(output_length - index - 1), c % 100);
            copy_pair(start.add(output_length - index - 3), c / 100);
            copy_pair(start.add(output_length - index - 5), d % 100);
            copy_pair(start.add(output_length - index - 7), d / 100);
            index += 8;
        }
        let mut low = output as u32;
        while low >= 10_000 {
            let c = low % 10_000;
            low /= 10_000;
            copy_pair(start.add(output_length - index - 1), c % 100);
            copy_pair(start.add(output_length - index - 3), c / 100);
            index += 4;
        }
        if low >= 100 {
            let c = low % 100;
            low /= 100;
            copy_pair(start.add(output_length - index - 1), c);
        }
        if low >= 10 {
            let pair = DIGIT_TABLE.as_ptr().add(2 * low as usize);
            *start.add(2) = *pair.add(1);
            *start = *pair;
        } else {
            *start = b'0' + low as u8;
        }
        *start.add(1) = b'.';
        let mut index = if output_length > 1 {
            output_length + 1
        } else {
            *start.add(2) = b'0';
            output_length + 2
        };
        *start.add(index) = b'e';
        index += 1;
        let exponent = if scientific_exponent < 0 {
            *start.add(index) = b'-';
            index += 1;
            -scientific_exponent
        } else {
            scientific_exponent
        } as u32;
        if exponent >= 100 {
            let c = exponent % 10;
            copy_pair(start.add(index), exponent / 10);
            *start.add(index + 2) = b'0' + c as u8;
        } else if exponent >= 10 {
            copy_pair(start.add(index), exponent);
        } else {
            *start.add(index) = b'0' + exponent as u8;
        }
        total_scientific_length + usize::from(sign)
    }
}

#[inline(always)]
unsafe fn copy_pair(result: *mut u8, digits: u32) {
    // SAFETY: the caller supplies space for two bytes and digits is in 0..100.
    unsafe { ptr::copy_nonoverlapping(DIGIT_TABLE.as_ptr().add(2 * digits as usize), result, 2) };
}
