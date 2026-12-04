#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_process.c (misc aux work), OTP-29.1.1.

use std::ffi::c_void;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

use arinsal_alloc::instances::{get_aux_work_tid, thread_alloc_ix_and_scheduler};
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_erts_process::{
    ErtsAuxWorkData,
    ssi::{self, ErtsSchedulerSleepInfo},
};

use crate::thr_queue::CleanState;
use crate::thr_queue::raw::{ErtsThrQ, notify_misc_aux_work};

/// The function pointer in `erts_misc_aux_work_t`.
pub type ErtsMiscAuxWorkFunction = unsafe fn(*mut c_void);

// Port of erts/emulator/beam/erl_process.c:1799-1803, OTP-29.1.1.
#[repr(C)]
struct ErtsMiscAuxWork {
    func: ErtsMiscAuxWorkFunction,
    arg: *mut c_void,
}

static MISC_AUX_WORK_PRE_ALLOC: OnceLock<SspaPool> = OnceLock::new();
static MISC_AUX_WORK_QUEUES: OnceLock<&'static [ErtsThrQ]> = OnceLock::new();

/// Initialize the permanent, cache-aligned queue array and the scheduler-preferred item pool.
// Port of erts/emulator/beam/erl_process.c:1825 (init_misc_aux_work), OTP-29.1.1.
pub fn init_misc_aux_work(ssi: &'static [ErtsSchedulerSleepInfo], schedulers: usize) {
    let prealloc_size = if cfg!(debug_assertions) {
        200 / 10 + 10
    } else {
        200
    };
    let pool = SspaPool::new(size_of::<ErtsMiscAuxWork>(), prealloc_size, schedulers)
        .expect("init_misc_aux_work runs after erts_thr_progress_init");
    assert!(MISC_AUX_WORK_PRE_ALLOC.set(pool).is_ok());

    let align = align_of::<ErtsThrQ>();
    let size = size_of::<ErtsThrQ>() * ssi.len() + align - 1;
    let block = erts_alloc_fnf(ErtsAlcType::MISC_AUX_WORK_Q, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::MISC_AUX_WORK_Q, size));
    let base = block.as_ptr();
    // SAFETY: the allocation includes up to one cache line of alignment padding and enough
    // storage for all queue headers. The runtime keeps the block for the life of the emulator.
    let queues = unsafe {
        let queues = base.add(base.align_offset(align)).cast::<ErtsThrQ>();
        for (tid, ssi) in ssi.iter().enumerate() {
            let queue = queues.add(tid);
            let arg = ptr::from_ref(ssi).cast_mut().cast();
            queue.write(ErtsThrQ::unlinked(notify_misc_aux_work, arg));
            Pin::new_unchecked(&mut *queue).initialize_marker();
        }
        std::slice::from_raw_parts(queues, ssi.len())
    };
    assert!(MISC_AUX_WORK_QUEUES.set(queues).is_ok());
}

fn queues() -> &'static [ErtsThrQ] {
    MISC_AUX_WORK_QUEUES
        .get()
        .expect("misc aux work is initialized")
}

// Port of erts/emulator/beam/erl_process.c:1805 (misc_aux_work_alloc), OTP-29.1.1.
fn misc_aux_work_alloc() -> NonNull<ErtsMiscAuxWork> {
    let (ix, scheduler) = thread_alloc_ix_and_scheduler();
    if scheduler && let Some(block) = MISC_AUX_WORK_PRE_ALLOC.get().unwrap().alloc(ix - 1) {
        return block.cast();
    }
    let size = size_of::<ErtsMiscAuxWork>();
    erts_alloc_fnf(ErtsAlcType::MISC_AUX_WORK, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::MISC_AUX_WORK, size))
        .cast()
}

// Port of erts/emulator/beam/erl_process.c:1805 (misc_aux_work_free), OTP-29.1.1.
fn misc_aux_work_free(work: NonNull<ErtsMiscAuxWork>) {
    let (ix, scheduler) = thread_alloc_ix_and_scheduler();
    let cix = if scheduler { (ix - 1) as isize } else { -1 };
    if !MISC_AUX_WORK_PRE_ALLOC
        .get()
        .unwrap()
        .free(cix, work.cast())
    {
        erts_free(ErtsAlcType::MISC_AUX_WORK, work.cast());
    }
}

