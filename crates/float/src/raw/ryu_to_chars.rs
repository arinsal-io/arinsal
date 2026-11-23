use super::digit_table::DIGIT_TABLE;
use super::{FloatBuffer, d2s::FloatingDecimal64};

/// Print the decimal mantissa in OTP's fixed/scientific layout.
// Port of erts/emulator/ryu/to_chars.h (to_chars), OTP-29.1.1.
#[inline]
pub(super) fn to_chars(value: FloatingDecimal64, sign: bool, result: &mut FloatBuffer) -> usize {
    let mut output = value.mantissa;
    let exponent = value.exponent;
    let output_length = super::d2s::decimal_length17(output) as i32;
    let scientific_exponent = exponent + output_length - 1;
    let (lower, upper) = if output_length == 1 {
        (-4, 2)
    } else if scientific_exponent >= 10 {
        (-(output_length + 2), 2)
    } else {
        (-(output_length + 2), 1)
    };
    let fixed = lower <= exponent
        && exponent <= upper
        && !(output >= (1u64 << 53) && exponent == 0)
        && !(output > (1u64 << 52) / 5 && exponent == 1)
        && !(output > (1u64 << 51) / 25 && exponent == 2);
    if sign {
        result.set(0, b'-');
    }
    let start = usize::from(sign);

    if fixed {
        let whole_digits = output_length + exponent;
        let total_length = if exponent >= 0 {
            (whole_digits + 2) as u32
        } else if whole_digits > 0 {
            (output_length + 1) as u32
        } else {
            (2 - exponent) as u32
        };
        let mut middle = if exponent >= 0 {
            start + output_length as usize
        } else {
            start + total_length as usize
        };
        if output >> 32 != 0 {
            let quotient = output / 100_000_000;
            let mut low = (output - 100_000_000 * quotient) as u32;
            output = quotient;
            let c = low % 10_000;
            low /= 10_000;
            let d = low % 10_000;
            copy_pair(result, middle - 2, ((c % 100) * 2) as usize);
            middle -= 2;
            copy_pair(result, middle - 2, ((c / 100) * 2) as usize);
            middle -= 2;
            copy_pair(result, middle - 2, ((d % 100) * 2) as usize);
            middle -= 2;
            copy_pair(result, middle - 2, ((d / 100) * 2) as usize);
            middle -= 2;
        }
        let mut low = output as u32;
        while low >= 10_000 {
            let c = low % 10_000;
            low /= 10_000;
            copy_pair(result, middle - 2, ((c % 100) * 2) as usize);
            middle -= 2;
            copy_pair(result, middle - 2, ((c / 100) * 2) as usize);
            middle -= 2;
        }
        if low >= 100 {
            let c = (low % 100) as usize * 2;
            low /= 100;
            copy_pair(result, middle - 2, c);
            middle -= 2;
        }
        if low >= 10 {
            copy_pair(result, middle - 2, low as usize * 2);
        } else {
            result.set(middle - 1, b'0' + low as u8);
        }

        if exponent > 0 {
            let point = start + output_length as usize + exponent as usize;
            result.fill(start + output_length as usize..point, b'0');
            result.set(point, b'.');
            result.set(point + 1, b'0');
        } else if exponent == 0 {
            result.set(start + output_length as usize, b'.');
            result.set(start + output_length as usize + 1, b'0');
        } else if whole_digits > 0 {
            result.copy_within(start + 1..start + 1 + whole_digits as usize, start);
            result.set(start + whole_digits as usize, b'.');
        } else {
            result.set(start, b'0');
            result.set(start + 1, b'.');
            result.fill(start + 2..start + 2 + (-whole_digits) as usize, b'0');
        }
        return total_length as usize + usize::from(sign);
    }

    let scientific_exponent_length = if scientific_exponent <= -100 {
        5
    } else if scientific_exponent <= -10 || scientific_exponent >= 100 {
        4
    } else if (scientific_exponent > -10 && scientific_exponent < 0) || scientific_exponent >= 10 {
        3
    } else {
        2
    };
    let total_scientific_length =
        output_length as usize + 1 + usize::from(output_length == 1) + scientific_exponent_length;
    let mut index = 0_usize;
    if output >> 32 != 0 {
        let quotient = output / 100_000_000;
        let mut low = (output - 100_000_000 * quotient) as u32;
        output = quotient;
        let c = low % 10_000;
        low /= 10_000;
        let d = low % 10_000;
        copy_pair(
            result,
            start + output_length as usize - index - 1,
            ((c % 100) * 2) as usize,
        );
        copy_pair(
            result,
            start + output_length as usize - index - 3,
            ((c / 100) * 2) as usize,
        );
        copy_pair(
            result,
            start + output_length as usize - index - 5,
            ((d % 100) * 2) as usize,
        );
        copy_pair(
            result,
            start + output_length as usize - index - 7,
            ((d / 100) * 2) as usize,
        );
        index += 8;
    }
    let mut low = output as u32;
    while low >= 10_000 {
        let c = low % 10_000;
        low /= 10_000;
        copy_pair(
            result,
            start + output_length as usize - index - 1,
            ((c % 100) * 2) as usize,
        );
        copy_pair(
            result,
            start + output_length as usize - index - 3,
            ((c / 100) * 2) as usize,
        );
        index += 4;
    }
    if low >= 100 {
        let c = (low % 100) as usize * 2;
        low /= 100;
        copy_pair(result, start + output_length as usize - index - 1, c);
    }
    if low >= 10 {
        let pair = low as usize * 2;
        result.set(start + 2, DIGIT_TABLE[pair + 1]);
        result.set(start, DIGIT_TABLE[pair]);
    } else {
        result.set(start, b'0' + low as u8);
    }
    let mut index = if output_length > 1 {
        result.set(start + 1, b'.');
        start + output_length as usize + 1
    } else {
        result.set(start + 1, b'.');
        result.set(start + 2, b'0');
        start + output_length as usize + 2
    };
    result.set(index, b'e');
    index += 1;
    let exponent = if scientific_exponent < 0 {
        result.set(index, b'-');
        index += 1;
        -scientific_exponent
    } else {
        scientific_exponent
    } as usize;
    if exponent >= 100 {
        let c = exponent % 10;
        copy_pair(result, index, 2 * (exponent / 10));
        result.set(index + 2, b'0' + c as u8);
    } else if exponent >= 10 {
        copy_pair(result, index, 2 * exponent);
    } else {
        result.set(index, b'0' + exponent as u8);
    }
    total_scientific_length + usize::from(sign)
}

#[inline(always)]
fn copy_pair(result: &mut FloatBuffer, at: usize, pair: usize) {
    result.set(at, DIGIT_TABLE[pair]);
    result.set(at + 1, DIGIT_TABLE[pair + 1]);
}
