//! Driver-side port state used by the library API (`driver_enq`, process
//! monitors, term output, busy flags, init acknowledgement).

use std::ffi::c_int;
use std::sync::atomic::Ordering;

use crate::drv::PortRef;
use crate::drv::binary::{self, ErlDrvBinary};
use crate::drv::termspec;
use crate::drv::{
    ErlIOVec, ExitReason, Port, SFLG_BINARY_IO, SFLG_CLOSING, SFLG_LINEBUF_IO, StartError,
    SysIOVec, layout, threads,
};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_drv::erl_io_queue::{ErtsIOQueue, ErtsIOVec};
use std::pin::Pin;

/// `ErlDrvMonitor`: here the first word is the monitor id, the rest zero, so
/// `driver_compare_monitors` is a plain byte comparison as in erts.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ErlDrvMonitor {
    data: [u8; 4 * size_of::<usize>()],
}

const _: () = assert!(size_of::<ErlDrvMonitor>() == layout::SIZE_ErlDrvMonitor);

impl ErlDrvMonitor {
    pub(crate) fn new(id: u64) -> Self {
        let mut data = [0; 4 * size_of::<usize>()];
        data[..8].copy_from_slice(&id.to_le_bytes());
        Self { data }
    }

    pub(crate) fn id(&self) -> u64 {
        u64::from_le_bytes(self.data[..8].try_into().expect("eight bytes"))
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.data
    }
}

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
const BUSY_MSGQ_READ_ONLY: usize = 0;

impl Port {
    /// `prt->port_data_lock`, null when the driver made none.
    fn port_data_lock(&self) -> *mut threads::PortDataLock {
        self.pdl.load(Ordering::Acquire) as *mut threads::PortDataLock
    }

