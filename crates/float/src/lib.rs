//! Port of erts/emulator/beam/bif.c (do_float_to_charbuf) and the system float conversions.

#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod raw;

/// Size of the stack buffer used by the float formatting BIFs in erts.
pub const FLOAT_BUFFER_SIZE: usize = 256;

/// Storage for the BIF's stack `char fbuf[256]`.
pub type FloatBuffer = std::mem::MaybeUninit<[u8; FLOAT_BUFFER_SIZE]>;

/// The final format selector in an Erlang float option list.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FloatNotation {
    /// Equivalent to an empty option list.
    #[default]
    ScientificDefault,
    /// Scientific notation with the given fractional digit count.
    Scientific(i32),
    /// Fixed notation with the given fractional digit count.
    Decimals(i32),
    /// The shortest round-trip representation.
    Short,
}

/// Options for `float_to_list/2`; later format selectors replace earlier ones in erts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FloatFormatOpts {
    /// The selected notation.
    pub notation: FloatNotation,
    /// Trim trailing zeroes when using fixed notation.
    pub compact: bool,
}

/// Error equivalent to `badarg` from float formatting BIFs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum FloatFormatError {
    /// The float is nonfinite or the requested output cannot fit in the erts buffer.
    #[error("badarg")]
    BadArg,
}

/// Error equivalent to `badarg` from float parsing BIFs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ParseError {
    /// The input is not an Erlang float or overflows to infinity.
    #[error("badarg")]
    BadArg,
}

/// Format a float as `erlang:float_to_list/2` does in OTP 29.1.1.
pub fn float_to_list(f: f64, opts: &FloatFormatOpts) -> Result<String, FloatFormatError> {
    let mut buffer = FloatBuffer::uninit();
    let bytes = float_to_raw_buffer(f, opts, &mut buffer)?;
    Ok(std::str::from_utf8(bytes)
        .expect("float formatting is ASCII")
        .to_owned())
}

/// Format a float into the caller's erts-sized stack buffer and return the byte count.
pub fn float_to_buffer(
    f: f64,
    opts: &FloatFormatOpts,
    buffer: &mut [u8; FLOAT_BUFFER_SIZE],
) -> Result<usize, FloatFormatError> {
    raw::format_into(f, opts, buffer)
}

/// Format a float in the caller's stack buffer and borrow the characters written there.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf), OTP-29.1.1.
pub fn float_to_raw_buffer<'a>(
    f: f64,
    opts: &FloatFormatOpts,
    buffer: &'a mut FloatBuffer,
) -> Result<&'a [u8], FloatFormatError> {
    raw::format_raw(f, opts, buffer)
}

/// Format the shortest round-trip float used by `io_lib_format:fwrite_g/1`.
pub fn format_shortest(f: f64) -> String {
    let mut buffer = FloatBuffer::uninit();
    std::str::from_utf8(raw::format_shortest(f, &mut buffer))
        .expect("float formatting is ASCII")
        .to_owned()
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
