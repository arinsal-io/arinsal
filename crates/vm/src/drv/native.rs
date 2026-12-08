//! The `erl_driver.h` API as the linked-in drivers written in Rust call it (inet_drv,
//! sys_drivers): methods on the port their `ErlDrvPort` names, called from the driver's own
//! `ErlDrvEntry` callbacks with the port lock held.
//! Port of erts/emulator/beam/io.c, OTP-29.1.1.

use std::ffi::c_void;

use crate::drv::PortRef;
use crate::drv::{Driver, DrvData, DrvPortPtr, Port};
use crate::drv::{SysIOVec, mem};
use arinsal_drv::erl_io_queue::ErtsIOQueue;

impl Driver {
    /// Whether this driver has an `outputv` callback, as `erts_driver_t.outputv`.
    pub fn has_outputv(&self) -> bool {
        self.callbacks.outputv.is_some()
    }
}

impl Port {
    /// `erts_port_inc_refc(prt)`: a counted reference to this port, for holders that keep
    /// it beyond the callback (`driver_select`, timers).
    pub fn arc(&self) -> PortRef {
        crate::drv::ports::raw::inc_refc(self)
    }
}

/// `ERTS_ErlDrvPort2Port(port)` from a callback of the port's own driver: the caller holds
/// the port lock, so the port outlives the callback.
// Port of erts/emulator/beam/erl_port.h (ERTS_ErlDrvPort2Port), OTP-29.1.1.
pub(crate) fn drvport2port<'a>(port: DrvPortPtr) -> &'a Port {
    mem::deref(port.cast::<Port>().cast_const()).expect("a driver callback names its port")
}

/// The bytes of an `output` callback's buffer.
pub(crate) fn output_bytes<'a>(buf: *mut std::ffi::c_char, len: usize) -> &'a [u8] {
    mem::slice(buf.cast::<u8>().cast_const(), len)
}

/// The `ErlIOVec` of an `outputv` callback.
pub(crate) fn outputv_ev<'a>(ev: *mut crate::drv::ErlIOVec) -> &'a mut crate::drv::ErlIOVec {
    mem::deref_mut(ev).expect("outputv passes an ErlIOVec")
}

/// The command data of a `control` callback.
pub(crate) fn control_bytes<'a>(buf: *mut std::ffi::c_char, len: usize) -> &'a [u8] {
    mem::slice(buf.cast::<u8>().cast_const(), len)
}

/// The reply of a `control` callback: into `*rbuf` when it fits in `rsize` bytes, else into a
/// `driver_alloc`ed buffer that replaces `*rbuf`. The reply length.
// Port of erts/emulator/drivers/common/inet_drv.c (ctl_reply), OTP-29.1.1.
pub(crate) fn ctl_reply(reply: &[u8], rbuf: *mut *mut std::ffi::c_char, rsize: usize) -> isize {
    let Some(slot) = mem::deref_mut(rbuf) else {
        return -1;
    };
    let len = reply.len();
    let dst = if slot.is_null() || rsize < len {
        let buf = crate::drv::binary::alloc(len.max(1)).cast::<std::ffi::c_char>();
        if buf.is_null() {
            return -1;
        }
        *slot = buf;
        buf
    } else {
        *slot
    };
    mem::slice_mut(dst.cast::<u8>(), len).copy_from_slice(reply);
    len as isize
}

/// The descriptor behind an `ErlDrvEvent` of `ready_input`/`ready_output`/`stop_select`.
pub(crate) fn event_fd(event: *mut c_void) -> i32 {
    crate::drv::task::fd_of(event)
}

/// `ERL_DRV_READ`.
pub const SELECT_READ: i32 = crate::drv::select::READ;
/// `ERL_DRV_WRITE`.
pub const SELECT_WRITE: i32 = crate::drv::select::WRITE;
/// `ERL_DRV_USE`: `stop_select` runs when the last event is removed.
pub const SELECT_USE: i32 = crate::drv::select::USE;
/// `ERL_DRV_USE_NO_CALLBACK`: the descriptor is released without `stop_select`.
pub const SELECT_USE_NO_CALLBACK: i32 = crate::drv::select::USE_NO_CALLBACK;

