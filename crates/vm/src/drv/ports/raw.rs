//! Port of erts/emulator/beam/erl_port_task.c (enqueue_port, pop_port), OTP-29.1.1.

use crate::drv::Port;

impl Port {
    /// `prt->common.u.alive.reg`, protected by `prt->lock`.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.u.alive.reg), OTP-29.1.1.
    pub(crate) fn reg(&self) -> &std::sync::atomic::AtomicPtr<crate::register::RegProc> {
        // SAFETY: `u.alive` is the live member until the port's release operation is written,
        // after which nothing registers or reads a name; `reg` is a pointer-sized word.
        unsafe {
            std::sync::atomic::AtomicPtr::from_ptr(
                (&raw mut (*self.common.alive_ptr()).reg).cast::<*mut crate::register::RegProc>(),
            )
        }
    }

    /// `ERTS_P_LINKS(prt)`.
    pub(crate) fn links(&self) -> PortField<'_, crate::proc_create::LinkTree> {
        // SAFETY: the field lives in `u.alive`, which the port owns until its release
        // operation is written.
        unsafe { PortField::new((&raw mut (*self.common.alive_ptr()).links).cast()) }
    }

    /// `ERTS_P_LT_MONITORS(prt)`.
    pub(crate) fn lt_monitors(&self) -> PortField<'_, crate::proc_create::TargetMonitorList> {
        // SAFETY: as in `links`.
        unsafe { PortField::new((&raw mut (*self.common.alive_ptr()).lt_monitors).cast()) }
    }

    /// `ERTS_P_MONITORS(prt)`.
    pub(crate) fn monitors(&self) -> PortField<'_, crate::proc_create::MonitorTree> {
        // SAFETY: as in `links`.
        unsafe { PortField::new((&raw mut (*self.common.alive_ptr()).monitors).cast()) }
    }

    /// `prt->common.tracee.first_ref`: the tracer references of the port.
    pub(crate) fn tracee(&self) -> PortField<'_, crate::trace::TracerRefs> {
        // SAFETY: `TracerRefs` is a nullable list head with the layout of the word
        // (asserted next to `Port`), as the process side reads it.
        unsafe { PortField::new(self.common.tracee.first_ref.get().cast()) }
    }

    /// `prt->common.tracee.all_trace_flags`: the sum of the references' flags, read without a
    /// lock.
    pub(crate) fn trace_flags(&self) -> &std::sync::atomic::AtomicU32 {
        &self.common.tracee.all_trace_flags
    }

    /// `&prt->common.u.release`, used after the port has been removed from the table.
    pub(crate) fn release_op(&self) -> *mut crate::ErtsThrPrgrLaterOp {
        self.common.release_ptr().cast()
    }

    /// `prt->common.u.alive.reg->name`, read with the port lock held.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.u.alive.reg), OTP-29.1.1.
    pub(crate) fn registered_atom(&self) -> Option<arinsal_term::Atom> {
        // print_port_info reads it unlocked while every managed thread is blocked.
        debug_assert!(
            self.lock().is_locked()
                || crate::erl_crash_dump::erts_is_crash_dumping()
                || arinsal_thr_progress::erts_thr_progress_is_blocking()
        );
        // SAFETY: the port lock excludes both a change to the entry and its freeing.
        unsafe {
            crate::register::raw::registered_atom(
                self.reg().load(std::sync::atomic::Ordering::Relaxed),
            )
        }
    }

    /// `prt->common.u.alive.reg->name` as the raw word: `handle_reap_ports` reads it before it
    /// rechecks the port state, when the port may already be released.
    // Port of erts/emulator/beam/erl_process.c (handle_reap_ports), OTP-29.1.1.
    pub(crate) fn registered_name_word(&self) -> Option<arinsal_term::Term> {
        debug_assert!(self.lock().is_locked());
        // SAFETY: the port lock is held; see `register::raw::registered_name_word`.
        unsafe {
            crate::register::raw::registered_name_word(
                self.reg().load(std::sync::atomic::Ordering::Relaxed),
            )
        }
    }

    /// The port's tracer references are freed with the port (`erts_port_free`).
    pub(crate) fn free_tracee(&mut self) {
        // SAFETY: the last reference is gone, so nothing reads the list.
        unsafe {
            self.common
                .tracee
                .first_ref
                .get()
                .cast::<crate::trace::TracerRefs>()
                .drop_in_place()
        };
    }
}

