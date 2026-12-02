// Port of erts/emulator/beam/erl_port_task.c (set_handle, reset_handle,
// erts_port_task_abort), OTP-29.1.1.

use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

use super::{PortTask, TaskHandle};

/// The port's `ErtsPortTaskHandle` for its timeout task, retaining the published task.
#[derive(Default)]
pub(crate) struct TimeoutTaskHandle(AtomicPtr<PortTask>);

impl TimeoutTaskHandle {
    pub(super) fn publish(&self, task: &Arc<PortTask>) {
        let task = Arc::into_raw(Arc::clone(task)).cast_mut();
        self.0.store(task, Ordering::Release);
    }

    pub(crate) fn take(&self) -> Option<TaskHandle> {
        let task = self.0.swap(ptr::null_mut(), Ordering::AcqRel);
        if task.is_null() {
            return None;
        }
        // SAFETY: taking the pointer transfers the strong reference given to the handle.
        Some(TaskHandle(unsafe { Arc::from_raw(task) }))
    }

    pub(super) fn reset(&self, task: &Arc<PortTask>) {
        let ptr = Arc::as_ptr(task).cast_mut();
        if self
            .0
            .compare_exchange(ptr, ptr::null_mut(), Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            // SAFETY: the successful exchange took the handle's strong reference.
            drop(unsafe { Arc::from_raw(ptr) });
        }
    }
}

impl Drop for TimeoutTaskHandle {
    fn drop(&mut self) {
        drop(self.take());
    }
}
