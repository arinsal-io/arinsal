//! Port of the erts system float formatters and Ryu buffer entry points.

use crate::{FLOAT_BUFFER_SIZE, FloatBuffer};
use std::ffi::{CStr, c_char, c_int, c_long};
use std::mem::MaybeUninit;
use std::{ptr, slice};

mod d2s;
mod d2s_full_table;
mod d2s_intrinsics;
mod digit_table;
mod ryu_to_chars;

unsafe extern "C" {
    #[link_name = "snprintf"]
    fn c_snprintf(buffer: *mut c_char, size: usize, format: *const c_char, ...) -> c_int;
}

// OTP uses libm here. On glibc an unversioned reference can bind to Rust's
// compiler-builtins when another crate uses the corresponding Rust intrinsic.
#[link(name = "m")]
unsafe extern "C" {
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "x86_64"),
        link_name = "floor@GLIBC_2.2.5"
    )]
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "aarch64"),
        link_name = "floor@GLIBC_2.17"
    )]
    fn floor(value: f64) -> f64;
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "x86_64"),
        link_name = "round@GLIBC_2.2.5"
    )]
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "aarch64"),
        link_name = "round@GLIBC_2.17"
    )]
    fn round(value: f64) -> f64;
    fn lround(value: f64) -> c_long;
}

pub(crate) fn sys_double_to_chars_fast_slice(
    value: f64,
    buffer: &mut FloatBuffer,
    decimals: i32,
    compact: bool,
) -> Option<&[u8]> {
    let result = buffer.as_mut_ptr().cast::<u8>();
    // SAFETY: result points to 256 writable bytes. On success sys_double_to_chars_fast
    // initializes `length` bytes and the terminating NUL.
    unsafe {
        let length = sys_double_to_chars_fast(value, decimals, compact, result);
        if length <= 0 {
            None
        } else {
            Some(slice::from_raw_parts(result, length as usize))
        }
    }
}

pub(crate) fn sys_double_to_chars_ext_slice(
    value: f64,
    buffer: &mut FloatBuffer,
    decimals: i32,
) -> Option<&[u8]> {
    let result = buffer.as_mut_ptr().cast::<u8>();
    // SAFETY: result points to 256 writable bytes. On success sys_double_to_chars_ext
    // initializes `length` bytes and the terminating NUL.
    unsafe {
        let length = sys_double_to_chars_ext(value, decimals, result);
        if length <= 0 {
            None
        } else {
            Some(slice::from_raw_parts(result, length as usize))
        }
    }
}

pub(crate) fn d2s_buffered_slice(value: f64, buffer: &mut FloatBuffer) -> Option<&[u8]> {
    if !value.is_finite() {
        return None;
    }
    let result = buffer.as_mut_ptr().cast::<u8>();
    // SAFETY: result points to 256 writable bytes. Ryu initializes its output and NUL.
    unsafe {
        let length = d2s_buffered(value, result);
        Some(slice::from_raw_parts(result, length))
    }
}

// Port of erts/lib_src/common/erl_printf.c (erts_snprintf, write_sn) and
// erl_printf_format.c (erts_printf_format, fmt_double, fmt_fld), OTP-29.1.1.
// The float BIFs use one field without width, padding, or flags.
unsafe fn erts_snprintf_float(value: f64, decimals: i32, format: &CStr, result: *mut u8) -> c_int {
    let precision = if decimals < 0 { 6 } else { decimals };
    let exponent = if value == 0.0 {
        0
    } else {
        value.abs().log10() as i32
    };
    let mut max_size = 2 + precision as usize;
    if format == c"%0.*f" {
        max_size += exponent.max(1) as usize + 1;
    } else {
        max_size += 4;
        let mut magnitude = exponent.unsigned_abs();
        if magnitude < 100 {
            max_size += 2;
        } else {
            while magnitude != 0 {
                max_size += 1;
                magnitude /= 10;
            }
        }
    }
    max_size += 1; // NUL in the temporary field.

    let mut stack = [MaybeUninit::<u8>::uninit(); 32];
    let mut heap = Vec::<u8>::new();
    let (field, capacity) = if max_size >= stack.len() {
        if heap.try_reserve_exact(max_size).is_err() {
            // SAFETY: result has room for the empty C string written on formatter errors.
            unsafe { *result = 0 };
            return -1;
        }
        (heap.as_mut_ptr(), max_size)
    } else {
        (stack.as_mut_ptr().cast::<u8>(), stack.len())
    };

    // SAFETY: field is writable for capacity bytes. Both format strings take an int
    // precision and a double. On success snprintf initializes the fitting field prefix.
    let length = unsafe { c_snprintf(field.cast(), capacity, format.as_ptr(), precision, value) };
    if length < 0 || length as usize >= capacity {
        // SAFETY: result has room for the empty C string written on formatter errors.
        unsafe { *result = 0 };
        return -1;
    }
    let copied = (length as usize).min(FLOAT_BUFFER_SIZE - 1);
    // SAFETY: both buffers are disjoint, field has copied initialized bytes, and result
    // is writable for FLOAT_BUFFER_SIZE bytes including the NUL.
    unsafe {
        ptr::copy_nonoverlapping(field, result, copied);
        *result.add(copied) = 0;
    }
    length
}

