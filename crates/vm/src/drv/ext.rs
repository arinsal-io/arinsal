//! Driver-side port state used by the library API (`driver_enq`, process
//! monitors, term output, busy flags, init acknowledgement).
// Port of erts/emulator/beam/io.c, OTP-29.1.1.

use std::ffi::c_int;
use std::sync::atomic::Ordering;

use crate::drv::PortRef;
use crate::drv::binary::{self, ErlDrvBinary};
use crate::drv::termspec;
use crate::drv::{
    ErlIOVec, ExitReason, Port, SFLG_BINARY_IO, SFLG_CLOSING, SFLG_LINEBUF_IO, StartError,
    SysIOVec, layout, threads,
};
use arinsal_drv::erl_io_queue::{ErtsIOQueue, ErtsIOVec};
pub use arinsal_drv::io::ErlDrvMonitor;
use std::pin::Pin;

const _: () = assert!(size_of::<ErlDrvMonitor>() == layout::SIZE_ErlDrvMonitor);

/// Reply of `erl_drv_init_ack` for a port opened with `ERL_DRV_FLAG_USE_INIT_ACK`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitAck {
    /// The port is open: `open_port` returns the port.
    Opened,
    /// The start failed: `open_port` fails like the same [`StartError`] of `start`.
    Failed(StartError),
}

/// Busy-port message queue limits of `erl_drv_busy_msgq_limits`.
#[derive(Clone, Copy)]
pub(crate) struct MsgqLimits {
    pub(crate) low: usize,
    pub(crate) high: usize,
    pub(crate) enabled: bool,
}

/// Defaults of `open_port` option `{busy_limits_msgq, ...}` (erl_port_task.c).
pub(crate) const MSGQ_LIMITS_DEFAULT: MsgqLimits = MsgqLimits {
    low: 4096,
    high: 8192,
    enabled: true,
};

/// `ERL_DRV_BUSY_MSGQ_DISABLED`.
pub const BUSY_MSGQ_DISABLED: usize = usize::MAX;
/// `ERL_DRV_BUSY_MSGQ_LIM_MAX`.
pub(crate) const BUSY_MSGQ_LIM_MAX: usize = BUSY_MSGQ_DISABLED - 1;
/// `ERL_DRV_BUSY_MSGQ_LIM_MIN`.
pub(crate) const BUSY_MSGQ_LIM_MIN: usize = 1;
const BUSY_MSGQ_READ_ONLY: usize = 0;

impl Port {
    /// `prt->port_data_lock`, null when the driver made none.
    fn port_data_lock(&self) -> *mut threads::PortDataLock {
        self.f_pdl().load(Ordering::Acquire) as *mut threads::PortDataLock
    }

    /// `drvport2ioq`: run `f` on the port's I/O queue (`prt->ioq`), allocated and
    /// `erts_ioq_init`ed by the first use (tcp_inet keeps its own send queue). The caller
    /// holds the port data lock when the port has one, else `prt->lock`.
    // Port of erts/emulator/beam/io.c (drvport2ioq, initq), OTP-29.1.1.
    pub(crate) fn with_ioq<R>(&self, f: impl FnOnce(Pin<&mut ErtsIOQueue>) -> R) -> R {
        self.locked_ioq(self.ioq_locked(), f)
    }

    /// `driver_enqv` / `driver_pushqv`: `ev` after `skip` bytes at the tail or at the head.
    // Port of erts/emulator/beam/io.c (driver_enqv, driver_pushqv), OTP-29.1.1.
    pub(crate) fn driver_enqv(&self, ev: &ErlIOVec, skip: usize, front: bool) -> c_int {
        let vec = ErtsIOVec {
            vsize: ev.vsize,
            size: ev.size,
            iov: ev.iov,
            binv: ev.binv.cast(),
        };
        self.with_ioq(|queue| {
            if front {
                queue.pushqv(vec, skip)
            } else {
                queue.enqv(vec, skip)
            }
        })
    }

