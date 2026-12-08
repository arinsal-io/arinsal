//! Port of erts/emulator/beam/erl_port_task.c (enqueue_port, pop_port), OTP-29.1.1.

use crate::drv::{Port, PortRef};

impl Port {
    /// `prt->common.u.alive.reg->name`, read with the port lock held.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.u.alive.reg), OTP-29.1.1.
    pub(crate) fn registered_atom(&self) -> Option<arinsal_term::Atom> {
        debug_assert!(self.lock().is_locked());
        // SAFETY: the port lock excludes both a change to the entry and its freeing.
        unsafe {
            crate::register::raw::registered_atom(
                self.reg.load(std::sync::atomic::Ordering::Relaxed),
            )
        }
    }
}
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::cell::UnsafeCell;
use std::pin::Pin;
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

/// `erts_mtx_t` of `prt->lock` (the port's own lock or `drv->lock`), with the lock checker
/// of debug builds (`ERTS_ENABLE_LOCK_CHECK`, `erts_lc_is_port_locked`).
// Port of erts/emulator/beam/erl_port.h (erts_port_lock, erts_port_trylock, erts_port_unlock,
// erts_lc_is_port_locked) and erl_lock_check.c, OTP-29.1.1.
pub(crate) struct PortMtx {
    mtx: ErtsMtx,
    /// The lock checker's owner: the locking thread's checker id, zero when unlocked.
    #[cfg(debug_assertions)]
    owner: std::sync::atomic::AtomicUsize,
}

#[cfg(debug_assertions)]
thread_local! {
    /// erl_lock_check.c `locks_key`: this thread's identity in the lock checker.
    static LC_THREAD: u8 = const { 0 };
}

#[cfg(debug_assertions)]
fn lc_thread() -> usize {
    LC_THREAD.with(|id| std::ptr::from_ref(id) as usize)
}

/// An acquisition of `prt->lock`; dropping it is `erts_port_unlock`.
#[must_use]
pub(crate) struct PortLockGuard<'a> {
    #[cfg(debug_assertions)]
    lock: &'a PortMtx,
    _guard: EthrMutexGuard<'a>,
}

impl Drop for PortLockGuard<'_> {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        self.lock.lc_unlock();
    }
}

impl PortMtx {
    /// `erts_mtx_init(lock, "port_lock")`.
    pub(crate) fn new() -> Self {
        Self {
            mtx: ErtsMtx::new(),
            #[cfg(debug_assertions)]
            owner: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn mtx(self: Pin<&Self>) -> Pin<&ErtsMtx> {
        // SAFETY: structural pinning; `mtx` is never moved out of a pinned PortMtx.
        unsafe { self.map_unchecked(|lock| &lock.mtx) }
    }

    /// `erts_port_lock`.
    pub(crate) fn lock(self: Pin<&Self>) -> PortLockGuard<'_> {
        let guard = self.mtx().lock();
        self.locked(guard)
    }

    /// `erts_port_trylock`.
    pub(crate) fn try_lock(self: Pin<&Self>) -> Option<PortLockGuard<'_>> {
        let guard = self.mtx().try_lock()?;
        Some(self.locked(guard))
    }

    fn locked<'a>(self: Pin<&'a Self>, guard: EthrMutexGuard<'a>) -> PortLockGuard<'a> {
        #[cfg(debug_assertions)]
        {
            let previous = self
                .owner
                .swap(lc_thread(), std::sync::atomic::Ordering::Relaxed);
            debug_assert_eq!(previous, 0, "port lock acquired twice");
        }
        PortLockGuard {
            #[cfg(debug_assertions)]
            lock: self.get_ref(),
            _guard: guard,
        }
    }

    #[cfg(debug_assertions)]
    fn lc_unlock(&self) {
        let previous = self.owner.swap(0, std::sync::atomic::Ordering::Relaxed);
        debug_assert_eq!(
            previous,
            lc_thread(),
            "port lock released by another thread"
        );
    }

    /// `erts_port_unlock` of an acquisition whose guard was forgotten.
    ///
    /// # Safety
    /// This thread locked the mutex and forgot that guard.
    unsafe fn unlock(self: Pin<&Self>) {
        #[cfg(debug_assertions)]
        self.lc_unlock();
        // SAFETY: forwarded from the caller.
        unsafe { arinsal_alloc::ethread::raw::erts_mtx_unlock(self.mtx()) };
    }

