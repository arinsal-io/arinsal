//! Guard and body addition in OTP-29.1.1 jit/arm/instr_arith.cpp (emit_i_plus).
#![cfg(target_arch = "aarch64")]

use arinsal_beamasm::{
    common::BeamFileRef,
    module::{ArgVal, BeamModuleAssembler},
    types::type_id,
};
// emit_i_plus also emits the calls to the VM's erts_mixed_plus and erts_mixed_minus.
use arinsal_vm as _;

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
fn guard_arithmetic_emits_fail_label_handling() {
    let code_size = |fail| {
        let mut asm = BeamModuleAssembler::with_code_header(ga(), 0, beam_with_types(&[])).unwrap();
        let start = asm.code_offset();
        asm.emit_i_plus(
            ArgVal::label(fail),
            ArgVal::word(2),
            ArgVal::xreg(0),
            ArgVal::xreg(1),
            ArgVal::xreg(1),
        )
        .unwrap();
        asm.code_offset() - start
    };
    assert!(code_size(2) > code_size(0));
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