    /// `driver_enq_bin` / `driver_pushq_bin`: `len` bytes of `bin` at `offs`.
    // Port of erts/emulator/beam/io.c (driver_enq_bin, driver_pushq_bin), OTP-29.1.1.
    pub(crate) fn driver_enq_bin(
        &self,
        bin: *mut ErlDrvBinary,
        offs: usize,
        len: usize,
        front: bool,
    ) -> c_int {
        if len == 0 {
            return 0;
        }
        let mut iov = SysIOVec {
            iov_base: binary::bytes_ptr(bin).wrapping_add(offs).cast(),
            iov_len: len,
        };
        let mut bin = bin;
        let ev = ErlIOVec {
            vsize: 1,
            size: len,
            iov: &mut iov,
            binv: &mut bin,
        };
        self.driver_enqv(&ev, 0, front)
    }

    /// `driver_enq` / `driver_pushq`: queue a copy of `data`. `-1` on allocation failure.
    // Port of erts/emulator/beam/io.c (driver_enq, driver_pushq), OTP-29.1.1.
    pub(crate) fn driver_enq(&self, data: &[u8], front: bool) -> c_int {
        if data.is_empty() {
            return 0;
        }
        let bin = binary::from_bytes(data);
        if bin.is_null() {
            return -1;
        }
        let code = self.driver_enq_bin(bin, 0, data.len(), front);
        binary::free_binary(bin); // dereference
        code
    }

    /// `erts_ioq_size(drvport2ioq(port))` without allocating the queue (`driver_sizeq`).
    pub(crate) fn ioq_size(&self) -> usize {
        self.locked_ioq(self.ioq_locked(), |queue| queue.size())
    }

    /// The lock checker's view of `drvport2ioq`'s assertion.
    fn ioq_locked(&self) -> bool {
        // print_port_info reads `erts_ioq_size(&p->ioq)` while every managed thread is blocked.
        if crate::erl_crash_dump::erts_is_crash_dumping()
            || arinsal_thr_progress::erts_thr_progress_is_blocking()
        {
            return true;
        }
        let pdl = self.port_data_lock();
        if pdl.is_null() {
            self.lock().is_locked()
        } else {
            threads::pdl_is_locked(pdl)
        }
    }

    /// `erts_port_ioq_size`: the queue size under the port lock, taking the port data lock
    /// when the port has one.
    // Port of erts/emulator/beam/io.c:141 (erts_port_ioq_size), OTP-29.1.1.
    pub(crate) fn queue_len(&self) -> usize {
        debug_assert!(self.lock().is_locked());
        let pdl = self.port_data_lock();
        if pdl.is_null() {
            return self.ioq_size();
        }
        threads::pdl_lock(pdl);
        let size = self.ioq_size();
        threads::pdl_unlock(pdl);
        size
    }

    /// Bytes in the driver queue (`erts_port_ioq_size`), for `port_info(queue_size)`.
    pub fn queue_size(&self) -> usize {
        self.queue_len()
    }

    /// Run `f` between `DRV_MONITOR_LOCK_PDL` and `DRV_MONITOR_UNLOCK_PDL`: with the port data
    /// lock held when the port has one.
    // Port of erts/emulator/beam/io.c (driver_monitor_lock_pdl, driver_monitor_unlock_pdl),
    // OTP-29.1.1.
    pub(crate) fn with_drv_monitor_pdl<R>(&self, f: impl FnOnce() -> R) -> R {
        let pdl = self.port_data_lock();
        if pdl.is_null() {
            return f();
        }
        threads::pdl_lock(pdl);
        let result = f();
        threads::pdl_unlock(pdl);
        result
    }

    /// Access `ERTS_P_MONITORS(prt)` under the port data lock, or the port lock without a PDL.
    // Port of erts/emulator/beam/erl_port.h (ERTS_P_MONITORS), OTP-29.1.1.
    pub(crate) fn drv_monitors<R>(
        &self,
        f: impl FnOnce(&mut crate::proc_create::MonitorTree) -> R,
    ) -> R {
        let pdl = self.port_data_lock();
        if pdl.is_null() {
            self.monitors().with(*self, f)
        } else {
            self.monitors().with_lc(threads::pdl_is_locked(pdl), f)
        }
    }

    /// Port of io.c:6711 (driver_pdl_create): the port's data lock, `None` when it has one.
    pub(crate) fn driver_pdl_create(&self) -> Option<*mut threads::PortDataLock> {
        let pdl = threads::pdl_new(self.arc());
        match self
            .f_pdl()
            .compare_exchange(0, pdl as usize, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(pdl),
            Err(_) => {
                threads::pdl_dec(pdl);
                None
            }
        }
    }

