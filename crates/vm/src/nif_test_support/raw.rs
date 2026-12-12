//! Port of erts/emulator/beam/erl_process.c (the `struct debug_lop` later op of debug wait),
//! OTP-29.1.1.

use crate::{ErtsThrPrgrLaterOp, erts_schedule_thr_prgr_later_op};
use std::ptr;
use std::sync::mpsc;

/// `struct debug_lop` of a test thread-progress wait: the later-op node and its waiter.
struct ThreadProgressWait {
    later_op: ErtsThrPrgrLaterOp,
    done: mpsc::Sender<()>,
}

/// Queue a later op on this normal scheduler that signals `done` once thread progress passes.
// Port of erts/emulator/beam/erl_process.c:2489 (init_thr_debug_wait_completed), OTP-29.1.1.
pub(super) fn schedule_thread_progress_wait(done: mpsc::Sender<()>) {
    let wait = Box::leak(Box::new(ThreadProgressWait {
        later_op: ErtsThrPrgrLaterOp::new(),
        done,
    }));
    let lop = ptr::from_mut(&mut wait.later_op);
    erts_schedule_thr_prgr_later_op(thread_progress_reached, ptr::from_mut(wait).cast(), lop);
}

// Port of erts/emulator/beam/erl_process.c:2475 (later_thr_debug_wait_completed), OTP-29.1.1.
fn thread_progress_reached(data: *mut ()) {
    // SAFETY: data is the ThreadProgressWait leaked by schedule_thread_progress_wait; the
    // scheduler took its node off the later-op list and calls this exactly once.
    let wait = unsafe { Box::from_raw(data.cast::<ThreadProgressWait>()) };
    wait.done.send(()).unwrap();
}

/// Run an existing test computation on the selected scheduler and return its result.
pub(super) fn run_on_scheduler<F, R>(tid: usize, work: F, timeout: std::time::Duration) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (done, result) = mpsc::channel();
    let arg = Box::into_raw(Box::new((work, done))).cast();
    // SAFETY: this test transfers one owned computation and reply sender to its scheduler.
    unsafe { crate::erts_schedule_misc_aux_work(tid, complete_test_call::<F, R>, arg) };
    result.recv_timeout(timeout).unwrap()
}

unsafe fn complete_test_call<F, R>(arg: *mut std::ffi::c_void)
where
    F: FnOnce() -> R,
{
    // SAFETY: run_on_scheduler allocated exactly this payload, owned by this invocation.
    let (work, done) = *unsafe { Box::from_raw(arg.cast::<(F, mpsc::Sender<R>)>()) };
    done.send(work()).unwrap();
}

/// Wait for a FIFO marker on a started scheduler's misc aux work queue.
pub(super) fn wait_for_aux_work(tid: usize) {
    let (done, reached) = mpsc::channel::<()>();
    let arg = Box::into_raw(Box::new(done)).cast();
    // SAFETY: the marker callback owns the sender transferred by this submission.
    unsafe { crate::erts_schedule_misc_aux_work(tid, aux_work_reached, arg) };
    reached
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
}

unsafe fn aux_work_reached(arg: *mut std::ffi::c_void) {
    // SAFETY: wait_for_aux_work transfers this unique sender to the callback.
    let done = unsafe { Box::from_raw(arg.cast::<mpsc::Sender<()>>()) };
    done.send(()).unwrap();
}
