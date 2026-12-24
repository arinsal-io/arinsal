//! `erlang:phash/2` and `erts_internal:cmp_term/2`.
//!
//! Port of erts/emulator/beam/bif.c (phash_2, erts_internal_cmp_term_2), OTP-29.1.1.

use super::bif_h::bif_badarg;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::cmp_exact;
use arinsal_term::make_hash;

/// `erlang:phash/2`.
// Port of erts/emulator/beam/bif.c (phash_2), OTP-29.1.1.
pub(crate) extern "C" fn phash_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [term, range_term] = bif_args::<2>(reg);
    let range = if arinsal_arith::big::term_equals_2pow32(range_term) {
        0
    } else {
        let Some(range) = arinsal_arith::big::term_to_uint(range_term) else {
            return bif_badarg(c_p);
        };
        if range >> 32 != 0 || range == 0 {
            return bif_badarg(c_p);
        }
        range as u32
    };

    let hash = make_hash(term);
    let final_hash = if range != 0 {
        1 + hash % range
    } else {
        let value = hash.wrapping_add(1);
        if value == 0 {
            return crate::erl_arith::erts_mixed_plus(
                c_p,
                Term::make_small(i64::from(hash)),
                Term::make_small(1),
            );
        }
        value
    };
    // `erts_make_integer`: the 32-bit result fits the small tag on both supported targets.
    Term::make_small(i64::from(final_hash))
}

/// `erts_internal:cmp_term/2`.
// Port of erts/emulator/beam/bif.c (erts_internal_cmp_term_2), OTP-29.1.1.
pub(crate) extern "C" fn cmp_term_2(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [left, right] = bif_args::<2>(reg);
    // `erts_internal_cmp_term_2` maps the Sint to -1, 0 or 1.
    let value = cmp_exact(left, right).signum() as i64;
    Term::small(value).expect("comparison result is small")
}