    /// `driver_pdl_create`.
    pub(crate) fn pdl_create(&self) -> Option<threads::PdlRef> {
        self.driver_pdl_create().map(threads::PdlRef::new)
    }

    /// `prt->os_pid` as set by `erl_drv_set_os_pid`, `-1` when unset.
    pub fn os_pid(&self) -> i64 {
        self.f_os_pid().load(Ordering::Acquire)
    }

    /// Port of io.c:5319 (get_port_flags).
    pub(crate) fn port_flags(&self) -> c_int {
        let state = self.f_state().load(Ordering::Acquire);
        let mut flags = 0;
        if state & SFLG_BINARY_IO != 0 {
            flags |= layout::PORT_FLAG_BINARY as c_int;
        }
        if state & SFLG_LINEBUF_IO != 0 {
            flags |= layout::PORT_FLAG_LINE as c_int;
        }
        flags
    }

    /// Port of io.c:3496/6333 (deliver_vec_message, driver_output_binary): deliver
    /// the segments as one message; `0` when the port is closing.
    pub(crate) fn output_vec(
        &self,
        header: &[u8],
        parts: &[crate::drv::VecPart<'_>],
        size: usize,
    ) -> c_int {
        let state = self.f_state().load(Ordering::Acquire);
        if state & SFLG_CLOSING != 0 {
            return 0;
        }
        self.add_bytes_in(header.len() + size);
        crate::port::io::deliver_vec(self, header, parts, size, state & SFLG_BINARY_IO != 0);
        0
    }

    /// Port of io.c:6333 (driver_output_binary) for a C driver's `ErlDrvBinary`: `hbuf` as list
    /// header and the `bytes` of `bin` it passed. A distribution port hands the bytes to
    /// `erts_net_message`; any other port delivers `{Port, {data, [H.. | Bin]}}` with `Bin`
    /// referencing `bin` (deliver_bin_message).
    pub(crate) fn output_drv_binary(
        &self,
        header: &[u8],
        bin: *mut crate::drv::ErlDrvBinary,
        bytes: &[u8],
    ) -> c_int {
        let state = self.f_state().load(Ordering::Acquire);
        if state & SFLG_CLOSING != 0 {
            return 0;
        }
        self.add_bytes_in(header.len() + bytes.len());
        if state & crate::drv::SFLG_DISTRIBUTION != 0 {
            // `ERTS_PORT_SFLG_DISTRIBUTION`: erts_net_message with `ErlDrvBinary2Binary(bin)`
            // as `binp`; the input holds its own count on it.
            let dep = self
                .dist_entry()
                .expect("a distribution port has ERTS_PRTSD_DIST_ENTRY");
            let binp = binary::view(bin);
            crate::dist::ingest_port_data(&dep, self.dist_conn_id(), Some(binp), bytes);
            return 0;
        }
        let part = crate::drv::VecPart::new(bin, bytes);
        crate::port::io::deliver_vec(
            self,
            header,
            &[part],
            bytes.len(),
            state & SFLG_BINARY_IO != 0,
        );
        0
    }

    /// Port of io.c:6333 (driver_output_binary) for a binary the runtime holds as a
    /// `RefcBinary`: `hbuf` as list header and `len` bytes of `bin` from `offs`. A distribution
    /// port hands the bytes and their Binary to `erts_net_message`; any other port delivers
    /// `{Port, {data, [H.. | Bin]}}` with `Bin` referencing `bin` (deliver_bin_message).
    pub(crate) fn output_binary(
        &self,
        header: &[u8],
        bin: &arinsal_term::RefcBinary,
        offs: usize,
        len: usize,
    ) -> c_int {
        let state = self.f_state().load(Ordering::Acquire);
        if state & SFLG_CLOSING != 0 {
            return 0;
        }
        self.add_bytes_in(header.len() + len);
        let bytes = &bin.bytes()[offs..offs + len];
        if state & crate::drv::SFLG_DISTRIBUTION != 0 {
            // `ERTS_PORT_SFLG_DISTRIBUTION`: erts_net_message with ERTS_PRTSD_DIST_ENTRY and
            // ERTS_PRTSD_CONN_ID; it ignores `hbuf` (`hlen == 0`).
            let dep = self
                .dist_entry()
                .expect("a distribution port has ERTS_PRTSD_DIST_ENTRY");
            crate::dist::ingest_port_data(&dep, self.dist_conn_id(), Some(bin.view()), bytes);
            return 0;
        }
        // deliver_bin_message: one element, `binv[0]` the binary.
        let part = crate::drv::VecPart::new(binary::of_refc(bin), bytes);
        crate::port::io::deliver_vec(self, header, &[part], len, state & SFLG_BINARY_IO != 0);
        0
    }

    /// The pid word of the connected process (`driver_connected`).
    pub(crate) fn connected_word(&self) -> usize {
        termspec::mk_pid(self.connected())
    }

    /// The pid word of the caller (`driver_caller`), NIL outside a callback.
    pub(crate) fn caller_word(&self) -> usize {
        match self.caller_data() {
            Some(data) => termspec::mk_pid(data),
            None => termspec::NIL,
        }
    }

    /// Port of io.c:6265/6301 (driver_output_term, driver_send_term): `-1`
    /// for an invalid specification, `0` when the receiver is gone, `1` when delivered.
    /// `to` is a pid word, `None` for the connected process.
    pub(crate) fn send_spec(&self, to: Option<usize>, spec: &[usize]) -> c_int {
        crate::port::io::deliver_term(self, to, spec, self.trace_deliver())
    }

    /// Port of io.c:6208 (deliver_term_check_port): managed threads call with the port
    /// already locked and carry the port into send tracing.
    fn trace_deliver(&self) -> bool {
        arinsal_thr_progress::is_managed_thread()
    }

    /// `driver_monitor_process`: write the monitor on success.
    // Port of erts/emulator/beam/io.c (driver_monitor_process), OTP-29.1.1.
    pub(crate) fn monitor_process(&self, process: usize, monitor: &mut ErlDrvMonitor) -> c_int {
        self.with_drv_monitor_pdl(|| {
            if !self.is_valid() {
                return -1;
            }
            crate::port::io::do_driver_monitor_process(self, process, monitor)
        })
    }

    /// `driver_demonitor_process`: `1` for an unknown monitor.
    // Port of erts/emulator/beam/io.c (driver_demonitor_process), OTP-29.1.1.
    pub(crate) fn demonitor_process(&self, monitor: &ErlDrvMonitor) -> c_int {
        self.with_drv_monitor_pdl(|| {
            if !self.is_valid() {
                return -1;
            }
            crate::port::io::do_driver_demonitor_process(self, monitor)
        })
    }

    /// `driver_get_monitored_process`: the pid word or NIL.
    // Port of erts/emulator/beam/io.c (driver_get_monitored_process), OTP-29.1.1.
    pub(crate) fn monitored_word(&self, monitor: &ErlDrvMonitor) -> usize {
        self.with_drv_monitor_pdl(|| {
            if !self.is_valid() {
                return termspec::NIL;
            }
            crate::port::io::do_driver_get_monitored_process(self, monitor)
        })
    }

    /// Port of erl_port_task.c:772 (erl_drv_busy_msgq_limits). `low` and `high`
    /// are read-write: zero reads, other values write, `BUSY_MSGQ_DISABLED`
    /// disables the feature; the current limits come back in both.
    pub(crate) fn busy_msgq_limits(&self, low: Option<&mut usize>, high: Option<&mut usize>) {
        // erl_port_task.c:790: `erts_port_task_sched_lock` orders writers; readers load the
        // two words.
        let mut sched_lock = self.sched_queues();
        let mut local = self.msgq_limits();
        let limits = &mut local;
        let mut new_low = low.as_deref().copied().unwrap_or(BUSY_MSGQ_READ_ONLY);
        let mut new_high = high.as_deref().copied().unwrap_or(BUSY_MSGQ_READ_ONLY);
        let written = limits.enabled
            && new_low != BUSY_MSGQ_DISABLED
            && new_high != BUSY_MSGQ_DISABLED
            && (new_low != BUSY_MSGQ_READ_ONLY || new_high != BUSY_MSGQ_READ_ONLY);
        let disabled =
            limits.enabled && (new_low == BUSY_MSGQ_DISABLED || new_high == BUSY_MSGQ_DISABLED);
        if !limits.enabled {
            (new_low, new_high) = (BUSY_MSGQ_DISABLED, BUSY_MSGQ_DISABLED);
        } else if new_low == BUSY_MSGQ_DISABLED || new_high == BUSY_MSGQ_DISABLED {
            // The inputs are reported back unchanged.
            limits.enabled = false;
        } else {
            if new_low == BUSY_MSGQ_READ_ONLY {
                new_low = limits.low;
            } else {
                if limits.high < new_low {
                    limits.high = new_low;
                }
                limits.low = new_low;
            }
            if new_high == BUSY_MSGQ_READ_ONLY {
                new_high = limits.high;
            } else {
                if new_low > new_high {
                    new_low = new_high;
                    limits.low = new_low;
                }
                limits.high = new_high;
            }
        }
        let (cur_low, cur_high) = (limits.low, limits.high);
        let mut resume = crate::drv::port_task::SuspendedProcs::default();
        if disabled {
            // erl_port_task.c (erl_drv_busy_msgq_limits): `pp->sched.taskq.bpq = NULL`.
            self.f_sched_bpq()
                .store(std::ptr::null_mut(), Ordering::Release);
            resume = self.bpq_disabled_locked(&mut sched_lock);
        } else if written {
            let bpq = self.bpq().expect("written limits need a busy port queue");
            bpq.low.store(local.low, Ordering::Release);
            bpq.high.store(local.high, Ordering::Release);
            self.bpq_limits_written_locked(cur_low, cur_high);
        }
        drop(sched_lock);
        if !resume.is_empty() {
            self.scheduler().erts_resume_processes(resume);
        }
        if let Some(low) = low {
            *low = new_low;
        }
        if let Some(high) = high {
            *high = new_high;
        }
    }

    /// Port of io.c:2927 (erl_drv_init_ack): answer the pending `open_port`;
    /// a failure also ends the port with reason `normal`.
    pub(crate) fn init_ack(&self, start_result: isize) {
        if !self.async_open_port() {
            return;
        }
        let ack = match start_result {
            -1 => InitAck::Failed(StartError::General),
            -2 => InitAck::Failed(StartError::Errno(
                std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
            )),
            -3 => InitAck::Failed(StartError::Badarg),
            _ => InitAck::Opened,
        };
        self.init_ack_with(ack, start_result);
    }

    /// `erl_drv_init_ack` of a failed start whose errno the driver already holds
    /// (`ERL_DRV_ERROR_ERRNO` with errno set from the forker's reply).
    pub(crate) fn init_ack_failed(&self, error: StartError) {
        if !self.async_open_port() {
            return;
        }
        let result = match error {
            StartError::General => -1,
            StartError::Errno(_) => -2,
            StartError::Badarg => -3,
        };
        self.init_ack_with(InitAck::Failed(error), result);
    }

    /// `port->async_open_port != NULL`: an `open_port` waits for `erl_drv_init_ack`; the
    /// reply (init_ack_send_reply) clears it.
    fn async_open_port(&self) -> bool {
        self.peek_cold(|cold| cold.async_open.is_some()) == Some(true)
    }

    fn init_ack_with(&self, ack: InitAck, start_result: isize) {
        crate::port::io::init_ack(self, ack);
        // erts ends the port before it records the start result as driver data,
        // so `stop` of a failed start still sees what `start` returned.
        if ack != InitAck::Opened {
            self.failure(ExitReason::Normal, false);
        }
        self.f_drv_data()
            .store(start_result as usize, Ordering::Release);
    }

    /// Port of io.c:781 (driver_create_port) after the VM made the port.
    pub(crate) fn create_port(&self, owner: u64, name: &str, drv_data: usize) -> Option<PortRef> {
        crate::port::io::driver_create_port(self, owner, name, drv_data)
    }

    /// Install `drv_data` of a port made by `driver_create_port` (no `start` callback runs
    /// for it).
    pub fn adopt(&self, drv_data: usize) {
        self.f_drv_data().store(drv_data, Ordering::Release);
    }

    /// Release the port's I/O queue, line buffer and driver data lock.
    // Port of erts/emulator/beam/io.c:504-516 (stopq) and io.c:3762-3766 (terminate_port),
    // OTP-29.1.1.
    pub fn cleanup_io(&self) {
        let pdl = self.f_pdl().swap(0, Ordering::AcqRel) as *mut threads::PortDataLock;
        if !pdl.is_null() {
            threads::pdl_lock(pdl);
        }
        self.locked_ioq(true, |queue| queue.clear());
        if !pdl.is_null() {
            threads::pdl_unlock(pdl);
            threads::pdl_dec(pdl);
        }
        self.peek_cold(|cold| cold.linebuf = None);
    }
}
