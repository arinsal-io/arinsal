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
