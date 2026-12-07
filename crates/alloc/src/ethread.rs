//! Port of erts/include/internal/ethr_mutex.h and erts/emulator/beam/erl_threads.h, OTP-29.1.1.

/// The ethread primitives and their thread registration operations.
#[path = "ethread/raw.rs"]
#[allow(unsafe_code)]
pub mod raw;

pub use raw::{
    EthrCond, EthrMutex, EthrMutexGuard, EthrRwMutex, EthrRwMutexLived, EthrRwMutexOptions,
    EthrRwMutexReadGuard, EthrRwMutexType, EthrRwMutexWriteGuard, EthrThrOpts,
    erts_thr_get_main_status, ethr_cond_destroy, ethr_cond_wait, ethr_init,
    ethr_install_exit_handler, ethr_late_init, ethr_mutex_destroy, ethr_no_used_tse,
    ethr_register_thread, ethr_run_exit_handlers__, ethr_rwmutex_destroy, ethr_rwmutex_runlock,
    ethr_rwmutex_rwunlock, ethr_rwmutex_set_reader_group, ethr_set_main_thread_status,
    ethr_thr_create, ethr_thr_exit, ethr_thr_join, ethr_tsd_get, ethr_tsd_key_create, ethr_tsd_set,
};

use std::pin::Pin;

/// Port of `erts_thr_init` in erl_threads.h, OTP-29.1.1.
pub fn erts_thr_init() {
    ethr_init(crate::cpuinfo::cpu_info().configured);
}

/// Port of `erts_thr_late_init` in erl_threads.h, OTP-29.1.1.
pub fn erts_thr_late_init(reader_groups: usize, main_threads: usize) {
    ethr_late_init(
        u16::try_from(reader_groups).expect("reader groups fit the ethread index"),
        u16::try_from(main_threads).expect("main threads fit the ethread index"),
    );
}

/// `erts_mtx_t` without lock instrumentation.
#[repr(transparent)]
pub struct ErtsMtx(EthrMutex);

impl Default for ErtsMtx {
    fn default() -> Self {
        Self::new()
    }
}

impl ErtsMtx {
    /// `erts_mtx_init`.
    pub const fn new() -> Self {
        Self(EthrMutex::new())
    }

    /// `erts_mtx_lock`. Dropping the guard calls `ethr_mutex_unlock`.
    #[inline]
    pub fn lock(self: Pin<&Self>) -> EthrMutexGuard<'_> {
        raw::erts_mtx(self).lock()
    }

    /// `erts_mtx_trylock`.
    #[inline]
    pub fn try_lock(self: Pin<&Self>) -> Option<EthrMutexGuard<'_>> {
        raw::erts_mtx(self).try_lock()
    }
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

/// `erts_rwmtx_t` without lock instrumentation.
#[repr(transparent)]
pub struct ErtsRwMtx(EthrRwMutex);

impl Default for ErtsRwMtx {
    fn default() -> Self {
        Self::new()
    }
}

impl ErtsRwMtx {
    /// `erts_rwmtx_init`.
    pub fn new() -> Self {
        Self::with_options(EthrRwMutexOptions::default())
    }

    /// `erts_rwmtx_init_opt`.
    pub fn with_options(options: EthrRwMutexOptions) -> Self {
        Self(EthrRwMutex::with_options(options))
    }

    /// `erts_rwmtx_size`, the size of the separately allocated reader array.
    pub fn reader_array_size(&self) -> usize {
        self.0.reader_array_size()
    }

    /// `erts_rwmtx_rlock`. Dropping the guard calls `ethr_rwmutex_runlock`.
    pub fn read(self: Pin<&Self>) -> EthrRwMutexReadGuard<'_> {
        raw::erts_rwmtx(self).read()
    }

    /// `erts_rwmtx_tryrlock`.
    pub fn try_read(self: Pin<&Self>) -> Option<EthrRwMutexReadGuard<'_>> {
        raw::erts_rwmtx(self).try_read()
    }

    /// `erts_rwmtx_rwlock`. Dropping the guard calls `ethr_rwmutex_rwunlock`.
    pub fn write(self: Pin<&Self>) -> EthrRwMutexWriteGuard<'_> {
        raw::erts_rwmtx(self).write()
    }

    /// `erts_rwmtx_tryrwlock`.
    pub fn try_write(self: Pin<&Self>) -> Option<EthrRwMutexWriteGuard<'_>> {
        raw::erts_rwmtx(self).try_write()
    }
}
