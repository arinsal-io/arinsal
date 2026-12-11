use arinsal_beamasm::module::{ArgVal, BeamModuleAssembler};
use similar_asserts::assert_eq;

#[test]
fn function_entries_are_eight_byte_aligned_behind_a_forty_byte_info_slot() {
    let _node = crate::common::node();
    use arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES;

    let mut asm = BeamModuleAssembler::with_code_header(
        super::asm_corpus::global_assembler(),
        104,
        3,
        Default::default(),
        None,
    );
    for label in [1u32, 2, 3] {
        asm.emit_i_func_label(ArgVal::label(label).r#as());
        asm.emit_i_func_info(
            ArgVal::word(u64::from(label)).r#as(),
            ArgVal::immed(arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word()).r#as(),
            ArgVal::immed(arinsal_term::Term::atom(arinsal_term::atoms::APPLY).word()).r#as(),
            ArgVal::word(1).r#as(),
        );
        asm.emit_label(ArgVal::label(label + 100).r#as());
        asm.emit_return();
        for _ in 0..label {
            asm.emit_return();
        }
    }
    asm.emit_label(ArgVal::label(7).r#as());
    asm.emit_return();
    asm.emit_i_func_label(ArgVal::label(4).r#as());
    asm.emit_int_code_end();
    let (_code, _hdr) = asm.codegen(&Default::default());
    assert_eq!(FUNC_INFO_BYTES, 40);
    for label in [1u32, 2, 3, 4] {
        let info = asm.get_code(label);
        assert_eq!(info % 8, 0, "info slot of {label}");
    }
    let first = asm.get_code(1);
    assert_eq!(
        (first + FUNC_INFO_BYTES) % 8,
        0,
        "entry of the first function"
    );
    assert!(asm.get_code(2) - first > FUNC_INFO_BYTES);
}
