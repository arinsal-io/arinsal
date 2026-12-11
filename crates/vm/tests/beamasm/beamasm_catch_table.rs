use arinsal_beamasm::module::{ArgVal, BeamModuleAssembler};

/// A module whose catch handler is a function label: `patchCatches` of the loader resolves
/// it with `getCode` after codegen (the VM's load tests patch and run the catches).
#[test]
fn catch_handler_resolves_after_codegen() {
    let _node = crate::common::node();
    let mut assembler = BeamModuleAssembler::with_code_header(
        super::asm_corpus::global_assembler(),
        3,
        2,
        Default::default(),
        None,
    );
    assembler.emit_i_func_label(ArgVal::label(1).r#as());
    assembler.allocate(2, 0);
    assembler.init_yregs(0, 2);
    assembler.emit_catch(ArgVal::yreg(0).r#as(), ArgVal::catch(2).r#as());
    assembler.emit_try_end(ArgVal::yreg(0).r#as());
    assembler.emit_deallocate(ArgVal::word(2).r#as());
    assembler.emit_return();
    assembler.emit_i_func_label(ArgVal::label(2).r#as());
    assembler.emit_deallocate(ArgVal::word(2).r#as());
    assembler.emit_return();
    assembler.emit_int_code_end();
    let (code, _hdr) = assembler.codegen(&Default::default());
    let handler = assembler.get_code(2);
    let base = code.as_ptr() as usize;
    assert!((base..base + code.capacity()).contains(&handler));
    assert!(assembler.get_code(1) < handler);
}
