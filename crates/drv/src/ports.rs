//! Ports with scheduled tasks on the normal scheduler run queues.
//!
//! Port of erts/emulator/beam/erl_port_task.c:941-987 (enqueue_port, pop_port) and
//! erl_port.h:209-249 (`prt->run_queue`), OTP-29.1.1. A port whose task queue became
//! non-empty is put at the end of the port queue of its run queue; the scheduler of that
//! run queue executes it between processes (erl_process.c:9977, schedule).

/// Intrusive port-list operations under the scheduler's run-queue lock.
pub mod raw;

use std::sync::atomic::{AtomicUsize, Ordering};

/// Outcome of [`crate::DriverPort::execute`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortExecution {
    /// The port still has tasks and goes back to a run queue (`active`).
    pub active: bool,
    /// Reductions to account to the run queue (`pp->reds - vreds`).
    pub reds: i32,
}

/// `prt->run_queue`: index of the run queue of a port.
#[derive(Default)]
pub struct PortRunQueue {
    index: AtomicUsize,
}

impl PortRunQueue {
    /// Port of erts/emulator/beam/erl_port.h:210 (erts_init_runq_port), OTP-29.1.1.
    pub fn new(ix: usize) -> Self {
        Self {
            index: AtomicUsize::new(ix),
        }
    }

    /// Port of erts/emulator/beam/erl_port.h:226 (erts_get_runq_port), OTP-29.1.1.
    pub fn get(&self) -> usize {
        self.index.load(Ordering::Acquire)
    }

    /// Port of erts/emulator/beam/erl_port.h:218 (erts_set_runq_port), OTP-29.1.1.
    pub fn set(&self, ix: usize) {
        self.index.store(ix, Ordering::Release);
    }
}
