//! Port of erts/emulator/beam/erl_port_task.c (enqueue_port, pop_port), OTP-29.1.1.

use crate::drv::PortStruct;
use arinsal_term::ptab::{ErtsPTabElementCommon, INVALID_PORT};
use std::mem::MaybeUninit;

/// Static port table element and port lock-busy address.
// Port of erts/emulator/beam/io.c (erts_invalid_port), OTP-29.1.1.
static ERTS_INVALID_PORT: MaybeUninit<PortStruct> = {
    let mut port = MaybeUninit::<PortStruct>::zeroed();
    // SAFETY: this writes the common field without forming a reference to the PortStruct.
    unsafe {
        (&raw mut (*port.as_mut_ptr()).common).write(ErtsPTabElementCommon::invalid(INVALID_PORT));
    }
    port
};

/// `&erts_invalid_port.common` for `erts_ptab_init_table`.
pub(crate) fn invalid_port_common() -> &'static ErtsPTabElementCommon {
    // SAFETY: the static initializes this field and port lookups only read its id.
    unsafe { &(*ERTS_INVALID_PORT.as_ptr()).common }
}

impl Port {
    /// The reserved port table element, compared by address in `erts_pix2port`.
    // Port of erts/emulator/beam/erl_port.h (ERTS_PORT_LOCK_BUSY), OTP-29.1.1.
    pub(crate) const ERTS_PORT_LOCK_BUSY: Self = Self(NonNull::from_ref(&ERTS_INVALID_PORT).cast());

    /// `prt->common.u.alive.reg`, protected by `prt->lock`.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.u.alive.reg), OTP-29.1.1.
    pub(crate) fn reg(&self) -> &std::sync::atomic::AtomicPtr<crate::register::RegProc> {
        // SAFETY: `u.alive` is the live member until the port's release operation is written,
        // after which nothing registers or reads a name; `reg` is a pointer-sized word.
        unsafe {
            std::sync::atomic::AtomicPtr::from_ptr(
                (&raw mut (*self.f_common().alive_ptr()).reg)
                    .cast::<*mut crate::register::RegProc>(),
            )
        }
    }

