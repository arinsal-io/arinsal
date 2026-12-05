//! Value-only libc operations used by the time and calendar BIFs.
//!
//! Port of erts/emulator/beam/erl_time_sup.c and erts/emulator/sys/unix/sys_time.c, OTP-29.1.1.

use arinsal_alloc::ethread::ErtsMtx;
use libc::{time_t, tm};
use std::cell::UnsafeCell;
use std::pin::Pin;

// Port of erts/emulator/beam/erl_time_sup.c (runtime_prev, init_time), OTP-29.1.1.
#[repr(C, align(64))]
struct RuntimePrev {
    mtx: ErtsMtx,
    times: UnsafeCell<(i64, i64)>,
}

// SAFETY: all access to the samples holds the embedded mutex.
unsafe impl Sync for RuntimePrev {}

static RUNTIME_PREV: RuntimePrev = RuntimePrev {
    mtx: ErtsMtx::new(),
    times: UnsafeCell::new((0, 0)),
};

// Port of erts/emulator/beam/erl_time_sup.c (erts_runtime_elapsed_both), OTP-29.1.1.
pub(super) fn replace_runtime_sample(sample: (i64, i64)) -> (i64, i64) {
    // SAFETY: the initialized mutex has a static address.
    let _held = unsafe { Pin::new_unchecked(&RUNTIME_PREV.mtx) }.lock();
    // SAFETY: the mutex gives this thread exclusive access to both samples.
    unsafe { RUNTIME_PREV.times.get().replace(sample) }
}

// Port of erts/emulator/beam/erl_time_sup.c (erts_runtime_elapsed_both), OTP-29.1.1.
pub(super) fn process_runtime_ms() -> (i64, i64) {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: usage points to writable storage for the rusage returned by getrusage.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            eprintln!(
                "getrusage(RUSAGE_SELF) failed: {}",
                std::io::Error::last_os_error()
            );
            std::process::abort();
        }
        usage.assume_init()
    };
    let millis = |time: libc::timeval| {
        (i128::from(time.tv_sec) * 1_000 + i128::from(time.tv_usec) / 1_000) as i64
    };
    (millis(usage.ru_utime), millis(usage.ru_stime))
}

// Port of erts/emulator/beam/erl_time_sup.c (get_time, get_sys_now), OTP-29.1.1.
pub(super) fn time() -> time_t {
    // SAFETY: a null pointer requests the current wall clock and is permitted by POSIX.
    unsafe { libc::time(std::ptr::null_mut()) }
}

pub(super) fn zero_tm() -> tm {
    // SAFETY: `tm` is a C plain data structure and zero is a valid initialized buffer.
    unsafe { std::mem::zeroed() }
}

// Port of erts/emulator/sys/unix/sys_time.c (sys_localtime_r), OTP-29.1.1.
pub(super) fn localtime(seconds: time_t) -> Option<tm> {
    let mut out = zero_tm();
    // SAFETY: `seconds` and `out` are live, aligned C values for this call.
    (!unsafe { libc::localtime_r(&seconds, &mut out) }.is_null()).then_some(out)
}

// Port of erts/emulator/beam/erl_time_sup.c (univ_to_local, local_to_univ), OTP-29.1.1.
pub(super) fn gmtime(seconds: time_t) -> Option<tm> {
    let mut out = zero_tm();
    // SAFETY: `seconds` and `out` are live, aligned C values for this call.
    (!unsafe { libc::gmtime_r(&seconds, &mut out) }.is_null()).then_some(out)
}

// Port of erts/emulator/beam/erl_time_sup.c (local_to_univ), OTP-29.1.1.
pub(super) fn mktime(value: &mut tm) -> time_t {
    // SAFETY: `value` is initialized and writable; libc normalizes the supplied calendar fields.
    unsafe { libc::mktime(value) }
}

/// Determine whether the current timezone has a daylight transition this year.
// Port of erts/emulator/sys/unix/sys_time.c (sys_init_time, sys_daylight fallback), OTP-29.1.1.
pub(super) fn daylight() -> bool {
    let now = time();
    let Some(mut date) = localtime(now) else {
        return false;
    };
    date.tm_hour = 0;
    date.tm_min = 0;
    date.tm_sec = 0;
    date.tm_mday = 1;
    for month in 0..12 {
        date.tm_mon = month;
        let timestamp = mktime(&mut date);
        if localtime(timestamp).is_some_and(|value| value.tm_isdst != 0) {
            return true;
        }
    }
    false
}
