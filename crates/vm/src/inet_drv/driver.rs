//! The `tcp_inet` / `inet` driver entries, their callbacks and the atoms they use.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_driver_entry, inet_init), OTP-29.1.1.

use super::close::{inet_emergency_close, inet_stop_select, tcp_inet_flush, tcp_inet_stop};
use super::codes::{INET_HIGH_MSGQ_WATERMARK, INET_LOW_MSGQ_WATERMARK, MAGIC};
use super::connect::tcp_inet_process_exit;
use super::ctl::tcp_inet_ctl;
use super::descriptor::{TcpDescriptor, prep_tcp_inet_start};
use super::raw::{self, BUFFER_STACK_KEY};
use super::recv::tcp_inet_input;
use super::send::{IOV_MAX, tcp_inet_command, tcp_inet_commandv, tcp_inet_drv_output};
use super::timers::tcp_inet_timeout;
use crate::Pid;
use crate::drv::{DrvData, DrvPortPtr, ErlDrvEntry, Port};
use arinsal_term::Term;
use arinsal_thr_progress::InitOnceStatic;
use std::sync::atomic::Ordering;

/// The atoms the inet driver sends, put into the atom table once.
// Port of erts/emulator/drivers/common/inet_drv.c (the static `am_*` driver terms that
// `inet_init` sets with INIT_ATOM), OTP-29.1.1.
pub(crate) struct InetAtoms {
    pub(super) inet_reply: Term,
    pub(super) udp_passive: Term,
    pub(crate) udp_error: Term,
    pub(crate) inet_async: Term,
    pub(crate) udp: Term,
    pub(super) tcp: Term,
    pub(super) tcp_closed: Term,
    pub(super) tcp_error: Term,
    pub(super) tcp_passive: Term,
    pub(super) empty_out_q: Term,
    pub(super) sendfile: Term,
}

/// The inet driver's atoms ([`InetAtoms`]), written by `inet_init`.
pub(crate) fn am() -> &'static InetAtoms {
    AM.get()
}

// Port of erts/emulator/drivers/common/inet_drv.c (the static `am_*` terms), OTP-29.1.1.
static AM: InitOnceStatic<InetAtoms> = InitOnceStatic::new();

// Port of erts/emulator/drivers/common/inet_drv.c (inet_init: INIT_ATOM), OTP-29.1.1.
fn init_atoms() {
    AM.init(InetAtoms {
        tcp: crate::atom_cache::put("tcp"),
        udp: crate::atom_cache::put("udp"),
        inet_async: crate::atom_cache::put("inet_async"),
        inet_reply: crate::atom_cache::put("inet_reply"),
        tcp_passive: crate::atom_cache::put("tcp_passive"),
        tcp_closed: crate::atom_cache::put("tcp_closed"),
        tcp_error: crate::atom_cache::put("tcp_error"),
        udp_passive: crate::atom_cache::put("udp_passive"),
        udp_error: crate::atom_cache::put("udp_error"),
        empty_out_q: crate::atom_cache::put("empty_out_q"),
        sendfile: crate::atom_cache::put("sendfile"),
    });
}

/// `driver_flags` of `tcp_inet_driver_entry`: `ERL_DRV_FLAG_USE_PORT_LOCKING |
/// ERL_DRV_FLAG_SOFT_BUSY` (erts/emulator/drivers/common/inet_drv.c).
const DRIVER_FLAGS: i32 = (1 << 0) | (1 << 1);

