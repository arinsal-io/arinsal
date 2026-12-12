//! Misc aux work (erl_process.c: schedule_misc_aux_work, erts_schedule_multi_misc_aux_work,
//! handle_misc_aux_work) on the booted runtime's aux thread and scheduler 1.

#[path = "misc_aux_work/raw.rs"]
mod raw;

use arinsal_erts_process::ssi;
use arinsal_vm::nif_test_support::start_nif_test_scheduler;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

fn misc_flag(tid: usize) -> u32 {
    ssi::aligned_sched_sleep_info()[tid]
        .aux_work
        .load(Ordering::SeqCst)
        & ssi::ERTS_SSI_AUX_WORK_MISC
}

/// Wait until `tid` has run the misc aux work queued on it before this call (its queue is
/// FIFO).
fn drain(tid: usize) {
    let (reached, processed) = mpsc::channel();
    raw::mark(tid, reached, ());
    processed.recv_timeout(WAIT).unwrap();
}

// erl_process.c / erl_thr_queue.c: the producer of misc aux work sets ERTS_SSI_AUX_WORK_MISC
// and pokes the owner only on the flag's 0 -> 1 transition (notify_misc_aux_work);
// handle_misc_aux_work clears the flag before it dequeues until the queue is empty, so work
// enqueued during that pass runs in the same pass with the flag set again.
#[test]
fn notification_pokes_once_for_each_misc_flag_transition() {
    start_nif_test_scheduler();
    let (entered, in_job) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    raw::hold(entered, released);
    similar_asserts::assert_eq!(in_job.recv_timeout(WAIT).unwrap(), 0);

    let (ran, order) = mpsc::channel();
    raw::sample(ran.clone(), "first");
    similar_asserts::assert_eq!(misc_flag(1), ssi::ERTS_SSI_AUX_WORK_MISC);
    raw::sample(ran.clone(), "second");
    similar_asserts::assert_eq!(misc_flag(1), ssi::ERTS_SSI_AUX_WORK_MISC);

    release.send(()).unwrap();
    let set = ssi::ERTS_SSI_AUX_WORK_MISC;
    similar_asserts::assert_eq!(order.recv_timeout(WAIT).unwrap(), ("first", set));
    similar_asserts::assert_eq!(order.recv_timeout(WAIT).unwrap(), ("second", set));

    // The next pass clears the flag and finds the queue empty; later work is a new transition
    // that wakes the owner again.
    drain(1);
    raw::mark(1, ran, ("third", 0));
    similar_asserts::assert_eq!(order.recv_timeout(WAIT).unwrap(), ("third", 0));
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

#[test]
fn multi_misc_aux_work_uses_the_same_argument_and_skips_registered_aux_tid() {
    start_nif_test_scheduler();
    // The test thread has no aux work tid: both the aux thread (0) and scheduler 1 run it.
    raw::count_on_all_other_threads();
    drain(0);
    drain(1);
    similar_asserts::assert_eq!(CALLS.load(Ordering::Relaxed), 2);

    // Scheduler 1 is registered as aux work tid 1 and skips itself.
    let (scheduled, done) = mpsc::channel();
    raw::count_from_scheduler(scheduled);
    similar_asserts::assert_eq!(done.recv_timeout(WAIT).unwrap(), Some(1));
    drain(0);
    drain(1);
    similar_asserts::assert_eq!(CALLS.load(Ordering::Relaxed), 3);
}
