//! The process-wide fragments (`ga`) of the byte tests, built once as the VM builds them. The
//! receive hooks are never entered: no byte test other than `receive.rs` loops a mailbox.

use arinsal_beamasm::{
    ErtsMessage, ProcessHeader,
    beam_asm_global::{BeamGlobalAssembler, ProcessOffsets},
    dispatch::DispatchRuntimeHelpers,
};

extern "C" fn unused_receive_helper(
    _: *mut ProcessHeader,
    _: i32,
    _: i32,
    _: *mut u64,
    _: *mut i32,
) -> i32 {
    unreachable!("no byte test loops a mailbox")
}

extern "C" fn unused_decode_dist(_: *mut ProcessHeader, _: *mut ErtsMessage) -> *mut ErtsMessage {
    unreachable!("no byte test loops a mailbox")
}

extern "C" fn unused_wait(_: *mut ProcessHeader, _: usize) {
    unreachable!("no byte test waits")
}

extern "C" fn unused_runtime() {
    unreachable!("no byte test raises")
}

/// `handle_error`: no catch frame, so the exception leaves native code (a zero return).
extern "C" fn no_handler(
    _: *mut ProcessHeader,
    _: usize,
    _: *mut u64,
    _: *const arinsal_term::ErtsCodeMfa,
) -> usize {
    0
}

/// `BeamGlobalAssembler` with `state` at `offsetof(Process, state)` and the given
/// `erts_garbage_collect_nobump` and the dispatch runtime functions; the byte tests never raise.
pub fn global_assembler(
    state: u32,
    garbage_collect_nobump: usize,
    dispatch: DispatchRuntimeHelpers,
) -> BeamGlobalAssembler {
    let unused_runtime = unused_runtime as *const () as usize;
    BeamGlobalAssembler::new(
        ProcessOffsets {
            state,
            sig_qs_save: 0,
            message_term: 0,
            def_arg_reg5: 0,
        },
        garbage_collect_nobump,
        no_handler as *const () as usize,
        unused_runtime,
        unused_receive_helper,
        unused_decode_dist,
        unused_wait,
        unused_wait,
        dispatch,
        Default::default(),
    )
    .unwrap()
}
