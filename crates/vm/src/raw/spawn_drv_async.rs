//! Async write state passed through `driver_async` as `async_data`.
//!
//! Port of erts/emulator/sys/unix/sys_drivers.c (`fd_async`, `fd_ready_async`), OTP-29.1.1.

use std::cell::UnsafeCell;
use std::ffi::c_void;

use crate::drv::Port;

use crate::spawn_drv::{Blocking, MAXIOV, SysDriverData};

// SAFETY: the driver data is owned by the port. `pkey` is accessed by serialized port callbacks;
// `res`/`err` are written by one async job and read only after `job.invoke.run` then `async_reply`
// enqueue completion (`crates/vm/src/drv/erl_async.rs`). The ready queue's `ErtsThrQ`
// enqueue/dequeue supplies the hand-off, and a new job starts only after the prior ready callback.
unsafe impl Sync for SysDriverData {}

// Port of erts/emulator/sys/unix/sys_drivers.c:1502 (`fd_async`), OTP-29.1.1.
extern "C" fn invoke_write(async_data: *mut c_void) {
    // SAFETY: `submit` passes the port-owned `SysDriverData`. The async job retains a strong
    // `PortRef` until invocation and completion finish, so both it and its weak handle allocation
    // remain live while the worker reaches the port queue. As sys_drivers.c:1505 (fd_async),
    // `dd->ofd->fd` is read without the port lock: the port does not change its output
    // descriptor while a write job is pending.
    let (data, handle, fd) = unsafe {
        let data = &*async_data.cast::<SysDriverData>();
        let handle = &*data.handle.as_ptr();
        let fd = (*data.dd.as_ptr())
            .ofd()
            .expect("async fd write has an output descriptor")
            .fd;
        (data, handle, fd)
    };
    let port = handle;

    // `driver_peekq` and its copy are protected by the port queue lock. The queued binaries
    // remain referenced until `ready_async` dequeues bytes after this worker returns.
    // sys_drivers.c:1511-1522: driver_peekq and its copy under dd->blocking->pdl.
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
    // scheduler reads after the ready queue's enqueue/dequeue hand-off. Inline execution is serialized by the
    // port callback, and `pkey` is a disjoint field from these worker-written values.
    unsafe {
        (*blocking).res = res;
        (*blocking).err = err;
    }
}

/// Submit `fd_async` with the port's driver data as `async_data` and no free callback.
// Port of erts/emulator/beam/erl_async.c:541 (`driver_async`), OTP-29.1.1.
pub(crate) fn submit(port: &Port, data: &SysDriverData) {
    let async_data = std::ptr::from_ref(data).cast_mut().cast::<c_void>();
    let blocking: &UnsafeCell<Blocking> =
        data.blocking.as_ref().expect("fd async has blocking state");
    // SAFETY: submissions run in serialized port callbacks. The worker can run inline, but it
    // writes only the disjoint `res` and `err` fields while this call borrows `pkey`.
    let pkey = unsafe { &mut (*blocking.get()).pkey };
    port.driver_async(pkey, invoke_write, async_data, None);
}

// Port of erts/emulator/sys/unix/sys_drivers.c:1536 (`fd_ready_async`), OTP-29.1.1.
pub(crate) fn ready_result(async_data: *mut c_void) -> (isize, i32) {
    // SAFETY: `async_main` calls `async_invoke` before `async_reply` queues this job for
    // `call_async_ready`; the ready queue's enqueue/dequeue publishes the plain writes. No next job starts until this
    // completion returns, so this read does not overlap a write.
    unsafe {
        let data = &*async_data.cast::<SysDriverData>();
        let blocking = data.blocking.as_ref().expect("fd async has blocking state");
        let blocking = &*blocking.get();
        (blocking.res, blocking.err)
    }
}
