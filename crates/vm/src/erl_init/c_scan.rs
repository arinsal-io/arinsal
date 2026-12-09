//! The C library number scanners `erl_init.c` reads its arguments with.
// Port of the libc calls in erts/emulator/beam/erl_init.c (atoi, sscanf "%d", strtol),
// OTP-29.1.1.

/// `sscanf(s, "%d", &n)`: leading white space, an optional sign, then digits. `None` when no
/// digit follows; otherwise the number and the unread rest.
pub(crate) fn sscanf_d(s: &str) -> Option<(i32, &str)> {
    let (value, overflow, rest) = strtol(s);
    if rest.len() == s.len() {
        return None;
    }
    let value = if overflow {
        if value < 0 { i32::MIN } else { i32::MAX }
    } else {
        i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
    };
    Some((value, rest))
}

/// `atoi(s)`: as `sscanf_d`, 0 when no digit follows.
pub(crate) fn atoi(s: &str) -> i32 {
    sscanf_d(s).map_or(0, |(value, _)| value)
}

/// `strtol(s, &end, 10)` on a 64-bit `long`: the value, whether it overflowed (`errno ==
/// ERANGE`, value clamped) and the unread rest (`s` itself when no digit was read).
pub(crate) fn strtol(s: &str) -> (i64, bool, &str) {
    let trimmed = s.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let count = digits.bytes().take_while(u8::is_ascii_digit).count();
    if count == 0 {
        return (0, false, s);
    }
    let mut value: i64 = 0;
    let mut overflow = false;
    for byte in digits[..count].bytes() {
        let digit = i64::from(byte - b'0');
        let next = value.checked_mul(10).and_then(|v| {
            if negative {
                v.checked_sub(digit)
            } else {
                v.checked_add(digit)
            }
        });
        match next {
            Some(next) => value = next,
            None => {
                overflow = true;
                value = if negative { i64::MIN } else { i64::MAX };
                break;
            }
        }
    }
    (value, overflow, &digits[count..])
}

/// `sscanf(arg, "%d:%d", &a, &b)` falling back to `sscanf(arg, ":%d", &b)`, as erl_init.c's
/// `-S`, `-SP`, `-SDcpu` and `-SDPcpu` arms switch on the conversion count.
pub(crate) enum ScanPair {
    /// `"%d:%d"` converted both.
    Both(i32, i32),
    /// `"%d:%d"` converted the first only.
    First(i32),
    /// `"%d:%d"` converted none and `":%d"` converted one.
    Second(i32),
}

pub(crate) fn sscanf_pair(arg: &str) -> Option<ScanPair> {
    if let Some((first, rest)) = sscanf_d(arg) {
        if let Some(rest) = rest.strip_prefix(':')
            && let Some((second, _)) = sscanf_d(rest)
        {
            return Some(ScanPair::Both(first, second));
        }
        return Some(ScanPair::First(first));
    }
    let (second, _) = sscanf_d(arg.strip_prefix(':')?)?;
    Some(ScanPair::Second(second))
}
