use arinsal_beamasm::module::{ArgVal, BeamModuleAssembler};
use similar_asserts::assert_eq;

#[test]
fn function_entries_are_eight_byte_aligned_behind_a_forty_byte_info_slot() {
    use arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES;

    let mut asm = BeamModuleAssembler::with_code_header(
        super::asm_corpus::global_assembler(),
        3,
        Default::default(),
    )
    .unwrap();
    for label in [1u32, 2, 3] {
        asm.emit_i_func_label(ArgVal::label(label)).unwrap();
        asm.emit_i_func_info(
            ArgVal::word(u64::from(label)),
            ArgVal::immed(0xa),
            ArgVal::immed(0xb),
            ArgVal::word(1),
        )
        .unwrap();
        asm.emit_i_entry_label(label + 100).unwrap();
        asm.return_().unwrap();
        for _ in 0..label {
            asm.return_().unwrap();
        }
    }
    asm.emit_label(ArgVal::label(7)).unwrap();
    asm.return_().unwrap();
    asm.emit_i_func_label(ArgVal::label(4)).unwrap();
    asm.emit_int_code_end().unwrap();
    let (_code, _hdr) = asm.codegen(&Default::default()).unwrap();
    assert_eq!(FUNC_INFO_BYTES, 40);
    for label in [1u32, 2, 3, 4] {
        let info = asm.get_code(label).unwrap();
        assert_eq!(info % 8, 0, "info slot of {label}");
    }
    let first = asm.get_code(1).unwrap();
    assert_eq!(
        (first + FUNC_INFO_BYTES) % 8,
        0,
        "entry of the first function"
    );
    assert!(asm.get_code(2).unwrap() - first > FUNC_INFO_BYTES);
}
