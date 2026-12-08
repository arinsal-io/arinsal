//! The async write of the fd driver: `fd_async` on an async thread over the driver data that
//! `driver_async` hands it as `async_data`.
//!
//! Port of erts/emulator/sys/unix/sys_drivers.c (`fd_async`, `fd_ready_async`), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::ffi::c_void;

use crate::drv::Port;

use crate::spawn_drv::{Blocking, MAXIOV, SysDriverData};

// Port of erts/emulator/sys/unix/sys_drivers.c:1502 (`fd_async`), OTP-29.1.1.
extern "C" fn fd_async(async_data: *mut c_void) {
    // SAFETY: `async_data` is the port's `dd` (sys_drivers.c outputv/fd_ready_async:
    // `driver_async(ix, &dd->blocking->pkey, fd_async, dd, NULL)`). As in C, the async thread
    // reads `dd->port_num`, `dd->blocking` and `dd->ofd->fd` without the port lock: the port
    // does not change them while a write job is pending.
    let (data, fd) = unsafe {
        let data = &*async_data.cast::<SysDriverData>();
        let fd = (*data.dd.as_ptr())
            .ofd()
            .expect("async fd write has an output descriptor")
            .fd;
        (data, fd)
    };
    let port = data.port();

    // sys_drivers.c:1511-1522: driver_peekq and its copy under dd->blocking->pdl. The queued
    // binaries stay referenced until `fd_ready_async` dequeues the bytes written.
    let pdl = data.pdl.map(crate::drv::PdlRef::lock);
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

    let blocking = data.blocking.as_ref().expect("fd async has blocking state");
    let blocking = blocking.get();
    // SAFETY: `async_main` runs `async_invoke` before `async_reply` queues completion; the
    // scheduler reads after the ready queue's enqueue/dequeue hand-off. Inline execution is
    // serialized by the port callback, and `pkey` is a disjoint field from these
    // worker-written values.
    unsafe {
        (*blocking).res = res;
        (*blocking).err = err;
    }
}

/// `driver_async(port, &dd->blocking->pkey, fd_async, dd, NULL)`.
// Port of erts/emulator/sys/unix/sys_drivers.c:1123 (outputv) and :1563 (fd_ready_async),
// OTP-29.1.1.
pub(crate) fn submit(port: &Port, data: &SysDriverData) {
    let async_data = std::ptr::from_ref(data).cast_mut().cast::<c_void>();
    let blocking: &UnsafeCell<Blocking> =
        data.blocking.as_ref().expect("fd async has blocking state");
    // SAFETY: submissions run in serialized port callbacks. The worker can run inline, but it
    // writes only the disjoint `res` and `err` fields while this call borrows `pkey`.
    let pkey = unsafe { &mut (*blocking.get()).pkey };
    port.driver_async(pkey, fd_async, async_data, None);
}

/// `dd->blocking->res`, `dd->blocking->err` in `fd_ready_async`.
// Port of erts/emulator/sys/unix/sys_drivers.c:1536 (`fd_ready_async`), OTP-29.1.1.
pub(crate) fn ready_result(data: &SysDriverData) -> (isize, i32) {
    let blocking = data.blocking.as_ref().expect("fd async has blocking state");
    // SAFETY: `async_main` calls `async_invoke` before `async_reply` queues this job for
    // `call_async_ready`; the ready queue's enqueue/dequeue publishes the plain writes. No
    // next job starts until this completion returns, so this read does not overlap a write.
    let blocking = unsafe { &*blocking.get() };
    (blocking.res, blocking.err)
}
