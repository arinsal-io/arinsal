//! Guard and body addition in OTP-29.1.1 jit/arm/instr_arith.cpp (emit_i_plus).
#![cfg(target_arch = "aarch64")]

use arinsal_beamasm::{
    module::{ArgVal, BeamModuleAssembler},
    raise_frag::{ArithFragments, BifFragments},
    types::{ArgType, TypedArg},
};
// emit_i_plus also emits the calls to the VM's erts_mixed_plus and erts_mixed_minus.
use arinsal_vm as _;

#[test]
fn guard_arithmetic_emits_fail_label_handling() {
    let code_size = |fail| {
        let mut asm = BeamModuleAssembler::new();
        asm.set_bif_fragments(BifFragments {
            arith: ArithFragments {
                // The emitter encodes the address as a call target.
                plus_body: 0x1000,
                ..Default::default()
            },
            ..Default::default()
        });
        asm.emit_i_plus_with_fail(
            TypedArg::new(ArgVal::xreg(0), ArgType::ANY),
            TypedArg::new(ArgVal::xreg(1), ArgType::ANY),
            ArgVal::xreg(1),
            fail,
        )
        .unwrap();
        asm.code_offset()
    };
    assert!(code_size(2) > code_size(0));
}
