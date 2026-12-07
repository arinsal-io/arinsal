//! The NIF thread API: each `enif_*` is its `erl_drv_*` of erl_drv_thread.c.
// Port of erts/emulator/beam/erl_nif.c (enif_mutex_create .. enif_thread_name), OTP-29.1.1.

use arinsal_drv::erl_drv_thread::{self as drv, ErlDrvThreadFunc};
use std::ffi::{c_char, c_int, c_void};
use std::hint::black_box;

/// `ErlNifMutex`.
pub type ErlNifMutex = drv::ErlDrvMutex;
/// `ErlNifCond`.
pub type ErlNifCond = drv::ErlDrvCond;
/// `ErlNifRWLock`.
pub type ErlNifRWLock = drv::ErlDrvRWLock;
/// `ErlNifTid`.
pub type ErlNifTid = drv::ErlDrvTid;
/// `ErlNifTSDKey`.
pub type ErlNifTSDKey = drv::ErlDrvTSDKey;
/// `ErlNifThreadOpts`.
pub type ErlNifThreadOpts = drv::ErlDrvThreadOpts;

/// `erl_drv_mutex_create`.
#[inline(never)]
pub extern "C" fn enif_mutex_create(name: *mut c_char) -> *mut ErlNifMutex {
    drv::erl_drv_mutex_create(name)
}

/// `erl_drv_mutex_destroy`.
#[inline(never)]
pub extern "C" fn enif_mutex_destroy(mtx: *mut ErlNifMutex) {
    drv::erl_drv_mutex_destroy(mtx);
}

/// `erl_drv_mutex_trylock`.
#[inline(never)]
pub extern "C" fn enif_mutex_trylock(mtx: *mut ErlNifMutex) -> c_int {
    drv::erl_drv_mutex_trylock(mtx)
}

/// `erl_drv_mutex_lock`.
#[inline(never)]
pub extern "C" fn enif_mutex_lock(mtx: *mut ErlNifMutex) {
    drv::erl_drv_mutex_lock(mtx);
}

/// `erl_drv_mutex_unlock`.
#[inline(never)]
pub extern "C" fn enif_mutex_unlock(mtx: *mut ErlNifMutex) {
    drv::erl_drv_mutex_unlock(mtx);
}

/// `erl_drv_mutex_name`.
#[inline(never)]
pub extern "C" fn enif_mutex_name(mtx: *mut ErlNifMutex) -> *mut c_char {
    drv::erl_drv_mutex_name(mtx)
}

/// `erl_drv_cond_create`.
#[inline(never)]
pub extern "C" fn enif_cond_create(name: *mut c_char) -> *mut ErlNifCond {
    drv::erl_drv_cond_create(name)
}

/// `erl_drv_cond_destroy`.
#[inline(never)]
pub extern "C" fn enif_cond_destroy(cnd: *mut ErlNifCond) {
    drv::erl_drv_cond_destroy(cnd);
}

/// `erl_drv_cond_signal`.
#[inline(never)]
pub extern "C" fn enif_cond_signal(cnd: *mut ErlNifCond) {
    drv::erl_drv_cond_signal(cnd);
}

/// `erl_drv_cond_broadcast`.
#[inline(never)]
pub extern "C" fn enif_cond_broadcast(cnd: *mut ErlNifCond) {
    drv::erl_drv_cond_broadcast(cnd);
}

/// `erl_drv_cond_wait`.
#[inline(never)]
pub extern "C" fn enif_cond_wait(cnd: *mut ErlNifCond, mtx: *mut ErlNifMutex) {
    drv::erl_drv_cond_wait(cnd, mtx);
}

/// `erl_drv_cond_name`.
#[inline(never)]
pub extern "C" fn enif_cond_name(cnd: *mut ErlNifCond) -> *mut c_char {
    drv::erl_drv_cond_name(cnd)
}

/// `erl_drv_rwlock_create`.
#[inline(never)]
pub extern "C" fn enif_rwlock_create(name: *mut c_char) -> *mut ErlNifRWLock {
    drv::erl_drv_rwlock_create(name)
}

/// `erl_drv_rwlock_destroy`.
#[inline(never)]
pub extern "C" fn enif_rwlock_destroy(rwlck: *mut ErlNifRWLock) {
    drv::erl_drv_rwlock_destroy(rwlck);
}

