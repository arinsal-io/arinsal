//! Immediate comparisons in OTP-29.1.1 jit/arm/instr_common.cpp
//! (emit_is_eq_exact and emit_is_ne_exact).
#![cfg(target_arch = "aarch64")]

use arinsal_beamasm::{
    module::{ArgVal, BeamModuleAssembler},
    types::{ArgType, TypedArg, type_id},
};
// emit_is_eq_exact also emits the call to the VM's eq for boxed operands.
use arinsal_vm as _;
use similar_asserts::assert_eq;

#[test]
fn typed_atom_exact_compare_only_emits_a_compare_and_branch() {
    let mut asm = BeamModuleAssembler::new();
    let atom = TypedArg::new(
        ArgVal::xreg(0),
        ArgType {
            union_bits: type_id::ATOM,
            ..ArgType::ANY
        },
    );
    asm.emit_is_eq_exact(atom, ArgVal::xreg(1), 2).unwrap();
    asm.emit_is_ne_exact(atom, ArgVal::xreg(1), 2).unwrap();
    assert_eq!(asm.code_offset(), 16);
}

#[test]
fn exact_comparisons_against_small_and_atom_immediates_are_inline() {
    let mut asm = BeamModuleAssembler::new();
    for term in [
        arinsal_term::Term::small(1).unwrap(),
        arinsal_term::Term::atom(arinsal_term::atoms::TRUE),
    ] {
        let before = asm.code_offset();
        let right = ArgVal::immed(term.tagged_word());
        asm.emit_is_eq_exact(ArgVal::xreg(0), right, 2).unwrap();
        asm.emit_is_ne_exact(ArgVal::xreg(0), right, 2).unwrap();
        assert_eq!(asm.code_offset() - before, 16);
    }
}
