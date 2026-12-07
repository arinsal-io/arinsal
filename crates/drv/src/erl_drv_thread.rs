//! The driver thread interface: `erl_drv_mutex_*`, `erl_drv_cond_*`, `erl_drv_rwlock_*`,
//! `erl_drv_tsd_*` and `erl_drv_thread_*`, over ethread. Drivers reach it through the
//! executable's exports and NIFs through the `enif_*` wrappers of erl_nif.c.
// Port of erts/emulator/beam/erl_drv_thread.c, OTP-29.1.1.
//!
//! Every pointer argument is the C contract of `erl_driver.h`: null or a handle this module
//! returned and the caller has not destroyed.

#[allow(unsafe_code)]
mod raw;

pub use raw::{ErlDrvCond, ErlDrvMutex, ErlDrvRWLock, ErlDrvTid_};

use arinsal_alloc::typed::ErtsAlcType;
use std::ffi::{c_char, c_int, c_void};

/// `ErlDrvTid`.
pub type ErlDrvTid = *mut ErlDrvTid_;
/// `ErlDrvTSDKey`.
pub type ErlDrvTSDKey = c_int;
/// The entry function of a driver or NIF thread.
pub type ErlDrvThreadFunc = extern "C" fn(*mut c_void) -> *mut c_void;

/// `ErlDrvThreadOpts` (erl_drv_nif.h).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ErlDrvThreadOpts {
    /// Stack size in kilo words; negative selects the default.
    pub suggested_stack_size: c_int,
}

// Port of erl_drv_thread.c (fatal_error): an invalid use is fatal.
fn fatal_error(err: c_int, func: &str) -> ! {
    eprintln!("Fatal error in {func}: {} [{err}]", raw::strerror(err));
    std::process::abort()
}

fn require<T>(handle: *mut T, func: &str) -> *mut T {
    if handle.is_null() {
        fatal_error(libc::EINVAL, func);
    }
    handle
}

/// Create the key of the calling thread's `ErlDrvTid` and the TSD key table.
// Port of erl_drv_thread.c (erl_drv_thr_init).
pub fn erl_drv_thr_init() {
    if let Err(res) = raw::thr_init() {
        fatal_error(res, "erl_drv_thr_init()");
    }
}

/// Port of `erl_drv_mutex_create`.
pub fn erl_drv_mutex_create(name: *mut c_char) -> *mut ErlDrvMutex {
    raw::mutex_create(name)
}

/// Port of `erl_drv_mutex_destroy`.
pub fn erl_drv_mutex_destroy(dmtx: *mut ErlDrvMutex) {
    let res = if dmtx.is_null() {
        libc::EINVAL
    } else {
        raw::mutex_destroy(dmtx)
    };
    if res != 0 {
        fatal_error(res, "erl_drv_mutex_destroy()");
    }
    raw::free(ErtsAlcType::DRV_MTX, dmtx);
}

/// Port of `erl_drv_mutex_name`.
pub fn erl_drv_mutex_name(dmtx: *mut ErlDrvMutex) -> *mut c_char {
    raw::mutex_name(dmtx)
}

/// Port of `erl_drv_mutex_trylock`: zero or `EBUSY`.
pub fn erl_drv_mutex_trylock(dmtx: *mut ErlDrvMutex) -> c_int {
    raw::mutex_trylock(require(dmtx, "erl_drv_mutex_trylock()"))
}

/// Port of `erl_drv_mutex_lock`.
pub fn erl_drv_mutex_lock(dmtx: *mut ErlDrvMutex) {
    raw::mutex_lock(require(dmtx, "erl_drv_mutex_lock()"));
}

/// Port of `erl_drv_mutex_unlock`.
pub fn erl_drv_mutex_unlock(dmtx: *mut ErlDrvMutex) {
    raw::mutex_unlock(require(dmtx, "erl_drv_mutex_unlock()"));
}

/// Port of `erl_drv_cond_create`.
pub fn erl_drv_cond_create(name: *mut c_char) -> *mut ErlDrvCond {
    raw::cond_create(name)
}