// Port of erts/emulator/sys/unix/sys_float.c (sys_double_to_chars_ext), OTP-29.1.1.
#[inline(never)]
unsafe fn sys_double_to_chars_ext(value: f64, decimals: i32, result: *mut u8) -> c_int {
    if !value.is_finite() {
        return -1;
    }
    // SAFETY: result points to a 256-byte array. Successful printf initializes the string
    // and its NUL. A finite value has at least one digit, and both scans stop at NUL.
    unsafe {
        let length = erts_snprintf_float(value, decimals, c"%0.*e", result);
        if !(0..FLOAT_BUFFER_SIZE as c_int).contains(&length) {
            return -1;
        }
        let mut cursor = result;
        if matches!(*cursor, b'+' | b'-') {
            cursor = cursor.add(1);
        }
        while (*cursor).is_ascii_digit() {
            cursor = cursor.add(1);
        }
        if *cursor == b',' {
            *cursor = b'.';
            cursor = cursor.add(1);
        }
        while *cursor != 0 {
            cursor = cursor.add(1);
        }
        cursor.offset_from(result) as c_int
    }
}

const POW10: [f64; 19] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18,
];

// Port of erts/emulator/sys/common/erl_sys_common_misc.c (sys_double_to_chars_fast), OTP-29.1.1.
#[inline(never)]
unsafe fn sys_double_to_chars_fast(
    value: f64,
    mut decimals: i32,
    compact: bool,
    result: *mut u8,
) -> c_int {
    if decimals < 0 {
        return -1;
    }
    let negative = value.is_sign_negative();
    let abs = if negative { -value } else { value };
    let has_decimals = decimals != 0;
    let mut cursor = result;

    // SAFETY: result is writable for 256 bytes. The direct branch only runs when `abs <= 2^53`
    // (excluding NaN/Inf) and `decimals < 19`, emitting at most 18 fractional digits, a radix,
    // 16 integer digits, a sign, and a NUL. The printf branch verifies finiteness and buffer bounds.
    unsafe {
        if abs <= 9_007_199_254_740_992.0 && (decimals as usize) < POW10.len() {
            let mut int_part;
            if has_decimals {
                let int_f = floor(abs);
                let scale = *POW10.get_unchecked(decimals as usize);
                let frac_f = round((abs - int_f) * scale);
                // MAX_FLOAT and pow10v bound both conversions below INT64_MAX.
                int_part = int_f.to_int_unchecked::<i64>() as u64;
                let mut frac_part = frac_f.to_int_unchecked::<i64>() as u64;
                if frac_f >= scale {
                    int_part += 1;
                    frac_part = 0;
                }

                loop {
                    if frac_part == 0 {
                        loop {
                            *cursor = b'0';
                            cursor = cursor.add(1);
                            decimals -= 1;
                            if decimals == 0 {
                                break;
                            }
                        }
                        break;
                    }
                    let quotient = frac_part / 10;
                    *cursor = (frac_part - quotient * 10) as u8 + b'0';
                    cursor = cursor.add(1);
                    frac_part = quotient;
                    decimals -= 1;
                    if decimals == 0 {
                        break;
                    }
                }
                *cursor = b'.';
                cursor = cursor.add(1);
            } else {
                int_part = lround(abs) as u64;
            }

            if int_part == 0 {
                *cursor = b'0';
                cursor = cursor.add(1);
            } else {
                loop {
                    let quotient = int_part / 10;
                    *cursor = (int_part - quotient * 10) as u8 + b'0';
                    cursor = cursor.add(1);
                    int_part = quotient;
                    if int_part == 0 {
                        break;
                    }
                }
            }
            if negative {
                *cursor = b'-';
                cursor = cursor.add(1);
            }

            let mut first = result;
            let mut last = cursor.sub(1);
            while first < last {
                ptr::swap(first, last);
                first = first.add(1);
                last = last.sub(1);
            }
            if compact && has_decimals {
                cursor = find_first_trailing_zero(cursor);
            }
            *cursor = 0;
            cursor.offset_from(result) as c_int
        } else {
            if !value.is_finite() {
                return -1;
            }
            let length = erts_snprintf_float(value, decimals, c"%0.*f", result);
            if !(0..FLOAT_BUFFER_SIZE as c_int).contains(&length) {
                return -1;
            }
            cursor = result.add(length as usize);
            if compact {
                cursor = find_first_trailing_zero(cursor);
            }
            *cursor = 0;
            cursor.offset_from(result) as c_int
        }
    }
}

