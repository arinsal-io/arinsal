//! Ports with scheduled tasks on the normal scheduler run queues.
//!
//! Port of erts/emulator/beam/erl_port_task.c:941-987 (enqueue_port, pop_port) and
//! erl_port.h:209-249 (`prt->run_queue`), OTP-29.1.1. A port whose task queue became
//! non-empty is put at the end of the port queue of its run queue; the scheduler of that
//! run queue executes it between processes (erl_process.c:9977, schedule).

/// Intrusive port-list operations under the scheduler's run-queue lock.
#[allow(unsafe_code)]
pub mod raw;

use std::sync::atomic::{AtomicPtr, Ordering};

/// Outcome of [`crate::drv::Port::execute`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortExecution {
    /// The port still has tasks and goes back to a run queue (`active`).
    pub active: bool,
    /// Reductions to account to the run queue (`pp->reds - vreds`).
    pub reds: i32,
}

/// `prt->run_queue`: address of a permanent run queue.
#[derive(Default)]
pub struct PortRunQueue {
    queue: AtomicPtr<()>,
}

impl PortRunQueue {
    /// Port of erts/emulator/beam/erl_port.h:226 (erts_get_runq_port), OTP-29.1.1.
    pub(crate) fn get(&self) -> *mut () {
        let queue = self.queue.load(Ordering::Relaxed);
        assert!(!queue.is_null(), "port run queue initialized");
        queue
    }

    /// Port of erts/emulator/beam/erl_port.h:209-224 (erts_init_runq_port,
    /// erts_set_runq_port), OTP-29.1.1.
    pub(crate) fn set(&self, queue: &crate::run_queue::ErtsRunQueue) {
        self.queue.store(
            std::ptr::from_ref(queue).cast_mut().cast(),
            Ordering::Relaxed,
        );
    }
}
