//! Port of erts/emulator/nifs/unix/unix_prim_file.c (efile_writev, efile_pwritev), OTP-29.1.1.

use std::io::IoSlice;
use std::os::fd::AsFd;

use rustix::io::Errno;

/// erts/emulator/nifs/unix/unix_prim_file.c:48, OTP-29.1.1.
const FALLBACK_RW_LENGTH: usize = (1 << 31) - 1;

/// Write the whole iovec at the file position; `Err` carries the errno.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:343-391 (efile_writev), OTP-29.1.1.
// `IoSlice::advance_slices` is shift_iov (unix_prim_file.c:270-290) and rustix caps the
// count at IOV_MAX.
pub(crate) fn efile_writev(fd: impl AsFd, mut iov: &mut [IoSlice<'_>]) -> Result<u64, i32> {
    let fd = fd.as_fd();
    let mut bytes_written: u64 = 0;
    let mut result: Result<usize, Errno>;
    loop {
        if iov.is_empty() {
            result = Ok(0);
            break;
        }
        result = rustix::io::writev(fd, iov);
        // Fall back to using write(2) if writev(2) reports that the combined size of iov
        // is greater than SSIZE_T_MAX.
        if result == Err(Errno::INVAL) {
            result = rustix::io::write(fd, &iov[0]);
            // Some OSs (e.g. macOS) do not allow writes greater than 2 GB, so if we get
            // EINVAL in the fallback, we try with a smaller length.
            if result == Err(Errno::INVAL) && iov[0].len() > FALLBACK_RW_LENGTH {
                result = rustix::io::write(fd, &iov[0][..FALLBACK_RW_LENGTH]);
            }
        }
        match result {
            Ok(0) => break,
            Ok(written) => {
                IoSlice::advance_slices(&mut iov, written);
                bytes_written += written as u64;
            }
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
    result
        .map(|_| bytes_written)
        .map_err(|errno| errno.raw_os_error())
}

/// Write the whole iovec at `offset`; `Err` carries the errno.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:452-506 (efile_pwritev, HAVE_PWRITEV),
// OTP-29.1.1.
pub(crate) fn efile_pwritev(
    fd: impl AsFd,
    mut offset: u64,
    mut iov: &mut [IoSlice<'_>],
) -> Result<u64, i32> {
    let fd = fd.as_fd();
    let mut bytes_written: u64 = 0;
    let mut result: Result<usize, Errno>;
    loop {
        if iov.is_empty() {
            result = Ok(0);
            break;
        }
        result = rustix::io::pwritev(fd, iov, offset);
        match result {
            Ok(0) => break,
            Ok(written) => {
                IoSlice::advance_slices(&mut iov, written);
                bytes_written += written as u64;
                offset += written as u64;
            }
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
    result
        .map(|_| bytes_written)
        .map_err(|errno| errno.raw_os_error())
}