// Port of erts/emulator/sys/common/erl_sys_common_misc.c (find_first_trailing_zero), OTP-29.1.1.
unsafe fn find_first_trailing_zero(mut cursor: *mut u8) -> *mut u8 {
    // SAFETY: cursor follows an initialized fixed-format string. The callers pass either
    // a string with a radix or a nonzero integer from the large-value printf branch.
    unsafe {
        while *cursor.sub(1) == b'0' {
            cursor = cursor.sub(1);
        }
        if *cursor.sub(1) == b'.' {
            cursor = cursor.add(1);
        }
        cursor
    }
}

// Port of erts/emulator/ryu/d2s.c (d2s_buffered), OTP-29.1.1.
#[inline(never)]
unsafe fn d2s_buffered(value: f64, result: *mut u8) -> usize {
    // SAFETY: the caller supplies a 256-byte array. Ryu requires at most 26 bytes of
    // output, leaving room for the terminating NUL.
    unsafe {
        let length = d2s_buffered_n(value, result);
        *result.add(length) = 0;
        length
    }
}

// Port of erts/emulator/ryu/d2s.c (d2s_buffered_n) and common.h (copy_special_str), OTP-29.1.1.
unsafe fn d2s_buffered_n(value: f64, result: *mut u8) -> usize {
    let bits = value.to_bits();
    let sign = bits >> (d2s::DOUBLE_MANTISSA_BITS + d2s::DOUBLE_EXPONENT_BITS) != 0;
    let mantissa = bits & ((1u64 << d2s::DOUBLE_MANTISSA_BITS) - 1);
    let exponent_mask = (1u32 << d2s::DOUBLE_EXPONENT_BITS) - 1;
    let exponent = (bits >> d2s::DOUBLE_MANTISSA_BITS) as u32 & exponent_mask;

    // SAFETY: the caller supplies 256 writable bytes. A special value uses at most 9,
    // and to_chars uses at most 26.
    unsafe {
        if exponent == exponent_mask || (exponent == 0 && mantissa == 0) {
            if mantissa != 0 {
                ptr::copy_nonoverlapping(b"NaN".as_ptr(), result, 3);
                return 3;
            }
            if sign {
                *result = b'-';
            }
            let start = result.add(usize::from(sign));
            if exponent != 0 {
                ptr::copy_nonoverlapping(b"Infinity".as_ptr(), start, 8);
                return usize::from(sign) + 8;
            }
            ptr::copy_nonoverlapping(b"0.0".as_ptr(), start, 3);
            return usize::from(sign) + 3;
        }

        let decimal = if let Some(mut decimal) = d2s::d2d_small_int(mantissa, exponent) {
            // Scientific notation needs the small integer's trailing zeroes in the exponent.
            loop {
                let quotient = decimal.mantissa / 10;
                let remainder =
                    (decimal.mantissa as u32).wrapping_sub(10u32.wrapping_mul(quotient as u32));
                if remainder != 0 {
                    break;
                }
                decimal.mantissa = quotient;
                decimal.exponent += 1;
            }
            decimal
        } else {
            d2s::d2d(mantissa, exponent)
        };
        ryu_to_chars::to_chars(decimal, sign, result)
    }
}

#[inline(always)]
fn log10_pow2(exponent: i32) -> u32 {
    ((exponent as u32) * 78_913) >> 18
}

#[inline(always)]
fn log10_pow5(exponent: i32) -> u32 {
    ((exponent as u32) * 732_923) >> 20
}

#[inline(always)]
fn pow5bits(exponent: i32) -> i32 {
    ((((exponent as u32) * 1_217_359) >> 19) + 1) as i32
}
