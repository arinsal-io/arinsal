//! Borrowed views of memory a C driver passes to the driver API.
//!
//! Every pointer argument of an `erl_driver.h` function is a promise by the
//! driver that it is valid for the call; these helpers are the only places that
//! turn such pointers into references, so the rest of the crate stays safe code.
// Port of erts/emulator/beam/io.c and erl_io_queue.c, OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;
pub(crate) use arinsal_drv::io::{
    driver_compare_monitors, erts_driver_monitor_to_ref, erts_ref_to_driver_monitor,
};
pub(crate) use raw::{
    cstr, deref, deref_mut, drv_data_alloc, drv_data_free, drv_data_mut, iov_memmove,
    iovec_segments, iovec_send_slice, iovec_with_header, slice, slice_mut, with_dist_iovec, writev,
};
