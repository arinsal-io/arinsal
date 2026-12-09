//! Instruction sizes for the paired loads and stores in OTP-29.1.1
//! jit/arm/instr_common.cpp and jit/arm/instr_call.cpp.
#![cfg(target_arch = "aarch64")]

use arinsal_beamasm::module::{ArgVal, BeamModuleAssembler, ModuleError};
use similar_asserts::assert_eq;

fn assert_size(
    expected: usize,
    emit: impl FnOnce(&mut BeamModuleAssembler) -> Result<(), ModuleError>,
) {
    let mut asm = BeamModuleAssembler::new(ga());
    let before = asm.code_offset();
    emit(&mut asm).unwrap();
    assert_eq!(asm.code_offset() - before, expected);
}

#[test]
fn load_two_xregs_is_one_ldp_for_register_backed_destinations() {
    assert_size(4, |asm| {
        asm.emit_load_two_xregs(
            ArgVal::yreg(0),
            ArgVal::xreg(2),
            ArgVal::yreg(1),
            ArgVal::xreg(3),
        )
    });
}

#[test]
fn load_two_xregs_into_memory_destinations_stores_one_pair() {
    assert_size(8, |asm| {
        asm.emit_load_two_xregs(
            ArgVal::yreg(0),
            ArgVal::xreg(6),
            ArgVal::yreg(1),
            ArgVal::xreg(7),
        )
    });
}

#[test]
fn swap_of_register_backed_xregs_takes_three_moves() {
    assert_size(12, |asm| asm.swap(ArgVal::xreg(0), ArgVal::xreg(1)));
}

#[test]
fn swap_of_a_y_register_and_an_xreg_takes_a_load_a_store_and_a_move() {
    assert_size(12, |asm| asm.swap(ArgVal::yreg(0), ArgVal::xreg(0)));
}

#[test]
fn swap_of_adjacent_y_registers_is_one_ldp_and_one_stp() {
    assert_size(8, |asm| asm.swap(ArgVal::yreg(1), ArgVal::yreg(0)));
}

#[test]
fn get_two_tuple_elements_is_one_ldp_from_the_tuple_pointer() {
    assert_size(4, |asm| {
        asm.emit_get_two_tuple_elements(
            ArgVal::xreg(0),
            ArgVal::word(8),
            ArgVal::xreg(1),
            ArgVal::xreg(2),
        )
    });
}

#[test]
fn get_tuple_element_swap_is_a_move_and_a_load() {
    assert_size(8, |asm| {
        asm.emit_get_tuple_element_swap(
            ArgVal::xreg(0),
            ArgVal::word(16),
            ArgVal::xreg(1),
            ArgVal::xreg(2),
        )
    });
}

#[test]
fn move_call_last_pairs_the_last_y_slot_with_the_continuation() {
    for (slots, expected) in [(1, 8), (3, 12), (4, 12)] {
        assert_size(expected, |asm| {
            asm.move_call_last(ArgVal::yreg(slots - 1), ArgVal::xreg(1), 2, slots)
        });
    }
}

#[test]
fn move_call_last_from_y0_loads_with_post_index() {
    assert_size(12, |asm| {
        asm.move_call_last(ArgVal::yreg(0), ArgVal::xreg(1), 2, 5)
    });
}

#[test]
fn move_call_last_in_the_general_case_moves_then_deallocates() {
    assert_size(16, |asm| {
        asm.move_call_last(ArgVal::yreg(1), ArgVal::xreg(1), 2, 4)
    });
}

#[test]
fn move_trim_from_y0_is_one_post_index_load() {
    assert_size(4, |asm| asm.move_trim(ArgVal::yreg(0), ArgVal::xreg(2), 1));
}

#[test]
fn move_two_trim_from_y0_is_one_post_index_pair_load() {
    assert_size(4, |asm| {
        asm.move_two_trim(0, ArgVal::xreg(2), 1, ArgVal::xreg(3), 2)
    });
}

#[test]
fn move_trim_into_the_first_surviving_slot_is_one_pre_index_store() {
    assert_size(4, |asm| asm.move_trim(ArgVal::xreg(1), ArgVal::yreg(1), 1));
}

#[test]
fn init_yregs_of_four_slots_is_one_vector_pair_store() {
    assert_size(8, |asm| asm.init_yregs(0, 4));
}

#[test]
fn put_list_deallocate_reads_y0_with_a_post_index_load() {
    assert_size(12, |asm| {
        asm.emit_put_list_deallocate(
            ArgVal::yreg(0),
            ArgVal::xreg(1),
            ArgVal::xreg(2),
            ArgVal::word(1),
        )
    });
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