impl Port {
    /// `driver_select(port, fd, mode, on)` (erl_check_io.c:988).
    pub fn select(&self, fd: i32, mode: i32, on: bool) -> i32 {
        crate::drv::select::driver_select(self, fd, mode, on)
    }

    /// `driver_exit(port, err)` (io.c:7230): unlink the connected process, then exit
    /// with reason `normal` (`err == 0`) or the errno atom.
    pub fn driver_exit(&self, err: i32) {
        crate::port::io::unlink_connected(self);
        if err == 0 {
            self.failure(crate::drv::ExitReason::Normal, false);
        } else {
            self.failure(
                crate::drv::ExitReason::Atom(crate::drv::errno_id(err)),
                false,
            );
        }
    }

    /// `set_busy_port(port, on)` (io.c:5203).
    pub fn set_busy(&self, on: bool) {
        self.set_busy_port(on);
    }

    /// `set_port_control_flags` (io.c:5312).
    pub fn set_control_flags(&self, flags: i32) {
        self.control_flags
            .store(flags, std::sync::atomic::Ordering::Release);
    }

    /// `driver_monitor_process` for the process with table data `pid`: the monitor id,
    /// `None` when the process does not exist.
    pub fn monitor(&self, pid: u64) -> Option<u64> {
        let mut monitor = crate::drv::ErlDrvMonitor::new(0);
        (self.monitor_process(crate::drv::termspec::mk_pid(pid), &mut monitor) == 0)
            .then(|| monitor.id())
    }

    /// `driver_demonitor_process`.
    pub fn demonitor(&self, monitor: u64) {
        self.demonitor_process(&crate::drv::ErlDrvMonitor::new(monitor));
    }
}

/// The driver API that drivers reach through `erl_driver.h`. Every
/// call is made from a driver callback, with the port lock held.
impl Port {
    /// `driver_output(port, buf, len)` (io.c:6427).
    pub fn driver_output(&self, data: &[u8]) {
        self.output2(&[], Some(data));
    }

    /// `driver_output2` (io.c:6381). The header is prepended as a list to the payload.
    pub fn driver_output2(&self, header: &[u8], data: Option<&[u8]>) {
        self.output2(header, data);
    }

    /// `driver_output_binary(port, hbuf, hlen, bin, offs, len)` (io.c:6333): the header as a
    /// list, then `len` bytes of `bin` from `offs`, referenced.
    pub fn driver_output_binary(
        &self,
        header: &[u8],
        bin: &arinsal_term::RefcBinary,
        offs: usize,
        len: usize,
    ) {
        self.output_binary(header, bin, offs, len);
    }

    /// `driver_failure_eof(port)` (io.c:7272).
    pub fn failure_eof(&self) {
        self.failure(crate::drv::ExitReason::Normal, true);
    }

    /// `driver_failure_posix(port, errno)` (io.c:7267).
    pub fn failure_posix(&self, errno: i32) {
        self.failure(
            crate::drv::ExitReason::Atom(crate::drv::errno_id(errno)),
            false,
        );
    }

    /// `driver_failure_atom(port, atom)` (io.c:7248).
    pub fn failure_atom(&self, atom: &str) {
        self.failure(crate::drv::ExitReason::Atom(atom.to_owned()), false);
    }

    /// `driver_enq(port, buf, len)` (io.c:6852); `-1` on allocation failure.
    pub fn enq(&self, data: &[u8]) -> i32 {
        self.driver_enq(data, false)
    }

    /// `driver_deq(port, size)` (io.c:6801): the bytes left, `None` when fewer than `size`
    /// bytes are queued.
    pub fn deq(&self, size: usize) -> Option<usize> {
        self.with_ioq(|mut queue| (queue.as_mut().deq(size) != -1).then(|| queue.size()))
    }

    /// `driver_sizeq(port)` (io.c:6821).
    pub fn sizeq(&self) -> usize {
        self.ioq_size()
    }

