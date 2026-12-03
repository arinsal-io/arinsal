//! Port of erts/emulator/beam/erl_port_task.c (enqueue_port, pop_port), OTP-29.1.1.

use crate::DriverPort;
use std::cell::UnsafeCell;
use std::ptr::NonNull;

/// `Port *` on a run queue. The port's table reference is retained until task cleanup.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct PortPtr(NonNull<DriverPort>);

// SAFETY: Port is shared by schedulers. Its task flags and the run-queue mutex govern use.
unsafe impl Send for PortPtr {}

impl PortPtr {
    /// Address of a port whose task scheduler has claimed `IN_RUNQ`.
    ///
    /// # Safety
    /// The table reference must live until the port's task cleanup, and the port must
    /// be enqueued only once for this claim.
    pub unsafe fn scheduled(port: &DriverPort) -> Self {
        Self(NonNull::from(port))
    }

    /// Access the port while queued, in transit between queues, or executing.
    ///
    /// # Safety
    /// The caller must own the queue link or be the scheduler executing the port and
    /// stay within the current thread progress interval.
    pub unsafe fn as_ref(&self) -> &DriverPort {
        // SAFETY: The caller guarantees that the retained table reference is live.
        unsafe { self.0.as_ref() }
    }
}

/// `Port.sched.next`. The owning run-queue lock serializes access.
#[derive(Default)]
pub(crate) struct PortLink(UnsafeCell<Option<PortPtr>>);

// SAFETY: The run-queue lock serializes accesses to the cell, and DriverPort is Send + Sync.
unsafe impl Sync for PortLink {}

impl PortLink {
    fn set(&self, next: Option<PortPtr>) {
        // SAFETY: This is only called while the run-queue lock owns this link.
        unsafe { self.0.get().write(next) }
    }

    fn get(&self) -> Option<PortPtr> {
        // SAFETY: This is only called while the run-queue lock owns this link.
        unsafe { self.0.get().read() }
    }
}

/// The intrusive FIFO stored in `ErtsRunQueue.ports`.
#[derive(Default)]
pub struct PortList {
    first: Option<PortPtr>,
    last: Option<PortPtr>,
}

impl PortList {
    /// Enqueue at the tail.
    ///
    /// # Safety
    ///
    /// The caller holds the list's run-queue lock and owns the unlinked port's run-queue link.
    pub unsafe fn push_back(&mut self, port: PortPtr) {
        // SAFETY: The scheduler owns the link of the incoming port under this queue lock.
        unsafe { port.as_ref() }.sched.next.set(None);
        if let Some(last) = self.last {
            // SAFETY: The tail is linked and cannot reach task cleanup while queued.
            unsafe { last.as_ref() }.sched.next.set(Some(port));
        } else {
            self.first = Some(port);
        }
        self.last = Some(port);
    }

    /// Dequeue the head.
    ///
    /// # Safety
    ///
    /// The caller holds the list's run-queue lock.
    pub unsafe fn pop_front(&mut self) -> Option<PortPtr> {
        let port = self.first?;
        // SAFETY: IN_RUNQ retains the table reference through dequeue and migration.
        self.first = unsafe { port.as_ref() }.sched.next.get();
        if self.first.is_none() {
            self.last = None;
        }
        Some(port)
    }
}
