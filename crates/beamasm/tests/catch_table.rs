#![cfg(target_arch = "aarch64")]
use arinsal_beamasm::module::{ArgVal, BeamModuleAssembler};

/// A module whose catch handler is a function label: `patchCatches` of the loader resolves
/// it with `getCode` after codegen (the VM's load tests patch and run the catches).
#[test]
fn catch_handler_resolves_after_codegen() {
    let mut assembler = BeamModuleAssembler::with_code_header(2).unwrap();
    assembler.emit_i_func_label(1).unwrap();
    assembler.allocate(2, 0).unwrap();
    assembler.init_yregs(0, 2).unwrap();
    assembler.emit_catch(ArgVal::Y(0), 2).unwrap();
    assembler.emit_try_end(ArgVal::Y(0)).unwrap();
    assembler.deallocate_return(2).unwrap();
    assembler.emit_i_func_label(2).unwrap();
    assembler.deallocate_return(2).unwrap();
    let (code, _hdr) = assembler.codegen(&Default::default()).unwrap();
    let handler = assembler.get_code(2).unwrap();
    let base = code.as_ptr() as usize;
    assert!((base..base + code.capacity()).contains(&handler));
    assert!(assembler.get_code(1).unwrap() < handler);
}
