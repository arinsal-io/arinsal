//! The math BIFs of erl_math.c.
//!
//! Port of erts/emulator/beam/erl_math.c (math_call_1, math_call_errno_1, math_call_2, and
//! math_*_1/math_*_2), OTP-29.1.1. The BIF entries use the register window passed by the
//! call fragment, convert numbers with the OTP arithmetic conversion, check the result, and
//! allocate the returned float on the process heap.

mod raw;

use arinsal_beamasm::ProcessHeader;
use arinsal_term::{Term, TermBuilder, TermKind, exc};

/// The double of a number argument; `None` is the `BIF_ERROR(p, BADARG | BADARITH)` of
/// `math_call_*`, with `p->freason` already set.
// Port of erts/emulator/beam/erl_math.c (math_call_1: get_double / big_to_double), OTP-29.1.1.
fn number_to_double(p: &mut crate::CP<'_>, term: Term) -> Option<f64> {
    if let Some(value) = term.as_small() {
        return Some(value as f64);
    }
    if let Some(value) = arinsal_term::raw::float_value(term) {
        return Some(value);
    }
    if term.classify() != TermKind::Number {
        p.heap_mut().abi.exc.freason = exc::EXC_BADARG;
        return None;
    }
    let value = arinsal_arith::number_to_f64(term).ok();
    if value.is_none() {
        p.heap_mut().abi.exc.freason = exc::EXC_BADARITH;
    }
    value
}

fn float_result(p: &mut crate::CP<'_>, value: f64) -> Term {
    // Port of erts/emulator/sys/unix/erl_unix_sys.h (`ERTS_FP_ERROR_THOROUGH`): `!isfinite`.
    if !value.is_finite() {
        p.heap_mut().abi.exc.freason = exc::EXC_BADARITH;
        return Term::NON_VALUE;
    }
    // erts HAlloc: the process heap, or a heap fragment when it is full.
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).float(value)
}

// Port of erts/emulator/beam/erl_math.c (math_call_1), OTP-29.1.1.
fn math_call_1(p: &mut crate::CP<'_>, function: fn(f64) -> f64, argument: Term) -> Term {
    // Port of erts/emulator/sys/unix/erl_unix_sys.h (`ERTS_FP_CHECK_INIT`): a no-op on Unix.
    let Some(value) = number_to_double(p, argument) else {
        return Term::NON_VALUE;
    };
    float_result(p, function(value))
}

// Port of erts/emulator/beam/erl_math.c (math_call_errno_1), OTP-29.1.1.
fn math_call_errno_1(p: &mut crate::CP<'_>, function: fn(f64) -> f64, argument: Term) -> Term {
    let (result, errno_error) = raw::with_errno(|| math_call_1(p, function, argument));
    if !result.is_non_value() && errno_error {
        p.heap_mut().abi.exc.freason = exc::EXC_BADARITH;
        return Term::NON_VALUE;
    }
    result
}

// Port of erts/emulator/beam/erl_math.c (math_call_2), OTP-29.1.1.
fn math_call_2(
    p: &mut crate::CP<'_>,
    function: fn(f64, f64) -> f64,
    first: Term,
    second: Term,
) -> Term {
    let Some(first) = number_to_double(p, first) else {
        return Term::NON_VALUE;
    };
    let Some(second) = number_to_double(p, second) else {
        return Term::NON_VALUE;
    };
    float_result(p, function(first, second))
}

macro_rules! unary_bifs {
    ($($rust_name:ident => $c_name:ident, $function:path);+ $(;)?) => {
        $(
            #[doc = concat!(
                "Port of erts/emulator/beam/erl_math.c (",
                stringify!($c_name),
                "), OTP-29.1.1."
            )]
            pub(crate) extern "C" fn $rust_name(
                c_p: *mut ProcessHeader,
                reg: *mut Term,
                _i: arinsal_term::ErtsCodePtr,
            ) -> Term {
                let p = &mut crate::CP::bif_p(c_p);
                let [argument] = crate::bif_table::bif_args::<1>(reg);
                math_call_1(p, $function, argument)
            }
        )+
    };
}

