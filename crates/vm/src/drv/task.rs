//! Event descriptors for port tasks and driver callbacks.
// Port of erts/emulator/beam/erl_port_task.c and io.c, OTP-29.1.1.

use std::ffi::c_void;

pub(crate) use super::raw::{call1, call2};

/// The `ErlDrvEvent` for descriptor `fd` (`(ErlDrvEvent)(long)fd` in drivers).
pub(crate) fn event_of(fd: i32) -> *mut c_void {
    fd as isize as usize as *mut c_void
}

/// The descriptor behind an `ErlDrvEvent`.
pub(crate) fn fd_of(event: *mut c_void) -> i32 {
    event as usize as isize as i32
}
