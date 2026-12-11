// Port of erts/emulator/drivers/common/ram_file_drv.c (rfile_start) and
// erts/emulator/sys/unix/sys_drivers.c (driver start callbacks), OTP-29.1.1.

/// Set the thread-local error reported with `ERL_DRV_ERROR_ERRNO`.
pub(crate) fn set_errno(err: i32) {
    // SAFETY: the location belongs to this thread and is writable.
    unsafe { *errno_location() = err };
}

#[cfg(target_os = "linux")]
use libc::__errno_location as errno_location;
#[cfg(target_os = "macos")]
use libc::__error as errno_location;
