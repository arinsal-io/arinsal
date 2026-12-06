#![cfg(target_arch = "aarch64")]
use arinsal_beamasm::{Update, emit_enter_runtime, emit_leave_runtime};
use similar_asserts::assert_eq;

#[test]
fn runtime_sync_emitters_encode_process_and_register_pairs() {
    let mut code = arinsal_a64::buf::CodeBuffer::new();
    let update = Update::HEAP_ALLOC
        .union(Update::REDUCTIONS)
        .union(Update::X_REGS);
    emit_enter_runtime(&mut code, 6, update).unwrap();
    emit_leave_runtime(&mut code, 6, update).unwrap();
    let (words, _) = code.finish_with_labels().unwrap();
    assert_eq!(words.len(), 10);
}