    /// `driver_peekq(port, &vsize)`, the queued elements: `iov[0]` is the head.
    fn peekq_slice(queue: &ErtsIOQueue) -> &[SysIOVec] {
        let (iov, count) = queue.peekq();
        mem::slice(iov.cast_const(), usize::try_from(count).unwrap_or(0))
    }

    /// `writev(fd, driver_peekq(port, &vsize))` with `vsize` capped at `max_vsize`
    /// (sys_drivers.c ready_output); the queue is left as it is.
    pub fn writev_queue(&self, fd: i32, max_vsize: usize) -> std::io::Result<usize> {
        self.with_ioq(|queue| {
            let iov = Self::peekq_slice(&queue);
            if iov.is_empty() {
                return Ok(0);
            }
            let count = iov.len().min(max_vsize);
            // SAFETY: `iov` holds `count` live `struct iovec`-shaped elements, each naming a
            // Binary the queue holds a count on.
            let n = unsafe {
                libc::writev(fd, iov.as_ptr().cast::<libc::iovec>(), count as libc::c_int)
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        })
    }

    /// Copy up to `max_vsize` queue iov entries while holding the port queue lock.
    // Port of erts/emulator/sys/unix/sys_drivers.c:1505-1524 (`fd_async`), OTP-29.1.1.
    pub fn copy_queue_iov(
        &self,
        max_vsize: usize,
    ) -> Result<Vec<crate::drv::SysIOVec>, std::collections::TryReserveError> {
        self.with_ioq(|queue| {
            let iov = Self::peekq_slice(&queue);
            let count = iov.len().min(max_vsize);
            let mut copied = Vec::new();
            copied.try_reserve_exact(count)?;
            copied.extend_from_slice(&iov[..count]);
            Ok(copied)
        })
    }

    /// `driver_peekq(port)[0]`: copy the start of the queue's head element into `out`; the
    /// bytes copied.
    pub fn peek_head(&self, out: &mut [u8]) -> usize {
        self.with_ioq(|queue| {
            let Some(head) = Self::peekq_slice(&queue).first() else {
                return 0;
            };
            let bytes = mem::slice(head.iov_base.cast_const().cast::<u8>(), head.iov_len);
            let n = bytes.len().min(out.len());
            out[..n].copy_from_slice(&bytes[..n]);
            n
        })
    }

    /// `driver_async(port, key, invoke, async_data, async_free)` (erl_async.c:541).
    ///
    /// `async_data` must remain valid until `ready_async` or `async_free` receives it. The
    /// callback that receives it owns its release, and exactly one of those callbacks runs.
    pub fn driver_async(
        &self,
        key: &mut u32,
        invoke: extern "C" fn(*mut c_void),
        async_data: *mut c_void,
        async_free: Option<extern "C" fn(*mut c_void)>,
    ) {
        crate::drv::erl_async::driver_async(
            self,
            Some(key),
            invoke as crate::drv::DrvFn1,
            async_data,
            async_free.map(|free| free as crate::drv::DrvFn1),
        );
    }

    /// `driver_async_port_key(port)` (erl_async.c:518).
    pub fn async_port_key(&self) -> u32 {
        crate::drv::erl_async::driver_async_port_key(self)
    }

    /// `erl_drv_set_os_pid(port, pid)` (io.c:2965).
    pub fn set_os_pid(&self, pid: i64) {
        self.os_pid.store(pid, std::sync::atomic::Ordering::Release);
    }

    /// `erl_drv_init_ack(port, drv_data)` with a started driver (io.c:2927): `drv_data`
    /// becomes the port's driver data.
    pub(crate) fn init_ack_opened(&self, drv_data: DrvData) {
        self.init_ack(drv_data as isize);
    }

    /// `erl_drv_init_ack(port, ERL_DRV_ERROR_ERRNO)` with `errno` (io.c:2927).
    pub fn init_ack_errno(&self, errno: i32) {
        self.init_ack_failed(crate::drv::StartError::Errno(errno));
    }
}
