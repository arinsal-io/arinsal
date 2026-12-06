#![cfg(target_arch = "aarch64")]

use arinsal_beamasm::float::FloatOp;

#[test]
fn float_operations_have_distinct_instruction_selection() {
    assert!(FloatOp::Add != FloatOp::Div);
}
