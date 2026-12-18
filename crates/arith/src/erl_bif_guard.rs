//! Port of erts/emulator/beam/erl_bif_guard.c, OTP-29.1.1.

use arinsal_term::{HeapAlloc, Term};

use crate::{ArithError, ArithResult};

#[allow(unsafe_code)]
mod raw;

#[inline]
fn float_integer<H: HeapAlloc + ?Sized>(
    term: Term,
    heap: &mut H,
    round: impl FnOnce(f64) -> f64,
) -> ArithResult {
    if let Some(value) = arinsal_term::raw::float_value(term) {
        Ok(raw::double_to_integer(heap, round(value)))
    } else if term.as_small().is_some() || term.is_big() {
        Ok(term)
    } else {
        Err(ArithError::Badarg)
    }
}

/// `trunc(A)`.
// Port of erts/emulator/beam/erl_bif_guard.c:134 (trunc_1), OTP-29.1.1.
#[inline]
pub fn trunc<H: HeapAlloc + ?Sized>(term: Term, heap: &mut H) -> ArithResult {
    float_integer(term, heap, |value| {
        if value >= 0.0 {
            raw::floor(value)
        } else {
            raw::ceil(value)
        }
    })
}

/// `round(A)`, ties away from zero.
// Port of erts/emulator/beam/erl_bif_guard.c:186 (round_1), OTP-29.1.1.
#[inline]
pub fn round<H: HeapAlloc + ?Sized>(term: Term, heap: &mut H) -> ArithResult {
    float_integer(term, heap, |value| raw::round(value))
}

/// `ceil(A)`.
// Port of erts/emulator/beam/erl_bif_guard.c:168 (ceil_1), OTP-29.1.1.
#[inline]
pub fn ceil<H: HeapAlloc + ?Sized>(term: Term, heap: &mut H) -> ArithResult {
    float_integer(term, heap, |value| raw::ceil(value))
}

/// `floor(A)`.
// Port of erts/emulator/beam/erl_bif_guard.c:153 (floor_1), OTP-29.1.1.
#[inline]
pub fn floor<H: HeapAlloc + ?Sized>(term: Term, heap: &mut H) -> ArithResult {
    float_integer(term, heap, |value| raw::floor(value))
}
