//! The port data lock of `driver_pdl_*` and the stolen Darwin main thread. The rest of the
//! driver thread interface is [`arinsal_drv::erl_drv_thread`].
// Port of erts/emulator/beam/io.c (driver_pdl_*) and erl_drv_thread.c
// (erl_drv_steal_main_thread, erl_drv_stolen_main_thread_join), OTP-29.1.1.

use arinsal_drv::erl_drv_thread::{ErlDrvThreadFunc, ErlDrvThreadOpts, ErlDrvTid};
#[cfg(not(target_os = "macos"))]
use arinsal_drv::erl_drv_thread::{erl_drv_thread_create, erl_drv_thread_join};
use std::ffi::{c_char, c_int, c_void};
#[cfg(not(target_os = "macos"))]
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::drv::mem;

#[allow(unsafe_code)]
mod raw;

pub(crate) use raw::{
    PdlRef, PortDataLock, pdl_dec, pdl_inc, pdl_is_locked, pdl_lock, pdl_new, pdl_refc, pdl_unlock,
};

#[cfg(target_os = "macos")]
pub(crate) fn darwin_main_thread_init() -> Result<(), c_int> {
    raw::initialize()
}

#[cfg(target_os = "macos")]
pub(crate) fn darwin_main_thread_park() -> ! {
    raw::park();
}

/// The thread `erl_drv_steal_main_thread` started, joined by `erl_drv_stolen_main_thread_join`.
#[cfg(not(target_os = "macos"))]
static STOLEN: AtomicUsize = AtomicUsize::new(0);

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
            STOLEN.store(created as usize, Ordering::Release);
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
        let stolen = STOLEN.swap(0, Ordering::AcqRel);
        if stolen == 0 {
            return libc::EINVAL;
        }
        erl_drv_thread_join(stolen as ErlDrvTid, result)
    }
}
