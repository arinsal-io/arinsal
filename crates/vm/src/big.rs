//! Bignum conversions called by native code.
//!
//! Port of erts/emulator/beam/big.c, OTP-29.1.1.

/// `int big_to_double(Eterm x, double *resp)`: converts the bignum `x` to a double; -1 when
/// it is too large for one.
// Port of erts/emulator/beam/big.c (big_to_double), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn big_to_double(x: arinsal_term::Term, resp: *mut f64) -> i32 {
    match crate::native_hooks::integer_float(x) {
        Ok(value) => {
            crate::raw::jit_ffi::write_out(resp, value);
            0
        }
        Err(_) => -1,
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BigToDoubleFn = big_to_double;

/// Return an unsigned machine word as a small integer or a one-digit bignum.
// Port of erts/emulator/beam/big.c:2247 (erts_make_integer), OTP-29.1.1.
#[inline(never)]
pub(crate) fn erts_make_integer(
    value: usize,
    c_p: *mut arinsal_term::NativeAbi,
) -> arinsal_term::Term {
    if value <= arinsal_term::MAX_SMALL as usize {
        return arinsal_term::Term::make_small(value as i64);
    }
    let p = &mut crate::CP::bif_p(c_p);
    p.heap_mut()
        .halloc(2)
        .make_pos_bignum_at(1, || value as u64)
}
