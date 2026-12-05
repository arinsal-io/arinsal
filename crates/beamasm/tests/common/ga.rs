//! The process-wide fragments (`ga`) of the byte tests, built once as the VM builds them. No
//! byte test loops a mailbox: the receive runtime symbols are the unreachable fixtures.
// Each byte-test binary compiles this module and uses only some of its helpers.
#![allow(dead_code)]

use arinsal_beamasm::beam_asm_global::{BeamGlobalAssembler, ProcessOffsets};

/// Starts the allocators and literal storage before creating fixture terms or native code.
// Port of erts/emulator/beam/erl_init.c (erl_init), OTP-29.1.1.
pub fn init_runtime() {
    arinsal_alloc::typed::start_test_allocators();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
}

/// `BeamGlobalAssembler` with `state` at `offsetof(Process, state)`.
pub fn global_assembler(state: u32) -> BeamGlobalAssembler {
    init_runtime();
    BeamGlobalAssembler::new(ProcessOffsets {
        state,
        sig_qs_save: 0,
        message_term: 0,
        def_arg_reg5: arinsal_beamasm::test_sched::DEF_ARG_REG5_OFFSET,
    })
    .unwrap()
}
