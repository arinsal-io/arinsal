//! Raw access of `bif_table`: the function pointer stored as an address and the argument
//! registers.
//!
//! Port of erts/emulator/beam/erl_bif_table.c (`bif_table[].f`), OTP-29.1.1.

use arinsal_spec::erl_bif_table::{BIF_SIZE, Bif, BifEntry};
use arinsal_term::ExportEntry;
use std::sync::OnceLock;

use super::{bif_functions, bif_implementations, predefined_atom};

/// BIF declarations in table order, with the entry points for this runtime.
// SAFETY: this is the unique definition of the symbol declared by BeamJIT using the shared type.
#[unsafe(export_name = "bif_table")]
pub(crate) static BIF_TABLE: [BifEntry; BIF_SIZE] = {
    let implementations = bif_implementations();
    let functions = bif_functions(implementations);
    arinsal_spec::bif_entries!(predefined_atom, functions, implementations)
};

/// Hidden exports installed in BIF table order at boot.
// SAFETY: this is the unique definition of the symbol declared by BeamJIT with the same type.
#[unsafe(export_name = "bif_trap_exports__")]
pub(super) static BIF_TRAP_EXPORTS: [OnceLock<ExportEntry>; BIF_SIZE] =
    [const { OnceLock::new() }; BIF_SIZE];

/// The [`Bif`] whose address is `address`.
///
/// `address` must be non-zero and come from a `bif!` expression, which type-checks the function
/// against [`Bif`]; every non-zero `bif_table` entry is stored that way by `install`.
pub(crate) fn bif_at(address: usize) -> Bif {
    debug_assert_ne!(address, 0);
    // SAFETY: per the contract above, `address` is a `Bif` function pointer cast to usize.
    unsafe { std::mem::transmute::<usize, Bif>(address) }
}

/// `BIF_ARG_1 .. BIF_ARG_N`: `reg[0..N]` of the `(c_p, reg, I)` a BIF is called with.
///
/// `reg` must be the register array the call passes: the X registers (`call_light_bif`,
/// the export trampoline, the executor) or the operand array of `i_bif*`, holding at least
/// `N` terms for a BIF of arity `N`.
// Port of erts/emulator/beam/bif.h (BIF_ARG_1..3 = `BIF__ARGS[0..2]`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn bif_args<const N: usize>(reg: *const u64) -> [arinsal_term::Term; N] {
    debug_assert!(!reg.is_null());
    // SAFETY: per the contract above, `reg[0..N]` are initialized argument words of the
    // running BIF, which no other thread writes while it runs.
    let words = unsafe { std::ptr::read(reg.cast::<[u64; N]>()) };
    words.map(crate::native_hooks::from_raw)
}

/// `reg[index] = term`: a BIF that fails after it trapped puts the original arguments back in
/// the register array the call passed, which handle_error reads.
///
/// `reg` must be the register array of the running BIF's `(c_p, reg, I)` with at least
/// `index + 1` registers.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_ERROR_TRAPPED1..3: `reg[0..2] = A0..A2`),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn set_bif_arg(reg: *mut u64, index: usize, term: arinsal_term::Term) {
    debug_assert!(!reg.is_null());
    // SAFETY: per the contract above, `reg[index]` is a register of the running BIF, which no
    // other thread reads or writes while it runs.
    unsafe { reg.add(index).write(crate::native_hooks::raw(term)) }
}

/// `reg[0..arity]` as a vector, for a BIF that names a run-time arity (a trap or an error that
/// carries the arguments of the export it stands for).
///
/// `reg` must be the register array of the running BIF's `(c_p, reg, I)` holding at least
/// `arity` initialized terms.
// Port of erts/emulator/beam/bif.h (`BIF__ARGS`), OTP-29.1.1.
pub(crate) fn bif_arg_vec(reg: *const u64, arity: usize) -> Vec<arinsal_term::Term> {
    debug_assert!(!reg.is_null() || arity == 0);
    if arity == 0 {
        return Vec::new();
    }
    // SAFETY: per the contract above, `reg[0..arity]` are initialized argument words of the
    // running BIF, which no other thread writes while it runs.
    let words = unsafe { std::slice::from_raw_parts(reg, arity) };
    words
        .iter()
        .copied()
        .map(crate::native_hooks::from_raw)
        .collect()
}
