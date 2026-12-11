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
        let mut asm = BeamModuleAssembler::with_code_header(ga(), 4, 0, beam_with_types(&[]), None);
        let start = asm.code_offset();
        asm.emit_i_plus(
            ArgVal::label(fail).r#as(),
            ArgVal::word(2).r#as(),
            ArgVal::xreg(0).r#as(),
            ArgVal::xreg(1).r#as(),
            ArgVal::xreg(1).r#as(),
        );
        asm.code_offset() - start
    };
    assert!(code_size(2) > code_size(0));
}

/// The process-wide fragments (`bga`) every module assembler calls.
fn ga() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    arinsal_vm::nif_test_support::test_bga()
}