    /// `drvport2ioq`: run `f` on the port's I/O queue (`prt->ioq`), allocated and
    /// `erts_ioq_init`ed by the first use (tcp_inet keeps its own send queue). The caller
    /// holds the port data lock when the port has one, else `prt->lock`.
    // Port of erts/emulator/beam/io.c (drvport2ioq, initq), OTP-29.1.1.
    pub(crate) fn with_ioq<R>(&self, f: impl FnOnce(Pin<&mut ErtsIOQueue>) -> R) -> R {
        self.queue.with_lc(self.ioq_locked(), |queue| {
            f(queue
                .get_or_insert_with(|| ErtsIOQueue::boxed(ErtsAlcType::IOQ, true))
                .as_mut())
        })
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
        self.queue.with_lc(self.ioq_locked(), |queue| {
            queue.as_ref().map_or(0, |queue| queue.size())
        })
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

    /// Run `f` on `ERTS_P_MONITORS(prt)` between `DRV_MONITOR_LOCK_PDL` and
    /// `DRV_MONITOR_UNLOCK_PDL`: the port data lock when the port has one (a driver thread
    /// holds only that), else the port lock, which the caller holds.
    // Port of erts/emulator/beam/io.c:6683-6703 (driver_monitor_lock_pdl,
    // driver_monitor_unlock_pdl) and erl_port.h (erts_thr_drvport2port with lock_pdl),
    // OTP-29.1.1.
    pub(crate) fn with_drv_monitors<R>(
        &self,
        f: impl FnOnce(&mut crate::proc_create::MonitorTree) -> R,
    ) -> R {
        self.with_drv_monitor_pdl(|| {
            let pdl = self.port_data_lock();
            if pdl.is_null() {
                self.monitors.with(self, f)
            } else {
                self.monitors.with_lc(threads::pdl_is_locked(pdl), f)
            }
        })
    }

    /// Port of io.c:6711 (driver_pdl_create): the port's data lock, `None` when it has one.
    pub(crate) fn driver_pdl_create(&self) -> Option<*mut threads::PortDataLock> {
        let pdl = threads::pdl_new(self.arc());
        match self
            .pdl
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
        self.os_pid.load(Ordering::Acquire)
    }

    /// Port of io.c:5319 (get_port_flags).
    pub(crate) fn port_flags(&self) -> c_int {
        let state = self.state.load(Ordering::Acquire);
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
        let state = self.state.load(Ordering::Acquire);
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
        let state = self.state.load(Ordering::Acquire);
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
            binary::inc_refc(bin);
            let binp = binary::take_binary(bin);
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
        let state = self.state.load(Ordering::Acquire);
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
            let binp = bin.share().expect("a live Binary");
            crate::dist::ingest_port_data(&dep, self.dist_conn_id(), Some(binp), bytes);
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

    /// Port of io.c:7006 (do_driver_monitor_process): `-1` without a
    /// `process_exit` callback, `1` when the process does not exist (or is not
    /// a pid), else `0` with the monitor in `monitor`.
    pub(crate) fn monitor_process(&self, process: usize, monitor: &mut ErlDrvMonitor) -> c_int {
        if self.driver.callbacks.process_exit.is_none() {
            return -1;
        }
        // erts_proc_sig_send_monitor fails for anything but an existing process.
        let Some(pid) = termspec::pid_data(process) else {
            return 1;
        };
        // Port of erts/emulator/beam/io.c:7017 (do_driver_monitor_process):
        // erts_make_ref_in_buffer; erts_ref_to_driver_monitor copies its numbers.
        let mut refn = [0; 3];
        arinsal_erts_process::unique::erts_make_ref_in_array(&mut refn);
        let id = arinsal_erts_process::unique::ordinary_ref_key(refn);
        if !crate::port::io::monitor_process(self, pid, id) {
            return 1;
        }
        *monitor = ErlDrvMonitor::new(id);
        0
    }

    /// Port of io.c:7059 (do_driver_demonitor_process): `1` for an unknown monitor.
    pub(crate) fn demonitor_process(&self, monitor: &ErlDrvMonitor) -> c_int {
        if crate::port::io::demonitor_process(self, monitor.id()) {
            0
        } else {
            1
        }
    }

    /// Port of io.c:7098 (do_driver_get_monitored_process): the pid word or NIL.
    pub(crate) fn monitored_word(&self, monitor: &ErlDrvMonitor) -> usize {
        match crate::port::io::monitored_process(self, monitor.id()) {
            Some(pid) => termspec::mk_pid(crate::Pid::from_internal(pid).data()),
            None => termspec::NIL,
        }
    }

    /// `(*prt->drv_ptr->process_exit)(prt->drv_data, &drv_monitor)`: the driver of a port
    /// with a monitor has the callback (`driver_monitor_process` checked it).
    // Port of erts/emulator/beam/io.c:7143 (erts_fire_port_monitor), OTP-29.1.1.
    pub(crate) fn process_exit(&self, monitor: u64) {
        let callback = self
            .driver
            .callbacks
            .process_exit
            .expect("a monitoring driver has process_exit");
        let mut drv_monitor = ErlDrvMonitor::new(monitor);
        callback(self.data(), &mut drv_monitor);
    }

    /// Port of erl_port_task.c:772 (erl_drv_busy_msgq_limits). `low` and `high`
    /// are read-write: zero reads, other values write, `BUSY_MSGQ_DISABLED`
    /// disables the feature; the current limits come back in both.
    pub(crate) fn busy_msgq_limits(&self, low: Option<&mut usize>, high: Option<&mut usize>) {
        // erl_port_task.c:790: `erts_port_task_sched_lock` orders writers; readers load the
        // two words.
        let mut sched_lock = self.sched.queues();
        let mut local = MsgqLimits {
            low: self.msgq_low.load(Ordering::Acquire),
            high: self.msgq_high.load(Ordering::Acquire),
            enabled: !self.bpq_off.load(Ordering::Acquire),
        };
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
            // erts frees `prt->bpq`; nothing is kept for a port without a busy queue.
            self.bpq_off.store(true, Ordering::Release);
            resume = self.bpq_disabled_locked(&mut sched_lock);
        } else if written {
            self.msgq_low.store(local.low, Ordering::Release);
            self.msgq_high.store(local.high, Ordering::Release);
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

    /// Set the message queue limits from the `{busy_limits_msgq, ...}` option
    /// of `open_port` (io.c:683).
    pub fn set_msgq_limits(&self, mut low: usize, mut high: usize) {
        self.busy_msgq_limits(Some(&mut low), Some(&mut high));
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
        self.drv_data
            .store(start_result as usize, Ordering::Release);
    }

    /// Port of io.c:781 (driver_create_port) after the VM made the port.
    pub(crate) fn create_port(&self, owner: u64, name: &str, drv_data: usize) -> Option<PortRef> {
        crate::port::io::create_port(self, owner, name, |port| port.adopt(drv_data))
    }

    /// Install `drv_data` of a port made by `driver_create_port` (no `start` callback runs
    /// for it).
    pub fn adopt(&self, drv_data: usize) {
        self.drv_data.store(drv_data, Ordering::Release);
    }

    /// Release the port's I/O queue, line buffer and driver data lock.
    // Port of erts/emulator/beam/io.c:504-516 (stopq) and io.c:3762-3766 (terminate_port),
    // OTP-29.1.1.
    pub fn cleanup_io(&self) {
        let pdl = self.pdl.swap(0, Ordering::AcqRel) as *mut threads::PortDataLock;
        if !pdl.is_null() {
            threads::pdl_lock(pdl);
        }
        self.queue.with_lc(true, |queue| {
            queue.as_mut().map(|queue| queue.as_mut().clear())
        });
        if !pdl.is_null() {
            threads::pdl_unlock(pdl);
            threads::pdl_dec(pdl);
        }
        self.peek_cold(|cold| cold.linebuf = None);
    }
}