/// Port of `erl_drv_cond_destroy`.
pub fn erl_drv_cond_destroy(dcnd: *mut ErlDrvCond) {
    let res = if dcnd.is_null() {
        libc::EINVAL
    } else {
        raw::cond_destroy(dcnd)
    };
    if res != 0 {
        fatal_error(res, "erl_drv_cond_destroy()");
    }
    raw::free(ErtsAlcType::DRV_CND, dcnd);
}

/// Port of `erl_drv_cond_name`.
pub fn erl_drv_cond_name(dcnd: *mut ErlDrvCond) -> *mut c_char {
    raw::cond_name(dcnd)
}

/// Port of `erl_drv_cond_signal`.
pub fn erl_drv_cond_signal(dcnd: *mut ErlDrvCond) {
    raw::cond_signal(require(dcnd, "erl_drv_cond_signal()"));
}

/// Port of `erl_drv_cond_broadcast`.
pub fn erl_drv_cond_broadcast(dcnd: *mut ErlDrvCond) {
    raw::cond_broadcast(require(dcnd, "erl_drv_cond_broadcast()"));
}

/// Port of `erl_drv_cond_wait`.
pub fn erl_drv_cond_wait(dcnd: *mut ErlDrvCond, dmtx: *mut ErlDrvMutex) {
    let dcnd = require(dcnd, "erl_drv_cond_wait()");
    let dmtx = require(dmtx, "erl_drv_cond_wait()");
    while raw::cond_wait(dcnd, dmtx) != 0 {}
}

/// Port of `erl_drv_rwlock_create`.
pub fn erl_drv_rwlock_create(name: *mut c_char) -> *mut ErlDrvRWLock {
    raw::rwlock_create(name)
}

/// Port of `erl_drv_rwlock_destroy`.
pub fn erl_drv_rwlock_destroy(drwlck: *mut ErlDrvRWLock) {
    let res = if drwlck.is_null() {
        libc::EINVAL
    } else {
        raw::rwlock_destroy(drwlck)
    };
    if res != 0 {
        fatal_error(res, "erl_drv_rwlock_destroy()");
    }
    raw::free(ErtsAlcType::DRV_RWLCK, drwlck);
}

/// Port of `erl_drv_rwlock_name`.
pub fn erl_drv_rwlock_name(drwlck: *mut ErlDrvRWLock) -> *mut c_char {
    raw::rwlock_name(drwlck)
}

/// Port of `erl_drv_rwlock_tryrlock`: zero or `EBUSY`.
pub fn erl_drv_rwlock_tryrlock(drwlck: *mut ErlDrvRWLock) -> c_int {
    raw::rwlock_tryrlock(require(drwlck, "erl_drv_rwlock_tryrlock()"))
}

/// Port of `erl_drv_rwlock_rlock`.
pub fn erl_drv_rwlock_rlock(drwlck: *mut ErlDrvRWLock) {
    raw::rwlock_rlock(require(drwlck, "erl_drv_rwlock_rlock()"));
}

/// Port of `erl_drv_rwlock_runlock`.
pub fn erl_drv_rwlock_runlock(drwlck: *mut ErlDrvRWLock) {
    raw::rwlock_runlock(require(drwlck, "erl_drv_rwlock_runlock()"));
}

/// Port of `erl_drv_rwlock_tryrwlock`: zero or `EBUSY`.
pub fn erl_drv_rwlock_tryrwlock(drwlck: *mut ErlDrvRWLock) -> c_int {
    raw::rwlock_tryrwlock(require(drwlck, "erl_drv_rwlock_tryrwlock()"))
}

/// Port of `erl_drv_rwlock_rwlock`.
pub fn erl_drv_rwlock_rwlock(drwlck: *mut ErlDrvRWLock) {
    raw::rwlock_rwlock(require(drwlck, "erl_drv_rwlock_rwlock()"));
}

/// Port of `erl_drv_rwlock_rwunlock`.
pub fn erl_drv_rwlock_rwunlock(drwlck: *mut ErlDrvRWLock) {
    raw::rwlock_rwunlock(require(drwlck, "erl_drv_rwlock_rwunlock()"));
}

