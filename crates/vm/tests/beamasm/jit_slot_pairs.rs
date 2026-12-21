//! Every operand relation of the instructions that move two X/Y slots, against erl 29.1.1:
//! `jit/x86/instr_common.cpp` (emit_move_two_words, emit_swap, emit_put_cons, emit_put_tuple2,
//! emit_get_list, emit_get_two_tuple_elements), `instr_fun.cpp` (emit_i_make_fun3,
//! emit_i_lambda_trampoline) and `instr_map.cpp` (emit_i_new_small_map_lit). x86 emits these word
//! by word where erts uses one 16-byte move (docs/runtime/jit-slot-pair-moves.md).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const DRIVER: &str = include_str!("../fixtures/jit_slot_pairs.erl");

/// Sources and destinations are consecutive, reversed, overlapping, the same slot, and X and Y
/// mixed; each case runs with the values in the register cache and with the cache empty.
#[test]
fn slot_pair_moves_match_erl_in_every_operand_relation() {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let driver = reference
        .compile_named("jit_slot_pairs", DRIVER, &[])
        .unwrap();
    reference.load("jit_slot_pairs", &driver).unwrap();
    let compiled = reference.call("jit_slot_pairs", "fixture", &[]);
    let CallResult::Ok(OwnedTerm::Binary(fixture)) = &compiled else {
        panic!("OTP did not assemble the slot pair cases: {compiled:?}");
    };
    reference.load("jit_slot_pairs_code", fixture).unwrap();
    let expected = reference.call("jit_slot_pairs", "run", &[]);
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, fixture).unwrap();
    crate::common::load_fixture(&mut vm, &driver).unwrap();
    let actual = vm.eval_scheduled("jit_slot_pairs", "run", &[], 1).unwrap();
    assert_eq!(CallResult::Ok(actual.term), expected);
}