/// A `struct _erl_drv_port` field that lives in the port's `ErtsPTabElementCommon` and is
/// protected by `prt->lock` (`ERTS_P_LINKS`, `ERTS_P_LT_MONITORS`, `ERTS_P_MONITORS`,
/// `common.tracee.first_ref`).
// Port of erts/emulator/beam/erl_port.h (struct _erl_drv_port, "Protected by port lock"),
// OTP-29.1.1.
pub(crate) struct PortField<'a, T> {
    ptr: *mut T,
    _port: std::marker::PhantomData<&'a Port>,
}

impl<T> PortField<'_, T> {
    /// # Safety
    /// `ptr` is the live field of the port that lends this view.
    unsafe fn new(ptr: *mut T) -> Self {
        Self {
            ptr,
            _port: std::marker::PhantomData,
        }
    }

    /// Run `f` on the field of `port`, whose lock this thread holds
    /// (`ERTS_LC_ASSERT(erts_lc_is_port_locked(prt))`).
    pub(crate) fn with<R>(&self, port: &Port, f: impl FnOnce(&mut T) -> R) -> R {
        self.with_lc(port.lock().is_locked(), f)
    }

    /// Run `f` on the field when the lock checker's `locked` holds for its protecting lock
    /// (`prt->lock`, or the port data lock).
    pub(crate) fn with_lc<R>(&self, locked: bool, f: impl FnOnce(&mut T) -> R) -> R {
        debug_assert!(locked, "port field accessed without its lock");
        // SAFETY: the port lock serializes all accesses of this field, and `f` is the only
        // one running.
        f(unsafe { &mut *self.ptr })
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
    /// `ErtsXPortsList.port`: a plain `Port *`; the child's lock, held by the creator's
    /// thread, keeps it from being terminated until `erts_port_handle_xports` releases it.
    port: NonNull<Port>,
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

/// A port that `erts_open_driver` returns locked by its creator: `create_port` locks `prt->lock`
/// and the opener holds it until `erts_port_release`, which dropping this does.
// Port of erts/emulator/beam/io.c (create_port, erts_open_driver) and erl_port.h
// (erts_port_release), OTP-29.1.1.
#[must_use]
pub(crate) struct LockedPort(NonNull<Port>);

impl LockedPort {
    /// `erts_port_lock` on a port that is not yet published, as `create_port` does. Like `Port *`
    /// in erts, it holds no reference: the table's reference keeps the port until a later op
    /// after thread progress, which the opener's thread does not pass meanwhile.
    pub(crate) fn new(port: &NewPort) -> Self {
        std::mem::forget(port.lock().lock());
        Self(port.0)
    }
}

impl std::ops::Deref for LockedPort {
    type Target = Port;

    fn deref(&self) -> &Port {
        // SAFETY: see `new`: the table's reference outlives the opener's lock.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for LockedPort {
    /// `erts_port_release`: the opener unlocks on the thread that locked.
    fn drop(&mut self) {
        // SAFETY: `new` locked this mutex on the opener's thread and forgot the guard; the BIF
        // runs to its end on that thread.
        unsafe { self.lock().unlock() };
    }
}

/// A `struct _erl_drv_port` field protected by `prt->lock` (`ERTS_P_LINKS`, `ERTS_P_MONITORS`,
/// `ERTS_P_LT_MONITORS`, `common.tracee`, `async_open_port`, `linebuf`, `common.u.alive.reg`).
// Port of erts/emulator/beam/erl_port.h (struct _erl_drv_port, "Protected by port lock"),
// OTP-29.1.1.
pub(crate) struct PortLocked<T> {
    value: UnsafeCell<T>,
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
        #[cfg(debug_assertions)]
        assert!(
            !self
                .borrowed
                .swap(true, std::sync::atomic::Ordering::Relaxed),
            "nested access of a port-locked field"
        );
        PortLockedMut {
            #[cfg(debug_assertions)]
            field: self,
            ptr: self.value.get(),
            _field: std::marker::PhantomData,
        }
    }

    /// The field's address, for a reader that erts lets read it without the lock (an async
    /// job reading a word its port does not change while the job is pending).
    pub(crate) fn as_ptr(&self) -> *mut T {
        self.value.get()
    }
}

/// An access of a [`PortLocked`] field; the port lock is held while it lives.
pub(crate) struct PortLockedMut<'a, T> {
    #[cfg(debug_assertions)]
    field: &'a PortLocked<T>,
    ptr: *mut T,
    _field: std::marker::PhantomData<&'a PortLocked<T>>,
}

