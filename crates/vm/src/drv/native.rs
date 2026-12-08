//! Drivers written in Rust: the callbacks of an `ErlDrvEntry` as a trait.
//!
//! The inet drivers of erts are linked-in drivers (erts/emulator/drivers/common/inet_drv.c)
//! that run on the generic port machinery: port tasks, the port lock, `driver_select`,
//! port timers, `driver_set_busy_port`. A [`NativeDriver`] takes the place of the C entry
//! so such a driver runs on exactly that machinery without a C ABI in between. The
//! driver's state is the port's native data ([`Port::native_data`]) instead of an
//! `ErlDrvData` pointer.
//! Port of erts/emulator/beam/io.c, OTP-29.1.1.

use std::any::Any;
use std::ffi::c_void;
use std::sync::Arc;

use crate::drv::PortRef;
use crate::drv::{ControlReply, Driver, Port};
use crate::drv::{SysIOVec, mem};
use arinsal_drv::erl_io_queue::ErtsIOQueue;

/// The callbacks of a native driver. Every method runs with the port lock held, like
/// the C callbacks of `erts_driver_t`.
pub trait NativeDriver: Send + Sync + 'static {
    /// `start`: initialize the driver data while the new port is locked.
    fn start(&self, _port: &Port, _command: &str) -> Result<usize, crate::drv::StartError> {
        Ok(0)
    }

    /// Whether this driver supplies `outputv` in its `ErlDrvEntry`.
    ///
    /// Port of erts/emulator/beam/io.c:7554 (`init_driver`), OTP-29.1.1.
    fn has_outputv(&self) -> bool {
        false
    }
    /// `stop`: the port terminates.
    fn stop(&self, _port: &Port) {}
    /// `ready_async(drv_data, async_data)`: a job of [`Port::driver_async`] finished.
    /// The callback owns and releases `async_data`; `async_free` releases it when delivery
    /// cannot reach this callback.
    fn ready_async(&self, _port: &Port, _async_data: *mut c_void) {}
    /// `flush`: the port closes with data left in its driver queue (io.c:3653 flush_port).
    fn flush(&self, _port: &Port) {}
    /// `output` with the flattened command data.
    fn output(&self, _port: &Port, _data: &[u8]) {}
    /// `outputv` with an `ErlIOVec` (`ev.iov[0]` reserved for driver header, `ev.binv` holding
    /// the owning `ErlDrvBinary*`s). The default flattens it for `output`.
    fn outputv(&self, port: &Port, ev: &mut crate::drv::ErlIOVec) {
        let mut data = Vec::with_capacity(ev.size);
        for seg in mem::iovec_segments(ev) {
            data.extend_from_slice(seg);
        }
        self.output(port, &data);
    }
    /// `control`; `None` is `badarg`.
    fn control(&self, _port: &Port, _command: u32, _data: &[u8]) -> Option<ControlReply> {
        None
    }
    /// `ready_input` for descriptor `fd`.
    fn ready_input(&self, _port: &Port, _fd: i32) {}
    /// `ready_output` for descriptor `fd`.
    fn ready_output(&self, _port: &Port, _fd: i32) {}
    /// `timeout`: the port timer expired.
    fn timeout(&self, _port: &Port) {}
    /// `stop_select`: nothing selects `fd` any more and the driver may close it.
    fn stop_select(&self, _fd: i32) {}
    /// `process_exit`: the process behind `monitor` exited.
    fn process_exit(&self, _port: &Port, _monitor: u64) {}
}

/// A linked-in driver entry written in Rust: the name, flags and `init` of an
/// `ErlDrvEntry`, with the callbacks as a [`NativeDriver`]. Like a C entry it is a static
/// that `init_driver` reads and `remove_driver_entry` matches by address.
pub struct NativeEntry {
    /// `driver_name`.
    pub name: &'static str,
    /// `driver_flags`.
    pub flags: i32,
    /// `init`, run once the driver is listed; nonzero fails `erts_add_driver_entry`.
    pub init: Option<fn() -> i32>,
    /// The callbacks.
    pub driver: &'static dyn NativeDriver,
}

impl Driver {
    /// Whether this is a [`NativeDriver`] (it has no `ErlDrvEntry`).
    pub fn is_native(&self) -> bool {
        self.native.is_some()
    }

    /// Whether this driver has an `outputv` callback, as `erts_driver_t.outputv`.
    pub fn has_outputv(&self) -> bool {
        self.native
            .as_ref()
            .map_or(self.callbacks.outputv.is_some(), |native| {
                native.has_outputv()
            })
    }
}

impl Port {
    /// Install `data` as the native driver state; no `start` callback runs (the VM built
    /// the state while creating the port).
    pub fn start_native(&self, data: Arc<dyn Any + Send + Sync>) {
        let psd = self
            .psd
            .get_or_init(|| Box::new(super::PortSpecificData::new()));
        let _ = psd.native_data.set(data);
    }

    /// The driver state set by [`Port::start_native`].
    pub fn native_data<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let psd = self.psd.get()?;
        Arc::clone(psd.native_data.get()?).downcast::<T>().ok()
    }

    /// `erts_port_inc_refc(prt)`: a counted reference to this port, for holders that keep
    /// it beyond the callback (`driver_select`, timers).
    pub fn arc(&self) -> PortRef {
        crate::drv::ports::raw::inc_refc(self)
    }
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

/// The driver API of a native driver that erts drivers reach through `erl_driver.h`. Every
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

    /// `erl_drv_init_ack(port, drv_data)` with a started driver (io.c:2927).
    pub fn init_ack_opened(&self) {
        self.init_ack(0);
    }

    /// `erl_drv_init_ack(port, ERL_DRV_ERROR_ERRNO)` with `errno` (io.c:2927).
    pub fn init_ack_errno(&self, errno: i32) {
        self.init_ack_failed(crate::drv::StartError::Errno(errno));
    }
}