    /// `ERTS_P_LINKS(prt)`.
    pub(crate) fn links(&self) -> PortField<'_, crate::proc_create::LinkTree> {
        // SAFETY: the field lives in `u.alive`, which the port owns until its release
        // operation is written.
        unsafe { PortField::new((&raw mut (*self.f_common().alive_ptr()).links).cast()) }
    }

    /// `ERTS_P_LT_MONITORS(prt)`.
    pub(crate) fn lt_monitors(&self) -> PortField<'_, crate::proc_create::TargetMonitorList> {
        // SAFETY: as in `links`.
        unsafe { PortField::new((&raw mut (*self.f_common().alive_ptr()).lt_monitors).cast()) }
    }

    /// `ERTS_P_MONITORS(prt)`.
    pub(crate) fn monitors(&self) -> PortField<'_, crate::proc_create::MonitorTree> {
        // SAFETY: as in `links`.
        unsafe { PortField::new((&raw mut (*self.f_common().alive_ptr()).monitors).cast()) }
    }

    /// `prt->common.tracee.first_ref`: the tracer references of the port.
    pub(crate) fn tracee(&self) -> PortField<'_, crate::trace::TracerRefs> {
        // SAFETY: `TracerRefs` is a nullable list head with the layout of the word
        // (asserted next to `Port`), as the process side reads it.
        unsafe { PortField::new(self.f_common().tracee.first_ref.get().cast()) }
    }

    /// `prt->common.tracee.all_trace_flags`: the sum of the references' flags, read without a
    /// lock.
    pub(crate) fn trace_flags(&self) -> &std::sync::atomic::AtomicU32 {
        &self.f_common().tracee.all_trace_flags
    }

    /// `&prt->common.u.release`, used after the port has been removed from the table.
    pub(crate) fn release_op(&self) -> *mut crate::ErtsThrPrgrLaterOp {
        self.f_common().release_ptr().cast()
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
    pub(crate) fn free_tracee(&self) {
        // SAFETY: the last reference is gone, so nothing reads the list.
        unsafe {
            self.f_common()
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
    pub(crate) fn with<R>(&self, port: Port, f: impl FnOnce(&mut T) -> R) -> R {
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
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_thr_progress::InitOnceStatic;
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::ptr::NonNull;

/// `prt->xports`, owned by the creator while its driver callback runs.
// Port of erts/emulator/beam/io.c (driver_create_port, erts_port_handle_xports), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct XPorts(UnsafeCell<Option<NonNull<XPort>>>);

struct XPort {
    /// `ErtsXPortsList.port`: a plain `Port *`; the child's lock, held by the creator's
    /// thread, keeps it from being terminated until `erts_port_handle_xports` releases it.
    port: Port,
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
    #[cfg(debug_assertions)]
    lc: crate::erl_lock_check::ErtsLcMtx,
}

/// An acquisition of `prt->lock`; dropping it is `erts_port_unlock`.
#[must_use]
pub(crate) struct PortLockGuard<'a> {
    #[cfg(debug_assertions)]
    lock: &'a PortMtx,
    _guard: EthrMutexGuard<'a>,
}

impl Drop for PortLockGuard<'_> {
    #[inline(always)]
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
            lc: crate::erl_lock_check::ErtsLcMtx::port(),
        }
    }

    /// `init_driver` initializes the shared mutex with the driver's name.
    // Port of erts/emulator/beam/io.c (init_driver), OTP-29.1.1.
    pub(crate) fn new_driver(_name: arinsal_term::Atom) -> Self {
        Self {
            mtx: ErtsMtx::new(),
            #[cfg(debug_assertions)]
            lc: crate::erl_lock_check::ErtsLcMtx::driver(_name),
        }
    }

    #[inline(always)]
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
    #[inline(always)]
    pub(crate) fn try_lock(self: Pin<&Self>) -> Option<PortLockGuard<'_>> {
        let guard = self.mtx().try_lock()?;
        Some(self.locked(guard))
    }

    #[inline(always)]
    fn locked<'a>(self: Pin<&'a Self>, guard: EthrMutexGuard<'a>) -> PortLockGuard<'a> {
        #[cfg(debug_assertions)]
        crate::erl_lock_check::erts_lc_lock(self.lc.get());
        PortLockGuard {
            #[cfg(debug_assertions)]
            lock: self.get_ref(),
            _guard: guard,
        }
    }

    #[cfg(debug_assertions)]
    fn lc_unlock(&self) {
        crate::erl_lock_check::erts_lc_unlock(
            self.lc.get(),
            "port lock released by another thread",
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
            crate::erl_lock_check::erts_lc_have_locks([self.lc.get()])[0]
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
pub(crate) struct LockedPort(Port);

impl LockedPort {
    /// Keep the lock acquired by `create_port` until `erts_port_release`. Like `Port *` in
    /// erts, it holds no reference: the table's reference keeps the port until a later op
    /// after thread progress, which the opener's thread does not pass meanwhile.
    pub(crate) fn new(port: &NewPort, guard: PortLockGuard<'_>) -> Self {
        std::mem::forget(guard);
        Self(port.0)
    }

    /// The `Port *` whose lock the creator keeps: no `erts_port_release` here; the lock is
    /// released by `erts_port_handle_xports` after the creating callback.
    pub(crate) fn keep_locked(self) -> Port {
        let port = self.0;
        std::mem::forget(self);
        port
    }
}

impl std::ops::Deref for LockedPort {
    type Target = Port;

    fn deref(&self) -> &Port {
        // See `new`: the table's reference outlives the opener's lock.
        &self.0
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

static XPORTS_LIST_PRE: InitOnceStatic<SspaPool> = InitOnceStatic::new();

/// Initialize the scheduler-preferred storage for `ErtsXPortsList`.
// Port of erts/emulator/beam/io.c (init_xports_list_alloc), OTP-29.1.1.
pub fn init_xports_list_alloc(schedulers: usize) {
    let prealloc = 50;
    let pool = SspaPool::new(std::mem::size_of::<XPort>(), prealloc, schedulers)
        .expect("erts_init_io initializes the extra port pool");
    XPORTS_LIST_PRE.init(pool);
}

// Port of erts/emulator/beam/io.c (xports_list_alloc), OTP-29.1.1.
fn xports_list_alloc(node: XPort) -> NonNull<XPort> {
    let scheduler = arinsal_erts_process::erts_get_scheduler_id();
    let pool = XPORTS_LIST_PRE.get();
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
    let pool = XPORTS_LIST_PRE.get();
    if !pool.free(ix, block.cast()) {
        erts_free(ErtsAlcType::XPORTS_LIST, block.cast());
    }
}

// SAFETY: `prt->lock` and `prt->name` point into the port's own block or at the driver's
// lock, which the port's driver reference keeps alive; the other fields are atomics or
// accessed under `prt->lock`.
unsafe impl Send for PortStruct {}
// SAFETY: as Send.
unsafe impl Sync for PortStruct {}

/// `Port *prt`: the address of a port's `ERTS_ALC_T_PORT` block. No `&PortStruct` is ever
/// formed: each field is reached through its own place (`&raw const (*prt).field`), so the
/// fields `prt->lock` protects are written through this pointer while other threads read the
/// atomics of the same port, as C code does through `Port *`.
// Port of erts/emulator/beam/erl_port.h:146 (struct _erl_drv_port, `Port *`), OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Port(NonNull<PortStruct>);

// SAFETY: as `PortStruct`: a port is shared between threads; every field access goes through
// a place projection of an atomic, an immutable field or a field under `prt->lock`.
unsafe impl Send for Port {}
// SAFETY: as Send.
unsafe impl Sync for Port {}

impl Port {
    /// The `Port *` of a live port block.
    ///
    /// # Safety
    /// `ptr` is a port block from [`NewPort::init`] that stays allocated while the handle
    /// is used (a count, the port lock or a thread progress delay keeps it).
    pub(crate) unsafe fn from_ptr(ptr: NonNull<PortStruct>) -> Self {
        Self(ptr)
    }

    /// The block address.
    pub(crate) fn as_ptr(self) -> *mut PortStruct {
        self.0.as_ptr()
    }

    /// `(ErtsPrtSD *) erts_atomic_read_nob(&prt->psd)` with
    /// `ERTS_THR_DATA_DEPENDENCY_READ_MEMORY_BARRIER`: NULL until the first non-NULL set.
    // Port of erts/emulator/beam/erl_port.h (erts_prtsd_get, erts_prtsd_set), OTP-29.1.1.
    fn prtsd(&self, psd: *mut crate::drv::ErtsPrtSD) -> Option<&crate::drv::ErtsPrtSD> {
        // SAFETY: a non-NULL `prt->psd` is this port's `ERTS_ALC_T_PRTSD` block, written once
        // before its address is published and freed only by `terminate_port`, after which
        // the port is not used for port-specific data.
        unsafe { psd.as_ref() }
    }

    /// `erts_prtsd_get(prt, ix)`: read without `prt->lock`.
    // Port of erts/emulator/beam/erl_port.h (erts_prtsd_get), OTP-29.1.1.
    pub(crate) fn erts_prtsd_get(&self, ix: usize) -> *mut std::ffi::c_void {
        match self.prtsd(self.f_psd().load(std::sync::atomic::Ordering::Acquire)) {
            None => std::ptr::null_mut(),
            Some(psd) => psd.data[ix].load(std::sync::atomic::Ordering::Acquire),
        }
    }

    /// `erts_prtsd_set(prt, ix, data)`: the previous value. The first non-NULL value
    /// allocates the `ErtsPrtSD` (`erts_atomic_cmpxchg_mb` against a racing set).
    // Port of erts/emulator/beam/erl_port.h (erts_prtsd_set), OTP-29.1.1.
    pub(crate) fn erts_prtsd_set(
        &self,
        ix: usize,
        data: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void {
        use std::sync::atomic::{AtomicPtr, Ordering};
        let mut psd = self.f_psd().load(Ordering::Acquire);
        if psd.is_null() {
            if data.is_null() {
                return std::ptr::null_mut();
            }
            let new_psd = erts_alloc(
                ErtsAlcType::PRTSD,
                std::mem::size_of::<crate::drv::ErtsPrtSD>(),
            )
            .cast::<crate::drv::ErtsPrtSD>();
            // SAFETY: the fresh block has the size of an `ErtsPrtSD` and the allocator's word
            // alignment; it is initialized before the cmpxchg publishes it.
            unsafe {
                new_psd.as_ptr().write(crate::drv::ErtsPrtSD {
                    data: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
                });
            }
            psd = match self.f_psd().compare_exchange(
                std::ptr::null_mut(),
                new_psd.as_ptr(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => new_psd.as_ptr(),
                Err(psd) => {
                    erts_free(ErtsAlcType::PRTSD, new_psd.cast());
                    psd
                }
            };
        }
        self.prtsd(psd).expect("prt->psd is set").data[ix].swap(data, Ordering::AcqRel)
    }

    /// `ERTS_PORT_SCHED_ID(prt, id)`: the scheduler that last executed the port.
    // Port of erts/emulator/beam/erl_port.h (ERTS_PORT_SCHED_ID), OTP-29.1.1.
    pub(crate) fn erts_port_sched_id(&self, id: usize) -> usize {
        self.erts_prtsd_set(
            crate::drv::ERTS_PRTSD_SCHED_ID,
            std::ptr::without_provenance_mut(id),
        )
        .addr()
    }

    /// `terminate_port`: `erts_free(ERTS_ALC_T_PRTSD, psd)` of a port whose dist entry slot
    /// is already NULL.
    // Port of erts/emulator/beam/io.c:3770-3774 (terminate_port), OTP-29.1.1.
    pub(crate) fn erts_free_prtsd(&self) {
        debug_assert!(
            self.erts_prtsd_get(crate::drv::ERTS_PRTSD_DIST_ENTRY)
                .is_null()
        );
        let psd = self.f_psd().load(std::sync::atomic::Ordering::Relaxed);
        if let Some(psd) = NonNull::new(psd) {
            erts_free(ErtsAlcType::PRTSD, psd.cast());
        }
    }

    /// `port->async_open_port = erts_alloc(ERTS_ALC_T_PRTSD, ...)` filled with the opener and
    /// its reply reference. The caller holds `prt->lock`.
    // Port of erts/emulator/beam/erl_bif_port.c (erts_internal_open_port_2), OTP-29.1.1.
    pub(crate) fn set_async_open_port(&self, to: crate::Pid, r#ref: [u32; 3]) {
        let block = erts_alloc(
            ErtsAlcType::PRTSD,
            std::mem::size_of::<crate::drv::AsyncOpenPort>(),
        )
        .cast::<crate::drv::AsyncOpenPort>();
        // SAFETY: the fresh block has the size of an `AsyncOpenPort` and word alignment.
        unsafe {
            block
                .as_ptr()
                .write(crate::drv::AsyncOpenPort { to, r#ref })
        };
        self.locked_async_open_port(self.lock().is_locked(), |field| {
            debug_assert!(field.is_null());
            *field = block.as_ptr();
        });
    }

    /// `port->async_open_port != NULL`. The caller holds `prt->lock`.
    pub(crate) fn has_async_open_port(&self) -> bool {
        self.locked_async_open_port(self.lock().is_locked(), |field| !field.is_null())
    }

    /// The opener and reference of `port->async_open_port`, then
    /// `erts_free(ERTS_ALC_T_PRTSD, port->async_open_port); port->async_open_port = NULL`.
    /// The caller holds `prt->lock`.
    // Port of erts/emulator/beam/io.c (init_ack_send_reply), OTP-29.1.1.
    pub(crate) fn take_async_open_port(&self) -> Option<(crate::Pid, [u32; 3])> {
        let block = self.locked_async_open_port(self.lock().is_locked(), |field| {
            NonNull::new(std::mem::replace(field, std::ptr::null_mut()))
        })?;
        // SAFETY: a non-NULL `async_open_port` is this port's block from
        // `set_async_open_port`, unshared and freed only here or by `erts_port_free`.
        let crate::drv::AsyncOpenPort { to, r#ref } = unsafe { block.as_ptr().read() };
        erts_free(ErtsAlcType::PRTSD, block.cast());
        Some((to, r#ref))
    }

    /// `pp->sched.taskq.bpq`: the busy port queue in the port's block, `None` when disabled.
    pub(crate) fn bpq(&self) -> Option<&crate::drv::port_task::ErtsPortTaskBusyPortQ> {
        let bpq = self
            .f_sched_bpq()
            .load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: a non-null `bpq` points into this port's block (`NewPort::init`), freed
        // with the port.
        unsafe { bpq.as_ref() }
    }

    /// `initq(prt)` while the creating thread owns the port lock.
    // Port of erts/emulator/beam/io.c (initq), OTP-29.1.1.
    pub(crate) fn initq(&self) {
        debug_assert!(self.lock().is_locked());
        // SAFETY: create_port has published INITIALIZING and holds the port lock. The
        // queue is written once, at its final address, before other threads can use it.
        unsafe {
            crate::drv::ErtsIOQueue::init(&mut (*self.0.as_ptr()).queue, ErtsAlcType::IOQ, true);
        }
    }

    /// `erts_ioq_*` on `prt->ioq`, while this thread holds its lock (the port data lock,
    /// or `prt->lock`).
    // Port of erts/emulator/beam/io.c (drvport2ioq, initq), OTP-29.1.1.
    pub(crate) fn locked_ioq<R>(
        &self,
        locked: bool,
        f: impl FnOnce(Pin<&mut crate::drv::ErtsIOQueue>) -> R,
    ) -> R {
        debug_assert!(locked, "port field accessed without its lock");
        // SAFETY: `initq` initialized `prt->ioq` in place; the block never moves; the lock
        // held by this thread serializes every access, and no reference covers the rest of
        // the port.
        f(unsafe { Pin::new_unchecked((*self.0.as_ptr()).queue.assume_init_mut()) })
    }

    /// Retain the port past the lifetime of the lock or lookup that exposes it.
    // Port of erts/emulator/beam/erl_port.h (erts_port_inc_refc), OTP-29.1.1.
    pub fn arc(&self) -> PortRef {
        inc_refc(*self)
    }

    /// `ERTS_ErlDrvPort2Port(port)`: the live pointer protected by the callback lock or PDL.
    /// A null or `ERTS_INVALID_ERL_DRV_PORT` handle has no port.
    // Port of erts/emulator/beam/erl_port.h (ERTS_ErlDrvPort2Port), OTP-29.1.1.
    pub(crate) fn from_drv_port(handle: crate::drv::DrvPortPtr) -> Option<Self> {
        if handle.addr() == usize::MAX {
            return None;
        }
        NonNull::new(handle.cast::<PortStruct>()).map(Self)
    }
}

/// `prt->field` places of a live [`Port`]: shared references to one field each, never to
/// the whole struct.
macro_rules! port_fields {
    ($($get:ident => $($field:ident).+: $ty:ty;)*) => {
        impl Port {
            $(
                #[inline(always)]
                pub(crate) fn $get(&self) -> &$ty {
                    // SAFETY: the handle names a live port (`Port::from_ptr`); this field is
                    // an atomic, interior mutable, or not written after `create`.
                    unsafe { &*(&raw const (*self.0.as_ptr()).$($field).+) }
                }
            )*
        }
    };
}

/// The plain fields `prt->lock` (or, for `prt->ioq`, the port data lock, and for
/// `prt->suspended`, `sched.mtx`) protects, reached as places: `f` gets the field while this
/// thread holds its lock, as C code writes `prt->field` between lock and unlock.
macro_rules! port_locked_fields {
    ($($get:ident => $($field:ident).+: $ty:ty;)*) => {
        impl Port {
            $(
                #[inline(always)]
                pub(crate) fn $get<R>(&self, locked: bool, f: impl FnOnce(&mut $ty) -> R) -> R {
                    debug_assert!(locked, "port field accessed without its lock");
                    // SAFETY: the handle names a live port; the field's lock, held by this
                    // thread (`locked`, the lock checker), serializes every access of the
                    // field, and no reference covers the rest of the port.
                    f(unsafe { &mut *(&raw mut (*self.0.as_ptr()).$($field).+) })
                }
            )*
        }
    };
}

port_locked_fields! {
    locked_linebuf => linebuf: Option<crate::drv::linebuf::LineBufPtr>;
    locked_caller => caller: arinsal_term::Term;
    locked_reds => reds: i32;
    locked_async_open_port => async_open_port: *mut crate::drv::AsyncOpenPort;
    locked_taskq_local => sched.local: crate::drv::port_task::PortTaskLocal;
    locked_suspended => suspended: crate::drv::port_task::SuspendedProcs;
}

port_fields! {
    f_common => common: arinsal_term::ptab::ErtsPTabElementCommon;
    f_driver => driver: crate::drv::io::DriverPtr;
    f_sched_next => sched.next: PortLink;
    f_sched_flags => sched.flags: std::sync::atomic::AtomicU32;
    f_exec_imm => sched.exec_imm: std::sync::atomic::AtomicBool;
    f_input => sched.input: crate::drv::port_task::raw::InputSlot;
    f_sched_mtx => sched.mtx: crate::drv::port_task::raw::PortSchedMtx;
    f_sched_bpq => sched.bpq: std::sync::atomic::AtomicPtr<crate::drv::port_task::ErtsPortTaskBusyPortQ>;
    f_timeout_task => timeout_task: crate::drv::port_task::ErtsPortTaskHandle;
    f_xports => xports: XPorts;
    f_run_queue => run_queue: crate::drv::ports::PortRunQueue;
    f_connected => connected: std::sync::atomic::AtomicU64;
    f_data => data: crate::port::PortDataCell;
    f_bytes_in => bytes_in: std::sync::atomic::AtomicU64;
    f_bytes_out => bytes_out: std::sync::atomic::AtomicU64;
    f_drv_data => drv_data: std::sync::atomic::AtomicUsize;
    f_os_pid => os_pid: std::sync::atomic::AtomicI64;
    f_state => state: std::sync::atomic::AtomicU32;
    f_control_flags => control_flags: std::sync::atomic::AtomicI32;
    f_pdl => pdl: std::sync::atomic::AtomicUsize;
    f_psd => psd: std::sync::atomic::AtomicPtr<crate::drv::ErtsPrtSD>;
}

impl Port {
    /// `prt->lock`: the driver lock, or the port's own lock in the port's block.
    pub(crate) fn lock(&self) -> Pin<&PortMtx> {
        // SAFETY: `NewPort::init` points `lock` at the driver's pinned lock, alive while the port
        // holds its driver, or at the mutex in the port's block, freed with the port; neither
        // moves.
        unsafe { Pin::new_unchecked((*self.0.as_ptr()).lock.as_ref()) }
    }

    /// The `open_port` name (`prt->name`).
    pub fn command_name(&self) -> &[u8] {
        // SAFETY: `NewPort::init` copied `name_len` bytes to `name`, inside the port's block.
        unsafe {
            let prt = self.0.as_ptr();
            std::slice::from_raw_parts((*prt).name.as_ptr(), (*prt).name_len)
        }
    }
}

/// Read `prt->common.id`, assigned before the table publishes the port.
pub(crate) fn port_id(port: Port) -> arinsal_term::Term {
    let word = port
        .f_common()
        .id
        .load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: Port::new and Port::init_id only write tagged Term values.
    unsafe { arinsal_term::Term::from_raw_bits(word) }
}

impl Port {
    /// Add the locked child to `creator_port->xports` for `erts_port_handle_xports`.
    // Port of erts/emulator/beam/io.c:781 (driver_create_port), OTP-29.1.1.
    pub(crate) fn add_xport(&self, port: LockedPort) {
        debug_assert!(self.lock().is_locked());
        let port = port.keep_locked();
        // SAFETY: this callback holds the creator's mutex exclusively.
        let list = unsafe { &mut *self.f_xports().0.get() };
        *list = Some(xports_list_alloc(XPort {
            port,
            next: list.take(),
        }));
    }

    /// `prt->xports != NULL`, read under the port lock.
    #[inline(always)]
    pub(crate) fn has_xports(&self) -> bool {
        debug_assert!(self.lock().is_locked());
        // SAFETY: the caller holds the port lock, which guards `xports`.
        unsafe { (*self.f_xports().0.get()).is_some() }
    }

    // Port of erts/emulator/beam/io.c:867 (erts_port_handle_xports), OTP-29.1.1.
    #[inline(never)]
    pub(crate) fn erts_port_handle_xports(&self) -> i32 {
        let mut reds = 0;
        loop {
            // SAFETY: every callback epilogue owns the creator's mutex.
            let child = unsafe {
                let list = &mut *self.f_xports().0.get();
                list.take().map(|block| {
                    let child = block.as_ptr().read();
                    *list = child.next;
                    (block, child.port)
                })
            };
            let Some((block, port)) = child else {
                return reds;
            };
            // The child's lock, taken by `publish_created_port` on this thread, is still
            // held, so nothing has terminated or released the port.
            let port = &port;
            if port.has_xports() {
                reds += port.erts_port_handle_xports();
            }
            if port.closing() && port.queue_len() == 0 {
                crate::port::io::terminate_port(*port);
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
pub(crate) fn inc_refc(port: Port) -> PortRef {
    // erl_ptab.h (erts_ptab_atmc_inc_refc): the caller borrows a live port, so the count is
    // above zero during the increment.
    let before = port
        .f_common()
        .refc
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    debug_assert!(before > 0);
    PortRef(port)
}

/// A counted reference to a port: one count of `prt->common.refc`
/// (`erts_port_inc_refc` / `erts_port_dec_refc`). The last drop frees the port
/// (`erts_port_free`).
// Port of erts/emulator/beam/erl_port.h (erts_port_inc_refc, erts_port_dec_refc) and
// erl_ptab.h (erts_ptab_atmc_inc_refc, erts_ptab_atmc_dec_test_refc), OTP-29.1.1.
pub struct PortRef(Port);

// SAFETY: a Port is shared between threads (its fields are atomics or locked) and lives until
// the last PortRef drops.
unsafe impl Send for PortRef {}
// SAFETY: as Send; a PortRef only hands out `&Port`.
unsafe impl Sync for PortRef {}

/// `Port *prt` of `create_port`: allocated (`erts_alloc(ERTS_ALC_T_PORT)`), and holding no
/// reference. `erts_ptab_new_element` sets the table's `refc` 1 when the port is published; the
/// creator keeps using the pointer under the port lock, as erts does.
// Port of erts/emulator/beam/io.c:291 (create_port), OTP-29.1.1.
pub(crate) struct NewPort(Port);

/// `ERTS_ALC_DATA_ALIGN_SIZE(sizeof(ErtsPortTaskBusyPortQ))`.
pub(crate) const BPQ_SIZE: usize =
    std::mem::size_of::<crate::drv::port_task::ErtsPortTaskBusyPortQ>()
        .next_multiple_of(std::mem::align_of::<u64>());

/// `ERTS_ALC_DATA_ALIGN_SIZE(sizeof(Port))`: the offset of what follows the struct.
pub(crate) const PORT_SIZE: usize =
    std::mem::size_of::<PortStruct>().next_multiple_of(std::mem::align_of::<u64>());

/// `sizeof(erts_mtx_t)` of the port-specific lock placed after the busy port queue.
pub(crate) const PORT_MTX_SIZE: usize = std::mem::size_of::<PortMtx>();

const _: () = {
    assert!(std::mem::align_of::<PortStruct>() <= std::mem::align_of::<u64>());
    assert!(std::mem::align_of::<PortMtx>() <= std::mem::align_of::<u64>());
    assert!(PORT_MTX_SIZE.is_multiple_of(std::mem::align_of::<u64>()));
};

/// `p = erts_alloc_fnf(ERTS_ALC_T_PORT, size)` of `create_port`: the fresh block that
/// [`NewPort::init`] carves into the port, its busy port queue, lock and name.
// Port of erts/emulator/beam/io.c:291 (create_port), OTP-29.1.1.
pub(crate) struct PortBlock {
    p: NonNull<u8>,
    size: usize,
}

impl PortBlock {
    /// `erts_alloc_fnf(ERTS_ALC_T_PORT, size)`; `None` is its NULL.
    pub(crate) fn alloc_fnf(size: usize) -> Option<Self> {
        let p = erts_alloc_fnf(ErtsAlcType::PORT, size).ok()?;
        Some(Self { p, size })
    }
}

impl NewPort {
    /// Carve `block` as `create_port` does: the port struct, then `busy_port_queue_size`
    /// bytes of `ErtsPortTaskBusyPortQ` (none when 0), then the port's own `erts_mtx_t` when
    /// `driver_lock` is `None`, then the NUL-terminated `name`. `prt->lock` is `driver_lock`
    /// or the mutex in the block; the fields get their `create_port` values.
    // Port of erts/emulator/beam/io.c:291 (create_port: busy_port_queue, prt->lock,
    // prt->name and the field init), OTP-29.1.1.
    pub(crate) fn init(
        block: PortBlock,
        busy_port_queue_size: usize,
        driver_lock: Option<NonNull<PortMtx>>,
        name: &[u8],
        driver: crate::drv::io::DriverPtr,
        pid: crate::Pid,
    ) -> Self {
        let lock_size = if driver_lock.is_none() {
            PORT_MTX_SIZE
        } else {
            0
        };
        assert!(busy_port_queue_size == 0 || busy_port_queue_size == BPQ_SIZE);
        assert_eq!(
            block.size,
            PORT_SIZE + busy_port_queue_size + lock_size + name.len() + 1
        );
        // SAFETY: `block.size` bytes from `block.p` are the fresh ERTS_ALC_T_PORT block, aligned
        // to a machine word and laid out as checked above: the word-aligned struct, the busy
        // port queue, the lock, then the name, each written once before the port is published.
        let port = unsafe {
            let mut p = block.p.as_ptr().add(PORT_SIZE);
            let busy_port_queue = if busy_port_queue_size == 0 {
                std::ptr::null_mut()
            } else {
                let busy_port_queue = p.cast::<crate::drv::port_task::ErtsPortTaskBusyPortQ>();
                busy_port_queue.write(crate::drv::port_task::ErtsPortTaskBusyPortQ::new());
                p = p.add(busy_port_queue_size);
                busy_port_queue
            };
            let lock = match driver_lock {
                Some(driver_lock) => driver_lock,
                None => {
                    let lock = p.cast::<PortMtx>();
                    lock.write(PortMtx::new());
                    p = p.add(PORT_MTX_SIZE);
                    NonNull::new_unchecked(lock)
                }
            };
            std::ptr::copy_nonoverlapping(name.as_ptr(), p, name.len());
            p.add(name.len()).write(0);
            let prt = block.p.cast::<PortStruct>();
            prt.write(PortStruct::new(
                driver,
                lock,
                busy_port_queue,
                (NonNull::new_unchecked(p), name.len()),
                pid,
            ));
            Port(prt)
        };
        Self(port)
    }

    /// Initialize and acquire an individual port lock, and name the port's `sched.mtx`, once
    /// its table ID is known.
    // Port of erts/emulator/beam/io.c:241 (port_init_instr), OTP-29.1.1.
    pub(crate) fn port_init_instr(&self, id: arinsal_term::Term) -> Option<PortLockGuard<'_>> {
        // !prt->drv_ptr->lock: the state flags are set only when create_port returns.
        let guard = self.f_driver().lock.is_none().then(|| {
            let lock = self.lock();
            #[cfg(debug_assertions)]
            lock.lc.init_port(id);
            lock.lock()
        });
        // erts_port_task_init_sched(&prt->sched, id).
        self.f_sched_mtx().init_instr(id);
        guard
    }

    /// `&prt->common`, the element address `erts_ptab_new_element` stores in the table slot:
    /// the slot owns the reference that `refc` 1 counts.
    pub(crate) fn as_common_ptr(&self) -> *mut arinsal_term::ptab::ErtsPTabElementCommon {
        const { assert!(std::mem::offset_of!(PortStruct, common) == 0) };
        self.0.as_ptr().cast()
    }

    /// `erts_free(ERTS_ALC_T_PORT, prt)` after `erts_ptab_new_element` failed: the port never
    /// had a reference. No lock guard of the port may be alive.
    // Port of erts/emulator/beam/io.c (port_init_instr_abort, create_port), OTP-29.1.1.
    pub(crate) fn free_unpublished(self) {
        let port = self.0;
        let prt = port.as_ptr();
        // SAFETY: the unpublished port is exclusively owned by its creator and unlocked.
        unsafe {
            // port_init_instr_abort: !prt->drv_ptr->lock.
            if port.f_driver().lock.is_none() {
                (*prt).lock.as_ptr().drop_in_place();
            }
            prt.drop_in_place();
        }
        erts_free(ErtsAlcType::PORT, port.0.cast());
    }
}

impl std::ops::Deref for NewPort {
    type Target = Port;
    fn deref(&self) -> &Port {
        // Carved by `init`; freed only by `free_unpublished` or after the table's
        // reference was released.
        &self.0
    }
}

impl PortRef {
    /// Hand the count to a holder of the `Port *` (`erts_port_inc_refc` already done by the
    /// caller); [`PortRef::from_raw`] of `as_ptr()` takes it back.
    pub(crate) fn into_port(self) -> Port {
        let port = self.0;
        std::mem::forget(self);
        port
    }

    /// Take back a count handed out by [`PortRef::into_port`].
    ///
    /// # Safety
    /// `port` must come from `into_port`, and its count is taken back once.
    pub(crate) unsafe fn from_raw(port: *const PortStruct) -> Self {
        // SAFETY: the caller transfers one count from into_raw, so the port is live.
        Self(Port(unsafe { NonNull::new_unchecked(port.cast_mut()) }))
    }

    /// Whether both references name the same port.
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.0 == b.0
    }
}

impl Clone for PortRef {
    fn clone(&self) -> Self {
        inc_refc(**self)
    }
}

impl Drop for PortRef {
    fn drop(&mut self) {
        // erl_ptab.h (erts_ptab_atmc_dec_test_refc): release ordering, then free on zero.
        let port = self.0;
        // This reference keeps the port live until the decrement below.
        let referred = port
            .f_common()
            .refc
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
        debug_assert!(referred > 0);
        if referred == 1 {
            std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
            // erl_port.h (erts_port_dec_refc) calls erts_port_free (io.c): no reference is
            // left, so no thread can reach the port.
            let state = port.f_state().load(std::sync::atomic::Ordering::Relaxed);
            debug_assert!(state & crate::drv::SFLGS_DEAD != 0);
            #[cfg(debug_assertions)]
            debug_assert!(state & crate::drv::SFLG_PORT_DEBUG != 0);
            let driver = port.drv_ptr();
            port.free_tracee();
            let prt = port.as_ptr();
            // io.c (erts_port_free): the reply block of an init ack that never came.
            // SAFETY: no reference is left, so this thread is the port's only user.
            let async_open_port = unsafe { (*prt).async_open_port };
            if let Some(block) = NonNull::new(async_open_port) {
                erts_free(ErtsAlcType::PRTSD, block.cast());
            }
            // SAFETY: the port was allocated by `create_port` (`NewPort::init`) and this was its last count.
            unsafe {
                let lock =
                    (state & crate::drv::SFLG_PORT_SPECIFIC_LOCK != 0).then_some((*prt).lock);
                prt.drop_in_place();
                if let Some(lock) = lock {
                    lock.as_ptr().drop_in_place();
                }
            }
            // Not before here: the driver lock may still be in use by others.
            if let Some(handle) = driver.handle() {
                crate::ddll::erts_ddll_dereference_driver(handle);
            }
            erts_free(ErtsAlcType::PORT, port.0.cast());
        }
    }
}

impl std::ops::Deref for PortRef {
    type Target = Port;
    fn deref(&self) -> &Port {
        // This reference holds a count, so the port is live.
        &self.0
    }
}

/// Release the last halting port before flushing the runtime.
// Port of erts/emulator/beam/io.c:3784 (terminate_port), OTP-29.1.1.
///
/// # Safety
/// The caller owns the port lock and must exit without returning or unwinding to its guard.
pub unsafe fn release_for_exit(port: Port) {
    // SAFETY: The caller owns the lock and will never reach the guard that acquired it.
    unsafe { port.lock().unlock() };
}

/// `Port *` on a run queue. The port's table reference is retained until task cleanup.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub struct PortPtr(Port);

// SAFETY: Port is shared by schedulers. Its task flags and the run-queue mutex govern use.
unsafe impl Send for PortPtr {}

impl PortPtr {
    /// Address of a port whose task scheduler has claimed `IN_RUNQ`.
    ///
    /// # Safety
    /// The table reference must live until the port's task cleanup, and the port must
    /// be enqueued only once for this claim.
    pub unsafe fn scheduled(port: Port) -> Self {
        Self(port)
    }

    /// Access the port while queued, in transit between queues, or executing.
    ///
    /// # Safety
    /// The caller must own the queue link or be the scheduler executing the port and
    /// stay within the current thread progress interval.
    pub unsafe fn as_ref(&self) -> &Port {
        // The caller guarantees that the retained table reference is live.
        &self.0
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
        unsafe { port.as_ref() }.f_sched_next().set(None);
        if let Some(last) = self.last {
            // SAFETY: The tail is linked and cannot reach task cleanup while queued.
            unsafe { last.as_ref() }.f_sched_next().set(Some(port));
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
        self.first = unsafe { port.as_ref() }.f_sched_next().get();
        if self.first.is_none() {
            self.last = None;
        }
        Some(port)
    }
}
