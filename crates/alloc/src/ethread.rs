//! Port of erts/include/internal/ethr_mutex.h and erts/emulator/beam/erl_threads.h, OTP-29.1.1.

/// The ethread primitives and their thread registration operations.
#[path = "ethread/raw.rs"]
#[allow(unsafe_code)]
pub mod raw;

pub use raw::{
    ETHR_THR_NAME_MAX, ErtsRwMtxStatic, EthrCond, EthrInitData, EthrLateInitData,
    EthrMemoryAllocator, EthrMemoryAllocators, EthrMutex, EthrMutexGuard, EthrRwMutex,
    EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard, EthrThrOpts, ThrFunc, erts_thr_get_main_status, ethr_cond_destroy,
    ethr_cond_wait, ethr_init, ethr_install_exit_handler, ethr_late_init, ethr_mutex_destroy,
    ethr_no_used_tse, ethr_register_thread, ethr_run_exit_handlers__, ethr_rwmutex_destroy,
    ethr_rwmutex_runlock, ethr_rwmutex_rwunlock, ethr_rwmutex_set_reader_group,
    ethr_set_main_thread_status, ethr_sigmask, ethr_thr_create, ethr_thr_exit, ethr_thr_join,
    ethr_tsd_get, ethr_tsd_key_create, ethr_tsd_set,
};

use std::ffi::c_void;
use std::pin::Pin;

/// `erts_tid_t`.
pub type ErtsTid = libc::pthread_t;

pub use arinsal_thr_progress::erl_init::erts_thr_fatal_error;
/// `erts_mtx_t`: the one port lives in the thread-progress crate, below every user.
pub use arinsal_thr_progress::ethread::ErtsMtx;

/// `erts_thr_sigmask`: [`ethr_sigmask`], fatal on failure.
// Port of erts/emulator/beam/erl_threads.h (erts_thr_sigmask), OTP-29.1.1.
pub fn erts_thr_sigmask(how: i32, set: Option<&libc::sigset_t>, oset: Option<&mut libc::sigset_t>) {
    let res = ethr_sigmask(how, set, oset);
    if res != 0 {
        erts_thr_fatal_error(res, "get or set signal mask");
    }
}

/// `erts_thr_create`: [`ethr_thr_create`], fatal on failure.
// Port of erts/emulator/beam/erl_threads.h (erts_thr_create), OTP-29.1.1.
pub fn erts_thr_create(
    tid: &mut ErtsTid,
    func: ThrFunc,
    arg: *mut c_void,
    opts: Option<&EthrThrOpts<'_>>,
) {
    let res = ethr_thr_create(tid, func, arg, opts);
    if res != 0 {
        erts_thr_fatal_error(res, "create thread");
    }
}

/// `erts_thr_init_data_t`.
pub type ErtsThrInitData = EthrInitData;

/// Port of `erts_thr_init` in erl_threads.h, OTP-29.1.1.
pub fn erts_thr_init(id: &ErtsThrInitData) {
    ethr_init(Some(id));
}

/// `erts_thr_late_init_data_t`.
pub type ErtsThrLateInitData = EthrLateInitData;

/// Port of `erts_thr_late_init` in erl_threads.h, OTP-29.1.1.
pub fn erts_thr_late_init(id: &ErtsThrLateInitData) {
    ethr_late_init(id);
}

/// `erts_cnd_t` on pthread builds.
#[repr(transparent)]
pub struct ErtsCnd(raw::EthrCond);

impl Default for ErtsCnd {
    fn default() -> Self {
        Self::new()
    }
}

impl ErtsCnd {
    /// `erts_cnd_init`.
    pub const fn new() -> Self {
        Self(raw::EthrCond::new())
    }

    /// `erts_cnd_wait`. Release the guard's mutex while waiting and reacquire it on return.
    pub fn wait(self: Pin<&Self>, mutex: &mut EthrMutexGuard<'_>) {
        raw::erts_cnd(self).wait(mutex);
    }

    /// `erts_cnd_signal`.
    pub fn signal(self: Pin<&Self>) {
        raw::erts_cnd(self).signal();
    }
}

pub use arinsal_thr_progress::ethread::rwmutex::ErtsRwMtx;
