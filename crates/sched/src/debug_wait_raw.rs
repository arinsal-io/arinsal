#![allow(unsafe_code)]

//! The raw pointers of `erts_debug_wait_completed`: the `Process *vproc` every thread's aux work
//! passes on, the heap node a later-op links into the scheduler's list, and the aux thread's
//! published `ErtsAuxWorkData`.
//!
//! Port of erts/emulator/beam/erl_process.c (`later_thr_debug_wait_completed`,
//! `setup_thr_debug_wait_completed`), OTP-29.1.1.

use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use std::sync::Arc;

use crate::{DebugWaitLaterOp, DebugWaitProc, ErtsAuxWorkData, ErtsThrPrgrLaterOp, Inner, Task};

/// The `void *vproc` argument of the debug-wait aux-work functions, as the misc aux work queue
/// carries it: one copy per thread, all naming the same [`DebugWaitProc`].
#[derive(Clone, Copy)]
pub(crate) struct DebugWaitArg(pub(crate) *mut ());

// SAFETY: the pointer names a heap `DebugWaitProc` that no thread frees before the thread that
// brings `debug_wait_completed_count` to zero; the pointer itself is only moved between threads.
unsafe impl Send for DebugWaitArg {}

/// `erts_proc_inc_refc(c_p)`: the heap record that stands for the suspended `Process *`.
pub(crate) fn new_proc<T: Task>(proc: DebugWaitProc<T>) -> *mut () {
    Box::into_raw(Box::new(proc)).cast()
}

/// The runtime a `vproc` belongs to, for the aux-work functions that get only `vproc`.
pub(crate) fn proc_inner<T: Task>(vproc: *mut ()) -> Arc<Inner<T>> {
    // SAFETY: `vproc` is live until the thread that zeroes `debug_wait_completed_count` takes it
    // with [`take_proc`]; every caller runs before that decrement.
    unsafe { Arc::clone(&(*vproc.cast::<DebugWaitProc<T>>()).inner) }
}

/// `erts_proc_dec_refc((Process *) vproc)` to zero: take the record back to resume its process.
pub(crate) fn take_proc<T: Task>(vproc: *mut ()) -> Box<DebugWaitProc<T>> {
    // SAFETY: only the thread that brought the count to zero calls this, once; every other
    // thread finished with `vproc` before its decrement.
    unsafe { Box::from_raw(vproc.cast::<DebugWaitProc<T>>()) }
}

/// `&lop->lop` of a heap `struct debug_lop`.
pub(crate) fn later_op_node(lop: *mut DebugWaitLaterOp) -> *mut ErtsThrPrgrLaterOp {
    // SAFETY: `lop` is the live `Box<DebugWaitLaterOp>` whose embedded node is linked into
    // exactly one scheduler's later-op list until `later_thr_debug_wait_completed` runs.
    unsafe { ptr::addr_of_mut!((*lop).later_op) }
}

/// `erts_free(ERTS_ALC_T_DEBUG, lop)` owner: take the box back when the later-op runs.
pub(crate) fn take_later_op(data: *mut ()) -> Box<DebugWaitLaterOp> {
    // SAFETY: `data` is the pointer `init_thr_debug_wait_completed` stored with the node; the
    // scheduler unlinks the node before calling `func`, so this is its single owner.
    unsafe { Box::from_raw(data.cast::<DebugWaitLaterOp>()) }
}

/// Run `f` on the aux thread's `ErtsAuxWorkData` (`awdp = tadp - offsetof(alloc_data)`).
///
/// Called only by the aux thread itself from its misc aux work, so the owner-only state of
/// the published data is not shared.
pub(crate) fn with_aux_thread_awd<R>(
    slot: &AtomicPtr<ErtsAuxWorkData>,
    f: impl FnOnce(&ErtsAuxWorkData) -> R,
) -> R {
    let awdp = slot.load(Ordering::Acquire);
    assert!(!awdp.is_null(), "aux thread publishes its aux work data");
    // SAFETY: `aux_thread` stores the address of its stack-resident `ErtsAuxWorkData`, which
    // lives for the whole (never returning) thread loop, before it handles any aux work.
    f(unsafe { &*awdp })
}