/// The linked-in `tcp_inet` driver, added to the driver list by `inet_init`. A port of it
/// is a port like any other driver's: process signals run as immediate calls or port
/// tasks, `driver_select` readiness and the port timer schedule port tasks that a scheduler
/// executes with the port locked.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:1348 (`tcp_inet_driver_entry`), OTP-29.1.1.
pub(crate) static TCP_INET_DRIVER_ENTRY: ErlDrvEntry = ErlDrvEntry {
    init: Some(entry::tcp_inet_init),
    start: Some(entry::tcp_inet_start),
    stop: Some(entry::tcp_inet_stop),
    output: Some(entry::tcp_inet_command),
    ready_input: Some(entry::tcp_inet_drv_input),
    ready_output: Some(entry::tcp_inet_drv_output),
    driver_name: c"tcp_inet".as_ptr(),
    control: Some(entry::tcp_inet_ctl),
    timeout: Some(entry::tcp_inet_timeout),
    outputv: Some(entry::tcp_inet_commandv),
    flush: Some(entry::tcp_inet_flush),
    driver_flags: DRIVER_FLAGS,
    process_exit: Some(entry::tcp_inet_process_exit),
    stop_select: Some(entry::inet_stop_select),
    emergency_close: Some(entry::inet_emergency_close),
    ..ErlDrvEntry::EMPTY
};

/// `inet_driver_entry`: the dummy `inet` driver of `driver_tab`. Its `init` adds the TCP
/// and UDP drivers and then removes the dummy.
// Port of erts/emulator/drivers/common/inet_drv.c:1636-1661 (inet_driver_entry), OTP-29.1.1.
pub(crate) static INET_DRIVER_ENTRY: ErlDrvEntry = ErlDrvEntry {
    init: Some(entry::inet_init),
    driver_name: c"inet".as_ptr(),
    ..ErlDrvEntry::EMPTY
};

// Port of erts/emulator/drivers/common/inet_drv.c:4597-4689 (inet_init), OTP-29.1.1.
fn inet_init() -> i32 {
    let n = raw::sysconf_iov_max();
    IOV_MAX.init(if n > 0 { n as usize } else { 16 });
    let mut key = -1;
    if arinsal_drv::erl_drv_thread::erl_drv_tsd_key_create(
        c"inet_buffer_stack_key".as_ptr().cast_mut(),
        &mut key,
    ) != 0
    {
        return -1;
    }
    BUFFER_STACK_KEY.store(key, Ordering::Relaxed);
    init_atoms();
    crate::drv::io::add_driver_entry(&TCP_INET_DRIVER_ENTRY);
    crate::drv::io::add_driver_entry(&crate::inet_udp::UDP_INET_DRIVER_ENTRY);
    crate::drv::io::remove_driver_entry(&INET_DRIVER_ENTRY);
    0
}

/// `(tcp_descriptor *) e`: the descriptor behind `drv_data`.
pub(super) fn sock_of<'a>(data: DrvData) -> &'a mut TcpDescriptor {
    crate::drv::drv_data_mut(data)
}

/// The `ErlDrvEntry` callbacks of `inet` and `tcp_inet` over the `tcp_descriptor` in
/// `drv_data`; each runs with the port lock held.
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_*), OTP-29.1.1.
mod entry {
    use super::{DrvData, DrvPortPtr, Pid, TcpDescriptor, sock_of};
    use crate::drv::{ErlDrvMonitor, ErlIOVec, drvport2port};
    use std::ffi::{c_char, c_uint, c_void};

    // Port of inet_drv.c:4597 (inet_init).
    pub(super) extern "C" fn inet_init() -> i32 {
        super::inet_init()
    }

    // Port of inet_drv.c:11749 (tcp_inet_init).
    pub(super) extern "C" fn tcp_inet_init() -> i32 {
        0
    }

    // Port of inet_drv.c:10862 (inet_emergency_close).
    pub(super) extern "C" fn inet_emergency_close(data: DrvData) {
        super::inet_emergency_close(&sock_of(data).inet);
    }

    // Port of inet_drv.c:11785 (tcp_inet_start).
    pub(super) extern "C" fn tcp_inet_start(
        port: DrvPortPtr,
        _args: *mut c_char,
        _opts: *mut c_void,
    ) -> DrvData {
        let mut desc = super::prep_tcp_inet_start(port);
        if desc.is_null() {
            desc = crate::drv::ERL_DRV_ERROR_ERRNO;
        }
        super::set_default_msgq_limits(drvport2port(port));
        desc
    }

