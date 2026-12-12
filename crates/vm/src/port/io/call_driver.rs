//! Calls into a port's driver callbacks: `start`, `output`, `outputv`, `control`, `call`,
//! `stop`, `flush` and `emergency_close`, with the port lock held.
// Port of erts/emulator/beam/io.c, OTP-29.1.1.

use super::*;
use crate::drv::raw;
use crate::drv::{
    ControlBytes, ControlReply, DRIVER_CALL_KEEP_BUFFER, DrvData, ERL_ONHEAP_BINARY_LIMIT,
    ErlIOVec, PORT_CONTROL_FLAG_BINARY, SFLG_SEND_CLOSED, SFLGS_INVALID_DRIVER_LOOKUP, StartFn,
    binary, task,
};
use std::ffi::{c_char, c_uint, c_void};

impl Port {
    /// Account command data sent to the driver while holding the port lock:
    /// `prt->bytes_out` and the scheduler's `esdp->io.out`.
    // Port of erts/emulator/beam/io.c (call_driver_output, call_driver_outputv), OTP-29.1.1.
    fn add_bytes_out(&self, count: usize) {
        let total = self.f_bytes_out().load(Ordering::Relaxed);
        self.f_bytes_out()
            .store(total.wrapping_add(count as u64), Ordering::Relaxed);
        crate::port::io::erts_io_bytes_out(count);
    }

    /// Consume the pending close acknowledgement before termination removes the port.
    // Port of erts/emulator/beam/io.c (terminate_port), OTP-29.1.1.
    pub fn take_send_closed(&self) -> bool {
        self.f_state()
            .fetch_and(!SFLG_SEND_CLOSED, Ordering::Relaxed)
            & SFLG_SEND_CLOSED
            != 0
    }

    /// `(*driver->start)(ERTS_Port2ErlDrvPort(port), name, opts)`: `name` is the NUL-terminated
    /// `name_buf` of the opener and `opts` its `SysDriverOpts*`. The result is the driver data
    /// or one of the `ERL_DRV_ERROR_*` values.
    // Port of erts/emulator/beam/io.c:713 (erts_open_driver), OTP-29.1.1.
    pub(crate) fn call_driver_start(
        &self,
        start: StartFn,
        name: &mut [u8],
        opts: *mut c_void,
    ) -> DrvData {
        raw::call_driver_start(start, self.handle(), name, opts)
    }

    /// `port->drv_ptr->emergency_close((ErlDrvData) port->drv_data)` of
    /// erts_emergency_close_ports, for a port that is alive or undead.
    // Port of erts/emulator/beam/io.c:7785 (erts_emergency_close_ports), OTP-29.1.1.
    pub(crate) fn emergency_close(&self) {
        if self.f_state().load(Ordering::Relaxed) & SFLGS_INVALID_DRIVER_LOOKUP != 0 {
            return;
        }
        if let Some(emergency_close) = self.f_driver().emergency_close {
            task::call1(emergency_close, self.data());
        }
    }

    /// Run `output` with the port lock held. The caller checked the port state
    /// (port_sig_output / try_imm_drv_call); the callback runs unconditionally.
    ///
    /// Port of erts/emulator/beam/io.c:1468 (call_driver_output), OTP-29.1.1.
    pub fn output(&self, data: &mut [u8], caller: u64) {
        let size = data.len();
        self.set_caller(caller);
        self.call_output(data);
        self.clear_caller();
        self.add_bytes_out(size);
    }

    /// Hand `data` to the `output` callback of a port the caller has locked, with no calling
    /// process.
    // Port of erts/emulator/beam/io.c (erts_raw_port_command), OTP-29.1.1.
    pub(crate) fn erts_raw_port_command(&self, data: &mut [u8]) {
        self.clear_caller();
        self.call_output(data);
    }

    /// `(*prt->drv_ptr->output)(prt->drv_data, data, size)`. `data` is followed by the one
    /// guard byte the callback's buffer has.
    pub(crate) fn call_output(&self, data: &mut [u8]) {
        raw::call_driver_output(self.f_driver().output, self.data(), data);
    }

    /// Run `outputv` with the port lock held. The caller checked the port state
    /// (port_sig_outputv / try_imm_drv_call); the callback runs unconditionally.
    ///
    /// Port of erts/emulator/beam/io.c:1354 (call_driver_outputv), OTP-29.1.1.
    pub fn outputv(&self, ev: &mut ErlIOVec, caller: u64) {
        let size = ev.size;
        self.set_caller(caller);
        self.call_outputv(ev);
        self.clear_caller();
        self.add_bytes_out(size);
    }

