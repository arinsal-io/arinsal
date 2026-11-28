#![cfg(target_arch = "aarch64")]
use arinsal_term_test_symbols as _;

// The byte-test collector (`erts_garbage_collect_nobump`) the fragments link.
mod common;

use arinsal_a64::enc::Gpr;
use arinsal_beamasm::{
    ExitReason, ProcessHeader, SchedulerRegisters, enter_native, module::BeamModuleAssembler,
};

/// The module's line table points at the disabled `b next` trampoline.
#[test]
fn disabled_line_breakpoint_skips_trap_and_is_patchable() {
    let mut asm = BeamModuleAssembler::new();
    asm.set_yield_fragments(arinsal_beamasm::test_sched::yield_entries());
    asm.emit_i_func_label(1).unwrap();
    asm.emit_i_debug_line(7, 9).unwrap();
    // The loader records each i_debug_line's location, duplicates included (asm_load.c
    // op_i_debug_line_IIt, add_line_entry).
    asm.record_line(1, None, 7, true);
    // 0x1000 is never called: the branch skips the trampoline body.
    asm.emit_i_line_breakpoint_trampoline(0x1000).unwrap();
    asm.emit_raw(|e| {
        e.mov_const(Gpr::x(25), 0x77)?;
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
    .unwrap();
    // An i_line_breakpoint_trampoline needs its i_debug_line.
    assert!(asm.emit_i_line_breakpoint_trampoline(0x1000).is_err());
    let module = asm.finalize().unwrap();

    let [line] = module.line_table.as_slice() else {
        panic!("expected exactly one line-table item");
    };
    similar_asserts::assert_eq!(line.line, 7);
    assert_eq!(line.offset % 8, 0, "the trampoline is word aligned");

    let mut header = ProcessHeader::default();
    let mut regs = SchedulerRegisters::default();
    let mut stack = [0_u64; 64];
    header.stop = stack.as_mut_ptr().wrapping_add(stack.len());
    header.fcalls = 100;
    let result = enter_native(&mut header, &mut regs, &module.entry(1).unwrap());
    assert!(matches!(result, ExitReason::Returned));
}