/// Enqueue a function and its opaque argument on the selected auxiliary work thread.
///
/// # Safety
/// The caller must pass the argument expected by `func` and keep it valid through the call.
// Port of erts/emulator/beam/erl_process.c:1922-1945 (schedule_misc_aux_work), OTP-29.1.1.
pub unsafe fn erts_schedule_misc_aux_work(
    tid: usize,
    func: ErtsMiscAuxWorkFunction,
    arg: *mut c_void,
) {
    let queue = &queues()[tid];
    let work = misc_aux_work_alloc();
    // SAFETY: work is the freshly allocated, aligned block owned by this producer.
    unsafe { work.as_ptr().write(ErtsMiscAuxWork { func, arg }) };
    queue.enqueue_data(work.as_ptr().cast());
}

/// Enqueue the same function and argument on each selected auxiliary work thread.
///
/// # Safety
/// The argument must satisfy `func` on all selected threads, including overlapping calls.
// Port of erts/emulator/beam/erl_process.c:1948-1987 (erts_schedule_multi_misc_aux_work), OTP-29.1.1.
pub unsafe fn erts_schedule_multi_misc_aux_work(
    ignore_self: bool,
    min_tid: usize,
    max_tid: usize,
    func: ErtsMiscAuxWorkFunction,
    arg: *mut c_void,
) {
    debug_assert!(min_tid <= max_tid && max_tid < queues().len());
    let self_tid = if ignore_self {
        get_aux_work_tid()
    } else {
        None
    };
    for tid in min_tid..=max_tid {
        if Some(tid) != self_tid {
            // SAFETY: the caller keeps the common argument valid on all selected threads.
            unsafe { erts_schedule_misc_aux_work(tid, func, arg) };
        }
    }
}

/// Run owned one-shot work whose data is transferred to its executing thread.
pub fn schedule_owned(tid: usize, work: impl FnOnce() + Send + 'static) {
    fn schedule<F: FnOnce() + Send + 'static>(tid: usize, work: F) {
        let arg = Box::into_raw(Box::new(work)).cast();
        // SAFETY: the callback consumes this allocation of exactly F once on the selected thread.
        unsafe { erts_schedule_misc_aux_work(tid, invoke_owned::<F>, arg) };
    }

    schedule(tid, work);
}

unsafe fn invoke_owned<F: FnOnce()>(arg: *mut c_void) {
    // SAFETY: schedule_owned transfers the unique allocation of F to this invocation.
    let work = unsafe { Box::from_raw(arg.cast::<F>()) };
    work();
}

/// Clear the work flag, invoke and free each record, then clean the queue.
///
/// # Safety
/// The caller must be the sole consumer of this auxiliary work thread's queue.
// Port of erts/emulator/beam/erl_process.c:1866 (handle_misc_aux_work), OTP-29.1.1.
pub unsafe fn handle_misc_aux_work(awdp: &ErtsAuxWorkData) -> (CleanState, u64) {
    let tid = awdp.sched_id;
    ssi::unset_aux_work_flags_mb(awdp.ssi, ssi::ERTS_SSI_AUX_WORK_MISC);
    run(&queues()[tid]);
    // SAFETY: this is the same designated consumer that drained the queue.
    unsafe { misc_aux_work_clean(tid) }
}

fn run(queue: &ErtsThrQ) {
    while let Some(data) = queue.dequeue_data() {
        let work = NonNull::new(data.cast::<ErtsMiscAuxWork>()).unwrap();
        // SAFETY: producers publish initialized records for this single consumer.
        let entry = unsafe { work.as_ref() };
        // SAFETY: the producer supplied the matching argument and its lifetime contract.
        unsafe { (entry.func)(entry.arg) };
        misc_aux_work_free(work);
    }
}

