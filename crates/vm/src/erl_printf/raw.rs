//! Port of erts/lib_src/common/erl_printf.c (erts_write_fd), OTP-29.1.1.

use std::os::fd::RawFd;

/// The file descriptor callback used by `erts_fdprintf` and unbuffered crash dumps.
pub(super) fn erts_write_fd(fd: RawFd, buf: &[u8]) -> libc::c_int {
    let mut len = buf.len();
    while len != 0 {
        // SAFETY: the entire input slice is readable, and len never exceeds its length.
        let size = unsafe { libc::write(fd, buf.as_ptr().cast(), len) };
        if size < 0 {
            let result = super::get_error_result(std::io::Error::last_os_error());
            if result == -libc::EINTR {
                continue;
            }
            return result;
        }
        if size as usize > len {
            return -libc::EIO;
        }
        len -= size as usize;
    }
    buf.len() as libc::c_int
}