    /// `(*prt->drv_ptr->outputv)(prt->drv_data, ev)`.
    pub(crate) fn call_outputv(&self, ev: &mut ErlIOVec) {
        if let Some(outputv) = self.f_driver().outputv {
            raw::call_driver_outputv(outputv, self.data(), ev);
        }
    }

    /// Port of io.c:4018 (call_driver_control) and io.c:4268 (erts_port_control).
    /// The caller holds the port lock and supplies the writable input buffer. `None` is `badarg`.
    pub fn control(&self, command: u32, data: &mut [u8], caller: u64) -> Option<ControlReply> {
        let control = self.f_driver().control?;
        let mut resp_buf = [0u8; ERL_ONHEAP_BINARY_LIMIT];
        let pre: *mut c_char = resp_buf.as_mut_ptr().cast();
        let mut rbuf = pre;
        self.set_caller(caller);
        let cres = raw::call_driver_control(
            control,
            self.data(),
            command,
            data,
            &mut rbuf,
            resp_buf.len(),
        );
        self.clear_caller();
        if cres < 0 {
            return None;
        }
        let size = cres as usize;
        if rbuf.is_null() {
            return Some(ControlReply::Nil);
        }
        // Port of io.c:4100 (write_port_control_result).
        let reply = if self.control_flags() & PORT_CONTROL_FLAG_BINARY != 0 {
            if rbuf == pre {
                ControlReply::Binary(ControlBytes::from_slice(
                    &resp_buf[..size.min(resp_buf.len())],
                ))
            } else {
                ControlReply::DriverBinary(binary::take_binary(rbuf.cast()))
            }
        } else if rbuf == pre {
            ControlReply::List(ControlBytes::from_slice(
                &resp_buf[..size.min(resp_buf.len())],
            ))
        } else {
            let bytes = mem::slice(rbuf.cast::<u8>(), size).to_vec();
            binary::free(rbuf.cast());
            ControlReply::List(bytes.into())
        };
        Some(reply)
    }

    /// Port of io.c:4460 (call_driver_call). The caller holds the port lock and runs
    /// the driver callback epilogue. The argument and reply use external term format.
    /// `None` is `badarg`.
    pub fn call(&self, command: u32, data: &[u8], caller: u64) -> Option<Vec<u8>> {
        let call = self.f_driver().call?;
        let mut input = data.to_vec();
        let mut resp_buf = [0u8; 255];
        let pre: *mut c_char = resp_buf.as_mut_ptr().cast();
        let mut rbuf = pre;
        let mut ret_flags: c_uint = 0;
        self.set_caller(caller);
        let cres = raw::call_driver_call(
            call,
            self.data(),
            command,
            &mut input,
            &mut rbuf,
            resp_buf.len(),
            &mut ret_flags,
        );
        self.clear_caller();
        let reply = if cres <= 0 || rbuf.is_null() {
            None
        } else if rbuf == pre {
            Some(resp_buf[..(cres as usize).min(resp_buf.len())].to_vec())
        } else {
            Some(mem::slice(rbuf.cast::<u8>(), cres as usize).to_vec())
        };
        if rbuf != pre && !rbuf.is_null() && ret_flags & DRIVER_CALL_KEEP_BUFFER == 0 {
            binary::free(rbuf.cast());
        }
        reply.filter(|bytes| bytes.first() == Some(&131))
    }

    /// Port of io.c:3725 (terminate_port): cancel the timer before the driver's stop callback.
    pub fn stop(&self) {
        if self.f_common().timer.load(Ordering::Relaxed) != crate::erl_process::PTMR_NONE {
            crate::erl_process::timer::erts_cancel_port_timer(*self);
        }
        debug_assert!(self.live());
        if let Some(stop) = self.f_driver().stop {
            task::call1(stop, self.data());
        }
        self.erts_port_handle_xports();
    }

    /// Port of io.c:3653 (flush_port).
    /// The driver can terminate the port recursively during the flush callback.
    pub fn flush_port(&self) {
        if let Some(flush) = self.f_driver().flush {
            crate::drv::task::call1(flush, self.data());
        }
        self.erts_port_handle_xports();
        if self.live() && self.queue_len() == 0 {
            crate::port::io::terminate_port(*self);
        }
    }
}
