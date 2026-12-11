//! The libc calls of erl_crash_dump_v: `time` + `ctime` for the header and the thread name of
//! a calling thread that is not a scheduler. Every `unsafe` of the crash dump lives here.
// Port of erts/emulator/beam/erl_crash_dump.c (erl_crash_dump_v: time, ctime) and
// erts/lib_src/pthread/ethread.c (ethr_getname, ethr_self), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn putc_unlocked(c: libc::c_int, stream: *mut libc::FILE) -> libc::c_int;
    fn fwrite_unlocked(
        ptr: *const libc::c_void,
        size: libc::size_t,
        count: libc::size_t,
        stream: *mut libc::FILE,
    ) -> libc::size_t;
}

/// The `base` writer of `erl_crash_dump_v`; owns either the stream or its fd.
pub(super) struct CrashDumpFile(CrashDumpFileKind);

enum CrashDumpFileKind {
    Buffered(NonNull<libc::FILE>),
    Unbuffered(File),
}

impl CrashDumpFile {
    // Port of erts/emulator/beam/erl_crash_dump.c (erl_crash_dump_v), OTP-29.1.1.
    pub(super) fn new(file: File, buffer_size: usize) -> Self {
        if let Ok(buffer) = erts_alloc_fnf(ErtsAlcType::TMP, buffer_size) {
            // SAFETY: file owns the fd, and buffer is writable for buffer_size bytes.
            // The crash dump owns the allocation until the node exits, as in erts.
            unsafe {
                if let Some(fp) = NonNull::new(libc::fdopen(file.as_raw_fd(), c"w".as_ptr())) {
                    std::mem::forget(file); // Ownership passed to FILE by fdopen.
                    libc::setvbuf(
                        fp.as_ptr(),
                        buffer.as_ptr().cast(),
                        libc::_IOFBF,
                        buffer_size,
                    );
                    return Self(CrashDumpFileKind::Buffered(fp));
                }
            }
        }
        Self(CrashDumpFileKind::Unbuffered(file))
    }

    // Port of erts/lib_src/common/erl_printf.c (erts_write_fp, erts_write_fd), OTP-29.1.1.
    pub(super) fn write(&mut self, buf: &[u8]) -> libc::c_int {
        match &self.0 {
            CrashDumpFileKind::Buffered(fp) => {
                // SAFETY: fp is exclusively owned by this writer, so the unlocked libc
                // operations need no FILE lock. buf is readable for buf.len() bytes.
                let written = unsafe {
                    #[cfg(target_os = "linux")]
                    if buf.len() <= 64 {
                        for &byte in buf {
                            if putc_unlocked(byte.into(), fp.as_ptr()) == libc::EOF {
                                return crate::erl_printf::get_error_result(
                                    std::io::Error::last_os_error(),
                                );
                            }
                        }
                        return buf.len() as libc::c_int;
                    }
                    #[cfg(target_os = "linux")]
                    {
                        fwrite_unlocked(buf.as_ptr().cast(), 1, buf.len(), fp.as_ptr())
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        libc::fwrite(buf.as_ptr().cast(), 1, buf.len(), fp.as_ptr())
                    }
                };
                if written == buf.len() {
                    written as libc::c_int
                } else {
                    crate::erl_printf::get_error_result(std::io::Error::last_os_error())
                }
            }
            CrashDumpFileKind::Unbuffered(file) => {
                crate::erl_printf::ErtsPrintTo::Fd(file.as_raw_fd()).write(buf)
            }
        }
    }
}

impl Drop for CrashDumpFile {
    // Port of erts/emulator/beam/erl_crash_dump.c (close_fp, close_fd), OTP-29.1.1.
    fn drop(&mut self) {
        if let CrashDumpFileKind::Buffered(fp) = self.0 {
            // SAFETY: this writer uniquely owns the open stream and closes it once.
            unsafe { libc::fclose(fp.as_ptr()) };
        }
    }
}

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

/// `erts_thr_self()`.
pub(super) fn erts_thr_self() -> arinsal_alloc::ethread::ErtsTid {
    // SAFETY: `pthread_self` has no precondition.
    unsafe { libc::pthread_self() }
}
