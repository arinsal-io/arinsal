//! Port of erts/emulator/beam/erl_port_task.c (enqueue_port, pop_port), OTP-29.1.1.

use crate::{DriverPort, PortRef};
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::cell::UnsafeCell;
use std::ptr::NonNull;
use std::sync::OnceLock;

/// `prt->xports`, owned by the creator while its driver callback runs.
// Port of erts/emulator/beam/io.c (driver_create_port, erts_port_handle_xports), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct XPorts(UnsafeCell<Option<NonNull<XPort>>>);

struct XPort {
    port: PortRef,
    next: Option<NonNull<XPort>>,
}

// SAFETY: the creating port's callback retains the children until it drains the list.
unsafe impl Send for XPorts {}
// SAFETY: the creating port's callback lock protects the list.
unsafe impl Sync for XPorts {}

static XPORTS_LIST_PRE: OnceLock<SspaPool> = OnceLock::new();

/// Initialize the scheduler-preferred storage for `ErtsXPortsList`.
// Port of erts/emulator/beam/io.c (init_xports_list_alloc), OTP-29.1.1.
pub fn init_xports_list_alloc(schedulers: usize) {
    let prealloc = if cfg!(debug_assertions) {
        50 / 10 + 10
    } else {
        50
    };
    let pool = SspaPool::new(std::mem::size_of::<XPort>(), prealloc, schedulers)
        .expect("erts_init_io initializes the extra port pool");
    assert!(XPORTS_LIST_PRE.set(pool).is_ok());
}

// Port of erts/emulator/beam/io.c (xports_list_alloc), OTP-29.1.1.
fn xports_list_alloc(node: XPort) -> NonNull<XPort> {
    let scheduler = arinsal_erts_process::erts_get_scheduler_id();
    let pool = XPORTS_LIST_PRE
        .get()
        .expect("erts_init_io initialized the pool");
    let size = std::mem::size_of::<XPort>();
    let block = pool.alloc(scheduler - 1).unwrap_or_else(|| {
        erts_alloc_fnf(ErtsAlcType::XPORTS_LIST, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::XPORTS_LIST, size))
    });
    let block = block.cast::<XPort>();
    // SAFETY: This scheduler owns the aligned storage for one XPort.
    unsafe { block.as_ptr().write(node) };
    block
}

// Port of erts/emulator/beam/io.c (xports_list_free), OTP-29.1.1.
fn xports_list_free(block: NonNull<XPort>) {
    let ix = arinsal_erts_process::erts_get_scheduler_id() as isize - 1;
    let pool = XPORTS_LIST_PRE
        .get()
        .expect("erts_init_io initialized the pool");
    if !pool.free(ix, block.cast()) {
        erts_free(ErtsAlcType::XPORTS_LIST, block.cast());
    }
}

impl DriverPort {
    /// Publish a port from the creator's driver callback, retaining the child's individual
    /// lock until `erts_port_handle_xports`.
    ///
    /// # Safety
    /// The caller holds the creator's lock, and the child has the same driver as the creator.
    // Port of erts/emulator/beam/io.c:781 (driver_create_port), OTP-29.1.1.
    pub unsafe fn publish_created_port(
        &self,
        port: &PortRef,
        publish: impl FnOnce() -> Option<PortRef>,
    ) -> Option<PortRef> {
        let guard = port.lock.as_ref().map(|lock| lock.lock());
        let published = publish()?;
        if let Some(guard) = guard {
            // SAFETY: this callback holds the creator's mutex exclusively.
            let list = unsafe { &mut *self.xports.0.get() };
            *list = Some(xports_list_alloc(XPort {
                port: port.clone(),
                next: list.take(),
            }));
            std::mem::forget(guard);
        }
        Some(published)
    }

    // Port of erts/emulator/beam/io.c:867 (erts_port_handle_xports), OTP-29.1.1.
    pub(crate) fn erts_port_handle_xports(&self) -> i32 {
        let mut reds = 0;
        loop {
            // SAFETY: every callback epilogue owns the creator's mutex.
            let child = unsafe {
                let list = &mut *self.xports.0.get();
                list.take().map(|block| {
                    let child = block.as_ptr().read();
                    *list = child.next;
                    (block, child.port)
                })
            };
            let Some((block, port)) = child else {
                return reds;
            };
            reds += port.erts_port_handle_xports();
            if port.closing() && port.queue_len() == 0 {
                port.host.terminate_port(&port);
                reds += crate::CONTEXT_REDS / 50;
            }
            // SAFETY: this child entered xports with its own mutex locked by this thread.
            unsafe { port.callback_lock().force_unlock() };
            xports_list_free(block);
            reds += 1;
        }
    }
}

/// Release the last halting port before flushing the runtime.
// Port of erts/emulator/beam/io.c:3784 (terminate_port), OTP-29.1.1.
///
/// # Safety
/// The caller owns the port lock and must exit without returning or unwinding to its guard.
pub unsafe fn release_for_exit(port: &DriverPort) {
    // SAFETY: The caller owns the lock and will never reach the guard that acquired it.
    unsafe { port.callback_lock().force_unlock() };
}

/// Raw slots of the global port table.
pub mod ptab;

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
