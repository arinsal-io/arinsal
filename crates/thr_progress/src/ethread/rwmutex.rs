//! Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_t), OTP-29.1.1.

use std::pin::Pin;

#[allow(unsafe_code)]
mod raw;

pub use raw::{
    ErtsRwMtxStatic, EthrRwMutex, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard,
    EthrRwMutexType, EthrRwMutexWriteGuard, PeekTsEvent, R_WAIT, ReaderSlot, UseTsEvent, W_WAIT,
    erts_rwmtx_rlock, erts_rwmtx_runlock, erts_rwmtx_rwlock, erts_rwmtx_rwunlock,
    erts_rwmtx_tryrlock, erts_rwmtx_tryrwlock, erts_thr_get_main_status, ethr_mutex_lib_init,
    ethr_mutex_lib_late_init, ethr_rwmutex_destroy, ethr_rwmutex_runlock, ethr_rwmutex_rwunlock,
    ethr_rwmutex_set_reader_group, ethr_set_main_thread_status, get_ts_event, peek_ts_event,
};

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