/// `erl_drv_rwlock_tryrlock`.
#[inline(never)]
pub extern "C" fn enif_rwlock_tryrlock(rwlck: *mut ErlNifRWLock) -> c_int {
    drv::erl_drv_rwlock_tryrlock(rwlck)
}

/// `erl_drv_rwlock_rlock`.
#[inline(never)]
pub extern "C" fn enif_rwlock_rlock(rwlck: *mut ErlNifRWLock) {
    drv::erl_drv_rwlock_rlock(rwlck);
}

/// `erl_drv_rwlock_runlock`.
#[inline(never)]
pub extern "C" fn enif_rwlock_runlock(rwlck: *mut ErlNifRWLock) {
    drv::erl_drv_rwlock_runlock(rwlck);
}

/// `erl_drv_rwlock_tryrwlock`.
#[inline(never)]
pub extern "C" fn enif_rwlock_tryrwlock(rwlck: *mut ErlNifRWLock) -> c_int {
    drv::erl_drv_rwlock_tryrwlock(rwlck)
}

/// `erl_drv_rwlock_rwlock`.
#[inline(never)]
pub extern "C" fn enif_rwlock_rwlock(rwlck: *mut ErlNifRWLock) {
    drv::erl_drv_rwlock_rwlock(rwlck);
}

/// `erl_drv_rwlock_rwunlock`.
#[inline(never)]
pub extern "C" fn enif_rwlock_rwunlock(rwlck: *mut ErlNifRWLock) {
    drv::erl_drv_rwlock_rwunlock(rwlck);
}

/// `erl_drv_rwlock_name`.
#[inline(never)]
pub extern "C" fn enif_rwlock_name(rwlck: *mut ErlNifRWLock) -> *mut c_char {
    drv::erl_drv_rwlock_name(rwlck)
}

/// `erl_drv_tsd_key_create`.
#[inline(never)]
pub extern "C" fn enif_tsd_key_create(name: *mut c_char, key: *mut ErlNifTSDKey) -> c_int {
    drv::erl_drv_tsd_key_create(name, key)
}

/// `erl_drv_tsd_key_destroy`.
#[inline(never)]
pub extern "C" fn enif_tsd_key_destroy(key: ErlNifTSDKey) {
    drv::erl_drv_tsd_key_destroy(key);
}

/// `erl_drv_tsd_set`.
#[inline(never)]
pub extern "C" fn enif_tsd_set(key: ErlNifTSDKey, data: *mut c_void) {
    drv::erl_drv_tsd_set(key, data);
}

/// `erl_drv_tsd_get`.
#[inline(never)]
pub extern "C" fn enif_tsd_get(key: ErlNifTSDKey) -> *mut c_void {
    drv::erl_drv_tsd_get(key)
}

/// `erl_drv_thread_opts_create`.
#[inline(never)]
pub extern "C" fn enif_thread_opts_create(name: *mut c_char) -> *mut ErlNifThreadOpts {
    drv::erl_drv_thread_opts_create(name)
}

/// `erl_drv_thread_opts_destroy`.
#[inline(never)]
pub extern "C" fn enif_thread_opts_destroy(opts: *mut ErlNifThreadOpts) {
    drv::erl_drv_thread_opts_destroy(opts);
}

/// `erl_drv_thread_create`.
#[inline(never)]
pub extern "C" fn enif_thread_create(
    name: *mut c_char,
    tid: *mut ErlNifTid,
    func: ErlDrvThreadFunc,
    args: *mut c_void,
    opts: *mut ErlNifThreadOpts,
) -> c_int {
    drv::erl_drv_thread_create(name, tid, func, args, opts)
}

/// `erl_drv_thread_self`.
#[inline(never)]
pub extern "C" fn enif_thread_self() -> ErlNifTid {
    drv::erl_drv_thread_self()
}

/// `erl_drv_equal_tids`.
#[inline(never)]
pub extern "C" fn enif_equal_tids(tid1: ErlNifTid, tid2: ErlNifTid) -> c_int {
    drv::erl_drv_equal_tids(tid1, tid2)
}

/// `erl_drv_thread_exit`.
#[inline(never)]
pub extern "C" fn enif_thread_exit(resp: *mut c_void) -> ! {
    drv::erl_drv_thread_exit(resp)
}

/// `erl_drv_thread_join`.
#[inline(never)]
pub extern "C" fn enif_thread_join(tid: ErlNifTid, respp: *mut *mut c_void) -> c_int {
    drv::erl_drv_thread_join(tid, respp)
}

