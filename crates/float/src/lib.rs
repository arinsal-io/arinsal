//! Erlang/OTP 29.1.1 float conversion without VM term dependencies.

#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod raw;
pub use raw::FloatBuffer;

use std::fmt::Write;

/// Size of the stack buffer used by the float formatting BIFs in erts.
pub const FLOAT_BUFFER_SIZE: usize = 256;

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
    let mut buffer = FloatBuffer::new();
    let len = float_to_raw_buffer(f, opts, &mut buffer)?;
    Ok(std::str::from_utf8(buffer.as_bytes(len))
        .expect("float formatting is ASCII")
        .to_owned())
}

/// Format a float into the caller's erts-sized stack buffer and return the byte count.
pub fn float_to_buffer(
    f: f64,
    opts: &FloatFormatOpts,
    buffer: &mut [u8; FLOAT_BUFFER_SIZE],
) -> Result<usize, FloatFormatError> {
    let mut output = FloatBuffer::new();
    let len = float_to_raw_buffer(f, opts, &mut output)?;
    buffer[..=len].copy_from_slice(output.as_bytes(len + 1));
    Ok(len)
}

/// Format a float into an uninitialized erts-sized stack buffer and return the byte count.
// Port of erts/emulator/beam/bif.c (do_float_to_charbuf), OTP-29.1.1.
pub fn float_to_raw_buffer(
    f: f64,
    opts: &FloatFormatOpts,
    buffer: &mut FloatBuffer,
) -> Result<usize, FloatFormatError> {
    // Port of erts/emulator/beam/bif.c (do_float_to_charbuf), OTP-29.1.1.
    if !f.is_finite() {
        return Err(FloatFormatError::BadArg);
    }
    match opts.notation {
        FloatNotation::Short => Ok(raw::shortest_into(f, buffer)),
        FloatNotation::ScientificDefault => scientific_into(f, 20, buffer),
        // Port of erts/emulator/sys/unix/sys_float.c (sys_double_to_chars_ext).
        // A negative printf precision selects the default precision of %e.
        FloatNotation::Scientific(d) if d <= 249 => {
            scientific_into(f, if d < 0 { 6 } else { d as usize }, buffer)
        }
        FloatNotation::Decimals(d) if (0..=253).contains(&d) => {
            fixed_into(f, d as usize, opts.compact, buffer)
        }
        _ => Err(FloatFormatError::BadArg),
    }
}

struct BufferWriter<'a> {
    bytes: &'a mut FloatBuffer,
    len: usize,
}

impl BufferWriter<'_> {
    fn new(bytes: &mut FloatBuffer) -> BufferWriter<'_> {
        BufferWriter { bytes, len: 0 }
    }

    fn bytes(&self) -> &[u8] {
        self.bytes.as_bytes(self.len)
    }

    fn truncate(&mut self, len: usize) {
        self.len = len;
    }

    fn finish(self) -> Result<usize, FloatFormatError> {
        if self.len >= FLOAT_BUFFER_SIZE {
            return Err(FloatFormatError::BadArg);
        }
        self.bytes.set(self.len, 0);
        Ok(self.len)
    }

    fn trim_compact(&mut self) {
        while self.len != 0 && self.bytes.as_bytes(self.len)[self.len - 1] == b'0' {
            self.len -= 1;
        }
        if self.len != 0 && self.bytes.as_bytes(self.len)[self.len - 1] == b'.' {
            self.bytes.set(self.len, b'0');
            self.len += 1;
        }
    }
}

impl std::fmt::Write for BufferWriter<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let end = self.len.checked_add(text.len()).ok_or(std::fmt::Error)?;
        if end >= FLOAT_BUFFER_SIZE {
            return Err(std::fmt::Error);
        }
        self.bytes.copy_from(self.len, text.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn scientific_into(
    f: f64,
    decimals: usize,
    buffer: &mut FloatBuffer,
) -> Result<usize, FloatFormatError> {
    // Port of erts/emulator/sys/unix/sys_float.c:55 (sys_double_to_chars_ext), OTP-29.1.1.
    let mut out = BufferWriter::new(buffer);
    write!(&mut out, "{f:.decimals$e}").map_err(|_| FloatFormatError::BadArg)?;
    let e = out
        .bytes()
        .iter()
        .rposition(|&byte| byte == b'e')
        .expect("Rust scientific format");
    let exponent = std::str::from_utf8(&out.bytes()[e + 1..])
        .expect("Rust scientific exponent is ASCII")
        .parse::<i32>()
        .expect("Rust scientific exponent");
    out.truncate(e);
    write!(&mut out, "e{exponent:+03}").map_err(|_| FloatFormatError::BadArg)?;
    out.finish()
}

const POW10: [f64; 19] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18,
];

fn fixed_into(
    f: f64,
    decimals: usize,
    compact: bool,
    buffer: &mut FloatBuffer,
) -> Result<usize, FloatFormatError> {
    // Port of erts/emulator/sys/common/erl_sys_common_misc.c:161
    // (sys_double_to_chars_fast), OTP-29.1.1.
    let af = f.abs();
    let has_decimals = decimals != 0;
    let mut out = BufferWriter::new(buffer);
    if af > 9_007_199_254_740_992.0 || decimals >= POW10.len() {
        write!(&mut out, "{f:.decimals$}").map_err(|_| FloatFormatError::BadArg)?;
        if compact {
            out.trim_compact();
        }
    } else {
        let mut int_part;
        let mut frac_part = 0_u64;
        if decimals != 0 {
            let int_f = af.floor();
            let frac_f = ((af - int_f) * POW10[decimals]).round();
            int_part = int_f as u64;
            frac_part = frac_f as u64;
            if frac_f >= POW10[decimals] {
                int_part += 1;
                frac_part = 0;
            }
        } else {
            int_part = af.round() as u64;
        }

        // The cursor `n` stays in a register like erts' `char *p`; `out.len` is a memory field
        // (the writer escapes into `write!` above), so a push per digit would chain every store
        // through a store-to-load forward. The bound holds: at most 18 fraction digits, 16
        // integer digits, '.' and '-'.
        let mut n = 0_usize;
        if has_decimals {
            if frac_part == 0 {
                for _ in 0..decimals {
                    out.bytes.set(n, b'0');
                    n += 1;
                }
            } else {
                for _ in 0..decimals {
                    let quotient = frac_part / 10;
                    out.bytes.set(n, (frac_part - quotient * 10) as u8 + b'0');
                    n += 1;
                    frac_part = quotient;
                }
            }
            out.bytes.set(n, b'.');
            n += 1;
        }

        if int_part == 0 {
            out.bytes.set(n, b'0');
            n += 1;
        } else {
            while int_part != 0 {
                let quotient = int_part / 10;
                out.bytes.set(n, (int_part - quotient * 10) as u8 + b'0');
                n += 1;
                int_part = quotient;
            }
        }
        if f.is_sign_negative() {
            out.bytes.set(n, b'-');
            n += 1;
        }

        out.bytes.reverse(0..n);
        out.len = n;
        if compact && has_decimals {
            out.trim_compact();
        }
    }
    out.finish()
}

/// Format the shortest round-trip float used by `io_lib_format:fwrite_g/1`.
pub fn format_shortest(f: f64) -> String {
    let mut buffer = FloatBuffer::new();
    let len = raw::shortest_into(f, &mut buffer);
    std::str::from_utf8(buffer.as_bytes(len))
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