    // Port of inet_drv.c:11895 (tcp_inet_stop) and :10847 (inet_stop: FREE(desc)).
    pub(super) extern "C" fn tcp_inet_stop(data: DrvData) {
        let sock = sock_of(data);
        super::tcp_inet_stop(sock.inet.port(), sock);
        crate::drv::drv_data_free::<TcpDescriptor>(arinsal_alloc::typed::ErtsAlcType::DRV, data);
    }

    // Port of inet_drv.c:12708 (tcp_inet_flush).
    pub(super) extern "C" fn tcp_inet_flush(data: DrvData) {
        let sock = sock_of(data);
        super::tcp_inet_flush(sock.inet.port(), sock);
    }

    // Port of inet_drv.c:12629 (tcp_inet_command).
    pub(super) extern "C" fn tcp_inet_command(data: DrvData, buf: *mut c_char, len: usize) {
        let sock = sock_of(data);
        let port = sock.inet.port();
        super::tcp_inet_command(
            port,
            sock,
            Pid::from_term(port.caller()),
            crate::drv::output_bytes(buf, len),
        );
    }

    // Port of inet_drv.c:12657 (tcp_inet_commandv): refc binaries of the command stay
    // referenced.
    pub(super) extern "C" fn tcp_inet_commandv(data: DrvData, ev: *mut ErlIOVec) {
        let sock = sock_of(data);
        let port = sock.inet.port();
        super::tcp_inet_commandv(
            port,
            sock,
            Pid::from_term(port.caller()),
            crate::drv::outputv_ev(ev),
        );
    }

    // Port of inet_drv.c (tcp_inet_ctl).
    pub(super) extern "C" fn tcp_inet_ctl(
        data: DrvData,
        cmd: c_uint,
        buf: *mut c_char,
        len: usize,
        rbuf: *mut *mut c_char,
        rsize: usize,
    ) -> isize {
        let sock = sock_of(data);
        let port = sock.inet.port();
        super::tcp_inet_ctl(
            port,
            sock,
            Pid::from_internal(port.caller()),
            i64::from(cmd) - super::MAGIC,
            crate::drv::control_bytes(buf, len),
            crate::drv::mem::deref_mut(rbuf).expect("control reply pointer"),
            rsize,
        )
    }

    // Port of inet_drv.c (tcp_inet_drv_input).
    pub(super) extern "C" fn tcp_inet_drv_input(data: DrvData, _event: *mut c_void) {
        let sock = sock_of(data);
        super::tcp_inet_input(sock.inet.port(), sock);
    }

    // Port of inet_drv.c (tcp_inet_drv_output).
    pub(super) extern "C" fn tcp_inet_drv_output(data: DrvData, _event: *mut c_void) {
        let sock = sock_of(data);
        super::tcp_inet_drv_output(sock.inet.port(), sock);
    }

    // Port of inet_drv.c (tcp_inet_timeout).
    pub(super) extern "C" fn tcp_inet_timeout(data: DrvData) {
        let sock = sock_of(data);
        super::tcp_inet_timeout(sock.inet.port(), sock);
    }

    // Port of inet_drv.c (inet_stop_select).
    pub(super) extern "C" fn inet_stop_select(event: *mut c_void, _reserved: *mut c_void) {
        super::inet_stop_select(crate::drv::event_fd(event));
    }

    // Port of inet_drv.c:12732 (tcp_inet_process_exit).
    pub(super) extern "C" fn tcp_inet_process_exit(data: DrvData, monitor: *mut ErlDrvMonitor) {
        let sock = sock_of(data);
        let port = sock.inet.port();
        let monitor =
            crate::drv::mem::deref(monitor.cast_const()).expect("process_exit passes its monitor");
        super::tcp_inet_process_exit(port, sock, monitor);
    }
}

/// The busy message queue limits of a new inet port.
// Port of erts/emulator/drivers/common/inet_drv.c:10875 (set_default_msgq_limits), OTP-29.1.1.
pub(crate) fn set_default_msgq_limits(port: Port) {
    let mut q_high = INET_HIGH_MSGQ_WATERMARK;
    let mut q_low = INET_LOW_MSGQ_WATERMARK;
    port.busy_msgq_limits(Some(&mut q_low), Some(&mut q_high));
}
