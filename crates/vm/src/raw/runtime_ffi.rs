//! Safe views of pointer arguments passed to erts-named runtime symbols.
// Port of erts/emulator/beam/erl_bits.h (`ErlSubBits`) and beam_common.h (`GetSource`), OTP-29.1.1.

use arinsal_term::Term;

const LOADER_TAG_MASK: u64 = 0x0f;
const LOADER_TAG_SIZE: u32 = 4;
const LOADER_X_REG: u64 = 0x3;
const LOADER_Y_REG: u64 = 0x7;

/// Returns a live mutable match-context term from the `ErlSubBits *` ABI argument.
pub(crate) fn match_context(sub_bits: *mut u64) -> Option<Term> {
    let address = sub_bits as usize;
    if address == 0 || !address.is_multiple_of(core::mem::align_of::<u64>()) {
        return None;
    }
    let context = arinsal_term::raw::make_boxed(sub_bits);
    arinsal_term::is_match_context(context).then_some(context)
}

/// Resolves one erts `GetSource` descriptor through X registers or the Erlang stack.
// Port of erts/emulator/beam/beam_common.h (GetSource), OTP-29.1.1.
pub(crate) fn get_source(descriptor: Term, x: &[Term], e: *const Term) -> Term {
    let word = descriptor.word();
    let index = (word >> LOADER_TAG_SIZE) as usize;
    match word & LOADER_TAG_MASK {
        LOADER_X_REG => x[index],
        LOADER_Y_REG => crate::raw::beam_common_ffi::read_term(e, index),
        _ => descriptor,
    }
}

/// Writes one erts `PUT_TERM_REG` destination from the encoded X/Y register descriptor.
// Port of erts/emulator/beam/beam_common.h (PUT_TERM_REG), OTP-29.1.1.
pub(crate) fn put_term_reg(descriptor: Term, value: Term, x: &mut [Term], e: *mut Term) {
    let word = descriptor.word();
    let index = (word >> LOADER_TAG_SIZE) as usize;
    match word & LOADER_TAG_MASK {
        LOADER_X_REG => x[index] = value,
        LOADER_Y_REG => crate::raw::beam_common_ffi::write_term(e.wrapping_add(index), value),
        _ => debug_assert!(false, "record field destination is a loader register"),
    }
}
