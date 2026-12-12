//! The async write of the fd driver: `fd_async` on an async thread over the driver data that
//! `driver_async` hands it as `async_data`.
//!
//! Port of erts/emulator/sys/unix/sys_drivers.c (`fd_async`, `fd_ready_async`), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use std::ffi::c_void;
use std::mem::{MaybeUninit, size_of_val};

use crate::drv::{Port, driver_async, mem};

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
    let (iov, count) = port.driver_peekq();
    let iov = mem::slice(iov, (count as usize).min(MAXIOV));
    let (res, err) = match erts_alloc_fnf(ErtsAlcType::SYS_WRITE_BUF, size_of_val(iov)) {
        Err(_) => {
            drop(pdl);
            (-1, libc::ENOMEM)
        }
        Ok(block) => {
            let dst = mem::slice_mut(block.as_ptr().cast::<MaybeUninit<_>>(), iov.len());
            let iov = dst.write_copy_of_slice(iov);
            drop(pdl);
            let result = loop {
                let res = mem::writev(fd, iov);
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
            };
            erts_free(ErtsAlcType::SYS_WRITE_BUF, block);
            result
        }
    };

    blocking.set_result(res, err);
}

/// `driver_async(port, &dd->blocking->pkey, fd_async, dd, NULL)`.
// Port of erts/emulator/sys/unix/sys_drivers.c:1123 (outputv) and :1563 (fd_ready_async),
// OTP-29.1.1.
pub(crate) fn submit(port: Port, dd: SysDriverData) {
    let blocking = dd.blocking().expect("fd async has blocking state");
    blocking.with_key(|pkey| {
        driver_async(port, Some(pkey), fd_async, dd.drv_data(), None);
    });
}
