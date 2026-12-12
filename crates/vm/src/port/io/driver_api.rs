//! The driver API of io.c on a port: I/O queue (`driver_enq` .. `driver_sizeq`, `initq`,
//! `stopq`), port data lock, process monitors, term and binary output, busy message queue
//! limits and `erl_drv_init_ack`.
// Port of erts/emulator/beam/io.c, OTP-29.1.1.

use std::ffi::c_int;
use std::sync::atomic::Ordering;

use crate::drv::binary::{self, ErlDrvBinary};
use crate::drv::termspec;
use crate::drv::{
    DrvData, ERL_DRV_ERROR_BADARG, ERL_DRV_ERROR_ERRNO, ERL_DRV_ERROR_GENERAL, ErlIOVec, Port,
    SFLG_BINARY_IO, SFLG_CLOSING, SFLG_DISTRIBUTION, SFLG_LINEBUF_IO, SFLG_SOFT_EOF, SysIOVec,
    layout, threads,
};
use arinsal_drv::erl_io_queue::{ErtsIOQueue, ErtsIOVec};
pub use arinsal_drv::io::ErlDrvMonitor;
use arinsal_term::{AtomEncoding, Term, atoms, global_atoms};
use std::pin::Pin;

const _: () = assert!(size_of::<ErlDrvMonitor>() == layout::SIZE_ErlDrvMonitor);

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
    pub(crate) fn port_data_lock(&self) -> *mut threads::PortDataLock {
        self.f_pdl().load(Ordering::Acquire) as *mut threads::PortDataLock
    }

    /// `drvport2ioq`: run `f` on the port's I/O queue (`prt->ioq`), initialized by `initq`.
    /// The caller holds the port data lock when present, or `prt->lock`.
    // Port of erts/emulator/beam/io.c (drvport2ioq, initq), OTP-29.1.1.
    pub(crate) fn with_ioq<R>(&self, f: impl FnOnce(Pin<&mut ErtsIOQueue>) -> R) -> R {
        self.locked_ioq(self.ioq_locked(), f)
    }

    /// Append the vector after skipping its first `skip` bytes.
    // Port of erts/emulator/beam/io.c (driver_enqv), OTP-29.1.1.
    pub(crate) fn driver_enqv(&self, ev: &ErlIOVec, skip: usize) -> c_int {
        let vec = ErtsIOVec {
            vsize: ev.vsize,
            size: ev.size,
            iov: ev.iov,
            binv: ev.binv.cast(),
        };
        self.with_ioq(|queue| queue.enqv(vec, skip))
    }

    /// Append a reference to `len` bytes of `bin` at `offs`.
    // Port of erts/emulator/beam/io.c (driver_enq_bin), OTP-29.1.1.
    pub(crate) fn driver_enq_bin(&self, bin: *mut ErlDrvBinary, offs: usize, len: usize) -> c_int {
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
        self.driver_enqv(&ev, 0)
    }

    /// Append a copy of `data`. `-1` on allocation failure.
    // Port of erts/emulator/beam/io.c (driver_enq), OTP-29.1.1.
    pub(crate) fn driver_enq(&self, data: &[u8]) -> c_int {
        if data.is_empty() {
            return 0;
        }
        let bin = binary::from_bytes(data);
        if bin.is_null() {
            return -1;
        }
        let code = self.driver_enq_bin(bin, 0, data.len());
        binary::free_binary(bin); // dereference
        code
    }

    /// Prepend the vector after skipping its first `skip` bytes.
    // Port of erts/emulator/beam/io.c (driver_pushqv), OTP-29.1.1.
    pub(crate) fn driver_pushqv(&self, ev: &ErlIOVec, skip: usize) -> c_int {
        let vec = ErtsIOVec {
            vsize: ev.vsize,
            size: ev.size,
            iov: ev.iov,
            binv: ev.binv.cast(),
        };
        self.with_ioq(|queue| queue.pushqv(vec, skip))
    }

    /// Prepend a reference to `len` bytes of `bin` at `offs`.
    // Port of erts/emulator/beam/io.c (driver_pushq_bin), OTP-29.1.1.
    pub(crate) fn driver_pushq_bin(
        &self,
        bin: *mut ErlDrvBinary,
        offs: usize,
        len: usize,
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
        self.driver_pushqv(&ev, 0)
    }

    /// Prepend a copy of `data`. `-1` on allocation failure.
    // Port of erts/emulator/beam/io.c (driver_pushq), OTP-29.1.1.
    pub(crate) fn driver_pushq(&self, data: &[u8]) -> c_int {
        if data.is_empty() {
            return 0;
        }
        let bin = binary::from_bytes(data);
        if bin.is_null() {
            return -1;
        }
        let code = self.driver_pushq_bin(bin, 0, data.len());
        binary::free_binary(bin); // dereference
        code
    }

    /// Remove bytes from the head and return the remaining size, or unsigned `-1`.
    // Port of erts/emulator/beam/io.c (driver_deq), OTP-29.1.1.
    pub(crate) fn driver_deq(&self, size: usize) -> usize {
        self.with_ioq(|mut queue| {
            if queue.as_mut().deq(size) == -1 {
                usize::MAX
            } else {
                queue.size()
            }
        })
    }

    /// Return the queue's vector and element count. Mutation invalidates the vector.
    // Port of erts/emulator/beam/io.c (driver_peekq), OTP-29.1.1.
    pub(crate) fn driver_peekq(&self) -> (*mut SysIOVec, c_int) {
        self.with_ioq(|queue| queue.peekq())
    }

    /// Return the number of bytes in the port's I/O queue.
    // Port of erts/emulator/beam/io.c (driver_sizeq), OTP-29.1.1.
    pub(crate) fn driver_sizeq(&self) -> usize {
        self.with_ioq(|queue| queue.size())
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
            return self.driver_sizeq();
        }
        threads::pdl_lock(pdl);
        let size = self.driver_sizeq();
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

    /// Deliver a list header and reference `len` bytes of `bin` starting at `offs`.
    // Port of erts/emulator/beam/io.c (driver_output_binary), OTP-29.1.1.
    pub(crate) fn driver_output_binary(
        &self,
        header: &[u8],
        bin: *mut ErlDrvBinary,
        offs: usize,
        len: usize,
    ) -> c_int {
        let state = self.f_state().load(Ordering::Acquire);
        if state & SFLG_CLOSING != 0 {
            return 0;
        }
        self.add_bytes_in(header.len() + len);
        let bytes = crate::drv::mem::slice(binary::bytes_ptr(bin).wrapping_add(offs), len);
        if state & crate::drv::SFLG_DISTRIBUTION != 0 {
            // `ERTS_PORT_SFLG_DISTRIBUTION`: erts_net_message with `ErlDrvBinary2Binary(bin)`
            // as `binp`; the input holds its own count on it.
            let dep = self
                .dist_entry()
                .expect("a distribution port has ERTS_PRTSD_DIST_ENTRY");
            dep.in_.fetch_add(1, Ordering::Relaxed);
            let binp = binary::view(bin);
            return crate::dist::erts_net_message(
                dep,
                self.dist_conn_id(),
                header,
                Some(binp),
                bytes,
            );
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

    /// Set the flags that determine the port control reply type.
    // Port of erts/emulator/beam/io.c (set_port_control_flags), OTP-29.1.1.
    pub(crate) fn set_port_control_flags(&self, flags: c_int) {
        self.f_control_flags().store(flags, Ordering::Release);
    }

    /// Publish the OS process id reported by the driver.
    // Port of erts/emulator/beam/io.c (erl_drv_set_os_pid), OTP-29.1.1.
    pub(crate) fn erl_drv_set_os_pid(&self, pid: i64) {
        self.f_os_pid().store(pid, Ordering::Release);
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
        let sched_lock = self.sched_queues();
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
            resume = self.bpq_disabled_locked();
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

    /// `erl_drv_init_ack(port, res)`: answer the `open_port` waiting on this port with the
    /// port or the error of `res`; an error also ends the port with reason `normal`, then
    /// `res` becomes the driver data.
    // Port of erts/emulator/beam/io.c:2927 (erl_drv_init_ack), OTP-29.1.1.
    pub(crate) fn erl_drv_init_ack(&self, res: DrvData) {
        if !self.has_async_open_port() {
            return;
        }
        let resp = if res == ERL_DRV_ERROR_BADARG {
            Term::atom(atoms::BADARG)
        } else if res == ERL_DRV_ERROR_ERRNO {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            Term::atom(
                global_atoms()
                    .put(
                        arinsal_drv::erl_errno_id(errno).to_bytes(),
                        AtomEncoding::Latin1,
                        true,
                    )
                    .expect("erl_errno_id atom"),
            )
        } else if res == ERL_DRV_ERROR_GENERAL {
            Term::atom(atoms::EINVAL)
        } else {
            self.id()
        };
        crate::port::io::init_ack_send_reply(*self, resp);
        if res == ERL_DRV_ERROR_BADARG || res == ERL_DRV_ERROR_ERRNO || res == ERL_DRV_ERROR_GENERAL
        {
            self.driver_failure_term(Term::atom(atoms::NORMAL), false);
        }
        self.f_drv_data().store(res as usize, Ordering::Release);
    }

    /// Clear the port's I/O queue memory and drop its driver data lock.
    // Port of erts/emulator/beam/io.c:504 (stopq), OTP-29.1.1.
    pub(crate) fn stopq(&self) {
        let pdl = self.f_pdl().swap(0, Ordering::AcqRel) as *mut threads::PortDataLock;
        if !pdl.is_null() {
            threads::pdl_lock(pdl);
        }
        self.locked_ioq(true, |queue| queue.clear());
        if !pdl.is_null() {
            threads::pdl_unlock(pdl);
            threads::pdl_dec(pdl);
        }
    }

    /// Account driver output to the connected process while holding the port lock:
    /// `prt->bytes_in` and the scheduler's `esdp->io.in`.
    // Port of erts/emulator/beam/io.c (driver_output2, driver_output_binary, driver_outputv),
    // OTP-29.1.1.
    pub(crate) fn add_bytes_in(&self, count: usize) {
        let total = self.f_bytes_in().load(Ordering::Relaxed);
        self.f_bytes_in()
            .store(total.wrapping_add(count as u64), Ordering::Relaxed);
        crate::port::io::erts_io_bytes_in(count);
    }

    /// Deliver driver bytes with an empty list header.
    // Port of erts/emulator/beam/io.c (driver_output), OTP-29.1.1.
    pub(crate) fn driver_output(&self, data: Option<&[u8]>) -> c_int {
        self.driver_output2(&[], data)
    }

    /// Deliver a list header followed by driver data in the port's configured mode.
    // Port of erts/emulator/beam/io.c (driver_output2), OTP-29.1.1.
    pub(crate) fn driver_output2(&self, header: &[u8], data: Option<&[u8]>) -> c_int {
        let state = self.f_state().load(Ordering::Acquire);
        if state & SFLG_CLOSING != 0 {
            // io.c:6394: a closing port delivers nothing.
            return 0;
        }
        self.add_bytes_in(header.len() + data.map_or(0, <[u8]>::len));
        if state & SFLG_DISTRIBUTION != 0 {
            // io.c:6402 (`ERTS_PORT_SFLG_DISTRIBUTION`): erts_net_message with
            // ERTS_PRTSD_DIST_ENTRY and ERTS_PRTSD_CONN_ID over the caller's buffer (`bin`
            // NULL), `hbuf` itself when there is no `buf`.
            let dep = self
                .dist_entry()
                .expect("a distribution port has ERTS_PRTSD_DIST_ENTRY");
            let (hbuf, buf) = match data {
                Some(buf) if !buf.is_empty() => (header, buf),
                _ => (&[][..], header),
            };
            dep.in_.fetch_add(1, Ordering::Relaxed);
            return crate::dist::erts_net_message(dep, self.dist_conn_id(), hbuf, None, buf);
        }
        if state & SFLG_LINEBUF_IO != 0 {
            crate::port::io::deliver_linebuf_message(
                self,
                state,
                self.owner_pid(),
                header,
                data.unwrap_or_default(),
            );
        } else {
            crate::port::io::deliver_read_message(
                self,
                state,
                self.owner_pid(),
                header,
                data,
                false,
            );
        }
        0
    }

    /// `driver_failure_term(port, term, eof)`: end the port with `term` (`normal` at `eof`),
    /// answering an `open_port` still waiting for `erl_drv_init_ack` with the port first.
    /// The caller holds `prt->lock`.
    // Port of erts/emulator/beam/io.c:7191 (driver_failure_term), OTP-29.1.1.
    pub(crate) fn driver_failure_term(&self, term: arinsal_term::Term, eof: bool) -> c_int {
        debug_assert!(self.lock().is_locked());
        let state = self.f_state().load(Ordering::Acquire);
        if self.has_async_open_port() {
            crate::port::io::init_ack_send_reply(*self, self.id());
        }
        if eof {
            crate::port::io::flush_linebuf_messages(self, state);
        }
        if state & SFLG_CLOSING != 0 {
            crate::port::io::terminate_port(*self);
        } else if eof && state & SFLG_SOFT_EOF != 0 {
            crate::port::io::deliver_eof(self);
        } else {
            // io.c:7213 "UGLY WORK AROUND": an empty queue lets erts_deliver_port_exit
            // terminate the port instead of flushing it.
            let pdl = self.port_data_lock();
            if !pdl.is_null() {
                threads::pdl_lock(pdl);
            }
            self.with_ioq(|ioq| ioq.set_size(0));
            if !pdl.is_null() {
                threads::pdl_unlock(pdl);
            }
            crate::port::io::erts_deliver_port_exit(
                *self,
                self.id(),
                if eof {
                    arinsal_term::Term::atom(arinsal_term::atoms::NORMAL)
                } else {
                    term
                },
                false,
                false,
            );
        }
        0
    }

    /// `driver_exit(port, err)`: unlink the connected process, then end the port with
    /// `normal` (`err == 0`) or the errno atom of `err`.
    // Port of erts/emulator/beam/io.c:7230 (driver_exit), OTP-29.1.1.
    pub fn driver_exit(&self, err: c_int) -> c_int {
        let connected = self.owner_pid();
        crate::port::io::unlink_proc(*self, connected);
        if err == 0 {
            self.driver_failure_term(arinsal_term::Term::atom(arinsal_term::atoms::NORMAL), false)
        } else {
            self.driver_failure_term(
                arinsal_term::Term::atom(
                    arinsal_term::global_atoms()
                        .put(
                            arinsal_drv::erl_errno_id(err).to_bytes(),
                            arinsal_term::AtomEncoding::Latin1,
                            true,
                        )
                        .expect("erts_atom_put"),
                ),
                false,
            )
        }
    }

    /// `driver_failure(port, code)`: end the port with the integer `code`; `0` is end of file.
    // Port of erts/emulator/beam/io.c:7252 (driver_failure), OTP-29.1.1.
    pub fn driver_failure(&self, code: c_int) -> c_int {
        self.driver_failure_term(arinsal_term::Term::make_small(i64::from(code)), code == 0)
    }

    /// `driver_failure_atom(port, string)`: end the port with the atom `string`.
    // Port of erts/emulator/beam/io.c:7257 (driver_failure_atom), OTP-29.1.1.
    pub fn driver_failure_atom(&self, string: &[u8]) -> c_int {
        self.driver_failure_term(
            arinsal_term::Term::atom(
                arinsal_term::global_atoms()
                    .put(string, arinsal_term::AtomEncoding::Latin1, true)
                    .expect("erts_atom_put"),
            ),
            false,
        )
    }

    /// `driver_failure_posix(port, err)`: end the port with the errno atom of `err`.
    // Port of erts/emulator/beam/io.c:7267 (driver_failure_posix), OTP-29.1.1.
    pub fn driver_failure_posix(&self, err: c_int) -> c_int {
        self.driver_failure_atom(arinsal_drv::erl_errno_id(err).to_bytes())
    }

    /// `driver_failure_eof(port)`: end of file; a `SOFT_EOF` port only delivers `eof`.
    // Port of erts/emulator/beam/io.c:7272 (driver_failure_eof), OTP-29.1.1.
    pub fn driver_failure_eof(&self) -> c_int {
        self.driver_failure_term(arinsal_term::Term::NIL, true)
    }
}
