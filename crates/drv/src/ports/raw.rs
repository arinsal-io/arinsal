//! Port of erts/emulator/beam/erl_port_task.c (enqueue_port, pop_port), OTP-29.1.1.

use super::RunPort;
use std::cell::UnsafeCell;
use std::sync::Arc;

/// `Port.sched.next`. The owning run-queue lock serializes access.
#[derive(Default)]
pub(super) struct PortLink(UnsafeCell<Option<Arc<dyn RunPort>>>);

// SAFETY: The run-queue lock serializes accesses to the cell, and RunPort is Send + Sync.
unsafe impl Sync for PortLink {}

impl PortLink {
    fn replace(&self, next: Option<Arc<dyn RunPort>>) -> Option<Arc<dyn RunPort>> {
        // SAFETY: This is only called while the run-queue lock owns this link.
        unsafe { std::mem::replace(&mut *self.0.get(), next) }
    }
}

/// The intrusive FIFO stored in `ErtsRunQueue.ports`.
#[derive(Default)]
pub struct PortList {
    first: Option<Arc<dyn RunPort>>,
    last: Option<Arc<dyn RunPort>>,
}

impl PortList {
    /// Enqueue at the tail.
    ///
    /// # Safety
    ///
    /// The caller holds the list's run-queue lock and owns the unlinked port's run-queue link.
    pub unsafe fn push_back(&mut self, port: Arc<dyn RunPort>) {
        let next = port.run_queue().next.replace(None);
        debug_assert!(next.is_none());
        if let Some(last) = &self.last {
            let next = last.run_queue().next.replace(Some(Arc::clone(&port)));
            debug_assert!(next.is_none());
        } else {
            self.first = Some(Arc::clone(&port));
        }
        self.last = Some(port);
    }

    /// Dequeue the head.
    ///
    /// # Safety
    ///
    /// The caller holds the list's run-queue lock.
    pub unsafe fn pop_front(&mut self) -> Option<Arc<dyn RunPort>> {
        let port = self.first.take()?;
        self.first = port.run_queue().next.replace(None);
        if self.first.is_none() {
            self.last = None;
        }
        Some(port)
    }
}
