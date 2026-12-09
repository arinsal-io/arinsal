//! Immediate comparisons in OTP-29.1.1 jit/arm/instr_common.cpp
//! (emit_is_eq_exact and emit_is_ne_exact).
#![cfg(target_arch = "aarch64")]

use arinsal_beamasm::{
    common::BeamFileRef,
    module::{ArgVal, BeamModuleAssembler},
    types::type_id,
};
// emit_is_eq_exact also emits the call to the VM's eq for boxed operands.
use arinsal_vm as _;
use similar_asserts::assert_eq;

/// A module file whose type table is `types` (entry 0 is "any"), for the assembler's `beam`.
fn beam_with_types(types: &[u16]) -> BeamFileRef {
    // The type table is an `erts_alloc(ERTS_ALC_T_PREPARED_CODE)` block.
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut file = Box::<arinsal_beam::BeamFile>::default();
    let entry = |union: u16| arinsal_beam::BeamType {
        type_union: i32::from(union),
        ..arinsal_beam::BeamType::ZERO
    };
    file.types.alloc(types.len() + 1, entry(type_id::ANY));
    for (slot, &union) in file.types.entries_mut()[1..].iter_mut().zip(types) {
        *slot = entry(union);
    }
    BeamFileRef::from_static(Box::leak(file))
}

#[test]
fn typed_atom_exact_compare_only_emits_a_compare_and_branch() {
    let mut asm =
        BeamModuleAssembler::with_code_header(ga(), 0, beam_with_types(&[type_id::ATOM])).unwrap();
    let start = asm.code_offset();
    let atom = ArgVal::typed_x(0, 1);
    asm.emit_is_eq_exact(ArgVal::label(2), atom, ArgVal::xreg(1))
        .unwrap();
    asm.emit_is_ne_exact(ArgVal::label(2), atom, ArgVal::xreg(1))
        .unwrap();
    assert_eq!(asm.code_offset() - start, 16);
}

#[test]
fn exact_comparisons_against_small_and_atom_immediates_are_inline() {
    let mut asm = BeamModuleAssembler::with_code_header(ga(), 0, beam_with_types(&[])).unwrap();
    for term in [
        arinsal_term::Term::small(1).unwrap(),
        arinsal_term::Term::atom(arinsal_term::atoms::TRUE),
    ] {
        let before = asm.code_offset();
        let right = ArgVal::immed(term.tagged_word());
        asm.emit_is_eq_exact(ArgVal::label(2), ArgVal::xreg(0), right)
            .unwrap();
        asm.emit_is_ne_exact(ArgVal::label(2), ArgVal::xreg(0), right)
            .unwrap();
        assert_eq!(asm.code_offset() - before, 16);
    }
}

/// The process-wide fragments (`ga`) every module assembler calls.
fn ga() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    static GA: std::sync::OnceLock<arinsal_beamasm::beam_asm_global::BeamGlobalAssembler> =
        std::sync::OnceLock::new();
    GA.get_or_init(|| {
        arinsal_beamasm::beam_asm_global::BeamGlobalAssembler::new(
            arinsal_beamasm::beam_asm_global::ProcessOffsets {
                state: arinsal_vm::PROCESS_STATE_OFFSET as u32,
                sig_qs_save: arinsal_vm::PROCESS_SIGQ_SAVE_OFFSET as u32,
                message_term: arinsal_vm::ERTS_MESSAGE_TERM_OFFSET as u32,
                def_arg_reg5: arinsal_vm::PROCESS_DEF_ARG_REG5_OFFSET as u32,
            },
        )
        .unwrap()
    })
}