    /// `erts_lc_is_port_locked`: always true without the lock checker.
    pub(crate) fn is_locked(&self) -> bool {
        #[cfg(debug_assertions)]
        {
            self.owner.load(std::sync::atomic::Ordering::Relaxed) == lc_thread()
        }
        #[cfg(not(debug_assertions))]
        {
            true
        }
    }
}

/// A `struct _erl_drv_port` field protected by `prt->lock` (`ERTS_P_LINKS`, `ERTS_P_MONITORS`,
/// `ERTS_P_LT_MONITORS`, `common.tracee`, `async_open_port`, `linebuf`, `common.u.alive.reg`).
// Port of erts/emulator/beam/erl_port.h (struct _erl_drv_port, "Protected by port lock"),
// OTP-29.1.1.
pub(crate) struct PortLocked<T> {
    value: UnsafeCell<T>,
    /// The access of a running callback lent to a callback it runs nested on the same port
    /// (`driver_exit` → `terminate_port` → `stop`, `flush`), as C hands both the same
    /// `prt->drv_data` pointer. Null when nothing is lent.
    lent: std::sync::atomic::AtomicPtr<T>,
    /// Debug check that a protected access is not nested in another access of the field.
    #[cfg(debug_assertions)]
    borrowed: std::sync::atomic::AtomicBool,
}

// SAFETY: every access holds the owning port's lock (`PortLocked::with`).
unsafe impl<T: Send> Sync for PortLocked<T> {}

impl<T: Default> Default for PortLocked<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> PortLocked<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
            lent: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            #[cfg(debug_assertions)]
            borrowed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Run `f` on the field of `port`, whose lock this thread holds
    /// (`ERTS_LC_ASSERT(erts_lc_is_port_locked(prt))`).
    pub(crate) fn with<R>(&self, port: &Port, f: impl FnOnce(&mut T) -> R) -> R {
        self.with_lc(port.lock().is_locked(), f)
    }

    /// Run `f` on the field when the lock checker's `locked` holds for its protecting lock
    /// (`prt->ioq`: the port data lock, or `prt->lock` without one).
    pub(crate) fn with_lc<R>(&self, locked: bool, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.borrow_lc(locked))
    }

    /// The field of `port` for as long as this thread holds the port lock, as a C callback
    /// reads `prt->drv_data` fields between lock and unlock.
    pub(crate) fn borrow_mut(&self, port: &Port) -> PortLockedMut<'_, T> {
        self.borrow_lc(port.lock().is_locked())
    }

    fn borrow_lc(&self, locked: bool) -> PortLockedMut<'_, T> {
        debug_assert!(locked, "port field accessed without its lock");
        let lent = self
            .lent
            .swap(std::ptr::null_mut(), std::sync::atomic::Ordering::Relaxed);
        if !lent.is_null() {
            return PortLockedMut {
                field: self,
                ptr: lent,
                lent: true,
            };
        }
        #[cfg(debug_assertions)]
        assert!(
            !self
                .borrowed
                .swap(true, std::sync::atomic::Ordering::Relaxed),
            "nested access of a port-locked field"
        );
        PortLockedMut {
            field: self,
            ptr: self.value.get(),
            lent: false,
        }
    }

    /// Run `f` (a call that re-enters the port's own callbacks, as `driver_exit` runs `stop`)
    /// with `access`, the running callback's access of this field, lent to the nested
    /// callbacks: C callbacks share one `drv_data` pointer, and the caller does not touch the
    /// data while `f` runs.
    pub(crate) fn lend<R>(&self, access: &mut T, f: impl FnOnce() -> R) -> R {
        let ptr: *mut T = access;
        debug_assert!(
            std::ptr::eq(ptr, self.value.get()),
            "lent access of another field"
        );
        let prev = self.lent.swap(ptr, std::sync::atomic::Ordering::Relaxed);
        let r = f();
        self.lent.store(prev, std::sync::atomic::Ordering::Relaxed);
        r
    }

    /// The field with no other access possible (the owner is being freed).
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    /// The field's address, for a reader that erts lets read it without the lock (an async
    /// job reading a word its port does not change while the job is pending).
    pub(crate) fn as_ptr(&self) -> *mut T {
        self.value.get()
    }
}

