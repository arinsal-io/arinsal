// Port of erts/emulator/beam/erl_port_task.c (set_handle, reset_handle,
// erts_port_task_abort, schedule_port_task_free), OTP-29.1.1.

use arinsal_thr_progress::{ErtsThrPrgrLaterOp, erts_thr_progress_unmanaged_delay};
use std::cell::UnsafeCell;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

use super::{PortTask, STATE_ABORTED, TaskKind};

/// The port's `ErtsPortTaskHandle` for its timeout task.
#[derive(Default)]
pub(crate) struct TimeoutTaskHandle(AtomicPtr<PortTask>);

impl TimeoutTaskHandle {
    pub(super) fn publish(&self, task: &PortTask) {
        debug_assert!(!self.is_scheduled());
        self.0
            .store(ptr::from_ref(task).cast_mut(), Ordering::Release);
    }

    pub(crate) fn is_scheduled(&self) -> bool {
        !self.0.load(Ordering::Acquire).is_null()
    }

    pub(crate) fn abort(&self) {
        let _delay = erts_thr_progress_unmanaged_delay();
        let task = self.0.load(Ordering::Acquire);
        // SAFETY: the incoming/executing queue owns the published task until it is
        // retired, and retirement delays freeing it past this read interval.
        if let Some(task) = unsafe { task.as_ref() }
            && task.claim(STATE_ABORTED)
        {
            self.reset();
        }
    }

    pub(super) fn reset(&self) {
        self.0.store(ptr::null_mut(), Ordering::Release);
    }
}

union TimeoutTaskData {
    handle: *const TimeoutTaskHandle,
    release: ManuallyDrop<ErtsThrPrgrLaterOp>,
}

/// `ErtsPortTask.u` for a timeout task, with the live backlink reused for reclamation.
pub(super) struct TimeoutTask(UnsafeCell<TimeoutTaskData>);

// SAFETY: The port owns the handle. Only the producer before enqueue or the
// scheduler that claims execution reads the backlink. The queue consumer
// replaces it with the release node once the task has left every task queue.
unsafe impl Send for TimeoutTask {}
// SAFETY: As above. Abort reads the atomic task state and its own handle.
unsafe impl Sync for TimeoutTask {}

impl TimeoutTask {
    pub(super) fn new(handle: &TimeoutTaskHandle) -> Self {
        Self(UnsafeCell::new(TimeoutTaskData { handle }))
    }

    pub(super) fn reset_handle(&self, task: &PortTask) {
        // SAFETY: The producer whose enqueue failed or the scheduler that won
        // SCHEDULED -> EXECUTING owns the live backlink. The port is still live.
        let handle = unsafe { &*(*self.0.get()).handle };
        debug_assert_eq!(
            handle.0.load(Ordering::Acquire),
            ptr::from_ref(task).cast_mut()
        );
        handle.reset();
    }
}

/// Hand the task queue's allocation reference to the thread-progress later op.
pub(super) fn schedule_port_task_free(task: Arc<PortTask>) {
    let TaskKind::Timeout(timeout) = &task.kind else {
        return;
    };
    let data = timeout.0.get();
    let task = Arc::into_raw(task);
    // SAFETY: The consumer removed the task from all queues. Even if abort
    // won, it only reads the task state and resets the port's handle.
    let node = unsafe {
        let node = ptr::addr_of_mut!((*data).release).cast::<ErtsThrPrgrLaterOp>();
        node.write(ErtsThrPrgrLaterOp::new());
        node
    };
    crate::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread(
        call_port_task_free,
        task.cast_mut().cast(),
        node,
        std::mem::size_of::<PortTask>(),
    );
}

fn call_port_task_free(task: *mut ()) {
    // SAFETY: This later op owns the queue's previously transferred strong reference.
    unsafe { Arc::decrement_strong_count(task.cast::<PortTask>()) };
}
