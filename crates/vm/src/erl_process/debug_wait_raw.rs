#![allow(unsafe_code)]

//! The retained process and later-op node of debug wait.
//!
//! Port of erts/emulator/beam/erl_process.c (`init_thr_debug_wait_completed`,
//! `later_thr_debug_wait_completed`), OTP-29.1.1.

use std::mem::{align_of, size_of};
use std::ptr::{self, NonNull};

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};

use super::{
    DebugWaitLaterOp, ErtsThrPrgrLaterOp, ProcRef, Process, erts_schedule_multi_misc_aux_work,
    init_thr_debug_wait_completed, setup_thr_debug_wait_completed,
};

// Port of erts/emulator/beam/erl_process.c:2512 (erts_debug_wait_completed), OTP-29.1.1.
pub(super) fn schedule_init(schedulers: usize, proc: *mut Process) {
    // SAFETY: erts_debug_wait_completed keeps this process reference for both wait phases.
    unsafe {
        erts_schedule_multi_misc_aux_work(
            false,
            1,
            schedulers,
            init_thr_debug_wait_completed,
            proc.cast(),
        );
    }
}

// Port of erts/emulator/beam/erl_process.c:2469 (later_thr_debug_wait_completed), OTP-29.1.1.
pub(super) fn schedule_setup(threads: usize, proc: *mut Process) {
    // SAFETY: only the last participating thread releases the retained process reference.
    unsafe {
        erts_schedule_multi_misc_aux_work(
            false,
            0,
            threads - 1,
            setup_thr_debug_wait_completed,
            proc.cast(),
        );
    }
}

/// Take back the `erts_proc_inc_refc` reference a callback argument carries
/// (`void *vproc` in erl_process.c and erl_bif_info.c).
pub(crate) fn take_proc(vproc: *mut ()) -> ProcRef {
    // SAFETY: vproc is a Process reference given up by ProcRef::into_raw for one callback
    // chain. Only its last callback calls this, after the others finish with vproc.
    unsafe { ProcRef::from_raw(vproc.cast()) }
}

/// Allocate the `struct debug_lop` on its normal scheduler.
// Port of erts/emulator/beam/erl_process.c:2489 (init_thr_debug_wait_completed), OTP-29.1.1.
pub(super) fn alloc_later_op(proc: *mut Process) -> NonNull<DebugWaitLaterOp> {
    const SIZE: usize = size_of::<DebugWaitLaterOp>();
    const { assert!(align_of::<DebugWaitLaterOp>() <= align_of::<usize>()) };
    let lop = erts_alloc_fnf(ErtsAlcType::DEBUG, SIZE)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::DEBUG, SIZE))
        .cast::<DebugWaitLaterOp>();
    // SAFETY: the fresh allocation has the size and alignment of DebugWaitLaterOp.
    unsafe {
        lop.as_ptr().write(DebugWaitLaterOp {
            later_op: ErtsThrPrgrLaterOp::new(),
            proc,
        });
    }
    lop
}

/// `&lop->lop` of a heap `struct debug_lop`.
pub(super) fn later_op_node(lop: NonNull<DebugWaitLaterOp>) -> *mut ErtsThrPrgrLaterOp {
    // SAFETY: the freshly allocated lop is live through the later-op callback.
    unsafe { ptr::addr_of_mut!((*lop.as_ptr()).later_op) }
}

/// Read `lop->proc` after the scheduler takes the node off the later-op list.
pub(super) fn later_op_proc(data: *mut ()) -> *mut Process {
    // SAFETY: the callback received the live DebugWaitLaterOp allocated by alloc_later_op.
    unsafe { (*data.cast::<DebugWaitLaterOp>()).proc }
}

/// Release the debug allocation after the later-op callback finishes with it.
// Port of erts/emulator/beam/erl_process.c:2475 (later_thr_debug_wait_completed), OTP-29.1.1.
pub(super) fn free_later_op(data: *mut ()) {
    erts_free(ErtsAlcType::DEBUG, NonNull::new(data.cast()).unwrap());
}
