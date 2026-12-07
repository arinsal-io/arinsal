//! The port data lock of `driver_pdl_*` and the stolen Darwin main thread. The rest of the
//! driver thread interface is [`arinsal_drv::erl_drv_thread`].
// Port of erts/emulator/beam/io.c (driver_pdl_*) and erl_drv_thread.c
// (erl_drv_steal_main_thread, erl_drv_stolen_main_thread_join), OTP-29.1.1.

use arinsal_drv::erl_drv_thread::{ErlDrvThreadFunc, ErlDrvThreadOpts, ErlDrvTid};
#[cfg(not(target_os = "macos"))]
use arinsal_drv::erl_drv_thread::{erl_drv_thread_create, erl_drv_thread_join};
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex};

use crate::drv::mem;

#[cfg(target_os = "macos")]
mod raw;

#[cfg(target_os = "macos")]
pub(crate) fn darwin_main_thread_init() -> Result<(), c_int> {
    raw::initialize()
}

#[cfg(target_os = "macos")]
pub(crate) fn darwin_main_thread_park() -> ! {
    raw::park();
}

/// A lock that is not tied to the locking thread.
#[derive(Default)]
struct RawMutex {
    held: Mutex<bool>,
    freed: Condvar,
}

impl RawMutex {
    fn lock(&self) {
        let mut held = self.held.lock().unwrap();
        while *held {
            held = self.freed.wait(held).unwrap();
        }
        *held = true;
    }

    fn unlock(&self) {
        *self.held.lock().unwrap() = false;
        self.freed.notify_one();
    }

    fn is_locked(&self) -> bool {
        *self.held.lock().unwrap()
    }
}

/// Port reference count and lock of `driver_pdl_create`.
pub(crate) struct PortDataLock {
    lock: RawMutex,
    refc: std::sync::atomic::AtomicIsize,
    /// `pdl->prt` with the port reference `driver_pdl_create` takes (`erts_port_inc_refc`),
    /// dropped when the lock is destroyed (io.c:6678 pdl_destroy).
    _port: crate::drv::PortRef,
}

/// `driver_pdl_create` lock (`struct erl_drv_port_data_lock`).
pub(crate) fn pdl_new(port: crate::drv::PortRef) -> *mut PortDataLock {
    mem::new_handle(PortDataLock {
        _port: port,
        lock: RawMutex::default(),
        refc: std::sync::atomic::AtomicIsize::new(1),
    })
}

fn pdl<'a>(handle: *mut PortDataLock) -> Option<&'a PortDataLock> {
    mem::deref(handle.cast_const())
}

/// Port of io.c:6731 (driver_pdl_lock): take a reference, then the lock.
pub(crate) fn pdl_lock(handle: *mut PortDataLock) {
    if let Some(pdl) = pdl(handle) {
        pdl.refc.fetch_add(1, Ordering::AcqRel);
        pdl.lock.lock();
    }
}

/// Port of io.c:6741 (driver_pdl_unlock): unlock, then drop the reference.
pub(crate) fn pdl_unlock(handle: *mut PortDataLock) {
    if let Some(pdl) = pdl(handle) {
        pdl.lock.unlock();
        pdl_dec(handle);
    }
}

/// `erts_lc_mtx_is_locked(&pdl->mtx)` of the lock checker: always true without it.
pub(crate) fn pdl_is_locked(handle: *mut PortDataLock) -> bool {
    !cfg!(debug_assertions) || pdl(handle).is_some_and(|pdl| pdl.lock.is_locked())
}

/// A port data lock a native driver created (`dd->blocking->pdl`), as `ErlDrvPDL`.
#[derive(Clone, Copy)]
pub(crate) struct PdlRef(*mut PortDataLock);

// SAFETY: the port keeps the lock alive while it has driver data (`prt->port_data_lock`
// holds a reference until erts_port_free), and the lock itself orders its users.
unsafe impl Send for PdlRef {}
// SAFETY: as for Send.
unsafe impl Sync for PdlRef {}

impl PdlRef {
    pub(crate) fn new(handle: *mut PortDataLock) -> Self {
        Self(handle)
    }

    /// `driver_pdl_lock`; dropping the guard is `driver_pdl_unlock`.
    pub(crate) fn lock(self) -> PdlGuard {
        pdl_lock(self.0);
        PdlGuard(self.0)
    }
}

/// A held `driver_pdl_lock`.
#[must_use]
pub(crate) struct PdlGuard(*mut PortDataLock);

impl Drop for PdlGuard {
    fn drop(&mut self) {
        pdl_unlock(self.0);
    }
}

pub(crate) fn pdl_refc(handle: *mut PortDataLock) -> isize {
    pdl(handle).map_or(0, |pdl| pdl.refc.load(Ordering::Acquire))
}

pub(crate) fn pdl_inc(handle: *mut PortDataLock) -> isize {
    pdl(handle).map_or(0, |pdl| pdl.refc.fetch_add(1, Ordering::AcqRel) + 1)
}

/// Port of io.c:6771 (driver_pdl_dec_refc): the last reference destroys the lock.
pub(crate) fn pdl_dec(handle: *mut PortDataLock) -> isize {
    let Some(pdl) = pdl(handle) else { return 0 };
    let left = pdl.refc.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        mem::free_handle(handle);
    }
    left
}

/// The thread `erl_drv_steal_main_thread` started, joined by `erl_drv_stolen_main_thread_join`.
#[cfg(not(target_os = "macos"))]
static STOLEN: Mutex<usize> = Mutex::new(0);

/// Port of erl_drv_thread.c:750 (erl_drv_steal_main_thread), OTP-29.1.1.
/// Darwin submits the callback to the parked process main thread; other platforms use the
/// existing driver thread implementation because this API's Darwin pipe protocol is unavailable.
pub(crate) fn steal_main_thread(
    name: *mut c_char,
    tid: *mut ErlDrvTid,
    func: ErlDrvThreadFunc,
    arg: *mut c_void,
    opts: *mut ErlDrvThreadOpts,
) -> c_int {
    #[cfg(target_os = "macos")]
    {
        let _ = (name, opts);
        if let Some(out) = mem::deref_mut(tid) {
            *out = std::ptr::null_mut();
        }
        raw::steal(func, arg)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut created: ErlDrvTid = std::ptr::null_mut();
        let status = erl_drv_thread_create(name, &mut created, func, arg, opts);
        if status == 0 {
            *STOLEN.lock().unwrap() = created as usize;
        }
        if let Some(out) = mem::deref_mut(tid) {
            *out = std::ptr::null_mut();
        }
        status
    }
}

/// Port of erl_drv_thread.c:737 (erl_drv_stolen_main_thread_join).
pub(crate) fn stolen_join(_tid: ErlDrvTid, result: *mut *mut c_void) -> c_int {
    #[cfg(target_os = "macos")]
    {
        raw::join(result)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stolen = std::mem::take(&mut *STOLEN.lock().unwrap());
        if stolen == 0 {
            return libc::EINVAL;
        }
        erl_drv_thread_join(stolen as ErlDrvTid, result)
    }
}
