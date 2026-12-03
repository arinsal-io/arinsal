#![allow(unsafe_code)]

//! The retained process and later-op node of debug wait.
//!
//! Port of erts/emulator/beam/erl_process.c (`init_thr_debug_wait_completed`,
//! `later_thr_debug_wait_completed`), OTP-29.1.1.

use std::mem::{align_of, size_of};
use std::ptr::{self, NonNull};

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};

use super::{DebugWaitLaterOp, ErtsThrPrgrLaterOp, ProcRef, Task};

/// The `void *vproc` argument of the debug-wait aux-work functions, as the misc aux work queue
/// carries it: one copy per thread, all naming the same process.
#[derive(Clone, Copy)]
pub(crate) struct DebugWaitArg(pub(crate) *mut ());

// SAFETY: the pointer names a counted process; its reference is released only after all
// participating threads decrement the wait count. Moving the pointer does not access the process.
unsafe impl Send for DebugWaitArg {}

/// Take back the reference retained by `erts_debug_wait_completed`.
pub(super) fn take_proc<T: Task>(vproc: *mut ()) -> ProcRef<T> {
    // SAFETY: vproc is the Process<T> reference given to the wait by ProcRef::into_raw.
    // Only the last participating thread calls this, after the others finish with vproc.
    unsafe { ProcRef::from_raw(vproc) }
}

/// Allocate the `struct debug_lop` on its normal scheduler.
// Port of erts/emulator/beam/erl_process.c:2489 (init_thr_debug_wait_completed), OTP-29.1.1.
pub(super) fn alloc_later_op(proc: *mut ()) -> NonNull<DebugWaitLaterOp> {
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
pub(super) fn later_op_proc(data: *mut ()) -> *mut () {
    // SAFETY: the callback received the live DebugWaitLaterOp allocated by alloc_later_op.
    unsafe { (*data.cast::<DebugWaitLaterOp>()).proc }
}

/// Release the debug allocation after the later-op callback finishes with it.
// Port of erts/emulator/beam/erl_process.c:2475 (later_thr_debug_wait_completed), OTP-29.1.1.
pub(super) fn free_later_op(data: *mut ()) {
    erts_free(ErtsAlcType::DEBUG, NonNull::new(data.cast()).unwrap());
}