/// Clean the queue and read its saved epoch for deferred reclamation.
///
/// # Safety
/// The caller must be the sole consumer of this auxiliary work thread's queue.
// Port of erts/emulator/beam/erl_process.c:1845 (misc_aux_work_clean), OTP-29.1.1.
pub unsafe fn misc_aux_work_clean(tid: usize) -> (CleanState, u64) {
    let queue = &queues()[tid];
    (queue.clean(), queue.need_thr_progress())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_erts_process::erl_poll::{
        ErtsPollThread, PollThreadBuffers, erts_poll_init, erts_poll_wait,
    };
    use std::io::ErrorKind;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn notification_pokes_once_for_each_misc_flag_transition() {
        crate::start_test_allocators();
        let _ = crate::thr_progress::init(0, 1, 4);
        crate::thr_queue::erts_thr_q_init(1);
        let (pollset, wait) = erts_poll_init(-1).unwrap();
        let psi = Box::leak(Box::new(ErtsPollThread::new(Arc::new(pollset), wait)));
        let ssi = Box::leak(Box::new(ErtsSchedulerSleepInfo::new(0)));
        ssi.set_poll_thread(psi);
        init_misc_aux_work(std::slice::from_ref(ssi), 1);
        let sleep = || {
            ssi::sched_prep_spin_wait(ssi);
            ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING);
        };
        let mut buffers = psi.buffers.lock().unwrap();
        let PollThreadBuffers { wait, events } = buffers.as_mut().unwrap();
        let mut poll = || {
            erts_poll_wait(psi.kernel_pollset(), wait, Some(Duration::ZERO), events)
                .unwrap_err()
                .kind()
        };

        sleep();
        schedule_owned(0, || {});
        similar_asserts::assert_eq!(poll(), ErrorKind::Interrupted);
        sleep();
        schedule_owned(0, || {});
        similar_asserts::assert_eq!(poll(), ErrorKind::TimedOut);

        let aux_work = ErtsAuxWorkData::new(0, ssi, 0);
        // SAFETY: this test is the only consumer of tid 0's queue.
        unsafe { handle_misc_aux_work(&aux_work) };

        sleep();
        schedule_owned(0, || {});
        similar_asserts::assert_eq!(poll(), ErrorKind::Interrupted);
        // SAFETY: this test is the only consumer of tid 0's queue.
        unsafe { handle_misc_aux_work(&aux_work) };
    }

    #[test]
    fn multi_misc_aux_work_uses_the_same_argument_and_skips_registered_aux_tid() {
        crate::start_test_allocators();
        let _ = crate::thr_progress::init(0, 1, 4);
        crate::thr_queue::erts_thr_q_init(1);
        let sleep_info = Box::leak(Box::new([
            ErtsSchedulerSleepInfo::new(0),
            ErtsSchedulerSleepInfo::new(0),
        ]));
        init_misc_aux_work(sleep_info, 1);
        let calls = AtomicUsize::new(0);
        let arg = ptr::from_ref(&calls).cast_mut().cast();
        // SAFETY: this test is the sole consumer; both invocations run before calls is dropped.
        unsafe { erts_schedule_multi_misc_aux_work(true, 0, 1, count, arg) };
        run(&queues()[0]);
        similar_asserts::assert_eq!(calls.load(Ordering::Relaxed), 1);
        run(&queues()[1]);
        similar_asserts::assert_eq!(calls.load(Ordering::Relaxed), 2);

        arinsal_alloc::register_delayed_dealloc_handler_thread(0);
        // SAFETY: calls still outlives the scheduled invocation.
        unsafe { erts_schedule_multi_misc_aux_work(true, 0, 1, count, arg) };
        run(&queues()[0]);
        similar_asserts::assert_eq!(calls.load(Ordering::Relaxed), 2);
        run(&queues()[1]);
        similar_asserts::assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    unsafe fn count(arg: *mut c_void) {
        // SAFETY: the test submits a shared reference to a live AtomicUsize.
        unsafe { &*arg.cast::<AtomicUsize>() }.fetch_add(1, Ordering::Relaxed);
    }
}