impl<T> std::ops::Deref for PortLockedMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the port lock serializes all accesses of this field and this is its only
        // access (checked in debug builds).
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
    let word = port.common.id.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: Port::new and Port::init_id only write tagged Term values.
    unsafe { arinsal_term::Term::from_raw_bits(word) }
}

impl Port {
    /// Publish a port from the creator's driver callback, retaining the child's individual
    /// lock until `erts_port_handle_xports`. `new_element` is `erts_ptab_new_element`: when it
    /// fails the port is freed (`create_port`: `erts_free(ERTS_ALC_T_PORT, prt)`); `publish`
    /// runs with the new identifier.
    ///
    /// # Safety
    /// The caller holds the creator's lock, the child has the same driver as the creator and
    /// is not used after a `None` from `new_element`.
    // Port of erts/emulator/beam/io.c:781 (driver_create_port), OTP-29.1.1.
    pub(crate) unsafe fn publish_created_port(
        &self,
        port: &NewPort,
        new_element: impl FnOnce() -> Option<arinsal_term::Term>,
        publish: impl FnOnce(arinsal_term::Term) -> Option<PortRef>,
    ) -> Option<PortRef> {
        let guard = port.lock.as_ref().map(|lock| lock.as_ref().lock());
        let Some(id) = new_element() else {
            drop(guard);
            // The caller does not use the port after a failed `new_element`.
            NewPort(port.0).free_unpublished();
            return None;
        };
        let published = publish(id)?;
        if let Some(guard) = guard {
            // SAFETY: this callback holds the creator's mutex exclusively.
            let list = unsafe { &mut *self.xports.0.get() };
            *list = Some(xports_list_alloc(XPort {
                port: NonNull::from(&**port),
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
            // SAFETY: the child's lock, taken by `publish_created_port` on this thread, is
            // still held, so nothing has terminated or released the port.
            let port = unsafe { port.as_ref() };
            reds += port.erts_port_handle_xports();
            if port.closing() && port.queue_len() == 0 {
                crate::port::io::terminate_port(port);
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
    // erl_ptab.h (erts_ptab_atmc_inc_refc): the caller borrows a live port, so the count is
    // above zero during the increment.
    let before = port
        .common
        .refc
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    debug_assert!(before > 0);
    PortRef(NonNull::from(port))
}

/// A counted reference to a port: one count of `prt->common.refc`
/// (`erts_port_inc_refc` / `erts_port_dec_refc`). The last drop frees the port
/// (`erts_port_free`).
// Port of erts/emulator/beam/erl_port.h (erts_port_inc_refc, erts_port_dec_refc) and
// erl_ptab.h (erts_ptab_atmc_inc_refc, erts_ptab_atmc_dec_test_refc), OTP-29.1.1.
pub struct PortRef(NonNull<Port>);

// SAFETY: a Port is shared between threads (its fields are atomics or locked) and lives until
// the last PortRef drops.
unsafe impl Send for PortRef {}
// SAFETY: as Send; a PortRef only hands out `&Port`.
unsafe impl Sync for PortRef {}

/// `Port *prt` of `create_port`: allocated (`erts_alloc(ERTS_ALC_T_PORT)`), and holding no
/// reference. `erts_ptab_new_element` sets the table's `refc` 1 when the port is published; the
/// creator keeps using the pointer under the port lock, as erts does.
// Port of erts/emulator/beam/io.c:352 (create_port), OTP-29.1.1.
pub(crate) struct NewPort(NonNull<Port>);

impl NewPort {
    /// `erts_alloc_fnf(ERTS_ALC_T_PORT, size)` and the initialization of the block; `None`
    /// when the allocation fails (`create_port` returns NULL with `*enop = ENOMEM`).
    pub(crate) fn new(port: Port) -> Option<Self> {
        const { assert!(std::mem::align_of::<Port>() <= std::mem::align_of::<u64>()) };
        let block = erts_alloc_fnf(ErtsAlcType::PORT, std::mem::size_of::<Port>()).ok()?;
        let block = block.cast::<Port>();
        // SAFETY: the block is a fresh allocation of the size of a `Port`, aligned to a
        // machine word, which `Port` does not exceed (asserted above).
        unsafe { block.as_ptr().write(port) };
        Some(Self(block))
    }

    /// The address `erts_ptab_new_element` stores in the table slot: the slot owns the
    /// reference that `refc` 1 counts.
    pub(crate) fn as_slot_word(&self) -> *mut () {
        self.0.as_ptr().cast()
    }

    /// `erts_free(ERTS_ALC_T_PORT, prt)` after `erts_ptab_new_element` failed: the port never
    /// had a reference. No lock guard of the port may be alive.
    pub(crate) fn free_unpublished(self) {
        // SAFETY: the port was allocated by `new` and never published, so `self` is the
        // creator's only handle of it.
        unsafe { erts_port_free(self.0) };
    }
}

impl std::ops::Deref for NewPort {
    type Target = Port;
    fn deref(&self) -> &Port {
        // SAFETY: allocated by `new`; freed only by `free_unpublished` or after the table's
        // reference was released.
        unsafe { self.0.as_ref() }
    }
}

/// The memory release of `erts_port_free`: `erts_free(ERTS_ALC_T_PORT, prt)`, after the fields
/// are dropped.
///
/// # Safety
/// `port` came from [`NewPort::new`] and nothing refers to it any more.
// Port of erts/emulator/beam/io.c (erts_port_free), OTP-29.1.1.
unsafe fn erts_port_free(port: NonNull<Port>) {
    // SAFETY: forwarded from the caller: the last holder drops the fields once.
    unsafe { port.as_ptr().drop_in_place() };
    erts_free(ErtsAlcType::PORT, port.cast());
}

impl PortRef {
    /// Hand the count to a raw holder (`erts_port_inc_refc` already done by the caller).
    pub(crate) fn into_raw(self) -> *const Port {
        let ptr = self.0.as_ptr().cast_const();
        std::mem::forget(self);
        ptr
    }

    /// Take back a count handed out by [`PortRef::into_raw`].
    ///
    /// # Safety
    /// `port` must come from `into_raw`, and its count is taken back once.
    pub(crate) unsafe fn from_raw(port: *const Port) -> Self {
        // SAFETY: the caller transfers one count from into_raw, so the port is live.
        Self(unsafe { NonNull::new_unchecked(port.cast_mut()) })
    }

    /// Whether both references name the same port.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.0 == b.0
    }
}

impl Clone for PortRef {
    fn clone(&self) -> Self {
        inc_refc(self)
    }
}

impl Drop for PortRef {
    fn drop(&mut self) {
        // erl_ptab.h (erts_ptab_atmc_dec_test_refc): release ordering, then free on zero.
        let port = self.0;
        // SAFETY: this reference keeps the port live until the decrement below.
        let referred = unsafe { port.as_ref() }
            .common
            .refc
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
        debug_assert!(referred > 0);
        if referred == 1 {
            std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
            // erl_port.h (erts_port_dec_refc) calls erts_port_free (io.c): no reference is
            // left, so no thread can reach the port.
            // SAFETY: the port was allocated by `NewPort::new` and this was its last count.
            unsafe { erts_port_free(port) };
        }
    }
}

impl std::ops::Deref for PortRef {
    type Target = Port;
    fn deref(&self) -> &Port {
        // SAFETY: this reference holds a count, so the port is live.
        unsafe { self.0.as_ref() }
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