/// An access of a [`PortLocked`] field; the port lock is held while it lives.
pub(crate) struct PortLockedMut<'a, T> {
    field: &'a PortLocked<T>,
    /// The field, or the access a running callback lent ([`PortLocked::lend`]).
    ptr: *mut T,
    lent: bool,
}

impl<T> std::ops::Deref for PortLockedMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the port lock serializes all accesses of this field and this is its only
        // access (checked in debug builds); a lent pointer is derived from the lending
        // callback's `&mut`, which is not used until this access is dropped.
        unsafe { &*self.ptr }
    }
}

impl<T> std::ops::DerefMut for PortLockedMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in deref; `&mut self` makes this the only reference.
        unsafe { &mut *self.ptr }
    }
}

impl<T> Drop for PortLockedMut<'_, T> {
    fn drop(&mut self) {
        if self.lent {
            // Give the lent access back for the next nested callback of the same `lend`.
            self.field
                .lent
                .store(self.ptr, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        #[cfg(debug_assertions)]
        self.field
            .borrowed
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

static XPORTS_LIST_PRE: OnceLock<SspaPool> = OnceLock::new();

/// Initialize the scheduler-preferred storage for `ErtsXPortsList`.
// Port of erts/emulator/beam/io.c (init_xports_list_alloc), OTP-29.1.1.
pub fn init_xports_list_alloc(schedulers: usize) {
    let prealloc = 50;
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

/// Read `prt->common.id`, assigned before the table publishes the port.
pub(crate) fn port_id(port: &Port) -> arinsal_term::Term {
    let word = port.id.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: Port::new and Port::init_id only write tagged Term values.
    unsafe { arinsal_term::Term::from_raw_bits(word) }
}

impl Port {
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
        let guard = port.lock.as_ref().map(|lock| lock.as_ref().lock());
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
                crate::port::io::terminate_port(&port);
                reds += crate::drv::CONTEXT_REDS / 50;
            }
            // SAFETY: this child entered xports with its own mutex locked by this thread.
            unsafe { port.lock().unlock() };
            xports_list_free(block);
            reds += 1;
        }
    }
}

/// `erts_port_inc_refc(prt)`.
// Port of erts/emulator/beam/erl_port.h (erts_port_inc_refc), OTP-29.1.1.
pub(crate) fn inc_refc(port: &Port) -> PortRef {
    let ptr = std::ptr::from_ref(port);
    // SAFETY: every Port is allocated in the Arc of PortRef::new (make_driver_handle), and
    // the caller borrows the live port, so the count is above zero during the increment.
    unsafe {
        std::sync::Arc::increment_strong_count(ptr);
        PortRef::from_raw(ptr)
    }
}

/// Release the last halting port before flushing the runtime.
// Port of erts/emulator/beam/io.c:3784 (terminate_port), OTP-29.1.1.
///
/// # Safety
/// The caller owns the port lock and must exit without returning or unwinding to its guard.
pub unsafe fn release_for_exit(port: &Port) {
    // SAFETY: The caller owns the lock and will never reach the guard that acquired it.
    unsafe { port.lock().unlock() };
}

/// `Port *` on a run queue. The port's table reference is retained until task cleanup.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct PortPtr(NonNull<Port>);

// SAFETY: Port is shared by schedulers. Its task flags and the run-queue mutex govern use.
unsafe impl Send for PortPtr {}

impl PortPtr {
    /// Address of a port whose task scheduler has claimed `IN_RUNQ`.
    ///
    /// # Safety
    /// The table reference must live until the port's task cleanup, and the port must
    /// be enqueued only once for this claim.
    pub unsafe fn scheduled(port: &Port) -> Self {
        Self(NonNull::from(port))
    }

    /// Access the port while queued, in transit between queues, or executing.
    ///
    /// # Safety
    /// The caller must own the queue link or be the scheduler executing the port and
    /// stay within the current thread progress interval.
    pub unsafe fn as_ref(&self) -> &Port {
        // SAFETY: The caller guarantees that the retained table reference is live.
        unsafe { self.0.as_ref() }
    }
}

/// `Port.sched.next`. The owning run-queue lock serializes access.
#[derive(Default)]
pub(crate) struct PortLink(UnsafeCell<Option<PortPtr>>);

// SAFETY: The run-queue lock serializes accesses to the cell, and Port is Send + Sync.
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