/// `erl_drv_thread_name`.
#[inline(never)]
pub extern "C" fn enif_thread_name(tid: ErlNifTid) -> *mut c_char {
    drv::erl_drv_thread_name(tid)
}

pub(crate) fn retain_exports() {
    black_box(enif_mutex_create as *const ());
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;

    #[unsafe(no_mangle)]
    extern "C" fn enif_mutex_create(a0: *mut c_char) -> *mut ErlNifMutex {
        super::enif_mutex_create(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_mutex_destroy(a0: *mut ErlNifMutex) {
        super::enif_mutex_destroy(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_mutex_trylock(a0: *mut ErlNifMutex) -> c_int {
        super::enif_mutex_trylock(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_mutex_lock(a0: *mut ErlNifMutex) {
        super::enif_mutex_lock(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_mutex_unlock(a0: *mut ErlNifMutex) {
        super::enif_mutex_unlock(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_mutex_name(a0: *mut ErlNifMutex) -> *mut c_char {
        super::enif_mutex_name(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_cond_create(a0: *mut c_char) -> *mut ErlNifCond {
        super::enif_cond_create(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_cond_destroy(a0: *mut ErlNifCond) {
        super::enif_cond_destroy(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_cond_signal(a0: *mut ErlNifCond) {
        super::enif_cond_signal(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_cond_broadcast(a0: *mut ErlNifCond) {
        super::enif_cond_broadcast(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_cond_wait(a0: *mut ErlNifCond, a1: *mut ErlNifMutex) {
        super::enif_cond_wait(a0, a1);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_cond_name(a0: *mut ErlNifCond) -> *mut c_char {
        super::enif_cond_name(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_create(a0: *mut c_char) -> *mut ErlNifRWLock {
        super::enif_rwlock_create(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_destroy(a0: *mut ErlNifRWLock) {
        super::enif_rwlock_destroy(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_tryrlock(a0: *mut ErlNifRWLock) -> c_int {
        super::enif_rwlock_tryrlock(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_rlock(a0: *mut ErlNifRWLock) {
        super::enif_rwlock_rlock(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_runlock(a0: *mut ErlNifRWLock) {
        super::enif_rwlock_runlock(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_tryrwlock(a0: *mut ErlNifRWLock) -> c_int {
        super::enif_rwlock_tryrwlock(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_rwlock(a0: *mut ErlNifRWLock) {
        super::enif_rwlock_rwlock(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_rwunlock(a0: *mut ErlNifRWLock) {
        super::enif_rwlock_rwunlock(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_rwlock_name(a0: *mut ErlNifRWLock) -> *mut c_char {
        super::enif_rwlock_name(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_tsd_key_create(a0: *mut c_char, a1: *mut ErlNifTSDKey) -> c_int {
        super::enif_tsd_key_create(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_tsd_key_destroy(a0: ErlNifTSDKey) {
        super::enif_tsd_key_destroy(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_tsd_set(a0: ErlNifTSDKey, a1: *mut c_void) {
        super::enif_tsd_set(a0, a1);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_tsd_get(a0: ErlNifTSDKey) -> *mut c_void {
        super::enif_tsd_get(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_thread_opts_create(a0: *mut c_char) -> *mut ErlNifThreadOpts {
        super::enif_thread_opts_create(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_thread_opts_destroy(a0: *mut ErlNifThreadOpts) {
        super::enif_thread_opts_destroy(a0);
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_thread_create(
        a0: *mut c_char,
        a1: *mut ErlNifTid,
        a2: ErlDrvThreadFunc,
        a3: *mut c_void,
        a4: *mut ErlNifThreadOpts,
    ) -> c_int {
        super::enif_thread_create(a0, a1, a2, a3, a4)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_thread_self() -> ErlNifTid {
        super::enif_thread_self()
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_equal_tids(a0: ErlNifTid, a1: ErlNifTid) -> c_int {
        super::enif_equal_tids(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_thread_exit(a0: *mut c_void) {
        super::enif_thread_exit(a0)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_thread_join(a0: ErlNifTid, a1: *mut *mut c_void) -> c_int {
        super::enif_thread_join(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_thread_name(a0: ErlNifTid) -> *mut c_char {
        super::enif_thread_name(a0)
    }
}
