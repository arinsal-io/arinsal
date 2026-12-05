//! Port of the erts system float formatters and parsers (`erl_sys_common_misc.c`, `sys_float.c`, `ryu/d2s.c`).

#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod raw;

/// Size of the stack buffer used by the float formatting BIFs in erts.
pub const FLOAT_BUFFER_SIZE: usize = 256;

/// Storage for the BIF's stack `char fbuf[256]`.
pub type FloatBuffer = std::mem::MaybeUninit<[u8; FLOAT_BUFFER_SIZE]>;

/// Error equivalent to `badarg` from float parsing BIFs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ParseError {
    /// The input is not an Erlang float or overflows to infinity.
    #[error("badarg")]
    BadArg,
}

/// Format a float in fixed notation into `buffer`, returning the formatted bytes on success.
// Port of erts/emulator/sys/common/erl_sys_common_misc.c (sys_double_to_chars_fast), OTP-29.1.1.
pub fn sys_double_to_chars_fast(
    f: f64,
    buffer: &mut FloatBuffer,
    decimals: i32,
    compact: bool,
) -> Option<&[u8]> {
    raw::sys_double_to_chars_fast_slice(f, buffer, decimals, compact)
}

/// Format a float in scientific notation into `buffer`, returning the formatted bytes on success.
// Port of erts/emulator/sys/unix/sys_float.c (sys_double_to_chars_ext), OTP-29.1.1.
pub fn sys_double_to_chars_ext(f: f64, buffer: &mut FloatBuffer, decimals: i32) -> Option<&[u8]> {
    raw::sys_double_to_chars_ext_slice(f, buffer, decimals)
}

/// Format a finite float in shortest round-trip notation into `buffer`.
// Port of erts/emulator/ryu/d2s.c (d2s_buffered), OTP-29.1.1.
pub fn d2s_buffered(f: f64, buffer: &mut FloatBuffer) -> Option<&[u8]> {
    raw::d2s_buffered_slice(f, buffer)
}

/// Parse the strict syntax accepted by `erlang:list_to_float/1` in OTP 29.1.1.
pub fn list_to_float(s: &[u8]) -> Result<f64, ParseError> {
    // Port of erts/emulator/sys/unix/sys_float.c:73 (sys_chars_to_double), OTP-29.1.1.
    // BIFs pass a NUL-terminated buffer, so bytes after the first NUL are unseen.
    let s = s.split(|&b| b == 0).next().unwrap_or_default();
    let mut i = 0;
    if matches!(s.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let start = i;
    while matches!(s.get(i), Some(b'0'..=b'9')) {
        i += 1;
    }
    if i == start || !matches!(s.get(i), Some(b'.' | b',')) {
        return Err(ParseError::BadArg);
    }
    let comma = s[i] == b',';
    i += 1;
    let start = i;
    while matches!(s.get(i), Some(b'0'..=b'9')) {
        i += 1;
    }
    if i == start {
        return Err(ParseError::BadArg);
    }
    if matches!(s.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(s.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while matches!(s.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        if i == start {
            return Err(ParseError::BadArg);
        }
    }
    if i != s.len() {
        return Err(ParseError::BadArg);
    }
    let parsed = if comma {
        let mut normalized = s.to_vec();
        if let Some(pos) = normalized.iter().position(|&b| b == b',') {
            normalized[pos] = b'.';
        }
        std::str::from_utf8(&normalized)
            .map_err(|_| ParseError::BadArg)?
            .parse::<f64>()
    } else {
        std::str::from_utf8(s)
            .map_err(|_| ParseError::BadArg)?
            .parse::<f64>()
    };
    let f = parsed.map_err(|_| ParseError::BadArg)?;
    if f.is_finite() {
        Ok(f)
    } else {
        Err(ParseError::BadArg)
    }
}
