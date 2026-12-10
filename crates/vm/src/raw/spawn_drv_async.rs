//! The async write of the fd driver: `fd_async` on an async thread over the driver data that
//! `driver_async` hands it as `async_data`.
//!
//! Port of erts/emulator/sys/unix/sys_drivers.c (`fd_async`, `fd_ready_async`), OTP-29.1.1.

use std::ffi::c_void;

use crate::drv::Port;

use crate::spawn_drv::{MAXIOV, SysDriverData};

// Port of erts/emulator/sys/unix/sys_drivers.c:1502 (`fd_async`), OTP-29.1.1.
extern "C" fn fd_async(async_data: *mut c_void) {
    let dd = SysDriverData::from_drv_data(async_data);
    let port = dd.port();
    let fd = dd.output_fd();
    let blocking = dd.blocking().expect("fd async has blocking state");

    // sys_drivers.c:1511-1522: driver_peekq and its copy under dd->blocking->pdl. The queued
    // binaries stay referenced until `fd_ready_async` dequeues the bytes written.
    let pdl = blocking.pdl().lock();
    let copied = port.copy_queue_iov(MAXIOV);
    drop(pdl);
    let (res, err) = match copied {
        Err(_) => (-1, libc::ENOMEM),
        Ok(iov) => loop {
            // SAFETY: the copied array has `iov.len()` valid C-layout entries, and each base is
            // backed by a binary still held by the queue until async completion.
            let res = unsafe {
                libc::writev(
                    fd,
                    iov.as_ptr().cast::<libc::iovec>(),
                    iov.len() as libc::c_int,
                )
            };
            if res < 0 {
                let err = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                if err == libc::EINTR {
                    continue;
                }
                break (res, err);
            }
            break (res, 0);
        },
    };

    blocking.set_result(res, err);
}

/// `driver_async(port, &dd->blocking->pkey, fd_async, dd, NULL)`.
// Port of erts/emulator/sys/unix/sys_drivers.c:1123 (outputv) and :1563 (fd_ready_async),
// OTP-29.1.1.
pub(crate) fn submit(port: Port, dd: SysDriverData) {
    let blocking = dd.blocking().expect("fd async has blocking state");
    blocking.with_key(|pkey| port.driver_async(pkey, fd_async, dd.drv_data(), None));
}
