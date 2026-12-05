//! Runtime callbacks used by BeamAsm slow paths.
// Ports of erts/emulator/beam/utils.c and beam_common.c, OTP-29.1.1.

use crate::Process;
use arinsal_arith::ArithError;
use arinsal_term::{Term, cmp, cmp_compound};
use std::cmp::Ordering;

pub(crate) fn set_error(process: &mut Process, name: &str) {
    // `am_badarg` and the other built-in error atoms. Interning the reason on
    // every `persistent_term:get/1` miss took the atom-table lock.
    let term = crate::atom_cache::put(name);
    process.heap.abi.exc.freason = arinsal_beamasm::exc::EXC_ERROR;
    process.heap.abi.exc.fvalue = term.tagged_word();
}

pub(crate) fn raw(term: Term) -> u64 {
    // SAFETY: Every value crossing this hook ABI is a tagged BEAM term.
    unsafe { term.raw_bits() }
}

pub(crate) fn from_raw(raw: u64) -> Term {
    // SAFETY: The emitter passes tagged BEAM terms for term operands.
    unsafe { Term::from_raw_bits(raw) }
}

fn order_bits(order: Ordering) -> i32 {
    match order {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Atom order. The shared fragment only calls this when both operands are atoms.
// Port of erts/emulator/beam/erl_utils.h:193 (erts_cmp_atoms), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_cmp_atoms(a: u64, b: u64) -> i32 {
    order_bits(cmp(from_raw(a), from_raw(b)))
}

/// Arithmetic term order (`exact == 0`) or exact term order, with an equality-only mode.
// Port of erts/emulator/beam/utils.c:1658 (erts_cmp_compound), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_cmp_compound(a: u64, b: u64, exact: i32, eq_only: i32) -> isize {
    order_bits(cmp_compound(
        from_raw(a),
        from_raw(b),
        exact != 0,
        eq_only != 0,
    )) as isize
}

/// Resolves a `bif.tab` utility BIF function to its stable export MFA.
// Port of erts/emulator/beam/beam_common.c:357-366 (ubif2mfa), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn ubif2mfa(function: *const core::ffi::c_void) -> *const arinsal_term::ErtsCodeMfa {
    let address = function as usize;
    for (number, bif) in crate::bif_table::BIF_TABLE.iter().enumerate() {
        if bif.kind == crate::bif_table::BifKind::Ubif && bif.implementation as usize == address {
            return std::ptr::from_ref(crate::bif_table::trap_export(number).mfa());
        }
    }
    std::process::abort()
}

/// Fun view for native ABI terms already recovered via [`from_raw`].
pub(crate) fn fun_view(term: Term) -> Option<arinsal_term::FunRef<'static>> {
    crate::raw::beam_common_ffi::fun_ref(term)
}

pub(crate) fn integer_float(term: Term) -> Result<f64, ArithError> {
    // Port of erts/emulator/beam/big.c (big_to_double), OTP-29.1.1.
    arinsal_arith::big::to_double(term).ok_or(ArithError::Badarith)
}
