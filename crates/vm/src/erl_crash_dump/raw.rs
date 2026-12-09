//! The libc calls of erl_crash_dump_v: `time` + `ctime` for the header and the thread name of
//! a calling thread that is not a scheduler. Every `unsafe` of the crash dump lives here.
// Port of erts/emulator/beam/erl_crash_dump.c (erl_crash_dump_v: time, ctime) and
// erts/lib_src/pthread/ethread.c (ethr_getname, ethr_self), OTP-29.1.1.

/// `time(&now); ctime(&now)`: the local time line, with its `\n`.
pub(super) fn ctime_now() -> String {
    let mut buf = [0 as libc::c_char; 32];
    // SAFETY: `time(NULL)` only returns the time; `ctime_r` writes at most 26 bytes into the
    // 32-byte buffer and returns it, or null on failure.
    let text = unsafe {
        let now = libc::time(std::ptr::null_mut());
        if libc::ctime_r(&now, buf.as_mut_ptr()).is_null() {
            return String::from("\n");
        }
        std::ffi::CStr::from_ptr(buf.as_ptr())
    };
    text.to_string_lossy().into_owned()
}

/// `erts_thr_getname(erts_thr_self(), buf, MAXPATHLEN)`: the calling thread's name, `None`
/// when `pthread_getname_np` fails.
pub(super) fn erts_thr_getname() -> Option<Vec<u8>> {
    let mut buf = [0 as libc::c_char; libc::PATH_MAX as usize];
    // SAFETY: the buffer is writable for its whole length, which is passed, and the thread is
    // the calling one.
    let rc = unsafe { libc::pthread_getname_np(libc::pthread_self(), buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: on success `pthread_getname_np` stored a NUL-terminated name in `buf`.
    Some(
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_bytes()
            .to_vec(),
    )
}

/// `erts_thr_self()` printed with `%p`.
pub(super) fn erts_thr_self() -> usize {
    // SAFETY: `pthread_self` has no precondition.
    unsafe { libc::pthread_self() as usize }
}