/// Port of `erl_drv_tsd_key_create`: zero or `ENOMEM`.
pub fn erl_drv_tsd_key_create(name: *mut c_char, key: *mut ErlDrvTSDKey) -> c_int {
    let key = require(key, "erl_drv_tsd_key_create()");
    raw::tsd_key_create(name, key)
}

/// Port of `erl_drv_tsd_key_destroy`.
pub fn erl_drv_tsd_key_destroy(key: ErlDrvTSDKey) {
    if raw::tsd_key_destroy(key).is_err() {
        fatal_error(libc::EINVAL, "erl_drv_tsd_key_destroy()");
    }
}

/// Port of `erl_drv_tsd_set`.
pub fn erl_drv_tsd_set(key: ErlDrvTSDKey, data: *mut c_void) {
    let dtid = erl_drv_thread_self();
    if !raw::tsd_key_used(key) {
        fatal_error(libc::EINVAL, "erl_drv_tsd_set()");
    }
    raw::tsd_set(dtid, key, data);
}

/// Port of `erl_drv_tsd_get`.
pub fn erl_drv_tsd_get(key: ErlDrvTSDKey) -> *mut c_void {
    let dtid = raw::current_tid();
    if !raw::tsd_key_used(key) {
        fatal_error(libc::EINVAL, "erl_drv_tsd_get()");
    }
    raw::tsd_get(dtid, key)
}

/// Port of `erl_drv_thread_opts_create`.
pub fn erl_drv_thread_opts_create(_name: *mut c_char) -> *mut ErlDrvThreadOpts {
    raw::thread_opts_create()
}

/// Port of `erl_drv_thread_opts_destroy`.
pub fn erl_drv_thread_opts_destroy(opts: *mut ErlDrvThreadOpts) {
    raw::free(
        ErtsAlcType::DRV_THR_OPTS,
        require(opts, "erl_drv_thread_opts_destroy()"),
    );
}

/// Port of `erl_drv_thread_create`: zero or the errno.
pub fn erl_drv_thread_create(
    name: *mut c_char,
    tid: *mut ErlDrvTid,
    func: ErlDrvThreadFunc,
    arg: *mut c_void,
    opts: *mut ErlDrvThreadOpts,
) -> c_int {
    raw::thread_create(name, tid, func, arg, opts)
}

/// Port of `erl_drv_thread_name`.
pub fn erl_drv_thread_name(tid: ErlDrvTid) -> *mut c_char {
    raw::thread_name(tid)
}

/// The calling thread's `ErlDrvTid`, made on first use for a thread of another origin.
// Port of erl_drv_thread.c (erl_drv_thread_self).
pub fn erl_drv_thread_self() -> ErlDrvTid {
    let dtid = raw::current_tid();
    if !dtid.is_null() {
        return dtid;
    }
    match raw::foreign_tid() {
        Ok(dtid) => dtid,
        Err(res) => fatal_error(res, "erl_drv_thread_self()"),
    }
}

/// Port of `erl_drv_equal_tids`.
pub fn erl_drv_equal_tids(tid1: ErlDrvTid, tid2: ErlDrvTid) -> c_int {
    let tid1 = require(tid1, "erl_drv_equal_tids()");
    let tid2 = require(tid2, "erl_drv_equal_tids()");
    c_int::from(tid1 == tid2)
}

/// Port of `erl_drv_thread_exit`: only a thread of [`erl_drv_thread_create`] may exit. The
/// callers' frames must have nothing to drop.
pub fn erl_drv_thread_exit(res: *mut c_void) -> ! {
    let dtid = raw::current_tid();
    if !dtid.is_null() && raw::is_drv_thread(dtid) {
        raw::thread_exit(res);
    }
    fatal_error(libc::EACCES, "erl_drv_thread_exit()")
}

/// Port of `erl_drv_thread_join`: zero or the errno.
pub fn erl_drv_thread_join(tid: ErlDrvTid, respp: *mut *mut c_void) -> c_int {
    let tid = require(tid, "erl_drv_thread_join()");
    if !raw::is_drv_thread(tid) {
        return libc::EINVAL;
    }
    let res = raw::thread_join(tid, respp);
    if res == 0 {
        raw::free(ErtsAlcType::DRV_TID, tid);
    }
    res
}