unary_bifs! {
    cos_1 => math_cos_1, raw::cos;
    cosh_1 => math_cosh_1, raw::cosh;
    sin_1 => math_sin_1, raw::sin;
    sinh_1 => math_sinh_1, raw::sinh;
    tan_1 => math_tan_1, raw::tan;
    tanh_1 => math_tanh_1, raw::tanh;
    acosh_1 => math_acosh_1, raw::acosh;
    asinh_1 => math_asinh_1, raw::asinh;
    atan_1 => math_atan_1, raw::atan;
    atanh_1 => math_atanh_1, raw::atanh;
    erf_1 => math_erf_1, raw::erf;
    erfc_1 => math_erfc_1, raw::erfc;
    exp_1 => math_exp_1, raw::exp;
    log_1 => math_log_1, raw::log;
    log2_1 => math_log2_1, raw::log2;
    log10_1 => math_log10_1, raw::log10;
    sqrt_1 => math_sqrt_1, raw::sqrt;
    ceil_1 => math_ceil_1, raw::ceil;
    floor_1 => math_floor_1, raw::floor;
}

macro_rules! unary_errno_bifs {
    ($($rust_name:ident => $c_name:ident, $function:path);+ $(;)?) => {
        $(
            #[doc = concat!(
                "Port of erts/emulator/beam/erl_math.c (",
                stringify!($c_name),
                "), OTP-29.1.1."
            )]
            pub(crate) extern "C" fn $rust_name(
                c_p: *mut ProcessHeader,
                reg: *mut Term,
                _i: arinsal_term::ErtsCodePtr,
            ) -> Term {
                let p = &mut crate::CP::bif_p(c_p);
                let [argument] = crate::bif_table::bif_args::<1>(reg);
                math_call_errno_1(p, $function, argument)
            }
        )+
    };
}

unary_errno_bifs! {
    acos_1 => math_acos_1, raw::acos;
    asin_1 => math_asin_1, raw::asin;
}

macro_rules! binary_bifs {
    ($($rust_name:ident => $c_name:ident, $function:path);+ $(;)?) => {
        $(
            #[doc = concat!(
                "Port of erts/emulator/beam/erl_math.c (",
                stringify!($c_name),
                "), OTP-29.1.1."
            )]
            pub(crate) extern "C" fn $rust_name(
                c_p: *mut ProcessHeader,
                reg: *mut Term,
                _i: arinsal_term::ErtsCodePtr,
            ) -> Term {
                let p = &mut crate::CP::bif_p(c_p);
                let [first, second] = crate::bif_table::bif_args::<2>(reg);
                math_call_2(p, $function, first, second)
            }
        )+
    };
}

binary_bifs! {
    atan2_2 => math_atan2_2, raw::atan2;
    pow_2 => math_pow_2, raw::pow;
    fmod_2 => math_fmod_2, raw::fmod;
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::{ErtsCodePtr, ProcessHeapHandle};

    type UnaryBif = crate::bif_table::Bif;

    fn call_unary(function: UnaryBif, value: f64) -> Term {
        let mut process = crate::boot::test_empty_process();
        let argument = TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).float(value);
        let mut regs = [argument];
        function(
            std::ptr::from_mut::<crate::Process>(&mut process).cast(),
            regs.as_mut_ptr(),
            ErtsCodePtr::NULL,
        )
    }

    #[test]
    fn math_call_rejects_nonfinite_like_erts_fp_error_thorough() {
        // OTP cannot inject inf/NaN through ETF (`binary_to_term` rejects them), so the
        // `ERTS_FP_ERROR_THOROUGH` arm is exercised here with a heap float, as `GET_DOUBLE` does.
        for (function, value) in [
            (cos_1 as UnaryBif, f64::INFINITY),
            (sin_1 as UnaryBif, f64::NEG_INFINITY),
            (cos_1 as UnaryBif, f64::NAN),
            (sin_1 as UnaryBif, f64::NAN),
        ] {
            similar_asserts::assert_eq!(
                call_unary(function, value),
                Term::NON_VALUE,
                "math of {value:?} must be BADARITH / THE_NON_VALUE"
            );
        }
    }
}
