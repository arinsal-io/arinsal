//! Raw stack-buffer and Ryu operations used by the OTP float formatter.

use std::ffi::{c_char, c_int};
use std::mem::MaybeUninit;

pub(crate) mod d2s;
mod d2s_full_table;
mod d2s_intrinsics;
mod digit_table;

#[allow(unsafe_code)]
mod ryu_to_chars;

unsafe extern "C" {
    #[link_name = "snprintf"]
    fn c_snprintf(buffer: *mut c_char, size: usize, format: *const c_char, ...) -> c_int;
}

/// Uninitialized erts-sized character buffer used by `do_float_to_charbuf`.
pub struct FloatBuffer {
    bytes: [MaybeUninit<u8>; crate::FLOAT_BUFFER_SIZE],
    initialized: usize,
}

impl FloatBuffer {
    /// Reserve `char sbuf[256]` without clearing its contents.
    pub const fn new() -> Self {
        Self {
            bytes: [const { MaybeUninit::uninit() }; crate::FLOAT_BUFFER_SIZE],
            initialized: 0,
        }
    }

    pub(crate) fn set(&mut self, index: usize, value: u8) {
        debug_assert!(index < self.bytes.len());
        self.bytes[index].write(value);
        self.initialized = self.initialized.max(index + 1);
    }

    pub(crate) fn copy_from(&mut self, index: usize, bytes: &[u8]) {
        debug_assert!(index + bytes.len() <= self.bytes.len());
        for (offset, byte) in bytes.iter().copied().enumerate() {
            self.set(index + offset, byte);
        }
    }

    pub(crate) fn fill(&mut self, range: std::ops::Range<usize>, byte: u8) {
        debug_assert!(range.end <= self.bytes.len());
        for index in range {
            self.set(index, byte);
        }
    }

    pub(crate) fn reverse(&mut self, range: std::ops::Range<usize>) {
        debug_assert!(range.end <= self.initialized);
        // SAFETY: every byte in this range was initialized by the formatter, and the range stays
        // within the fixed array.
        unsafe {
            let start = self.bytes.as_mut_ptr().cast::<u8>().add(range.start);
            std::slice::from_raw_parts_mut(start, range.len()).reverse();
        }
    }

    pub(crate) fn copy_within(&mut self, source: std::ops::Range<usize>, destination: usize) {
        debug_assert!(source.end <= self.initialized);
        debug_assert!(destination + source.len() <= self.bytes.len());
        let len = source.len();
        // SAFETY: source is initialized; destination is within the fixed array. `copy` supports
        // overlap, as C `memmove` does in OTP's fixed-layout branch.
        unsafe {
            std::ptr::copy(
                self.bytes.as_ptr().add(source.start),
                self.bytes.as_mut_ptr().add(destination),
                len,
            );
        }
        self.initialized = self.initialized.max(destination + len);
    }

    /// Read the initialized prefix after a formatter has completed.
    pub fn as_bytes(&self, len: usize) -> &[u8] {
        assert!(len <= self.initialized);
        // SAFETY: `initialized` is advanced only when each byte is written.
        unsafe { std::slice::from_raw_parts(self.bytes.as_ptr().cast::<u8>(), len) }
    }
}

impl Default for FloatBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Format one finite float through the bounded C conversion used by `erts_snprintf`.
// Port of erts/lib_src/common/erl_printf.c (erts_snprintf) and erl_printf_format.c (fmt_double), OTP-29.1.1.
fn printf_float(
    value: f64,
    decimals: usize,
    format: &'static [u8],
    result: &mut FloatBuffer,
) -> Option<usize> {
    let precision = c_int::try_from(decimals).ok()?;
    // SAFETY: `result.bytes` is a writable fixed-size buffer; `format` is a NUL-terminated
    // constant for the `(int, double)` variadic arguments below. `snprintf` bounds writes to the
    // supplied size and writes its terminator within the buffer.
    let length = unsafe {
        c_snprintf(
            result.bytes.as_mut_ptr().cast(),
            result.bytes.len(),
            format.as_ptr().cast(),
            precision,
            value,
        )
    };
    if length < 0 {
        return None;
    }
    let length = length as usize;
    result.initialized = result.bytes.len().min(length.saturating_add(1));
    (length < result.bytes.len()).then_some(length)
}

/// Format scientific notation directly into the caller's erts-sized buffer.
// Port of erts/emulator/sys/unix/sys_float.c (sys_double_to_chars_ext), OTP-29.1.1.
pub(crate) fn scientific_into(
    value: f64,
    decimals: usize,
    result: &mut FloatBuffer,
) -> Option<usize> {
    let length = printf_float(value, decimals, b"%.*e\0", result)?;
    if let Some(point) = result
        .as_bytes(length)
        .iter()
        .position(|&byte| byte == b',')
    {
        result.set(point, b'.');
    }
    Some(length)
}

/// Format the large-value or high-precision fixed fallback into the caller's buffer.
// Port of erts/emulator/sys/common/erl_sys_common_misc.c (sys_double_to_chars_fast), OTP-29.1.1.
pub(crate) fn fixed_fallback_into(
    value: f64,
    decimals: usize,
    result: &mut FloatBuffer,
) -> Option<usize> {
    printf_float(value, decimals, b"%.*f\0", result)
}

/// Write the OTP shortest representation directly into the caller's buffer.
// Port of erts/emulator/ryu/d2s.c (d2s_buffered_n, d2d_small_int), OTP-29.1.1.
pub(crate) fn shortest_into(f: f64, result: &mut FloatBuffer) -> usize {
    let bits = f.to_bits();
    let sign = bits >> 63 != 0;
    let mantissa = bits & ((1u64 << d2s::DOUBLE_MANTISSA_BITS) - 1);
    let exponent =
        ((bits >> d2s::DOUBLE_MANTISSA_BITS) & ((1u64 << d2s::DOUBLE_EXPONENT_BITS) - 1)) as u32;
    if exponent == 0 && mantissa == 0 {
        if sign {
            result.copy_from(0, b"-0.0");
            result.set(4, 0);
            return 4;
        }
        result.copy_from(0, b"0.0");
        result.set(3, 0);
        return 3;
    }

    let decimal = if let Some(decimal) = d2s::d2d_small_int(mantissa, exponent) {
        decimal
    } else {
        d2s::d2d(mantissa, exponent)
    };
    let len = ryu_to_chars::to_chars(decimal, sign, result);
    result.set(len, 0);
    len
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
