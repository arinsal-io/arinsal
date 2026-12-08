//! Port of erts/include/internal/ethr_mutex.h and erts/emulator/beam/erl_threads.h, OTP-29.1.1.

/// The ethread primitives and their thread registration operations.
#[path = "ethread/raw.rs"]
#[allow(unsafe_code)]
pub mod raw;

pub use raw::{
    ETHR_THR_NAME_MAX, EthrCond, EthrInitData, EthrMutex, EthrMutexGuard, EthrRwMutex,
    EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard, EthrRwMutexType,
    EthrRwMutexWriteGuard, EthrThrOpts, ThrFunc, erts_thr_get_main_status, ethr_cond_destroy,
    ethr_cond_wait, ethr_init, ethr_install_exit_handler, ethr_late_init, ethr_mutex_destroy,
    ethr_no_used_tse, ethr_register_thread, ethr_run_exit_handlers__, ethr_rwmutex_destroy,
    ethr_rwmutex_runlock, ethr_rwmutex_rwunlock, ethr_rwmutex_set_reader_group,
    ethr_set_main_thread_status, ethr_sigmask, ethr_thr_create, ethr_thr_exit, ethr_thr_join,
    ethr_tsd_get, ethr_tsd_key_create, ethr_tsd_set,
};

use std::ffi::c_void;
use std::io::Write;
use std::pin::Pin;

/// `erts_tid_t`.
pub type ErtsTid = libc::pthread_t;

/// `erts_thr_fatal_error`: report a failed thread-library operation and end the node.
// Port of erts/emulator/beam/erl_init.c (erts_thr_fatal_error), OTP-29.1.1.
pub fn erts_thr_fatal_error(err: i32, what: &str) -> ! {
    let errstr = (err != 0).then(|| std::io::Error::from_raw_os_error(err).to_string());
    // `strerror` text without the " (os error N)" suffix std appends.
    let errstr = errstr.map(|text| match text.rfind(" (os error ") {
        Some(end) => text[..end].to_owned(),
        None => text,
    });
    let slogan = format!(
        "Failed to {what}: {}{}({err})",
        errstr.as_deref().unwrap_or(""),
        if errstr.is_some() { " " } else { "" },
    );
    let mut stderr = std::io::stderr().lock();
    if err == libc::ENOMEM {
        // erts_exit(ERTS_DUMP_EXIT, ...): the slogan, then the crash dump banner
        // (erl_crash_dump.c), then exit(1).
        let _ = write!(
            stderr,
            "{slogan}\n\nCrash dump is being written to: erl_crash.dump...done\n"
        );
        let _ = stderr.flush();
        std::process::exit(1)
    }
    let _ = writeln!(stderr, "{slogan}");
    let _ = stderr.flush();
    std::process::abort()
}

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
