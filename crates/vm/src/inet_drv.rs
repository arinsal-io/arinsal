//! `tcp_inet` / `tcp_inet6` port driver.
//!
//! Erlang `prim_inet` talks to this port with `port_control` (`INET_REQ_*`,
//! `TCP_REQ_*` in `inet_int.hrl`, plus `16#03f1a300`) and `port_command`.
//! Replies are `{inet_reply, …}`, `{inet_async, …}`, `{tcp, S, Data}`,
//! `{tcp_closed, S}` and `{tcp_passive, S}`.
//!
//! Port of `erts/emulator/drivers/common/inet_drv.c` (`tcp_inet_ctl`,
//! `tcp_inet_command`, `tcp_message`, `tcp_closed_message`), OTP-29.1.1.
#![deny(unsafe_code)]

use self::raw::{
    BUFFER_STACK_KEY, DrvBinary, InetAsyncTmo, InetDescPtr, sendfile_chunk, set_nonblock,
    sock_sendv, write_control,
};
pub(crate) use self::raw::{alloc_buffer, release_buffer};
use crate::Pid;
use crate::drv::{DrvData, DrvPortPtr, ErlDrvEntry, ErlDrvMonitor, ErlIOVec, Port, layout};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use arinsal_packet::{
    HttpAtom, PacketCallbacks, PacketHttpUri, PacketOptions, PacketState, PacketType, UriType,
    packet_get_body, packet_get_length, packet_parse,
};
use arinsal_term::Term;
use std::borrow::Cow;
use std::ffi::c_char;
use std::mem::MaybeUninit;
use std::ptr;

use arinsal_thr_progress::InitOnceStatic;
use std::os::fd::IntoRawFd;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::atomic::Ordering;

mod inet_ctl;
#[allow(unsafe_code)]
pub(crate) mod raw;
pub(crate) use inet_ctl::{
    INET_ADDRESS_SIZE, INET_AF_UNSPEC, InetAddress, inet_ctl, inet_get_address, inet_set_faddress,
};

// Port of inet_drv.c ERTS_INET_DRV_CONTROL_MAGIC_NUMBER, OTP-29.1.1.
// g_inet_udp
pub(crate) const MAGIC: i64 = 0x03f1_a300;
pub(crate) const INFINITY: u32 = 0xffff_ffff;
const TCP_MAX_PACKET: i32 = 0x400_0000;

// Port of erts/emulator/drivers/common/inet_drv.c:853-866 (tcp_add_flags bits), OTP-29.1.1.
/// Send through the delayed-send timer.
const TCP_ADDF_DELAY_SEND: i32 = 1;
/// Close sent (active mode only).
const TCP_ADDF_CLOSE_SENT: i32 = 2;
/// If receive fails, report `{error, closed}` (passive mode).
const TCP_ADDF_DELAYED_CLOSE_RECV: i32 = 4;
/// If send fails, report `{error, closed}` (passive mode).
const TCP_ADDF_DELAYED_CLOSE_SEND: i32 = 8;
/// An ECONNRESET error occurred on send or shutdown.
const TCP_ADDF_DELAYED_ECONNRESET: i32 = 128;
/// Call shutdown(sock, SHUT_WR) when the queue empties.
const TCP_ADDF_PENDING_SHUT_WR: i32 = 16;
/// Call shutdown(sock, SHUT_RDWR) when the queue empties.
const TCP_ADDF_PENDING_SHUT_RDWR: i32 = 32;
const TCP_ADDF_PENDING_SHUTDOWN: i32 = TCP_ADDF_PENDING_SHUT_WR | TCP_ADDF_PENDING_SHUT_RDWR;
/// Tell the user about an incoming RST.
const TCP_ADDF_SHOW_ECONNRESET: i32 = 64;
/// A shutdown(sock, SHUT_WR) or SHUT_RDWR was made.
const TCP_ADDF_SHUTDOWN_WR_DONE: i32 = 256;
/// Discard driver queue on port close.
const TCP_ADDF_LINGER_ZERO: i32 = 512;
/// Send from the descriptor's duplicated file instead of the port output queue.
const TCP_ADDF_SENDFILE: i32 = 1024;
/// Don't read ahead in packet modes.
const TCP_ADDF_NO_READ_AHEAD: i32 = 2048;

const AM_UNDEFINED: Term = Term::atom(arinsal_term::atoms::UNDEFINED);
// Port of erts/emulator/drivers/common/inet_drv.c:1062-1067, OTP-29.1.1.
const INET_HIGH_WATERMARK: i32 = 1024 * 8;
const INET_LOW_WATERMARK: i32 = 1024 * 4;
const INET_INFINITY: i32 = -1;
const INET_HIGH_MSGQ_WATERMARK: usize = 1024 * 8;
const INET_LOW_MSGQ_WATERMARK: usize = 1024 * 4;

pub(crate) const REQ_OPEN: i64 = 1;
pub(crate) const REQ_CLOSE: i64 = 2;
pub(crate) const REQ_CONNECT: i64 = 3;
const REQ_PEER: i64 = 4;
const REQ_NAME: i64 = 5;
const REQ_BIND: i64 = 6;
const REQ_SETOPTS: i64 = 7;
const REQ_GETOPTS: i64 = 8;
const REQ_GETSTAT: i64 = 11;
pub(crate) const REQ_FDOPEN: i64 = 13;
const REQ_GETFD: i64 = 14;
const REQ_GETTYPE: i64 = 15;
const REQ_GETSTATUS: i64 = 16;
const REQ_GETIFLIST: i64 = 21;
const REQ_IFGET: i64 = 22;
const REQ_SUBSCRIBE: i64 = 24;
const REQ_GETSERVBYNAME: i64 = 17;
const REQ_GETSERVBYPORT: i64 = 18;
const REQ_GETIFADDRS: i64 = 25;
const REQ_ACCEPT: i64 = 26;
pub(crate) const REQ_LISTEN: i64 = 27;
const TCP_REQ_RECV: i64 = 42;
const TCP_REQ_UNRECV: i64 = 43;
const TCP_REQ_SHUTDOWN: i64 = 44;
const TCP_REQ_SENDFILE: i64 = 45;

// Port of erts/emulator/drivers/common/inet_drv.c:766-775 (INET_TYPE_*, INET_PROTO_*),
// OTP-29.1.1.
pub(crate) const INET_TYPE_STREAM: u8 = 1;
pub(crate) const INET_TYPE_DGRAM: u8 = 2;
pub(crate) const INET_PROTO_DEFAULT: u8 = 0;
const INET_PROTO_TCP: u8 = 1;
pub(crate) const INET_PROTO_UDP: u8 = 2;
#[cfg(target_os = "linux")]
const INET_PROTO_MPTCP: u8 = 4;
pub(crate) const AF_INET_CODE: u8 = 1;
pub(crate) const AF_INET6_CODE: u8 = 2;
const AF_ANY: u8 = 3;
const AF_LOOPBACK: u8 = 4;
pub(crate) const AF_LOCAL_CODE: u8 = 5;

// Port of inet_drv.c:874 (INET_OPT_* / INET_LOPT_* / TCP_OPT_*), OTP-29.1.1.
const OPT_REUSEADDR: u8 = 0;
const OPT_KEEPALIVE: u8 = 1;
const OPT_DONTROUTE: u8 = 2;
const OPT_LINGER: u8 = 3;
const OPT_BROADCAST: u8 = 4;
const OPT_OOBINLINE: u8 = 5;
const OPT_SNDBUF: u8 = 6;
const OPT_RCVBUF: u8 = 7;
const OPT_PRIORITY: u8 = 8;
pub(crate) const OPT_TOS: u8 = 9;
const OPT_NODELAY: u8 = 10;
const OPT_MULTICAST_IF: u8 = 11;
const OPT_MULTICAST_TTL: u8 = 12;
const OPT_MULTICAST_LOOP: u8 = 13;
const OPT_ADD_MEMBERSHIP: u8 = 14;
const OPT_DROP_MEMBERSHIP: u8 = 15;
const OPT_V6ONLY: u8 = 16;
const OPT_REUSEPORT: u8 = 17;
const OPT_REUSEPORT_LB: u8 = 18;
const OPT_EXCLUSIVEADDRUSE: u8 = 19;
const OPT_NON_BLOCK_SEND: u8 = 50;
const OPT_BUFFER: u8 = 20;
const OPT_HEADER: u8 = 21;
const OPT_ACTIVE: u8 = 22;
const OPT_PACKET: u8 = 23;
const OPT_MODE: u8 = 24;
const OPT_DELIVER: u8 = 25;
const OPT_EXIT: u8 = 26;
const OPT_HIGH: u8 = 27;
const OPT_LOW: u8 = 28;
const OPT_SEND_TIMEOUT: u8 = 30;
const OPT_DELAY_SEND: u8 = 31;
const OPT_PACKET_SIZE: u8 = 32;
const OPT_READ_PACKETS: u8 = 33;
const OPT_RAW: u8 = 34;
const OPT_SEND_TIMEOUT_CLOSE: u8 = 35;
const OPT_MSGQ_HIGH: u8 = 36;
const OPT_MSGQ_LOW: u8 = 37;
// HAVE_SETNS: Linux OTP 29.1.1 defines it, Darwin does not.
#[cfg(target_os = "linux")]
const OPT_NETNS: u8 = 38;
const OPT_SHOW_ECONNRESET: u8 = 39;
const OPT_LINE: u8 = 40;
pub(crate) const OPT_TCLASS: u8 = 41;
#[cfg(have_so_bindtodevice)]
const OPT_BIND_TO_DEVICE: u8 = 42;
const OPT_RECVTOS: u8 = 43;
const OPT_RECVTCLASS: u8 = 44;
const OPT_PKTOPTIONS: u8 = 45;
pub(crate) const OPT_TTL: u8 = 46;
const OPT_RECVTTL: u8 = 47;
const OPT_NOPUSH: u8 = 48;
const OPT_READ_AHEAD: u8 = 49;
#[cfg(target_os = "linux")]
const OPT_KEEPCNT: u8 = 51;
#[cfg(target_os = "linux")]
const OPT_KEEPIDLE: u8 = 52;
#[cfg(target_os = "linux")]
const OPT_KEEPINTVL: u8 = 53;
#[cfg(target_os = "linux")]
const OPT_USER_TIMEOUT: u8 = 54;
const OPT_DEBUG: u8 = 99;

// Port of erts/emulator/drivers/common/inet_drv.c:951-958 (INET_IFOPT_*) and :973-983
// (INET_IFF_*), OTP-29.1.1.
const INET_IFOPT_ADDR: u8 = 1;
const INET_IFOPT_BROADADDR: u8 = 2;
const INET_IFOPT_DSTADDR: u8 = 3;
const INET_IFOPT_MTU: u8 = 4;
const INET_IFOPT_NETMASK: u8 = 5;
const INET_IFOPT_FLAGS: u8 = 6;
const INET_IFOPT_HWADDR: u8 = 7;

const INET_IFF_UP: i32 = 0x0001;
const INET_IFF_BROADCAST: i32 = 0x0002;
const INET_IFF_LOOPBACK: i32 = 0x0004;
const INET_IFF_POINTTOPOINT: i32 = 0x0008;
const INET_IFF_RUNNING: i32 = 0x0010;
const INET_IFF_MULTICAST: i32 = 0x0020;
const INET_IFF_DOWN: i32 = 0x0100;
const INET_IFF_NBROADCAST: i32 = 0x0200;
const INET_IFF_NPOINTTOPOINT: i32 = 0x0800;

const DELIVER_PORT: i32 = 0;
const MAX_OPT_BUFFER: usize = 64 * 1024;

// Port of erts/emulator/drivers/common/inet_drv.c:792-800 (INET_F_*) and :1026-1044
// (INET_STATE_*, IS_OPEN, IS_CONNECTED, IS_CONNECTING, IS_BUSY), OTP-29.1.1.
pub(crate) const INET_F_OPEN: u32 = 0x0001;
pub(crate) const INET_F_ACTIVE: u32 = 0x0004;
const INET_F_LISTEN: u32 = 0x0008;
const INET_F_CON: u32 = 0x0010;
const INET_F_ACC: u32 = 0x0020;
const INET_F_BUSY: u32 = 0x0080;
/// Multiple clients for one descriptor, i.e. multi-accept.
const INET_F_MULTI_CLIENT: u32 = 0x0100;

pub(crate) const INET_STATE_CLOSED: u32 = 0;
pub(crate) const INET_STATE_OPEN: u32 = INET_F_OPEN;
pub(crate) const INET_STATE_CONNECTED: u32 = INET_STATE_OPEN | INET_F_ACTIVE;
const INET_STATE_LISTENING: u32 = INET_STATE_OPEN | INET_F_LISTEN;
const INET_STATE_CONNECTING: u32 = INET_STATE_OPEN | INET_F_CON;
const INET_STATE_ACCEPTING: u32 = INET_STATE_LISTENING | INET_F_ACC;
const INET_STATE_MULTI_ACCEPTING: u32 = INET_STATE_ACCEPTING | INET_F_MULTI_CLIENT;

pub(crate) fn is_open(desc: &InetDescriptor) -> bool {
    desc.state & INET_F_OPEN == INET_F_OPEN
}

pub(crate) fn is_connected(desc: &InetDescriptor) -> bool {
    desc.state & INET_STATE_CONNECTED == INET_STATE_CONNECTED
}

fn is_connecting(desc: &InetDescriptor) -> bool {
    desc.state & INET_F_CON == INET_F_CON
}

fn is_busy(desc: &InetDescriptor) -> bool {
    desc.state & INET_F_BUSY == INET_F_BUSY
}

/// The atoms the inet driver sends, put into the atom table once.
// Port of erts/emulator/drivers/common/inet_drv.c (the static `am_*` driver terms that
// `inet_init` sets with INIT_ATOM), OTP-29.1.1.
pub(crate) struct InetAtoms {
    pub(crate) inet_reply: Term,
    pub(crate) udp_passive: Term,
    pub(crate) udp_error: Term,
    pub(crate) inet_async: Term,
    pub(crate) udp: Term,
    pub(crate) tcp: Term,
    pub(crate) tcp_closed: Term,
    pub(crate) tcp_error: Term,
    pub(crate) tcp_passive: Term,
    pub(crate) empty_out_q: Term,
    pub(crate) sendfile: Term,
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
fn sock_of<'a>(data: DrvData) -> &'a mut TcpDescriptor {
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

/// The port terminates: waiting operations fail with `closed`, input is dropped, a sendfile's
/// dup'ed descriptor closes and the socket closes. The output queue is already empty or
/// discarded (the port waited in `ERTS_PORT_SFLG_CLOSING`, `tcp_inet_flush`).
// Port of erts/emulator/drivers/common/inet_drv.c:11895 (tcp_inet_stop) and :10847
// (inet_stop, erl_inet_close), OTP-29.1.1.
fn tcp_inet_stop(handle: Port, inner: &mut TcpDescriptor) {
    tcp_close_check(handle, inner);
    tcp_clear_input(inner);
    // TCP_ADDF_SENDFILE: close the dup'ed file descriptor.
    if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 {
        inner.tcp_add_flags &= !TCP_ADDF_SENDFILE;
        drop(inner.sendfile.dup_file_fd.take());
    }
    inet_stop(handle, &mut inner.inet);
}

/// The port is closing with output queued: discard the queue unless it is being written
/// (FD_WRITE selected), `{linger, {true, 0}}` is set or a sendfile is in progress.
// Port of erts/emulator/drivers/common/inet_drv.c:12708 (tcp_inet_flush), OTP-29.1.1.
fn tcp_inet_flush(handle: Port, inner: &mut TcpDescriptor) {
    // Discard send queue to avoid hanging port (OTP-7615).
    let discard_output = inner.inet.event_mask & libc::c_long::from(FD_WRITE) == 0
        || inner.tcp_add_flags & (TCP_ADDF_LINGER_ZERO | TCP_ADDF_SENDFILE) != 0;
    if discard_output {
        tcp_clear_output(handle, inner);
    }
}

/// Fail the operations waiting on a socket that closes: the accepts of a listening socket,
/// a connect, or every queued operation of a connected one.
// Port of erts/emulator/drivers/common/inet_drv.c:11859 (tcp_close_check), OTP-29.1.1.
fn tcp_close_check(handle: Port, inner: &mut TcpDescriptor) {
    // XXX:PaN - multiple clients to handle!
    let state = inner.inet.state;
    if state == INET_STATE_ACCEPTING {
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
        if let Some(this_op) = inner.inet.async_op() {
            demonitor_op(handle, this_op);
        }
        async_error_am(handle, &mut inner.inet, "closed");
    } else if state == INET_STATE_MULTI_ACCEPTING {
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
        while let Some(op) = deq_multi_op(inner) {
            demonitor_op(handle, &op);
            send_async_error(handle, op.id, op.caller, "closed");
        }
    } else if state == INET_STATE_CONNECTING {
        async_error_am(handle, &mut inner.inet, "closed");
    } else if state == INET_STATE_CONNECTED {
        async_error_am_all(handle, &mut inner.inet, "closed");
    }
    clean_multi_timers(handle, inner);
}

/// The `output` entry: the caller tag prefix, then one packet sent with `tcp_send`.
/// Normal sockets use `tcp_inet_commandv`; distribution still uses this one.
// Port of erts/emulator/drivers/common/inet_drv.c:12629 (tcp_inet_command), OTP-29.1.1.
fn tcp_inet_command(handle: Port, inner: &mut TcpDescriptor, caller: Option<Pid>, buf: &[u8]) {
    let Some(buf) = init_caller(&mut inner.inet, caller, buf) else {
        handle.driver_failure_posix(libc::EINVAL);
        return;
    };
    if !is_connected(&inner.inet) {
        std::hint::cold_path();
        inet_reply_error(handle, &mut inner.inet, libc::ENOTCONN);
    } else if tcp_send(handle, inner, buf) == 0 {
        inet_reply_ok(handle, &mut inner.inet);
    }
}

/// The `outputv` entry: the caller tag prefix is in `ev.iov[1]`, the packet is everything
/// after it, with refc binaries referenced.
// Port of erts/emulator/drivers/common/inet_drv.c:12657 (tcp_inet_commandv), OTP-29.1.1.
fn tcp_inet_commandv(
    handle: Port,
    inner: &mut TcpDescriptor,
    caller: Option<Pid>,
    ev: &mut ErlIOVec,
) {
    if !init_caller_iov(&mut inner.inet, caller, ev) {
        std::hint::cold_path();
        handle.driver_failure_posix(libc::EINVAL);
        return;
    }
    tcp_inet_command_ev(handle, inner, ev);
}

/// The packet of `tcp_inet_commandv`, once `init_caller_iov` has taken the caller tag off it:
/// send and reply. Also the body of [`tcp_inet_send`].
// Port of erts/emulator/drivers/common/inet_drv.c:12670-12700 (tcp_inet_commandv), OTP-29.1.1.
#[inline(always)]
fn tcp_inet_command_ev(handle: Port, inner: &mut TcpDescriptor, ev: &mut ErlIOVec) {
    if !is_connected(&inner.inet) {
        if inner.tcp_add_flags & TCP_ADDF_DELAYED_CLOSE_SEND != 0 {
            inner.tcp_add_flags &= !TCP_ADDF_DELAYED_CLOSE_SEND;
            if inner.tcp_add_flags & TCP_ADDF_DELAYED_ECONNRESET != 0 {
                // Don't clear the flag: leave it for the next receive.
                inet_reply_error(handle, &mut inner.inet, libc::ECONNRESET);
            } else {
                inet_reply_error_am(handle, &mut inner.inet, "closed");
            }
        } else {
            inet_reply_error(handle, &mut inner.inet, libc::ENOTCONN);
        }
    } else if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUTDOWN != 0 {
        std::hint::cold_path();
        tcp_shutdown_error(handle, inner, libc::EPIPE);
    } else if tcp_sendv(handle, inner, ev) == 0 {
        inet_reply_ok(handle, &mut inner.inet);
    }
}

/// Beyond erts (docs/runtime/inet-send.md): whether a packet given to the driver now is
/// answered before the driver returns. It is unless data is queued or a sendfile runs: then the
/// packet goes behind them, and at the high watermark its answer waits until they are written.
// The conditions of tcp_sendv in erts/emulator/drivers/common/inet_drv.c:13762, OTP-29.1.1.
#[inline(always)]
pub(crate) fn tcp_inet_answers_at_once(handle: Port) -> bool {
    let inner = sock_of(handle.data());
    inner.tcp_add_flags & TCP_ADDF_SENDFILE == 0 && handle.driver_sizeq() == 0
}

/// Beyond erts (docs/runtime/inet-send.md): `tcp_inet_commandv` for a caller that waits for the
/// answer in the call, after [`tcp_inet_answers_at_once`]. `inet_reply_finish` leaves the answer
/// in `prt->caller`.
#[inline(always)]
pub(crate) fn tcp_inet_send(handle: Port, caller: Pid, ev: &mut ErlIOVec) {
    let inner = sock_of(handle.data());
    inner.inet.caller = caller.into();
    inner.inet.caller_ref = CallerRef::InCall;
    tcp_inet_command_ev(handle, inner, ev);
}

/// `if (desc->busy_on_send) { cancel_multi_timer(desc, port, &tcp_inet_send_timeout);
/// desc->busy_on_send = 0; }`.
fn cancel_send_timer(port: Port, inner: &mut TcpDescriptor) {
    if inner.busy_on_send != 0 {
        cancel_multi_timer(port, inner, tcp_inet_send_timeout);
        inner.busy_on_send = 0;
    }
}

/// The packet header of `len` bytes for `desc->inet.htype` (`TCP_PB_1/2/4`; 3 is
/// `TCP_PB_4`), and its length.
fn tcp_packet_header(htype: i32, len: usize) -> ([u8; 4], usize) {
    let mut buf = [0u8; 4];
    let h_len = match htype {
        1 => {
            buf[0] = len as u8;
            1
        }
        2 => {
            buf[..2].copy_from_slice(&(len as u16).to_be_bytes());
            2
        }
        3 => {
            buf.copy_from_slice(&(len as u32).to_be_bytes());
            4
        }
        _ => 0,
    };
    (buf, h_len)
}

/// Queue behind pending output (or a sendfile in progress); at the high watermark either
/// reply `{error, timeout}` (send_timeout 0) or mark the port busy and start the send timer.
/// 1: the reply is pending or was sent; 0: queued below the watermark.
// Port of erts/emulator/drivers/common/inet_drv.c:13773-13793 (tcp_sendv) and :13883-13903
// (tcp_send), OTP-29.1.1.
fn tcp_check_high(handle: Port, inner: &mut TcpDescriptor, queued: usize) -> i32 {
    if queued < inner.high.max(0) as usize {
        return 0;
    }
    if inner.send_timeout == 0 {
        // Shortcut to speed up polling of the high watermark.
        inet_reply_error_am(handle, &mut inner.inet, "timeout");
        return 1;
    }
    // Mark for the low watermark.
    inner.inet.state |= INET_F_BUSY;
    handle.set_busy_port(true);
    if inner.send_timeout as u32 != INFINITY {
        inner.busy_on_send = 1;
        add_multi_timer(
            handle,
            inner,
            Term::atom(arinsal_term::atoms::UNDEFINED),
            inner.send_timeout as u32,
            tcp_inet_send_timeout,
        );
    }
    1
}

/// Send an `ErlIOVec` without blocking: 0 when sent or queued, 1 when the port became busy
/// (the reply waits in `desc->caller`) or `{error, timeout}` was sent, -1 when the send
/// failed and `tcp_send_error` ran.
// Port of erts/emulator/drivers/common/inet_drv.c:13736 (tcp_sendv), OTP-29.1.1.
fn tcp_sendv(handle: Port, inner: &mut TcpDescriptor, ev: &mut ErlIOVec) -> i32 {
    let len = ev.size;
    let (buf, h_len) = tcp_packet_header(inner.inet.htype, len);
    inet_output_count(&mut inner.inet, len + h_len);
    if h_len > 0 {
        raw::tcp_sendv_header(ev, &buf, h_len);
    }
    let sz = handle.driver_sizeq();
    if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 || sz > 0 {
        handle.driver_enqv(ev, 0);
        return tcp_check_high(handle, inner, sz + ev.size);
    }
    // Shortcut for an empty send.
    if h_len == 0 && len == 0 {
        return 0;
    }
    let vsize = ev.vsize.min(max_vsize() as i32);
    let n = if inet_ignored(&inner.inet) {
        inner.inet.flags |= INET_IGNORE_WRITE;
        0
    } else if inner.tcp_add_flags & TCP_ADDF_DELAY_SEND != 0 {
        handle.driver_enqv(ev, 0);
        add_multi_timer(
            handle,
            inner,
            Term::atom(arinsal_term::atoms::UNDEFINED),
            0,
            tcp_inet_delay_send,
        );
        return 0;
    } else {
        match sock_sendv(inner.inet.s.as_fd(), ev.iov.cast(), vsize) {
            Ok(n) if n == ev.size => return 0,
            Ok(n) => n,
            Err(libc::EAGAIN | libc::EINTR) => 0,
            Err(err) => return tcp_send_error(handle, inner, err),
        }
    };
    handle.driver_enqv(ev, n);
    if !inet_ignored(&inner.inet) {
        sock_select(handle, &mut inner.inet, FD_WRITE | FD_CLOSE, true);
    }
    0
}

/// Send one buffer without blocking; returns as `tcp_sendv`.
// Port of erts/emulator/drivers/common/inet_drv.c:13852 (tcp_send), OTP-29.1.1.
fn tcp_send(handle: Port, inner: &mut TcpDescriptor, ptr: &[u8]) -> i32 {
    let len = ptr.len();
    let (buf, h_len) = tcp_packet_header(inner.inet.htype, len);
    let buf = &buf[..h_len];
    inet_output_count(&mut inner.inet, len + h_len);
    let sz = handle.driver_sizeq();
    if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 || sz > 0 {
        if h_len > 0 {
            handle.driver_enq(buf);
        }
        handle.driver_enq(ptr);
        return tcp_check_high(handle, inner, sz + h_len + len);
    }
    // Shortcut for an empty send.
    if h_len == 0 && len == 0 {
        return 0;
    }
    let fd = inner.inet.s.as_raw_fd();
    let n = if inet_ignored(&inner.inet) {
        inner.inet.flags |= INET_IGNORE_WRITE;
        0
    } else if inner.tcp_add_flags & TCP_ADDF_DELAY_SEND != 0 {
        raw::sock_send(fd, &buf[..0]);
        0
    } else {
        let iov = [
            libc::iovec {
                iov_base: buf.as_ptr().cast_mut().cast(),
                iov_len: h_len,
            },
            libc::iovec {
                iov_base: ptr.as_ptr().cast_mut().cast(),
                iov_len: len,
            },
        ];
        match sock_sendv(inner.inet.s.as_fd(), iov.as_ptr(), iov.len() as i32) {
            Ok(n) if n == len + h_len => return 0,
            Ok(n) => n,
            Err(libc::EAGAIN | libc::EINTR) => 0,
            Err(err) => return tcp_send_error(handle, inner, err),
        }
    };
    if n < h_len {
        handle.driver_enq(&buf[n..]);
        handle.driver_enq(ptr);
    } else {
        handle.driver_enq(&ptr[n - h_len..]);
    }
    if !inet_ignored(&inner.inet) {
        sock_select(handle, &mut inner.inet, FD_WRITE | FD_CLOSE, true);
    }
    0
}

/// An EPIPE that is not the result of our own shutdown(write) is a reset by the peer.
// Port of erts/emulator/drivers/common/inet_drv.c:13690 (tcp_send_error), OTP-29.1.1.
fn tcp_send_error(handle: Port, inner: &mut TcpDescriptor, err: i32) -> i32 {
    let err = if err == libc::EPIPE && inner.tcp_add_flags & TCP_ADDF_SHUTDOWN_WR_DONE == 0 {
        libc::ECONNRESET
    } else {
        err
    };
    tcp_send_or_shutdown_error(handle, inner, err)
}

// Port of erts/emulator/drivers/common/inet_drv.c:13722 (tcp_shutdown_error), OTP-29.1.1.
fn tcp_shutdown_error(handle: Port, inner: &mut TcpDescriptor, err: i32) -> i32 {
    tcp_send_or_shutdown_error(handle, inner, err)
}

/// A failed send or shutdown: an active socket reports `tcp_closed` (after `tcp_error` with
/// show_econnreset) and replies; a passive one closes and leaves `{error, closed}` (or
/// `econnreset`) for the next send or receive. `caller` is the running command's
/// `desc->caller` (`init_caller`), else the busy sender's.
// Port of erts/emulator/drivers/common/inet_drv.c:13613 (tcp_send_or_shutdown_error),
// OTP-29.1.1.
fn tcp_send_or_shutdown_error(handle: Port, inner: &mut TcpDescriptor, err: i32) -> i32 {
    let show_econnreset =
        err == libc::ECONNRESET && inner.tcp_add_flags & TCP_ADDF_SHOW_ECONNRESET != 0;
    // If the port is busy, we must do some clean-up before proceeding.
    if is_busy(&inner.inet) {
        cancel_send_timer(handle, inner);
        inner.inet.state &= !INET_F_BUSY;
        handle.set_busy_port(false);
    }
    if inner.inet.active != INET_PASSIVE {
        let err_atom = if show_econnreset {
            tcp_error_message(handle, "econnreset");
            "econnreset"
        } else {
            "closed"
        };
        tcp_closed_message(handle, inner);
        if inner.tcp_add_flags & TCP_ADDF_SENDFILE == 0 {
            inet_reply_error_am(handle, &mut inner.inet, err_atom);
        }
        if inner.inet.exitf != 0 {
            handle.driver_exit(0);
        } else {
            tcp_desc_close(handle, inner);
        }
    } else {
        // Fails the queued operations (a blocked receiver gets {error, closed}) and cancels
        // the multi timers, before the busy sender is answered.
        tcp_close_check(handle, inner);
        if !inner.inet.caller.is_pid() {
            // No blocking send op to reply to right now: the next send returns
            // {error, closed} rather than {error, enotconn}.
            inner.tcp_add_flags |= TCP_ADDF_DELAYED_CLOSE_SEND;
        } else if inner.tcp_add_flags & TCP_ADDF_SENDFILE == 0 {
            let reason = if show_econnreset {
                "econnreset"
            } else {
                "closed"
            };
            inet_reply_error_am(handle, &mut inner.inet, reason);
        }
        tcp_desc_close(handle, inner);
        // The next receive gets {error, closed} rather than {error, enotconn}: the caller
        // can ignore send errors and handle them in the receive.
        inner.tcp_add_flags |= TCP_ADDF_DELAYED_CLOSE_RECV;
        if show_econnreset {
            // {error, econnreset} instead of {error, closed} on send or receive.
            inner.tcp_add_flags |= TCP_ADDF_DELAYED_ECONNRESET;
        }
    }
    -1
}

// Port of erts/emulator/drivers/common/inet_drv.c:11956 (tcp_inet_ctl), OTP-29.1.1.
fn tcp_inet_ctl(
    handle: Port,
    inner: &mut TcpDescriptor,
    caller: Pid,
    cmd: i64,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    match cmd {
        REQ_OPEN => open_socket(inner, data, rbuf, rsize),
        REQ_FDOPEN => fdopen_socket(inner, data, rbuf, rsize),
        REQ_CLOSE => {
            // Port of inet_drv.c:12259 (INET_REQ_CLOSE: tcp_close_check, tcp_desc_close),
            // OTP-29.1.1.
            tcp_close_check(handle, inner);
            tcp_desc_close(handle, inner);
            ctl_reply_ok(rbuf, rsize)
        }
        REQ_LISTEN => listen_socket(inner, data, rbuf, rsize),
        REQ_CONNECT => connect_socket(handle, inner, data, rbuf, rsize),
        REQ_ACCEPT => accept_socket(handle, inner, caller, data, rbuf, rsize),
        TCP_REQ_RECV => recv_req(handle, inner, data, rbuf, rsize),
        TCP_REQ_UNRECV => unrecv_req(handle, inner, data, rbuf, rsize),
        TCP_REQ_SHUTDOWN => shutdown_sock(handle, inner, data, rbuf, rsize),
        TCP_REQ_SENDFILE => sendfile_req(handle, inner, data, rbuf, rsize),
        _ => inet_ctl(
            handle,
            InetDescPtr::tcp(inner),
            caller,
            cmd,
            data,
            rbuf,
            rsize,
        ),
    }
}

/// Port of inet_drv.c (inet_ctl INET_REQ_GETSERVBYNAME), OTP-29.1.1: `L1 Name L2 Proto`.
fn servbyname_req(data: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
    if data.len() < 2 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let n = usize::from(data[0]);
    // The `=` makes the test include the next length byte.
    if n >= data.len() - 1 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let name = &data[1..1 + n];
    let rest = &data[1 + n..];
    let m = usize::from(rest[0]);
    if m > rest.len() - 1 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let proto = &rest[1..1 + m];
    let (Ok(name), Ok(proto)) = (std::ffi::CString::new(name), std::ffi::CString::new(proto))
    else {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    };
    match arinsal_nif_socket::servbyname(&name, &proto) {
        Some(port) => ctl_reply(INET_REP_OK, &port.to_be_bytes(), rbuf, rsize),
        None => ctl_error(libc::EINVAL, rbuf, rsize),
    }
}

/// Port of inet_drv.c (inet_ctl INET_REQ_GETSERVBYPORT), OTP-29.1.1: `P1 P0 L1 Proto`.
fn servbyport_req(data: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
    if data.len() < 3 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let port = u16::from_be_bytes([data[0], data[1]]);
    let n = usize::from(data[2]);
    if n > data.len() - 3 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let Ok(proto) = std::ffi::CString::new(&data[3..3 + n]) else {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    };
    match arinsal_nif_socket::servbyport(port, &proto) {
        Some(name) => ctl_reply(INET_REP_OK, name.as_bytes(), rbuf, rsize),
        None => ctl_error(libc::EINVAL, rbuf, rsize),
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:11961 (tcp_inet_ctl INET_REQ_OPEN),
// OTP-29.1.1.
fn open_socket(
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    if data.len() != 3 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let domain = match data[0] {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        _ => return ctl_xerror("eafnosupport", rbuf, rsize),
    };
    if data[1] != INET_TYPE_STREAM {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let protocol = match data[2] {
        INET_PROTO_DEFAULT => 0,
        INET_PROTO_TCP => libc::IPPROTO_TCP,
        #[cfg(target_os = "linux")]
        INET_PROTO_MPTCP => libc::IPPROTO_MPTCP,
        _ => return ctl_xerror("eprotonosupport", rbuf, rsize),
    };
    inet_ctl_open(
        &mut inner.inet,
        domain,
        libc::SOCK_STREAM,
        protocol,
        rbuf,
        rsize,
    )
}

// Port of erts/emulator/drivers/common/inet_drv.c:12003 (tcp_inet_ctl INET_REQ_FDOPEN),
// OTP-29.1.1.
fn fdopen_socket(
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    if data.len() != 6 && data.len() != 10 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let domain = match data[0] {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        _ => return ctl_xerror("eafnosupport", rbuf, rsize),
    };
    if data[1] != INET_TYPE_STREAM {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let bound = data.len() == 6 || get_int32(&data[6..]) != 0;
    inet_ctl_fdopen(
        &mut inner.inet,
        domain,
        libc::SOCK_STREAM,
        get_int32(&data[2..]),
        bound,
        rbuf,
        rsize,
    )
}

fn get_int32(buf: &[u8]) -> i32 {
    i32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])
}

/// Open the socket of a closed descriptor.
// Port of erts/emulator/drivers/common/inet_drv.c:5118 (inet_ctl_open), OTP-29.1.1.
pub(crate) fn inet_ctl_open(
    desc: &mut InetDescriptor,
    domain: i32,
    ty: i32,
    protocol: i32,
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    if desc.state != INET_STATE_CLOSED {
        return ctl_xerror("exbadseq", rbuf, rsize);
    }
    #[cfg(target_os = "linux")]
    let netns = crate::drv::mem::cstr(desc.netns).map(std::ffi::CStr::to_bytes);
    #[cfg(not(target_os = "linux"))]
    let netns = None;
    let fd = match open_inet_socket(domain, ty, protocol, netns) {
        Ok(fd) => fd,
        Err(error) => return ctl_error(error, rbuf, rsize),
    };
    set_nonblock(fd.as_raw_fd());
    desc.s = SockFd::new(fd);
    desc.event = libc::c_long::from(desc.s.as_raw_fd());
    desc.state = INET_STATE_OPEN;
    desc.stype = ty;
    desc.sfamily = domain;
    ctl_reply_ok(rbuf, rsize)
}

/// Take an open (and optionally bound) socket of the right type as the port's socket. The
/// port is `prebound`: it never closes the socket.
// Port of erts/emulator/drivers/common/inet_drv.c:5223 (inet_ctl_fdopen), OTP-29.1.1.
pub(crate) fn inet_ctl_fdopen(
    desc: &mut InetDescriptor,
    domain: i32,
    ty: i32,
    s: RawFd,
    bound: bool,
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    if bound {
        // Check that it is a socket and that the socket is bound.
        let mut name = raw::zero_sockaddr_storage();
        let rc = raw::sock_name(s, &mut name);
        if rc < 0 {
            return ctl_error(last_errno(), rbuf, rsize);
        }
        if i32::from(name.ss_family) != domain {
            return ctl_error(libc::EINVAL, rbuf, rsize);
        }
    }
    // `desc->s = s` replaces the socket without closing the one before (C keeps no other
    // reference to it).
    desc.s = SockFd { fd: s };
    desc.event = libc::c_long::from(s);
    // sock_create_event: the socket itself, INVALID_EVENT for INVALID_SOCKET.
    if s == -1 {
        return ctl_error(last_errno(), rbuf, rsize);
    }
    set_nonblock(s);
    desc.state = INET_STATE_OPEN;
    if ty == libc::SOCK_STREAM {
        // Check if connected.
        let mut name = raw::zero_sockaddr_storage();
        let rc = raw::sock_peer(s, &mut name);
        if rc == 0 {
            desc.state = INET_STATE_CONNECTED;
        }
    }
    // Used to prevent a real close since the fd probably comes from an external wrapper
    // program, so it is not certain that we can open it again.
    desc.prebound = 1;
    desc.stype = ty;
    desc.sfamily = domain;
    ctl_reply_ok(rbuf, rsize)
}

/// `INET_REQ_GETFD`.
// Port of erts/emulator/drivers/common/inet_drv.c:11205 (inet_ctl INET_REQ_GETFD), OTP-29.1.1.
fn inet_getfd(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    if !is_open(desc) {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let s = desc.s.as_raw_fd();
    ctl_reply(INET_REP_OK, &s.to_be_bytes(), rbuf, rsize)
}

/// `INET_REQ_GETTYPE`: the `INET_AF_*` of `sfamily` and the `INET_TYPE_*` of `stype`.
// Port of erts/emulator/drivers/common/inet_drv.c:11165 (inet_ctl INET_REQ_GETTYPE),
// OTP-29.1.1.
fn inet_gettype(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    let family = match desc.sfamily {
        libc::AF_INET => AF_INET_CODE,
        libc::AF_INET6 => AF_INET6_CODE,
        libc::AF_UNIX => AF_LOCAL_CODE,
        _ => return ctl_error(libc::EINVAL, rbuf, rsize),
    };
    let ty = match desc.stype {
        libc::SOCK_STREAM => INET_TYPE_STREAM,
        libc::SOCK_DGRAM => INET_TYPE_DGRAM,
        _ => return ctl_error(libc::EINVAL, rbuf, rsize),
    };
    let mut out = [0; 8];
    out[..4].copy_from_slice(&u32::from(family).to_be_bytes());
    out[4..].copy_from_slice(&u32::from(ty).to_be_bytes());
    ctl_reply(INET_REP_OK, &out, rbuf, rsize)
}

fn listen_socket(
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    // Port of inet_drv.c:12042 (INET_REQ_LISTEN), OTP-29.1.1.
    if inner.inet.state == INET_STATE_CLOSED || !is_open(&inner.inet) {
        return ctl_xerror("exbadport", rbuf, rsize);
    }
    if data.len() != 2 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let backlog = i16::from_be_bytes([data[0], data[1]]) as i32;
    // `desc->inet.s`: an open descriptor has its socket.
    let fd = inner.inet.s.as_raw_fd();
    let rc = raw::sock_listen(fd, backlog);
    if rc < 0 {
        return ctl_error(last_errno(), rbuf, rsize);
    }
    inner.inet.state = INET_STATE_LISTENING;
    ctl_reply_ok(rbuf, rsize)
}

fn connect_socket(
    handle: Port,
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    // Port of inet_drv.c:12064 (INET_REQ_CONNECT), OTP-29.1.1.
    if !is_open(&inner.inet) {
        return ctl_xerror("exbadport", rbuf, rsize);
    }
    if is_connected(&inner.inet) {
        return ctl_error(libc::EISCONN, rbuf, rsize);
    }
    if is_connecting(&inner.inet) {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    if data.len() < 6 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let mut buf = &data[4..];
    let len = match inet_set_faddress(inner.inet.sfamily, &mut inner.inet.remote, &mut buf) {
        Ok(len) => len,
        Err(xerror) => return ctl_xerror(xerror, rbuf, rsize),
    };
    let fd = inner.inet.s.as_raw_fd();
    let rc = raw::sock_connect(fd, &inner.inet.remote, len);
    if rc == 0 {
        inner.inet.state = INET_STATE_CONNECTED;
        if inner.inet.active != INET_PASSIVE {
            sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, true);
        }
        return ctl_reply_ok(rbuf, rsize);
    }
    let err = last_errno();
    // Port of inet_drv.c:12098-12114 (EINPROGRESS → sock_select FD_CONNECT and
    // driver_set_timer), OTP-29.1.1. Completion is tcp_inet_output when the
    // poll set reports the socket writable, not a wait inside this call.
    if err == libc::EINPROGRESS || err == libc::EAGAIN || err == libc::EWOULDBLOCK {
        sock_select(handle, &mut inner.inet, FD_CONNECT, true);
        inner.inet.state = INET_STATE_CONNECTING;
        if timeout != INFINITY {
            crate::port::io::driver_set_timer(&handle, u64::from(timeout));
        }
        // erts ignores the result: an open socket that is not connecting has no queued op,
        // so the queue is never full here (C leaves the reply id unset if it were).
        let id = enq_async(handle, &mut inner.inet, REQ_CONNECT as i32).unwrap_or_default();
        return ctl_reply(INET_REP_OK, &id.to_be_bytes(), rbuf, rsize);
    }
    ctl_error(err, rbuf, rsize)
}

/// `INET_REQ_ACCEPT`: a listening socket accepts at once or enters `INET_STATE_ACCEPTING`
/// with the caller as its one async op; a second acceptor moves both into the `multi_*`
/// queue (`INET_STATE_MULTI_ACCEPTING`), where every further one is appended. Each waiting
/// acceptor is monitored.
// Port of erts/emulator/drivers/common/inet_drv.c:12144-12256 (INET_REQ_ACCEPT), OTP-29.1.1.
fn accept_socket(
    handle: Port,
    inner: &mut TcpDescriptor,
    caller: Pid,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    let state = inner.inet.state;
    if (state != INET_STATE_LISTENING
        && state != INET_STATE_ACCEPTING
        && state != INET_STATE_MULTI_ACCEPTING)
        || data.len() != 4
    {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    match state {
        INET_STATE_ACCEPTING => {
            let mut monitor = ErlDrvMonitor::uninit();
            if handle.monitor_process(caller.word() as usize, &mut monitor) != 0 {
                return ctl_xerror("noproc", rbuf, rsize);
            }
            // deq_async_w_tmo + enq_old_multi_op: the single acceptor heads the queue with
            // the time its driver timer has left as its multi-timer.
            if let Some(mut old) = deq_async(&mut inner.inet) {
                let mut omtd = ptr::null_mut();
                if old.tmo.value() != INFINITY {
                    let time_left = crate::port::io::driver_read_timer(&handle);
                    crate::port::io::driver_cancel_timer(&handle);
                    let time_left = if time_left == 0 { 1 } else { time_left };
                    omtd = add_multi_timer(
                        handle,
                        inner,
                        old.caller.into(),
                        u32::try_from(time_left).unwrap_or(u32::MAX),
                        tcp_inet_multi_timeout,
                    );
                }
                old.tmo = InetAsyncTmo { mtd: omtd };
                enq_old_multi_op(inner, old);
            }
            let mut mtd = ptr::null_mut();
            if timeout != INFINITY {
                mtd = add_multi_timer(
                    handle,
                    inner,
                    caller.into(),
                    timeout,
                    tcp_inet_multi_timeout,
                );
            }
            let id = enq_multi_op(inner, caller, mtd, monitor);
            inner.inet.state = INET_STATE_MULTI_ACCEPTING;
            ctl_reply(INET_REP_OK, &id.to_be_bytes(), rbuf, rsize)
        }
        INET_STATE_MULTI_ACCEPTING => {
            let mut monitor = ErlDrvMonitor::uninit();
            if handle.monitor_process(caller.word() as usize, &mut monitor) != 0 {
                return ctl_xerror("noproc", rbuf, rsize);
            }
            let mut mtd = ptr::null_mut();
            if timeout != INFINITY {
                mtd = add_multi_timer(
                    handle,
                    inner,
                    caller.into(),
                    timeout,
                    tcp_inet_multi_timeout,
                );
            }
            let id = enq_multi_op(inner, caller, mtd, monitor);
            ctl_reply(INET_REP_OK, &id.to_be_bytes(), rbuf, rsize)
        }
        _ => match sock_accept(inner) {
            Err(err) if err == libc::EAGAIN || err == libc::EWOULDBLOCK => {
                let mut monitor = ErlDrvMonitor::uninit();
                if handle.monitor_process(caller.word() as usize, &mut monitor) != 0 {
                    return ctl_xerror("noproc", rbuf, rsize);
                }
                // A listening socket has no queued op: the queue is never full here.
                let id = enq_async_w_tmo(
                    handle,
                    &mut inner.inet,
                    REQ_ACCEPT as i32,
                    timeout,
                    Some(monitor),
                )
                .unwrap_or_default();
                inner.inet.state = INET_STATE_ACCEPTING;
                sock_select(handle, &mut inner.inet, FD_ACCEPT, true);
                if timeout != INFINITY {
                    crate::port::io::driver_set_timer(&handle, u64::from(timeout));
                }
                ctl_reply(INET_REP_OK, &id.to_be_bytes(), rbuf, rsize)
            }
            Err(err) => ctl_error(err, rbuf, rsize),
            Ok((fd, remote)) => {
                let Ok(accepted) = tcp_inet_copy(handle, inner, fd, caller) else {
                    return ctl_error(INET_ERRNO_SYSTEM_LIMIT, rbuf, rsize);
                };
                let accepted = sock_of(accepted);
                accepted.inet.remote = remote;
                set_nonblock(accepted.inet.s.as_raw_fd());
                accepted.inet.state = INET_STATE_CONNECTED;
                let id = enq_async(handle, &mut inner.inet, REQ_ACCEPT as i32).unwrap_or_default();
                async_ok_port(handle, &mut inner.inet, accepted.inet.dport);
                ctl_reply(INET_REP_OK, &id.to_be_bytes(), rbuf, rsize)
            }
        },
    }
}

/// A monitored acceptor exited: a multi-acceptor leaves the queue (the listener returns to
/// `INET_STATE_LISTENING` once it is empty); the single acceptor's op and timer go.
// Port of erts/emulator/drivers/common/inet_drv.c:12732 (tcp_inet_process_exit), OTP-29.1.1.
fn tcp_inet_process_exit(handle: Port, inner: &mut TcpDescriptor, monitor: &ErlDrvMonitor) {
    let who = handle.monitored_word(monitor);
    let state = inner.inet.state;
    if state & INET_STATE_MULTI_ACCEPTING == INET_STATE_MULTI_ACCEPTING {
        let Some(who) = crate::drv::termspec::pid(who) else {
            return;
        };
        let Some(op) = remove_multi_op(inner, who) else {
            return;
        };
        let timeout = op.tmo.mtd();
        if !timeout.is_null() {
            remove_multi_timer(handle, inner, timeout);
        }
        if inner.multi_first.is_null() {
            sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
            // Restore state.
            inner.inet.state = INET_STATE_LISTENING;
        }
    } else if state & INET_STATE_ACCEPTING == INET_STATE_ACCEPTING {
        deq_async(&mut inner.inet);
        crate::port::io::driver_cancel_timer(&handle);
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
    }
}

/// Accept a socket and its peer address. The accepted port sets the socket mode.
// Port of erts/emulator/drivers/common/inet_drv.c (sock_accept), OTP-29.1.1.
fn sock_accept(inner: &TcpDescriptor) -> Result<(OwnedFd, InetAddress), i32> {
    if inner.inet.s.as_raw_fd() == -1 {
        return Err(libc::EBADF);
    }
    let mut remote = InetAddress::zeroed();
    let accepted = crate::port::accept_cloexec(&inner.inet.s, &mut remote.0)
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
    Ok((accepted, remote))
}

/// Create a locked port for the accepted socket, owned by `owner`, with the listener's options.
/// `Err` is `INET_ERRNO_SYSTEM_LIMIT` (`driver_create_port` failed; the socket closes).
// Port of erts/emulator/drivers/common/inet_drv.c:11795 (tcp_inet_copy), OTP-29.1.1.
fn tcp_inet_copy(
    handle: Port,
    inner: &TcpDescriptor,
    fd: OwnedFd,
    owner: Pid,
) -> Result<DrvData, ()> {
    let desc = prep_tcp_inet_start(inner.inet.port);
    if desc.is_null() {
        return Err(());
    }
    let copy_desc = sock_of(desc);
    copy_desc.inet.s = SockFd { fd: fd.as_raw_fd() };
    copy_desc.inet.event = libc::c_long::from(fd.as_raw_fd());
    copy_desc.inet.mode = inner.inet.mode;
    copy_desc.inet.exitf = inner.inet.exitf;
    copy_desc.inet.deliver = inner.inet.deliver;
    copy_desc.inet.htype = inner.inet.htype;
    copy_desc.inet.psize = inner.inet.psize;
    copy_desc.inet.stype = inner.inet.stype;
    copy_desc.inet.sfamily = inner.inet.sfamily;
    copy_desc.inet.hsz = inner.inet.hsz;
    copy_desc.inet.bufsz = inner.inet.bufsz;
    copy_desc.high = inner.high;
    copy_desc.low = inner.low;
    copy_desc.send_timeout = inner.send_timeout;
    copy_desc.send_timeout_close = inner.send_timeout_close;
    copy_desc.tcp_add_flags = inner.tcp_add_flags
        & (TCP_ADDF_SHOW_ECONNRESET | TCP_ADDF_LINGER_ZERO | TCP_ADDF_NO_READ_AHEAD);

    let ty = arinsal_alloc::typed::ErtsAlcType::DRV;
    let Some(port) = crate::port::io::driver_create_port(handle, owner, b"tcp_inet", desc as usize)
    else {
        crate::drv::drv_data_free::<TcpDescriptor>(ty, desc);
        return Err(());
    };
    // The fd now belongs to the accepted port. Its individual lock is still on xports.
    std::mem::forget(fd);
    let (mut q_low, mut q_high) = (0, 0);
    handle.busy_msgq_limits(Some(&mut q_low), Some(&mut q_high));
    port.busy_msgq_limits(Some(&mut q_low), Some(&mut q_high));
    let copy_desc = sock_of(desc);
    copy_desc.inet.port = port.handle();
    copy_desc.inet.dport = port.id();
    Ok(desc)
}

/// `INET_REQ_GETSTAT`: `put_int32` keeps the low 32 bits of each `unsigned long`.
// Port of erts/emulator/drivers/common/inet_drv.c:10732 (inet_fill_stat), OTP-29.1.1.
fn inet_fill_stat(port: Port, desc: &InetDescriptor, data: &[u8], dst: *mut c_char) -> isize {
    let mut used = 1;
    write_control(dst, 0, &[INET_REP_OK]);
    for &op in data {
        write_control(dst, used, &[op]);
        used += 1;
        let val: u64 = match op {
            1 => desc.recv_cnt,
            2 => desc.recv_max,
            3 => desc.recv_avg as u64,
            4 => desc.recv_dvi.abs() as u64,
            5 => desc.send_cnt,
            6 => desc.send_max,
            7 => desc.send_avg as u64,
            8 => port.driver_sizeq() as u64,
            9 | 10 => {
                let val = if op == 9 {
                    desc.recv_oct
                } else {
                    desc.send_oct
                };
                write_control(dst, used, &val.to_be_bytes());
                used += 8;
                continue;
            }
            _ => return -1,
        };
        write_control(dst, used, &(val as u32).to_be_bytes());
        used += 4;
    }
    used as isize
}

/// A subscriber list starts in `inet_descriptor`; only later subscribers need a node.
// Port of erts/emulator/drivers/common/inet_drv.c (subs_list), OTP-29.1.1.
#[repr(C)]
struct SubsList {
    subscriber: Term,
    next: *mut SubsList,
}

/// `save_subscriber`: the first subscriber stays at the head, later ones go right behind it.
// Port of erts/emulator/drivers/common/inet_drv.c (save_subscriber), OTP-29.1.1.
fn save_subscriber(subs: &mut SubsList, pid: Pid) -> bool {
    if subs.subscriber == Term::NON_VALUE {
        subs.subscriber = pid.into();
        subs.next = ptr::null_mut();
    } else {
        let next = crate::drv::drv_data_alloc(
            ErtsAlcType::DRV,
            SubsList {
                subscriber: pid.into(),
                next: subs.next,
            },
        );
        if next.is_null() {
            return false;
        }
        subs.next = next.cast();
    }
    true
}

// Port of erts/emulator/drivers/common/inet_drv.c (free_subscribers), OTP-29.1.1.
fn free_subscribers(subs: &mut SubsList) {
    let mut at = subs.next;
    while let Some(node) = crate::drv::mem::deref(at) {
        let next = node.next;
        crate::drv::drv_data_free::<SubsList>(ErtsAlcType::DRV, at.cast());
        at = next;
    }
    subs.subscriber = Term::NON_VALUE;
    subs.next = ptr::null_mut();
}

/// Send `{empty_out_q, S}` to every subscriber and free the list.
// Port of erts/emulator/drivers/common/inet_drv.c:10794 (send_empty_out_q_msgs), OTP-29.1.1.
fn send_empty_out_q_msgs(handle: Port, inner: &mut TcpDescriptor) {
    let subs = &mut inner.inet.empty_out_q_subs;
    if subs.subscriber == Term::NON_VALUE {
        return;
    }
    let mut spec = Spec::<6>::new();
    spec.atom(am().empty_out_q).port(inner.inet.dport).tuple(2);
    send_to_subscribers(handle, subs, true, &spec);
}

// Port of erts/emulator/drivers/common/inet_drv.c:15844 (send_to_subscribers), OTP-29.1.1.
fn send_to_subscribers<const N: usize>(
    port: Port,
    subs: &mut SubsList,
    free_subs: bool,
    msg: &Spec<'_, N>,
) {
    if subs.subscriber == Term::NON_VALUE {
        return;
    }
    erl_drv_send_term(port, Pid::from_internal(subs.subscriber), msg);
    let mut at = subs.next;
    while let Some(node) = crate::drv::mem::deref(at) {
        erl_drv_send_term(port, Pid::from_internal(node.subscriber), msg);
        let next = node.next;
        if free_subs {
            crate::drv::drv_data_free::<SubsList>(ErtsAlcType::DRV, at.cast());
        }
        at = next;
    }
    if free_subs {
        subs.subscriber = Term::NON_VALUE;
        subs.next = ptr::null_mut();
    }
}

/// `INET_REQ_GETIFLIST`: the names of the interfaces with an IPv4 or IPv6 address, from
/// `SIOCGIFCONF` on the port's socket.
// Port of erts/emulator/drivers/common/inet_drv.c:5671 (inet_ctl_getiflist), OTP-29.1.1.
fn inet_ctl_getiflist(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    let s = desc.s.as_raw_fd();
    let (ifbuf, ifc_len) = match get_ifconf(s) {
        Ok(buf) => buf,
        Err(err) => return ctl_error(err, rbuf, rsize),
    };
    let buf = crate::drv::mem::slice(ifbuf, ifc_len);
    let sbuf = crate::drv::binary::alloc(ifc_len + 1).cast::<c_char>();
    if sbuf.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, ifc_len + 1);
    }
    write_control(sbuf, 0, &[INET_REP_OK]);
    let mut used = 1;
    let mut i = 0;
    let ifreq = std::mem::size_of::<libc::ifreq>();
    let name_len = libc::IFNAMSIZ;
    loop {
        if i + name_len + 2 > buf.len() {
            break;
        }
        // n = sizeof(ifr_name) + SIZEA(ifr_addr): BSD sockaddrs carry sa_len and a one-byte
        // family; Linux entries are all sizeof(struct ifreq) with a native-endian family.
        #[cfg(target_os = "macos")]
        let (n, family) = {
            let sa_len = buf[i + name_len] as usize;
            let sa_size = sa_len.max(std::mem::size_of::<libc::sockaddr>());
            (
                (name_len + sa_size).max(ifreq),
                i32::from(buf[i + name_len + 1]),
            )
        };
        #[cfg(not(target_os = "macos"))]
        let (n, family) = (
            ifreq,
            i32::from(u16::from_ne_bytes([
                buf[i + name_len],
                buf[i + name_len + 1],
            ])),
        );
        if i + n > buf.len() {
            break;
        }
        if family == libc::AF_INET6 || family == libc::AF_INET {
            let name = &buf[i..i + name_len];
            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
            write_control(sbuf, used, &name[..end]);
            used += end;
            write_control(sbuf, used, &[0]);
            used += 1;
        }
        i += n;
        if i >= buf.len() {
            break;
        }
    }
    crate::drv::binary::free(ifbuf.cast());
    *rbuf = sbuf;
    used as isize
}

/// `get_ifconf`: `SIOCGIFCONF` into a buffer grown until the kernel's answer stops growing.
// Port of erts/emulator/drivers/common/inet_drv.c:5643 (get_ifconf), OTP-29.1.1.
fn get_ifconf(s: RawFd) -> Result<(*mut u8, usize), i32> {
    let mut ifc_len = 0;
    let mut buflen = 100 * std::mem::size_of::<libc::ifreq>();
    let mut buf = crate::drv::binary::alloc(buflen).cast::<u8>();
    if buf.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, buflen);
    }
    loop {
        match raw::sock_ifconf(s, buf, buflen) {
            Err(res) => {
                if res != libc::EINVAL || ifc_len != 0 {
                    crate::drv::binary::free(buf.cast());
                    return Err(res);
                }
            }
            Ok(len) => {
                if len == ifc_len {
                    // buf large enough
                    return Ok((buf, len));
                }
                ifc_len = len;
            }
        }
        buflen += 10 * std::mem::size_of::<libc::ifreq>();
        buf = crate::drv::binary::realloc(buf.cast(), buflen).cast();
        if buf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, buflen);
        }
    }
}

/// `IFGET_FLAGS(cflags)`.
fn ifget_flags(cflags: u32) -> i32 {
    // Port of inet_drv.c:5476 (IFGET_FLAGS), OTP-29.1.1.
    let mut flags = 0i32;
    if cflags & libc::IFF_UP as u32 != 0 {
        flags |= INET_IFF_UP | INET_IFF_RUNNING;
    }
    if cflags & libc::IFF_BROADCAST as u32 != 0 {
        flags |= INET_IFF_BROADCAST;
    }
    if cflags & libc::IFF_LOOPBACK as u32 != 0 {
        flags |= INET_IFF_LOOPBACK;
    }
    if cflags & libc::IFF_POINTOPOINT as u32 != 0 {
        flags |= INET_IFF_POINTTOPOINT;
    }
    if cflags & libc::IFF_MULTICAST as u32 != 0 {
        flags |= INET_IFF_MULTICAST;
    }
    flags
}

/// `TCP_REQ_RECV`: `enq_async`, then `tcp_recv` (`tcp_inet_recv`).
fn recv_req(
    handle: Port,
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    // Port of inet_drv.c:12268 (TCP_REQ_RECV), OTP-29.1.1.
    if !is_connected(&inner.inet) {
        if inner.tcp_add_flags & TCP_ADDF_DELAYED_CLOSE_RECV != 0 {
            inner.tcp_add_flags &= !(TCP_ADDF_DELAYED_CLOSE_RECV | TCP_ADDF_DELAYED_CLOSE_SEND);
            if inner.tcp_add_flags & TCP_ADDF_DELAYED_ECONNRESET != 0 {
                inner.tcp_add_flags &= !TCP_ADDF_DELAYED_ECONNRESET;
                return ctl_error(libc::ECONNRESET, rbuf, rsize);
            }
            return ctl_xerror("closed", rbuf, rsize);
        }
        return ctl_error(libc::ENOTCONN, rbuf, rsize);
    }
    if inner.inet.active != INET_PASSIVE || data.len() != 8 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let length = i32::from_be_bytes(data[4..8].try_into().unwrap());
    if inner.inet.htype != 0 && length != 0 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    if !(0..=TCP_MAX_PACKET).contains(&length) {
        return ctl_error(libc::ENOMEM, rbuf, rsize);
    }
    let Some(id) = enq_async(handle, &mut inner.inet, TCP_REQ_RECV as i32) else {
        return ctl_error(libc::EALREADY, rbuf, rsize);
    };
    tcp_inet_recv(handle, inner, length as usize, timeout);
    ctl_reply(INET_REP_OK, &id.to_be_bytes(), rbuf, rsize)
}

fn shutdown_sock(
    port: Port,
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    // Port of inet_drv.c:12339 (TCP_REQ_SHUTDOWN), OTP-29.1.1.
    if !is_connected(&inner.inet) {
        return ctl_error(libc::ENOTCONN, rbuf, rsize);
    }
    if data.len() != 1 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let how = i32::from(data[0]);
    if how != libc::SHUT_RD && port.driver_sizeq() > 0 {
        if how == libc::SHUT_WR {
            inner.tcp_add_flags |= TCP_ADDF_PENDING_SHUT_WR;
        } else if how == libc::SHUT_RDWR {
            inner.tcp_add_flags |= TCP_ADDF_PENDING_SHUT_RDWR;
        }
        return ctl_reply_ok(rbuf, rsize);
    }
    let fd = inner.inet.s.as_raw_fd();
    let rc = raw::sock_shutdown(fd, how);
    if rc < 0 {
        if how != libc::SHUT_RD {
            inner.tcp_add_flags |= TCP_ADDF_SHUTDOWN_WR_DONE;
        }
        return ctl_error(last_errno(), rbuf, rsize);
    }
    ctl_reply_ok(rbuf, rsize)
}

/// Shutdown on the socket once the queue has emptied.
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_shutdown_async), OTP-29.1.1.
fn tcp_shutdown_async(handle: Port, inner: &mut TcpDescriptor) {
    let how = if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUT_WR != 0 {
        libc::SHUT_WR
    } else {
        libc::SHUT_RDWR
    };
    let fd = inner.inet.s.as_raw_fd();
    if raw::sock_shutdown(fd, how) < 0 {
        tcp_shutdown_error(handle, inner, last_errno());
    } else {
        inner.tcp_add_flags |= TCP_ADDF_SHUTDOWN_WR_DONE;
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:1549 (NEW_ASYNC_ID), OTP-29.1.1.
fn new_async_id(desc: &mut InetDescriptor) -> i32 {
    let id = desc.op_ref & 0xffff;
    desc.op_ref = desc.op_ref.wrapping_add(1);
    id
}

/// Update the statistics on output packets.
// Port of erts/emulator/drivers/common/inet_drv.c:11560 (inet_output_count), OTP-29.1.1.
pub(crate) fn inet_output_count(desc: &mut InetDescriptor, len: usize) {
    let mut n = desc.send_cnt.wrapping_add(1);
    let avg = desc.send_avg;
    desc.send_oct = desc.send_oct.wrapping_add(len as u64);
    if n == 0 {
        // WRAP, use old avg as input to a new sequence
        n = 1;
    }
    desc.send_avg += (len as f64 - avg) / n as f64;
    if len as u64 > desc.send_max {
        desc.send_max = len as u64;
    }
    desc.send_cnt = n;
}

/// Update the statistics on input packets.
// Port of erts/emulator/drivers/common/inet_drv.c:11585 (inet_input_count), OTP-29.1.1.
pub(crate) fn inet_input_count(desc: &mut InetDescriptor, len: usize) {
    let mut n = desc.recv_cnt.wrapping_add(1);
    let mut avg = desc.recv_avg;
    desc.recv_oct = desc.recv_oct.wrapping_add(len as u64);
    if n == 0 {
        // WRAP
        n = 1;
    }
    // average packet length
    avg += (len as f64 - avg) / n as f64;
    desc.recv_avg = avg;
    if len as u64 > desc.recv_max {
        desc.recv_max = len as u64;
    }
    // average deviation from average packet length
    let dvi = desc.recv_dvi;
    desc.recv_dvi = dvi + ((len as f64 - avg) - dvi) / n as f64;
    desc.recv_cnt = n;
}

/// `MAX_VSIZE`: the most entries one `sock_sendv` passes.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:1319-1321 and :4532-4537
/// (`iov_max = sysconf(_SC_IOV_MAX)`, POSIX minimum 16), OTP-29.1.1.
fn max_vsize() -> usize {
    *IOV_MAX.get()
}

// Port of erts/emulator/drivers/common/inet_drv.c (static int iov_max), OTP-29.1.1.
static IOV_MAX: InitOnceStatic<usize> = InitOnceStatic::new();

/// The queue dropped to the low watermark: a busy sender is released and gets `ok`.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14350-14360 (tcp_inet_output) and
/// :14006-14021 (tcp_sendfile_completed), OTP-29.1.1.
fn release_unbusy(handle: Port, inner: &mut TcpDescriptor, queued: usize) {
    if is_busy(&inner.inet) && queued <= inner.low.max(0) as usize {
        inner.inet.state &= !INET_F_BUSY;
        handle.set_busy_port(false);
        // If we have a timer then cancel it, and send ok to the client.
        cancel_send_timer(handle, inner);
        inet_reply_ok(handle, &mut inner.inet);
    }
}

/// Port of erts/emulator/drivers/common/inet_drv.c:1498-1511 (`tcp_descriptor.sendfile`),
/// OTP-29.1.1.
#[repr(C)]
#[derive(Default)]
struct Sendfile {
    /// Bytes queued when sendfile was issued; they go out before the file.
    ioq_skip: usize,
    /// The file handle to send from, duplicated when sendfile is issued.
    dup_file_fd: Option<OwnedFd>,
    bytes_sent: u64,
    offset: u64,
    length: u64,
}

// Port of erts/emulator/drivers/common/inet_drv.c:12380-12441 (TCP_REQ_SENDFILE with
// HAVE_SENDFILE), OTP-29.1.1.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sendfile_req(
    handle: Port,
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    const REQUIRED_LEN: usize = std::mem::size_of::<i32>() + std::mem::size_of::<u64>() * 2;
    if data.len() != REQUIRED_LEN {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    } else if !is_connected(&inner.inet) || inner.inet.s.as_raw_fd() == -1 {
        return ctl_error(libc::ENOTCONN, rbuf, rsize);
    } else if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 {
        // prim_inet.erl lets only the controlling process sendfile; erts checks anyway.
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let raw_file_fd = i32::from_ne_bytes(data[0..4].try_into().unwrap());
    // inet_drv.c:12409 dups the handle with close-on-exec already set.
    let dup_file_fd = match crate::port::duplicate_fd(raw_file_fd) {
        Ok(fd) => fd,
        Err(error) => return ctl_error(error.raw_os_error().unwrap_or(libc::EINVAL), rbuf, rsize),
    };
    let offset = u64::from_be_bytes(data[4..12].try_into().unwrap());
    let length = u64::from_be_bytes(data[12..20].try_into().unwrap());
    inner.sendfile = Sendfile {
        ioq_skip: handle.driver_sizeq(),
        dup_file_fd: Some(dup_file_fd),
        bytes_sent: 0,
        offset,
        length,
    };
    inner.tcp_add_flags |= TCP_ADDF_SENDFILE;
    // See if we can finish sending without selecting & rescheduling.
    if tcp_inet_sendfile(handle, inner) == 0 && inner.sendfile.length > 0 {
        sock_select(handle, &mut inner.inet, FD_WRITE, true);
    }
    ctl_reply_ok(rbuf, rsize)
}

// Port of erts/emulator/drivers/common/inet_drv.c:12442-12444 (TCP_REQ_SENDFILE without
// HAVE_SENDFILE), OTP-29.1.1: configure checks sendfile only on Linux, the BSDs and Darwin.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sendfile_req(
    _handle: Port,
    _inner: &mut TcpDescriptor,
    _data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    ctl_error(libc::ENOTSUP, rbuf, rsize)
}

/// Send the queue's head and then the file: 0 while the socket would block, else the
/// completion's or the error's result (`-1` after a socket error).
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14077-14227 (tcp_inet_sendfile),
/// OTP-29.1.1.
fn tcp_inet_sendfile(port: Port, inner: &mut TcpDescriptor) -> i32 {
    enum Step {
        Blocked,
        Completed,
        SocketError(i32),
    }
    let s = inner.inet.s.as_raw_fd();
    if s == -1 {
        return 0;
    }
    let step = 'done: {
        let sf = &mut inner.sendfile;
        // If there was any data in the queue by the time sendfile was issued, it goes
        // first. Busy status is not cleared until the file is sent.
        while sf.ioq_skip > 0 {
            assert!(
                port.driver_sizeq() >= sf.ioq_skip,
                "ioq smaller than sendfile.ioq_skip"
            );
            let (iov, _) = port.driver_peekq();
            let head = crate::drv::mem::deref(iov).expect("ioq empty when sendfile.ioq_skip > 0");
            let bytes_to_send = sf.ioq_skip.min(head.iov_len);
            let bytes = crate::drv::mem::slice(head.iov_base.cast::<u8>(), bytes_to_send);
            let n = raw::sock_send(s, bytes);
            if n >= 0 {
                sf.ioq_skip -= n as usize;
                port.driver_deq(n as usize);
            } else {
                let err = last_errno();
                if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                    break 'done Step::Blocked;
                } else if err != libc::EINTR {
                    break 'done Step::SocketError(err);
                }
            }
        }
        while sf.length > 0 {
            // For some reason the maximum ssize_t cannot be used as the max size.
            // 1GB seems to work on all platforms.
            const SENDFILE_CHUNK_SIZE: u64 = (1 << 30) - 1;
            let bytes_to_send = SENDFILE_CHUNK_SIZE.min(sf.length);
            let file = sf
                .dup_file_fd
                .as_ref()
                .expect("sendfile owns its duplicate");
            let (n, err) = sendfile_chunk(s, file.as_raw_fd(), sf.offset, bytes_to_send);
            if n > 0 {
                sf.bytes_sent += n as u64;
                sf.offset += n as u64;
                sf.length -= n as u64;
            } else if n == 0 {
                // EOF.
                sf.length = 0;
                break;
            } else if err != libc::EINTR {
                if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
                    break 'done Step::SocketError(err);
                }
                break;
            }
        }
        if sf.length == 0 {
            Step::Completed
        } else {
            Step::Blocked
        }
    };
    match step {
        Step::Blocked => 0,
        Step::Completed => tcp_sendfile_completed(port, inner),
        Step::SocketError(err) => {
            tcp_sendfile_aborted(port, err);
            // tcp_send_error closes the socket; the sendfile state stays until the port
            // stops, as in erts.
            tcp_send_error(port, inner, err)
        }
    }
}

/// Port of erts/emulator/drivers/common/inet_drv.c:13987-14046 (tcp_sendfile_completed),
/// OTP-29.1.1.
fn tcp_sendfile_completed(handle: Port, inner: &mut TcpDescriptor) -> i32 {
    // Clears TCP_ADDF_SENDFILE and closes the dup'ed descriptor.
    let bytes_sent = inner.sendfile.bytes_sent;
    inner.tcp_add_flags &= !TCP_ADDF_SENDFILE;
    drop(inner.sendfile.dup_file_fd.take());
    // Busy status was deferred until now; more data may have been queued meanwhile.
    let queued = handle.driver_sizeq();
    release_unbusy(handle, inner, queued);
    if queued == 0 {
        sock_select(handle, &mut inner.inet, FD_WRITE, false);
        send_empty_out_q_msgs(handle, inner);
        // tcp_shutdown_async
        if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUTDOWN != 0 {
            tcp_shutdown_async(handle, inner);
        }
    }
    let mut spec = Spec::<
        { LOAD_PORT_CNT + LOAD_TUPLE_CNT * 2 + LOAD_ATOM_CNT * 2 + LOAD_UINT_CNT * 2 },
    >::new();
    spec.atom(am().sendfile)
        .port(handle.id())
        .atom(Term::atom(arinsal_term::atoms::OK))
        .uint(bytes_sent & 0xFFFF_FFFF)
        .uint(bytes_sent >> 32)
        .tuple(3)
        .tuple(3);
    erl_drv_output_term(handle, &spec)
}

/// Port of erts/emulator/drivers/common/inet_drv.c:14048-14075 (tcp_sendfile_aborted),
/// OTP-29.1.1: the reason in `{sendfile, S, {error, Reason}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:14047 (tcp_sendfile_aborted), OTP-29.1.1.
fn tcp_sendfile_aborted(handle: Port, socket_error: i32) -> i32 {
    let reason = match socket_error {
        libc::ECONNRESET | libc::ENOTCONN | libc::EPIPE => Cow::Borrowed("closed"),
        _ => errno_str(socket_error),
    };
    let mut spec = Spec::<{ LOAD_PORT_CNT + LOAD_TUPLE_CNT * 2 + LOAD_ATOM_CNT * 3 }>::new();
    spec.atom(am().sendfile)
        .port(handle.id())
        .atom(Term::atom(arinsal_term::atoms::ERROR))
        .atom(crate::atom_cache::put(&reason))
        .tuple(2)
        .tuple(3);
    erl_drv_output_term(handle, &spec)
}

/// `desc->s`: the socket of an inet port (`INVALID_SOCKET` is `None`). The descriptor does
/// not close it: `desc_close` deselects it with `ERL_DRV_USE` and `inet_stop_select` closes
/// it once check_io lets go of it; a prebound socket (`inet_ctl_fdopen`) is never closed.
#[repr(transparent)]
pub(crate) struct SockFd {
    fd: RawFd,
}

impl SockFd {
    /// `desc->s = s`: the descriptor takes the socket over; from here only
    /// `inet_stop_select` closes it.
    pub(crate) fn new(fd: OwnedFd) -> Self {
        Self {
            fd: fd.into_raw_fd(),
        }
    }
}

impl AsRawFd for SockFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl AsFd for SockFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        raw::sock_borrow(&self.fd)
    }
}

/// `inet_emergency_close`: close the socket of any (UDP or TCP) descriptor before a crash
/// dump, without deselecting it.
// Port of erts/emulator/drivers/common/inet_drv.c:10862 (inet_emergency_close), OTP-29.1.1.
pub(crate) fn inet_emergency_close(desc: &InetDescriptor) {
    if desc.s.as_raw_fd() != -1 {
        raw::sock_close(desc.s.as_raw_fd());
    }
}

/// `inet_stop_select`: check_io released the socket (or it was never selected, or it is
/// ignored by this driver): close it.
// Port of erts/emulator/drivers/common/inet_drv.c:4625 (inet_stop_select), OTP-29.1.1.
pub(crate) fn inet_stop_select(event: RawFd) {
    raw::sock_close(event);
}

/// `desc->mode`.
// Port of erts/emulator/drivers/common/inet_drv.c:778-779 (INET_MODE_*), OTP-29.1.1.
pub(crate) const INET_MODE_LIST: i32 = 0;
pub(crate) const INET_MODE_BINARY: i32 = 1;
/// `desc->active`.
// Port of erts/emulator/drivers/common/inet_drv.c:786-789 (INET_PASSIVE ..), OTP-29.1.1.
pub(crate) const INET_PASSIVE: i32 = 0;
pub(crate) const INET_ONCE: i32 = 2;
pub(crate) const INET_MULTI: i32 = 3;
/// `desc->deliver`.
pub(crate) const INET_DELIVER_TERM: i32 = 1;
/// `desc->recv_cmsgflags`.
// Port of erts/emulator/drivers/common/inet_drv.c:1008-1010 (INET_CMSG_*), OTP-29.1.1.
pub(crate) const INET_CMSG_RECVTOS: i32 = 1 << 0;
pub(crate) const INET_CMSG_RECVTCLASS: i32 = 1 << 1;
pub(crate) const INET_CMSG_RECVTTL: i32 = 1 << 2;
/// `desc->flags`.
// Port of erts/emulator/drivers/common/inet_drv.c:1013 (INET_FLG_BUFFER_SET), OTP-29.1.1.
pub(crate) const INET_FLG_BUFFER_SET: i32 = 1 << 0;
// Port of erts/emulator/drivers/common/inet_drv.c:1014-1019 (INET_FLG_IS_IGNORED*) and
// :1078-1082 (INET_IGNORE_*), OTP-29.1.1.
/// The fd is ignored by the inet driver (`INET_REQ_IGNOREFD`): another user selects on it.
pub(crate) const INET_FLG_IS_IGNORED: i32 = 1 << 1;
pub(crate) const INET_FLG_IS_IGNORED_RD: i32 = 1 << 2;
pub(crate) const INET_FLG_IS_IGNORED_WR: i32 = 1 << 3;
pub(crate) const INET_FLG_IS_IGNORED_PASS: i32 = 1 << 4;
pub(crate) const INET_IGNORE_READ: i32 = INET_FLG_IS_IGNORED | INET_FLG_IS_IGNORED_RD;
pub(crate) const INET_IGNORE_WRITE: i32 = INET_FLG_IS_IGNORED | INET_FLG_IS_IGNORED_WR;
pub(crate) const INET_IGNORE_PASSIVE: i32 = INET_FLG_IS_IGNORED | INET_FLG_IS_IGNORED_PASS;

/// `INET_IGNORED(desc)`.
pub(crate) fn inet_ignored(desc: &InetDescriptor) -> bool {
    desc.flags & INET_FLG_IS_IGNORED != 0
}

/// `INET_IGNORE_CLEAR(desc)`.
pub(crate) fn inet_ignore_clear(desc: &InetDescriptor) -> i32 {
    desc.flags & !(INET_IGNORE_READ | INET_IGNORE_WRITE | INET_IGNORE_PASSIVE)
}
/// `INET_BUFFER_TCP_DEFAULT` / `INET_BUFFER_UDP_DEFAULT` and `INET_BUFFER_MIN`.
pub(crate) const INET_BUFFER_DEFAULT: i32 = 9216;
pub(crate) const INET_BUFFER_MIN: i32 = 1;

/// `inet_descriptor`: the part of the driver data common to `tcp_inet` and `udp_inet`,
/// `desc->inet` of a `tcp_descriptor` / `udp_descriptor` (`INETP(desc)`).
// Port of erts/emulator/drivers/common/inet_drv.c:1223 (inet_descriptor), OTP-29.1.1.
#[repr(C)]
pub(crate) struct InetDescriptor {
    /// `s`: the socket, `INVALID_SOCKET` before open.
    pub(crate) s: SockFd,
    /// Unix uses the socket itself as the poll event.
    event: libc::c_long,
    /// `event_mask`: the events `sock_select` turned on.
    pub(crate) event_mask: libc::c_long,
    /// Driver port and its term representation from `driver_mk_port`.
    port: DrvPortPtr,
    pub(crate) dport: Term,
    /// `state`: `INET_STATE_*` with `INET_F_BUSY` on top.
    pub(crate) state: u32,
    /// `prebound`: opened by `inet_ctl_fdopen`; the port never closes the socket.
    pub(crate) prebound: i32,
    /// `mode`: `INET_MODE_LIST` / `INET_MODE_BINARY`.
    pub(crate) mode: i32,
    /// `exitf`: exit the port when an active socket closes.
    pub(crate) exitf: i32,
    /// `deliver`: `INET_DELIVER_TERM` / `INET_DELIVER_PORT`.
    pub(crate) deliver: i32,
    /// Sender and tag of a reply waiting on the busy port.
    caller: Term,
    caller_ref: CallerRef,
    /// The one-entry async request queue; both cursors are null while it is empty.
    oph: *mut InetAsyncOp,
    opt: *mut InetAsyncOp,
    op_queue: [MaybeUninit<InetAsyncOp>; 1],
    /// `op_ref`: the last async id (`NEW_ASYNC_ID`).
    op_ref: i32,
    /// `active`: `INET_PASSIVE`, `INET_ACTIVE`, `INET_ONCE`, `INET_MULTI` (any int is kept).
    pub(crate) active: i32,
    /// `active_count`: the counter of `{active, N}`.
    pub(crate) active_count: i16,
    /// `stype`: `SOCK_STREAM` / `SOCK_DGRAM`, -1 before open.
    pub(crate) stype: i32,
    /// `sprotocol`: `IPPROTO_TCP` / `IPPROTO_UDP`, the driver's protocol from `inet_start`;
    /// written only there, it tags the enclosing driver descriptor (`InetDescPtr` casts).
    sprotocol: i32,
    /// `sfamily`: the address family, -1 before open.
    pub(crate) sfamily: i32,
    /// `htype`: the packet type (`enum PacketParseType`).
    pub(crate) htype: i32,
    /// `psize`: the maximum packet size, 0 for no check.
    pub(crate) psize: u32,
    /// `remote`: the remote address of a connected socket.
    pub(crate) remote: InetAddress,
    /// `peer_addr` / `name_addr`: the fake peer and local addresses of
    /// `INET_REQ_SETPEER` / `INET_REQ_SETNAME`.
    pub(crate) peer_addr: InetAddress,
    pub(crate) name_addr: InetAddress,
    /// Points to the corresponding inline address while the override is in use.
    peer_ptr: *const InetAddress,
    name_ptr: *const InetAddress,
    /// `peer_addr_len` / `name_addr_len`: the fake addresses' sizes.
    pub(crate) peer_addr_len: u32,
    pub(crate) name_addr_len: u32,
    /// `bufsz`: the minimum buffer constraint.
    pub(crate) bufsz: i32,
    /// `hsz`: the list header size.
    pub(crate) hsz: u32,
    /// Statistics: `recv_oct` .. `send_avg`.
    pub(crate) recv_oct: u64,
    pub(crate) recv_cnt: u64,
    pub(crate) recv_max: u64,
    pub(crate) recv_avg: f64,
    pub(crate) recv_dvi: f64,
    pub(crate) send_oct: u64,
    /// `delimiter`: the line delimiter of `{packet, line}`.
    pub(crate) delimiter: u8,
    pub(crate) send_cnt: u64,
    pub(crate) send_max: u64,
    pub(crate) send_avg: f64,
    /// Inline head of the `empty_out_q` subscriber list.
    empty_out_q_subs: SubsList,
    /// `flags`: `INET_FLG_*`.
    pub(crate) flags: i32,
    /// `netns` (`HAVE_SETNS`): the path stored by `INET_LOPT_NETNS`.
    #[cfg(target_os = "linux")]
    netns: *mut std::ffi::c_char,
    /// `recv_cmsgflags`: `INET_CMSG_*`, the ancillary data to expect.
    pub(crate) recv_cmsgflags: i32,
    /// `debug`.
    pub(crate) debug: i32,
}

impl InetDescriptor {
    /// `desc->sprotocol`.
    pub(crate) fn sprotocol(&self) -> i32 {
        self.sprotocol
    }

    /// The descriptor `inet_start` initialises for a port of `protocol`.
    // Port of erts/emulator/drivers/common/inet_drv.c:10891 (inet_start), OTP-29.1.1.
    pub(crate) fn inet_start(port: DrvPortPtr, protocol: i32) -> Self {
        Self {
            s: SockFd { fd: -1 },
            event: -1,
            event_mask: 0,
            port,
            dport: crate::drv::drvport2port(port).id(),
            state: INET_STATE_CLOSED,
            prebound: 0,
            // INET_BUFFER_TCP_DEFAULT and INET_BUFFER_UDP_DEFAULT are both 9216.
            bufsz: INET_BUFFER_DEFAULT,
            hsz: 0,
            htype: 0, // TCP_PB_RAW
            psize: 0,
            remote: InetAddress::zeroed(),
            peer_addr: InetAddress::zeroed(),
            name_addr: InetAddress::zeroed(),
            peer_ptr: ptr::null(),
            name_ptr: ptr::null(),
            peer_addr_len: 0,
            name_addr_len: 0,
            stype: -1,
            sfamily: -1,
            sprotocol: protocol,
            mode: INET_MODE_LIST,
            exitf: 1,
            deliver: INET_DELIVER_TERM,
            active: INET_PASSIVE,
            active_count: 0,
            delimiter: b'\n',
            oph: ptr::null_mut(),
            opt: ptr::null_mut(),
            op_queue: [MaybeUninit::uninit(); 1],
            op_ref: 0,
            caller: AM_UNDEFINED,
            caller_ref: CallerRef::default(),
            recv_oct: 0,
            recv_cnt: 0,
            recv_max: 0,
            recv_avg: 0.0,
            recv_dvi: 0.0,
            send_oct: 0,
            send_cnt: 0,
            send_max: 0,
            send_avg: 0.0,
            empty_out_q_subs: SubsList {
                subscriber: Term::NON_VALUE,
                next: ptr::null_mut(),
            },
            flags: 0,
            #[cfg(target_os = "linux")]
            netns: ptr::null_mut(),
            recv_cmsgflags: 0,
            debug: 0,
        }
    }

    /// The port whose lock serializes callbacks for this descriptor.
    pub(crate) fn port(&self) -> Port {
        crate::drv::drvport2port(self.port)
    }

    // INET_MAX_ASYNC is 1. Borrow the slot from this descriptor instead of borrowing it
    // through the cursor of an earlier exclusive callback.
    fn async_op(&self) -> Option<&InetAsyncOp> {
        if self.opt.is_null() {
            return None;
        }
        crate::drv::mem::deref(self.op_queue[0].as_ptr())
    }
}

/// One queued async request (connect, accept, recv): its reply id, the caller the
/// `inet_async` reply goes to, the request, its timeout and the monitor of an acceptor.
// Port of erts/emulator/drivers/common/inet_drv.c:1194 (inet_async_op), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct InetAsyncOp {
    pub(crate) id: i32,
    pub(crate) caller: Pid,
    req: i32,
    tmo: InetAsyncTmo,
    /// `driver_monitor_process` of an accepting process.
    monitor: ErlDrvMonitor,
}

/// A pending multi-accept request in the descriptor's singly linked queue.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_async_multi_op), OTP-29.1.1.
#[repr(C)]
struct InetAsyncMultiOp {
    op: InetAsyncOp,
    next: *mut InetAsyncMultiOp,
}

/// `tcp_descriptor`, allocated as the port's driver data by `prep_tcp_inet_start`.
// Port of erts/emulator/drivers/common/inet_drv.c:1480 (tcp_descriptor), OTP-29.1.1.
#[repr(C)]
pub(crate) struct TcpDescriptor {
    /// `inet`: the common data structure.
    inet: InetDescriptor,
    /// `high` / `low`: the output queue watermarks.
    high: i32,
    low: i32,
    /// `send_timeout` / `send_timeout_close`.
    send_timeout: i32,
    send_timeout_close: i32,
    /// `busy_on_send`: busy on send with a `tcp_inet_send_timeout` multi-timer.
    busy_on_send: i32,
    /// Logical capacity, which can be smaller than the cached binary's allocation.
    i_bufsz: i32,
    /// Current driver binary and cursors for the next read and packet start.
    i_buf: Option<DrvBinary>,
    i_ptr: *mut u8,
    i_ptr_start: *mut u8,
    /// Bytes still to read when the packet length is known.
    i_remain: i32,
    /// `tcp_add_flags`: `TCP_ADDF_*`.
    tcp_add_flags: i32,
    /// `http_state`.
    http_state: PacketState,
    /// The acceptors of `INET_STATE_MULTI_ACCEPTING`, in request order.
    multi_first: *mut InetAsyncMultiOp,
    multi_last: *mut InetAsyncMultiOp,
    /// Multi-timers sorted by expiry and one detached node for reuse.
    mtd: *mut MultiTimerData,
    mtd_cache: *mut MultiTimerData,
    /// State of a `TCP_ADDF_SENDFILE` operation.
    sendfile: Sendfile,
}

// Port of erts/emulator/drivers/common/inet_drv.c (inet_start, prep_tcp_inet_start),
// OTP-29.1.1.
fn prep_tcp_inet_start(port: DrvPortPtr) -> DrvData {
    crate::drv::drv_data_alloc(
        arinsal_alloc::typed::ErtsAlcType::DRV,
        TcpDescriptor {
            inet: InetDescriptor::inet_start(port, libc::IPPROTO_TCP),
            high: INET_HIGH_WATERMARK,
            low: INET_LOW_WATERMARK,
            send_timeout: INET_INFINITY,
            send_timeout_close: 0,
            busy_on_send: 0,
            i_bufsz: 0,
            i_buf: None,
            i_ptr: std::ptr::null_mut(),
            i_ptr_start: std::ptr::null_mut(),
            i_remain: 0,
            tcp_add_flags: 0,
            http_state: PacketState::default(),
            multi_first: ptr::null_mut(),
            multi_last: ptr::null_mut(),
            mtd: ptr::null_mut(),
            mtd_cache: ptr::null_mut(),
            sendfile: Sendfile::default(),
        },
    )
}

pub(crate) fn sock_getopt_int(fd: RawFd, level: i32, name: i32) -> Option<i32> {
    let mut val = 0i32;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    let rc = raw::sock_getopt(fd, level, name, (&mut val as *mut i32).cast(), &mut len);
    (rc == 0).then_some(val)
}

/// Port of inet_drv.c:6831 (`inet_setopt`), OTP-29.1.1.
pub(crate) fn inet_setopt(
    fd: Option<RawFd>,
    proto: i32,
    ty: i32,
    arg: *const u8,
    arg_sz: libc::socklen_t,
    propagate: bool,
) -> bool {
    let Some(fd) = fd else {
        return !propagate;
    };
    #[cfg(target_os = "linux")]
    {
        setopt_prio_tos_trick(fd, proto, ty, arg, arg_sz, propagate)
    }
    #[cfg(not(target_os = "linux"))]
    {
        raw::sock_setopt(fd, proto, ty, arg, arg_sz) == 0 || !propagate
    }
}

pub(crate) fn inet_setopt_int(
    fd: Option<RawFd>,
    proto: i32,
    ty: i32,
    val: i32,
    propagate: bool,
) -> bool {
    inet_setopt(
        fd,
        proto,
        ty,
        (&val as *const i32).cast(),
        std::mem::size_of::<i32>() as libc::socklen_t,
        propagate,
    )
}

/// Port of inet_drv.c:6773 (`setopt_prio_tos_trick`), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn setopt_prio_tos_trick(
    fd: RawFd,
    proto: i32,
    ty: i32,
    arg: *const u8,
    arg_sz: libc::socklen_t,
    propagate: bool,
) -> bool {
    let mut prio = 0i32;
    let mut prio_sz = std::mem::size_of::<i32>() as libc::socklen_t;
    let res_prio = raw::sock_getopt(
        fd,
        libc::SOL_SOCKET,
        libc::SO_PRIORITY,
        (&mut prio as *mut i32).cast(),
        &mut prio_sz,
    );
    let mut tos = 0i32;
    let mut tos_sz = std::mem::size_of::<i32>() as libc::socklen_t;
    let res_tos = raw::sock_getopt(
        fd,
        libc::IPPROTO_IP,
        libc::IP_TOS,
        (&mut tos as *mut i32).cast(),
        &mut tos_sz,
    );
    let mut res = raw::sock_setopt(fd, proto, ty, arg, arg_sz);
    if res == 0 && ty != libc::SO_PRIORITY {
        if ty != libc::IP_TOS && res_tos == 0 {
            let restored = raw::sock_setopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_TOS,
                (&tos as *const i32).cast(),
                tos_sz,
            );
            if propagate {
                res = restored;
            }
        }
        if res == 0 && res_prio == 0 {
            let restored = raw::sock_setopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PRIORITY,
                (&prio as *const i32).cast(),
                prio_sz,
            );
            if propagate {
                if restored != 0 && last_errno() == libc::EPERM {
                    res = 0;
                } else {
                    res = restored;
                }
            }
        }
    }
    res == 0 || !propagate
}

/// Port of inet_drv.c:5118 (`inet_ctl_open`, including `HAVE_SETNS`), OTP-29.1.1.
pub(crate) fn open_inet_socket(
    domain: i32,
    ty: i32,
    proto: i32,
    netns: Option<&[u8]>,
) -> Result<OwnedFd, i32> {
    let proto = if domain == libc::AF_UNIX { 0 } else { proto };
    #[cfg(target_os = "linux")]
    if let Some(path) = netns {
        return open_socket_in_netns(domain, ty, proto, path);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = netns;
    crate::port::socket_cloexec(domain, ty, proto)
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))
}

#[cfg(target_os = "linux")]
fn open_socket_in_netns(domain: i32, ty: i32, proto: i32, path: &[u8]) -> Result<OwnedFd, i32> {
    // Port of inet_drv.c:5133-5199 (`inet_ctl_open` `HAVE_SETNS`), OTP-29.1.1.
    let current_ns = raw::open_rdonly(b"/proc/self/ns/net")?;
    let new_ns = match raw::open_rdonly(path) {
        Ok(fd) => fd,
        Err(save_errno) => {
            raw::close_eintr(current_ns);
            return Err(save_errno);
        }
    };
    if raw::setns(new_ns, libc::CLONE_NEWNET) != 0 {
        let save_errno = last_errno();
        raw::close_eintr(new_ns);
        raw::close_eintr(current_ns);
        return Err(save_errno);
    }
    raw::close_eintr(new_ns);

    let opened = crate::port::socket_cloexec(domain, ty, proto);
    if raw::setns(current_ns, libc::CLONE_NEWNET) != 0 {
        let save_errno = if opened.is_ok() {
            last_errno()
        } else {
            opened
                .as_ref()
                .err()
                .and_then(|error| error.raw_os_error())
                .unwrap_or(libc::EIO)
        };
        if let Ok(fd) = opened {
            raw::close_eintr(fd.into_raw_fd());
        }
        raw::close_eintr(current_ns);
        return Err(save_errno);
    }
    raw::close_eintr(current_ns);
    opened.map_err(io_errno)
}

#[cfg(target_os = "linux")]
fn io_errno(error: std::io::Error) -> i32 {
    error.raw_os_error().unwrap_or(libc::EIO)
}

/// `INET_REP_ERROR`: the first byte of an error reply.
pub(crate) const INET_REP_ERROR: u8 = 0;
/// `INET_REP_OK`: the first byte of an ok reply.
pub(crate) const INET_REP_OK: u8 = 1;

/// Write the reply tag followed by the payload.
// Port of erts/emulator/drivers/common/inet_drv.c:2260 (ctl_reply), OTP-29.1.1.
pub(crate) fn ctl_reply(rep: u8, data: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
    let len = data.len() + 1;
    if len > rsize {
        *rbuf = crate::drv::binary::alloc(len).cast();
        if rbuf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, len);
        }
    }
    write_control(*rbuf, 0, &[rep]);
    write_control(*rbuf, 1, data);
    len as isize
}

/// Reply with just `INET_REP_OK`.
// Port of erts/emulator/drivers/common/inet_drv.c:2280 (ctl_reply_ok), OTP-29.1.1.
pub(crate) fn ctl_reply_ok(rbuf: &mut *mut c_char, rsize: usize) -> isize {
    ctl_reply(INET_REP_OK, &[], rbuf, rsize)
}

/// Write a control reply with a POSIX error identifier.
// Port of erts/emulator/drivers/common/inet_drv.c:2300 (ctl_error), OTP-29.1.1.
pub(crate) fn ctl_error(err: i32, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    ctl_reply(INET_REP_ERROR, errno_str(err).as_bytes(), rbuf, rsize)
}

/// Write a control reply with an explicit error identifier.
// Port of erts/emulator/drivers/common/inet_drv.c:2307 (ctl_xerror), OTP-29.1.1.
pub(crate) fn ctl_xerror(err: &str, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    ctl_reply(INET_REP_ERROR, err.as_bytes(), rbuf, rsize)
}

/// `init_caller`: for a process caller, `desc->caller` and its tag (`CallerRef.tag_buf`,
/// `get_int16` length first) from the head of `buf`, and the command data after it; `None`
/// (C's FALSE) when `buf` is too short. Any other caller leaves `desc->caller` and `buf`
/// as they are.
// Port of erts/emulator/drivers/common/inet_drv.c:1853 (init_caller), OTP-29.1.1.
pub(crate) fn init_caller<'a>(
    desc: &mut InetDescriptor,
    caller: Option<Pid>,
    buf: &'a [u8],
) -> Option<&'a [u8]> {
    let Some(caller) = caller else {
        return Some(buf);
    };
    desc.caller = caller.into();
    let n = usize::from(u16::from_be_bytes(buf.get(..2)?.try_into().unwrap()));
    let tag = buf[2..].get(..n)?;
    desc.caller_ref = CallerRef::from_bytes(tag);
    Some(&buf[2 + n..])
}

/// `init_caller` over an `ErlIOVec`: the 16-bit tag length and the tag are taken from the
/// front of the segments, wherever they lie. A caller that is not an internal pid
/// (`prt->caller = NIL` of dist.c dist_port_commandv) leaves `desc->caller` and the data as
/// they are. `false` when the data is shorter than the prefix.
// Port of erts/emulator/drivers/common/inet_drv.c:1827 (init_caller_iov), OTP-29.1.1.
fn init_caller_iov(desc: &mut InetDescriptor, caller: Option<Pid>, ev: &mut ErlIOVec) -> bool {
    let Some(caller) = caller else {
        return true;
    };
    desc.caller = caller.into();
    if ev.size < 2 {
        return false;
    }
    let mut buf = [0u8; 2];
    raw::iov_memmove(ev.iov, buf.as_mut_ptr(), buf.len());
    ev.size -= 2;
    let n = usize::from(u16::from_be_bytes(buf));
    if ev.size < n {
        return false;
    }
    if n == crate::natives::external::LOCAL_REF_ETF_LEN {
        let mut bytes = [0; crate::natives::external::LOCAL_REF_ETF_LEN];
        raw::iov_memmove(ev.iov, bytes.as_mut_ptr(), n);
        desc.caller_ref = CallerRef::from_bytes(&bytes);
    } else {
        let tag_buf = CallerRef::alloc(n);
        raw::iov_memmove(ev.iov, tag_buf, n);
        desc.caller_ref = CallerRef::External {
            tag_len: n as u16,
            tag_buf,
        };
    }
    ev.size -= n;
    true
}

// g_inet_udp
pub(crate) fn last_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

/// The driver reserves this value outside the POSIX errno range.
// Port of erts/emulator/drivers/common/inet_drv.c (INET_ERRNO_SYSTEM_LIMIT), OTP-29.1.1.
const INET_ERRNO_SYSTEM_LIMIT: i32 = 15 << 8;

/// The name shared by control errors and asynchronous socket errors.
// Port of erts/emulator/drivers/common/inet_drv.c:2249 (errno_str), OTP-29.1.1.
pub(crate) fn errno_str(err: i32) -> Cow<'static, str> {
    match err {
        INET_ERRNO_SYSTEM_LIMIT => Cow::Borrowed("system_limit"),
        _ => Cow::Borrowed(
            arinsal_drv::erl_errno_id(err)
                .to_str()
                .expect("errno names are ASCII"),
        ),
    }
}

/// `ErlDrvTermData spec[N]` and its fill index `i`, filled by the `LOAD_*` macros of
/// inet_drv.c; every sender declares the size erts gives its array. The `STRING`,
/// `BUF2BINARY`, `BINARY` and `EXT2TERM` entries point at data borrowed for `'a`.
// Port of erts/emulator/drivers/common/inet_drv.c:1721-1801 (LOAD_* macros), OTP-29.1.1.
pub(crate) struct Spec<'a, const N: usize> {
    v: [std::mem::MaybeUninit<usize>; N],
    i: usize,
    data: std::marker::PhantomData<&'a [u8]>,
}

/// `PACKET_ERL_DRV_TERM_DATA_LEN` without `HAVE_SCTP` (no `sctp_inet` driver here): the spec
/// of a packet that may carry an address and ancillary data.
pub(crate) const PACKET_ERL_DRV_TERM_DATA_LEN: usize = 64;

/// `LOAD_ATOM_CNT`.
pub(crate) const LOAD_ATOM_CNT: usize = 2;
/// `LOAD_INT_CNT`.
const LOAD_INT_CNT: usize = 2;
/// `LOAD_UINT_CNT`.
const LOAD_UINT_CNT: usize = 2;
/// `LOAD_PORT_CNT`.
pub(crate) const LOAD_PORT_CNT: usize = 2;
/// `LOAD_TUPLE_CNT`.
pub(crate) const LOAD_TUPLE_CNT: usize = 2;
/// `LOAD_EXT_CNT`.
const LOAD_EXT_CNT: usize = 3;

impl<'a, const N: usize> Spec<'a, N> {
    #[inline(always)]
    pub(crate) fn new() -> Self {
        Self {
            v: [const { std::mem::MaybeUninit::uninit() }; N],
            i: 0,
            data: std::marker::PhantomData,
        }
    }

    /// `(vec)[i] = tag, (vec)[i+1..] = args, i + LOAD_*_CNT`.
    #[inline(always)]
    fn load<const K: usize>(&mut self, words: [usize; K]) -> &mut Self {
        self.v[self.i..self.i + K].write_copy_of_slice(&words);
        self.i += K;
        self
    }

    /// `LOAD_ATOM`.
    pub(crate) fn atom(&mut self, atom: Term) -> &mut Self {
        self.load([layout::ERL_DRV_ATOM as usize, atom.tagged_word() as usize])
    }

    /// `LOAD_INT`.
    pub(crate) fn int(&mut self, value: i64) -> &mut Self {
        self.load([layout::ERL_DRV_INT as usize, value as isize as usize])
    }

    /// `LOAD_UINT`.
    pub(crate) fn uint(&mut self, value: u64) -> &mut Self {
        self.load([layout::ERL_DRV_UINT as usize, value as usize])
    }

    /// `LOAD_PORT`.
    pub(crate) fn port(&mut self, port: Term) -> &mut Self {
        self.load([layout::ERL_DRV_PORT as usize, port.tagged_word() as usize])
    }

    /// `LOAD_BINARY(spec, i, bin, offs, len)`: `bin` is the driver binary's `ErlDrvBinary`.
    pub(crate) fn binary(&mut self, bin: &'a DrvBinary, offs: usize, len: usize) -> &mut Self {
        let bin = bin.as_ptr() as usize;
        self.load([layout::ERL_DRV_BINARY as usize, bin, len, offs])
    }

    /// `LOAD_BUF2BINARY`.
    pub(crate) fn buf2binary(&mut self, buf: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_BUF2BINARY as usize,
            buf.as_ptr() as usize,
            buf.len(),
        ])
    }

    /// `LOAD_STRING`.
    pub(crate) fn string(&mut self, s: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_STRING as usize,
            s.as_ptr() as usize,
            s.len(),
        ])
    }

    /// `LOAD_STRING_CONS`.
    pub(crate) fn string_cons(&mut self, s: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_STRING_CONS as usize,
            s.as_ptr() as usize,
            s.len(),
        ])
    }

    /// `LOAD_TUPLE`.
    pub(crate) fn tuple(&mut self, size: usize) -> &mut Self {
        self.load([layout::ERL_DRV_TUPLE as usize, size])
    }

    /// `LOAD_NIL`.
    pub(crate) fn nil(&mut self) -> &mut Self {
        self.load([layout::ERL_DRV_NIL as usize])
    }

    /// `LOAD_LIST`.
    pub(crate) fn list(&mut self, size: usize) -> &mut Self {
        self.load([layout::ERL_DRV_LIST as usize, size])
    }

    /// `LOAD_EXT`.
    pub(crate) fn ext(&mut self, buf: &'a [u8]) -> &mut Self {
        self.load([
            layout::ERL_DRV_EXT2TERM as usize,
            buf.as_ptr() as usize,
            buf.len(),
        ])
    }
}

/// `erl_drv_output_term(desc->dport, spec, i)`: the term to the port owner.
// Port of erts/emulator/beam/io.c:6248 (erl_drv_output_term), OTP-29.1.1.
pub(crate) fn erl_drv_output_term<const N: usize>(port: Port, spec: &Spec<'_, N>) -> i32 {
    match crate::port::io::deliver_term_check_port(port.id(), true) {
        Ok((prt, connected)) => {
            crate::port::io::driver_deliver_inet_term(prt, connected, spec.as_slice())
        }
        Err(res) => res,
    }
}

/// `erl_drv_send_term(desc->dport, to, spec, i)`.
// Port of erts/emulator/beam/io.c:6283 (erl_drv_send_term), OTP-29.1.1.
pub(crate) fn erl_drv_send_term<const N: usize>(port: Port, to: Pid, spec: &Spec<'_, N>) -> i32 {
    match crate::port::io::deliver_term_check_port(port.id(), false) {
        Ok((prt, _)) => crate::port::io::driver_deliver_inet_term(prt, Some(to), spec.as_slice()),
        Err(res) => res,
    }
}

/// Caller tag from the command header. Ordinary local references can live in the
/// descriptor after validation, including across a busy write or timer callback.
#[derive(Default)]
enum CallerRef {
    #[default]
    None,
    External {
        tag_len: u16,
        tag_buf: *mut u8,
    },
    Local([u32; 3]),
    /// Beyond erts: the caller is in [`tcp_inet_send`] and takes the answer from there.
    InCall,
}

impl CallerRef {
    // Port of erts/emulator/drivers/common/inet_drv.c (init_caller), OTP-29.1.1.
    fn alloc(tag_len: usize) -> *mut u8 {
        let tag_buf = crate::drv::binary::alloc(tag_len).cast::<u8>();
        if tag_buf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, tag_len);
        }
        tag_buf
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        if let Some(numbers) = crate::natives::external::decode_local_ref(bytes) {
            return Self::Local(numbers);
        }
        let tag_buf = Self::alloc(bytes.len());
        crate::drv::mem::slice_mut::<MaybeUninit<u8>>(tag_buf.cast(), bytes.len())
            .write_copy_of_slice(bytes);
        Self::External {
            tag_len: bytes.len() as u16,
            tag_buf,
        }
    }
}

impl Drop for CallerRef {
    // Port of erts/emulator/drivers/common/inet_drv.c (end_caller_ref), OTP-29.1.1.
    fn drop(&mut self) {
        if let Self::External { tag_buf, .. } = self {
            crate::drv::binary::free(tag_buf.cast());
        }
    }
}

/// `{inet_async, Port, Ref, ok}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2492 (send_async_ok), OTP-29.1.1.
fn send_async_ok(port: Port, aref: i32, recipient: Pid) -> i32 {
    let mut spec =
        Spec::<{ 2 * LOAD_ATOM_CNT + LOAD_PORT_CNT + LOAD_INT_CNT + LOAD_TUPLE_CNT }>::new();
    spec.atom(am().inet_async)
        .port(port.id())
        .int(i64::from(aref))
        .atom(Term::atom(arinsal_term::atoms::OK))
        .tuple(4);
    erl_drv_send_term(port, recipient, &spec)
}

/// `{inet_async, Port, Ref, {ok, Port2}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2514 (send_async_ok_port), OTP-29.1.1.
fn send_async_ok_port(port: Port, aref: i32, recipient: Pid, port2: Term) -> i32 {
    let mut spec = Spec::<
        { 2 * LOAD_ATOM_CNT + 2 * LOAD_PORT_CNT + LOAD_INT_CNT + 2 * LOAD_TUPLE_CNT },
    >::new();
    spec.atom(am().inet_async)
        .port(port.id())
        .int(i64::from(aref))
        .atom(Term::atom(arinsal_term::atoms::OK))
        .port(port2)
        .tuple(2)
        .tuple(4);
    erl_drv_send_term(port, recipient, &spec)
}

/// `{inet_async, Port, Ref, {error, Reason}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2540 (send_async_error), OTP-29.1.1.
fn send_async_error(port: Port, aref: i32, recipient: Pid, reason: &str) -> i32 {
    let mut spec =
        Spec::<{ 3 * LOAD_ATOM_CNT + LOAD_PORT_CNT + LOAD_INT_CNT + 2 * LOAD_TUPLE_CNT }>::new();
    spec.atom(am().inet_async)
        .port(port.id())
        .int(i64::from(aref))
        .atom(Term::atom(arinsal_term::atoms::ERROR))
        .atom(crate::atom_cache::put(reason))
        .tuple(2)
        .tuple(4);
    erl_drv_send_term(port, recipient, &spec)
}

/// `enq_async_w_tmo`: a new async id for `driver_caller` as the one op of `desc->opt`
/// (`INET_MAX_ASYNC` is 1); `None` when the queue is full.
// Port of erts/emulator/drivers/common/inet_drv.c:2413 (enq_async_w_tmo), OTP-29.1.1.
pub(crate) fn enq_async_w_tmo(
    port: Port,
    desc: &mut InetDescriptor,
    req: i32,
    timeout: u32,
    monitor: Option<ErlDrvMonitor>,
) -> Option<u16> {
    let id = new_async_id(desc);
    if !desc.oph.is_null() {
        // Queue full.
        return None;
    }
    let slot = desc.op_queue[0].write(InetAsyncOp {
        id,
        caller: Pid::from_internal(port.caller()),
        req,
        tmo: InetAsyncTmo { value: timeout },
        monitor: monitor.unwrap_or_else(ErlDrvMonitor::uninit),
    });
    let slot = ptr::from_mut(slot);
    desc.oph = slot;
    desc.opt = slot;
    Some(id as u16)
}

// Port of erts/emulator/drivers/common/inet_drv.c:2448 (enq_async), OTP-29.1.1.
pub(crate) fn enq_async(port: Port, desc: &mut InetDescriptor, req: i32) -> Option<u16> {
    enq_async_w_tmo(port, desc, req, INFINITY, None)
}

/// `deq_async` / `deq_async_w_tmo`: the op of `desc->opt`, which leaves the queue.
// Port of erts/emulator/drivers/common/inet_drv.c:2453 (deq_async_w_tmo), OTP-29.1.1.
pub(crate) fn deq_async(desc: &mut InetDescriptor) -> Option<InetAsyncOp> {
    let op = *desc.async_op()?;
    desc.opt = ptr::null_mut();
    desc.oph = ptr::null_mut();
    Some(op)
}

// Port of erts/emulator/drivers/common/inet_drv.c:2563 (async_ok), OTP-29.1.1.
pub(crate) fn async_ok(port: Port, desc: &mut InetDescriptor) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_ok(port, op.id, op.caller),
        None => -1,
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:2574 (async_ok_port), OTP-29.1.1.
pub(crate) fn async_ok_port(port: Port, desc: &mut InetDescriptor, port2: Term) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_ok_port(port, op.id, op.caller, port2),
        None => -1,
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:2585 (async_error_am), OTP-29.1.1.
pub(crate) fn async_error_am(port: Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_error(port, op.id, op.caller, reason),
        None => -1,
    }
}

/// Dequeue all operations, each gets `{error, Reason}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2597 (async_error_am_all), OTP-29.1.1.
pub(crate) fn async_error_am_all(port: Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    while let Some(op) = deq_async(desc) {
        send_async_error(port, op.id, op.caller, reason);
    }
    0
}

// Port of erts/emulator/drivers/common/inet_drv.c:2610 (async_error), OTP-29.1.1.
pub(crate) fn async_error(port: Port, desc: &mut InetDescriptor, err: i32) -> i32 {
    async_error_am(port, desc, &errno_str(err))
}

/// Append an op to the `multi_first` .. `multi_last` queue, keeping its id.
// Port of erts/emulator/drivers/common/inet_drv.c:2320 (enq_old_multi_op), OTP-29.1.1.
fn enq_old_multi_op(inner: &mut TcpDescriptor, op: InetAsyncOp) {
    let node = crate::drv::drv_data_alloc(
        ErtsAlcType::DRV,
        InetAsyncMultiOp {
            op,
            next: ptr::null_mut(),
        },
    )
    .cast::<InetAsyncMultiOp>();
    if node.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, std::mem::size_of::<InetAsyncMultiOp>());
    }
    if let Some(last) = crate::drv::mem::deref_mut(inner.multi_last) {
        last.next = node;
    } else {
        inner.multi_first = node;
    }
    inner.multi_last = node;
}

/// Append an op with a new async id.
// Port of erts/emulator/drivers/common/inet_drv.c:2343 (enq_multi_op), OTP-29.1.1.
fn enq_multi_op(
    inner: &mut TcpDescriptor,
    caller: Pid,
    timeout: *mut MultiTimerData,
    monitor: ErlDrvMonitor,
) -> u16 {
    let id = new_async_id(&mut inner.inet);
    enq_old_multi_op(
        inner,
        InetAsyncOp {
            id,
            caller,
            req: REQ_ACCEPT as i32,
            tmo: InetAsyncTmo { mtd: timeout },
            monitor,
        },
    );
    id as u16
}

/// The head of the multi queue; the queue is freed once empty (`multi_first == NULL`).
// Port of erts/emulator/drivers/common/inet_drv.c:2353 (deq_multi_op), OTP-29.1.1.
fn deq_multi_op(inner: &mut TcpDescriptor) -> Option<InetAsyncOp> {
    let head = inner.multi_first;
    let node = crate::drv::mem::deref(head)?;
    inner.multi_first = node.next;
    if inner.multi_first.is_null() {
        inner.multi_last = ptr::null_mut();
    }
    let op = node.op;
    crate::drv::drv_data_free::<InetAsyncMultiOp>(ErtsAlcType::DRV, head.cast());
    Some(op)
}

/// The first queued op of `caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2379 (remove_multi_op), OTP-29.1.1.
fn remove_multi_op(inner: &mut TcpDescriptor, caller: Pid) -> Option<InetAsyncOp> {
    let mut at = inner.multi_first;
    let mut prev = ptr::null_mut::<InetAsyncMultiOp>();
    while let Some(node) = crate::drv::mem::deref(at) {
        if node.op.caller == caller {
            if let Some(prev) = crate::drv::mem::deref_mut(prev) {
                prev.next = node.next;
            } else {
                inner.multi_first = node.next;
            }
            if at == inner.multi_last {
                inner.multi_last = prev;
            }
            let op = node.op;
            crate::drv::drv_data_free::<InetAsyncMultiOp>(ErtsAlcType::DRV, at.cast());
            return Some(op);
        }
        prev = at;
        at = node.next;
    }
    None
}

/// `driver_demonitor_process` of an op's monitor.
fn demonitor_op(port: Port, op: &InetAsyncOp) {
    debug_assert_eq!(op.req, REQ_ACCEPT as i32);
    port.demonitor_process(&op.monitor);
}

/// Append the caller tag, then send to `desc->caller`, which is then forgotten
/// (`desc->caller = am_undefined; end_caller_ref`). No caller: nothing is sent.
// Port of erts/emulator/drivers/common/inet_drv.c:2618 (inet_reply_finish), OTP-29.1.1.
fn inet_reply_finish(port: Port, desc: &mut InetDescriptor, atom: Term, error: bool) -> i32 {
    let result = Pid::from_term(desc.caller).map_or(0, |caller| {
        if let CallerRef::InCall = desc.caller_ref {
            // `ok` or the reason of the error, which is never `ok`.
            debug_assert_eq!(error, atom != Term::atom(arinsal_term::atoms::OK));
            port.set_caller(atom);
            return 1;
        }
        send_inet_reply(port, desc.dport, caller, &desc.caller_ref, atom, error)
    });
    desc.caller = AM_UNDEFINED;
    desc.caller_ref = CallerRef::default();
    result
}

fn send_inet_reply(
    port: Port,
    dport: Term,
    caller: Pid,
    tag: &CallerRef,
    atom: Term,
    error: bool,
) -> i32 {
    if let CallerRef::Local(numbers) = *tag {
        let prt = match crate::port::io::deliver_term_check_port(port.id(), false) {
            Ok((prt, _)) => prt,
            Err(result) => return result,
        };
        let words = 5 + arinsal_term::raw::ERTS_REF_THING_SIZE + 3 * usize::from(error);
        let build = |factory: &mut arinsal_term::HeapFactory| {
            let mut builder = arinsal_term::TermBuilder::new(factory);
            let reference = builder.local_ref(numbers);
            let status = if error {
                builder.tuple2(Term::atom(arinsal_term::atoms::ERROR), atom)
            } else {
                atom
            };
            Some(builder.tuple4(am().inet_reply, dport, status, reference))
        };
        return crate::port::io::driver_deliver_inet_message(prt, caller, words, build);
    }
    let mut spec =
        Spec::<{ 3 * LOAD_ATOM_CNT + LOAD_PORT_CNT + 2 * LOAD_TUPLE_CNT + LOAD_EXT_CNT }>::new();
    spec.atom(am().inet_reply).port(dport);
    if error {
        spec.atom(Term::atom(arinsal_term::atoms::ERROR))
            .atom(atom)
            .tuple(2);
    } else {
        spec.atom(atom);
    }
    if let CallerRef::External { tag_buf, tag_len } = *tag {
        let bytes = crate::drv::mem::slice(tag_buf, usize::from(tag_len));
        spec.ext(bytes).tuple(4);
    } else {
        spec.tuple(3);
    }
    erl_drv_send_term(port, caller, &spec)
}

/// `{inet_reply, S, Atom, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2668 (inet_reply_am), OTP-29.1.1.
fn inet_reply_am(port: Port, desc: &mut InetDescriptor, atom: Term) -> i32 {
    inet_reply_finish(port, desc, atom, false)
}

/// `{inet_reply, S, ok, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2689 (inet_reply_ok), OTP-29.1.1.
pub(crate) fn inet_reply_ok(port: Port, desc: &mut InetDescriptor) -> i32 {
    inet_reply_am(port, desc, Term::atom(arinsal_term::atoms::OK))
}

/// `{inet_reply, S, {error, Reason}, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2719 (inet_reply_error_am), OTP-29.1.1.
pub(crate) fn inet_reply_error_am(port: Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    inet_reply_finish(port, desc, crate::atom_cache::put(reason), true)
}

/// `{inet_reply, S, {error, Errno}, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2745 (inet_reply_error), OTP-29.1.1.
pub(crate) fn inet_reply_error(port: Port, desc: &mut InetDescriptor, err: i32) -> i32 {
    inet_reply_error_am(port, desc, &errno_str(err))
}

/// `{tcp_error, S, Error}` to the owner.
// Port of erts/emulator/drivers/common/inet_drv.c:4079 (tcp_error_message), OTP-29.1.1.
fn tcp_error_message(port: Port, reason: &str) -> i32 {
    let mut spec = Spec::<8>::new();
    spec.atom(am().tcp_error)
        .port(port.id())
        .atom(crate::atom_cache::put(reason))
        .tuple(3);
    erl_drv_output_term(port, &spec)
}

/// `{tcp_passive, S}` / `{udp_passive, S}` to the owner, by `sprotocol`.
// Port of erts/emulator/drivers/common/inet_drv.c:4215 (packet_passive_message), OTP-29.1.1.
pub(crate) fn packet_passive_message(port: Port, desc: &InetDescriptor) -> i32 {
    let passive = if desc.sprotocol == libc::IPPROTO_TCP {
        am().tcp_passive
    } else {
        am().udp_passive
    };
    let mut spec = Spec::<6>::new();
    spec.atom(passive).port(port.id()).tuple(2);
    erl_drv_output_term(port, &spec)
}

/// `[H1..Hsz | Data]` of a packet body (`INET_MODE_LIST`, or only headers: a string; else the
/// binary after a `hsz`-byte string head). `bin` set references the driver binary
/// (`LOAD_BINARY`), otherwise the bytes are copied (`LOAD_BUF2BINARY`).
// Port of erts/emulator/drivers/common/inet_drv.c:3987 (tcp_message), 4024 (tcp_binary_message)
// and 3870 (inet_async_binary_data), OTP-29.1.1.
pub(crate) fn load_packet_data<'a, const N: usize>(
    spec: &mut Spec<'a, N>,
    buf: &'a [u8],
    bin: Option<(&'a DrvBinary, usize)>,
    binary: bool,
    hsz: usize,
) {
    if !binary || hsz > buf.len() {
        spec.string(buf);
        return;
    }
    let sz = buf.len() - hsz;
    match bin {
        Some((bin, offs)) => spec.binary(bin, offs + hsz, sz),
        None => spec.buf2binary(&buf[hsz..]),
    };
    if hsz > 0 {
        spec.string_cons(&buf[..hsz]);
    }
}

/// The socket is readable: accept for the waiting acceptor(s) of a listening socket, else
/// `tcp_recv(desc, 0)` on a connected one.
// Port of erts/emulator/drivers/common/inet_drv.c:13461 (tcp_inet_input), OTP-29.1.1.
fn tcp_inet_input(handle: Port, inner: &mut TcpDescriptor) -> i32 {
    debug_assert!(!inet_ignored(&inner.inet));
    match inner.inet.state {
        INET_STATE_ACCEPTING => {
            let s = sock_accept(inner);
            if matches!(s, Err(err) if err == libc::EAGAIN || err == libc::EWOULDBLOCK) {
                // A ghost trigger from poll: try again.
                return 0;
            }
            sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
            // Restore state.
            inner.inet.state = INET_STATE_LISTENING;
            if let Some(this_op) = inner.inet.async_op() {
                demonitor_op(handle, this_op);
            }
            // Possibly cancel a timer.
            crate::port::io::driver_cancel_timer(&handle);
            match s {
                Err(err) => async_error(handle, &mut inner.inet, err),
                Ok((fd, remote)) => {
                    let Some(caller) = inner.inet.async_op().map(|op| op.caller) else {
                        // No caller setup: the accepted socket closes with `fd`.
                        return async_error(handle, &mut inner.inet, libc::EINVAL);
                    };
                    let Ok(accepted) = tcp_inet_copy(handle, inner, fd, caller) else {
                        return async_error_am(handle, &mut inner.inet, "system_limit");
                    };
                    let accepted = sock_of(accepted);
                    accepted.inet.remote = remote;
                    set_nonblock(accepted.inet.s.as_raw_fd());
                    accepted.inet.state = INET_STATE_CONNECTED;
                    async_ok_port(handle, &mut inner.inet, accepted.inet.dport)
                }
            }
        }
        INET_STATE_MULTI_ACCEPTING => {
            let mut ret = 0;
            while inner.inet.state == INET_STATE_MULTI_ACCEPTING {
                let s = sock_accept(inner);
                if matches!(s, Err(err) if err == libc::EAGAIN || err == libc::EWOULDBLOCK) {
                    // Try again, keep the last return code.
                    return ret;
                }
                let Some(op) = deq_multi_op(inner) else {
                    return -1;
                };
                if inner.multi_first.is_null() {
                    sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
                    // Restore state.
                    inner.inet.state = INET_STATE_LISTENING;
                }
                let timeout = op.tmo.mtd();
                if !timeout.is_null() {
                    remove_multi_timer(handle, inner, timeout);
                }
                demonitor_op(handle, &op);
                match s {
                    Err(err) => {
                        return send_async_error(handle, op.id, op.caller, &errno_str(err));
                    }
                    Ok((fd, remote)) => {
                        let Ok(accepted) = tcp_inet_copy(handle, inner, fd, op.caller) else {
                            return send_async_error(handle, op.id, op.caller, "system_limit");
                        };
                        let accepted = sock_of(accepted);
                        accepted.inet.remote = remote;
                        set_nonblock(accepted.inet.s.as_raw_fd());
                        accepted.inet.state = INET_STATE_CONNECTED;
                        ret = send_async_ok_port(handle, op.id, op.caller, accepted.inet.dport);
                    }
                }
            }
            ret
        }
        _ if is_connected(&inner.inet) => tcp_recv(handle, inner, 0),
        _ => {
            // Maybe a close op from a connection attempt.
            sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
            0
        }
    }
}

/// The socket is writable: a pending connect completes, else queued output is sent.
// Port of erts/emulator/drivers/common/inet_drv.c:14242 (tcp_inet_output), OTP-29.1.1.
fn tcp_inet_drv_output(handle: Port, inner: &mut TcpDescriptor) -> i32 {
    match inner.inet.state {
        INET_STATE_CONNECTING => {
            poll_connect(handle, inner);
            0
        }
        _ if is_connected(&inner.inet) => tcp_inet_output(handle, inner),
        _ => {
            // inet_drv.c:14364-14366: bad state.
            sock_select(handle, &mut inner.inet, FD_CONNECT, false);
            0
        }
    }
}

/// Write queued output once the poll set reports the connected socket writable.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14289-14361, OTP-29.1.1
/// (`tcp_inet_output`, connected branch): send from the driver queue until it is empty
/// (FD_WRITE off, `empty_out_q` messages, a pending shutdown) or the socket would block,
/// and drop the busy state at the low watermark (`inet_reply_ok` to the busy sender).
fn tcp_inet_output(handle: Port, inner: &mut TcpDescriptor) -> i32 {
    debug_assert!(!inet_ignored(&inner.inet));
    // Port of erts/emulator/drivers/common/inet_drv.c:14291-14295, OTP-29.1.1: with
    // TCP_ADDF_SENDFILE set, output continues the file instead of the queue.
    if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 {
        return tcp_inet_sendfile(handle, inner);
    }
    let fd = inner.inet.s.as_raw_fd();
    if fd == -1 {
        return 0;
    }
    loop {
        let (iov, vsize) = handle.driver_peekq();
        if iov.is_null() {
            sock_select(handle, &mut inner.inet, FD_WRITE, false);
            send_empty_out_q_msgs(handle, inner);
            if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUTDOWN != 0 {
                tcp_shutdown_async(handle, inner);
            }
            return 0;
        }
        let vsize = vsize.min(max_vsize() as i32);
        let mut n = sock_sendv(inner.inet.s.as_fd(), iov.cast(), vsize);
        if n == Ok(0) {
            // inet_drv.c:14331-14346: some kernels return 0 for sizes over the 32-bit
            // signed maximum; send the first non-empty entry with `sock_send`.
            let iov = crate::drv::mem::slice(iov.cast::<libc::iovec>(), vsize as usize);
            n = iov
                .iter()
                .find(|iov| iov.iov_len != 0)
                .map_or(Ok(0), |first| {
                    let one = libc::iovec {
                        iov_base: first.iov_base,
                        iov_len: first.iov_len.min(0x7FFF_FFFF),
                    };
                    sock_sendv(inner.inet.s.as_fd(), &one, 1)
                });
        }
        let n = match n {
            Ok(n) => n,
            Err(err) if err != libc::EAGAIN && err != libc::EINTR => {
                return tcp_send_error(handle, inner, err);
            }
            // With delay_send the output may run from the timer without a select, so
            // select to get into the right state.
            Err(_) => {
                if inner.tcp_add_flags & TCP_ADDF_DELAY_SEND != 0 {
                    sock_select(handle, &mut inner.inet, FD_WRITE, true);
                }
                return 0;
            }
        };
        let queued = handle.driver_deq(n);
        release_unbusy(handle, inner, queued);
    }
}

/// `TCP_REQ_RECV` after `enq_async`: `tcp_recv(desc, n)`; when that delivers nothing, a zero
/// timeout answers `{error, timeout}` at once, else the receive waits for input.
// Port of erts/emulator/drivers/common/inet_drv.c:12309 (TCP_REQ_RECV), OTP-29.1.1.
fn tcp_inet_recv(handle: Port, inner: &mut TcpDescriptor, n: usize, timeout: u32) {
    if inet_ignored(&inner.inet) || tcp_recv(handle, inner, n) == 0 {
        if timeout == 0 {
            async_error_am(handle, &mut inner.inet, "timeout");
        } else {
            if timeout != INFINITY {
                add_multi_timer(
                    handle,
                    inner,
                    Term::atom(arinsal_term::atoms::UNDEFINED),
                    timeout,
                    tcp_inet_recv_timeout,
                );
            }
            if !inet_ignored(&inner.inet) {
                sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, true);
            } else {
                inner.inet.flags |= INET_IGNORE_READ;
            }
        }
    }
}

/// `TCP_REQ_UNRECV`: the data goes back in front of the input, and an active socket gets the
/// packets it completes.
// Port of erts/emulator/drivers/common/inet_drv.c:12327 (TCP_REQ_UNRECV), OTP-29.1.1.
fn unrecv_req(
    handle: Port,
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    if !is_connected(&inner.inet) {
        return ctl_error(libc::ENOTCONN, rbuf, rsize);
    }
    tcp_push_buffer(inner, data);
    if inner.inet.active != INET_PASSIVE {
        tcp_deliver(handle, inner, 0);
    }
    ctl_reply_ok(rbuf, rsize)
}

/// Read what the input buffer needs and deliver the packets it then holds.
// Port of erts/emulator/drivers/common/inet_drv.c:13130 (tcp_recv), OTP-29.1.1.
fn tcp_recv(handle: Port, inner: &mut TcpDescriptor, request_len: usize) -> i32 {
    // request_len is 0 unless called from TCP_REQ_RECV, and then htype is TCP_PB_RAW and the
    // socket is passive.
    let mut nread;
    if inner.i_buf.is_none() {
        // Allocate a read buffer.
        let sz = if request_len > 0 {
            request_len
        } else {
            inner.inet.bufsz as usize
        };
        let Some(bin) = alloc_buffer(sz) else {
            return -1;
        };
        inner.i_ptr_start = bin.bytes_ptr();
        inner.i_ptr = inner.i_ptr_start;
        inner.i_buf = Some(bin);
        // Use i_bufsz, not the binary's size.
        inner.i_bufsz = sz as i32;
        if request_len > 0 {
            inner.i_remain = request_len as i32;
            nread = request_len;
        } else {
            nread = packet_header_length(inner);
            if nread == 0 {
                // Read ahead.
                nread = sz;
            }
            inner.i_remain = 0;
        }
    } else if request_len > 0 {
        // Data in the buffer and a request.
        let n = inner.i_ptr.addr() - inner.i_ptr_start.addr();
        if n >= request_len {
            return tcp_deliver(handle, inner, request_len);
        } else if tcp_expand_buffer(inner, request_len).is_err() {
            return tcp_recv_error(handle, inner, libc::ENOMEM);
        }
        nread = request_len - n;
        inner.i_remain = nread as i32;
    } else if inner.i_remain == 0 {
        // Poll remain from buffer data.
        let mut len = 0;
        let remain = tcp_remain(inner, &mut len);
        if remain < 0 {
            return tcp_recv_error(handle, inner, libc::EMSGSIZE);
        } else if remain == 0 {
            // A complete packet.
            return tcp_deliver(handle, inner, len);
        }
        nread = remain as usize;
        if len > 0 {
            // nread bytes are known to be missing.
            inner.i_remain = nread as i32;
        }
    } else {
        nread = inner.i_remain as usize;
    }
    loop {
        let read = {
            let fd = &inner.inet.s;
            let bin = inner.i_buf.as_mut().expect("tcp_recv has an input buffer");
            let offset = inner.i_ptr.addr() - bin.bytes_ptr().addr();
            let buf = bin
                .bytes_mut_unique()
                .expect("tcp_recv owns its input buffer");
            // `sock_recv(desc->inet.s, desc->i_ptr, nread, 0)`: recv(2), as erts.
            rustix::net::recv(
                fd,
                &mut buf[offset..offset + nread],
                rustix::net::RecvFlags::empty(),
            )
            .map(|((bytes, _), _)| bytes.len())
        };
        let n = match read {
            Ok(0) => return tcp_recv_closed(handle, inner),
            Ok(n) => n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::CONNRESET) => {
                // An RST is an error only with show_econnreset, else it reads as a close.
                return if inner.tcp_add_flags & TCP_ADDF_SHOW_ECONNRESET != 0 {
                    tcp_recv_error(handle, inner, libc::ECONNRESET)
                } else {
                    tcp_recv_closed(handle, inner)
                };
            }
            Err(rustix::io::Errno::WOULDBLOCK) => return 0,
            Err(err) => return tcp_recv_error(handle, inner, err.raw_os_error()),
        };
        inner.i_ptr = inner.i_ptr.wrapping_add(n);
        if inner.i_remain > 0 {
            inner.i_remain -= n as i32;
            if inner.i_remain == 0 {
                let len = inner.i_ptr.addr() - inner.i_ptr_start.addr();
                return tcp_deliver(handle, inner, len);
            }
            // The whole packet was asked for: no point in reading again immediately.
            return 0;
        }
        let mut len = 0;
        let remain = tcp_remain(inner, &mut len);
        if remain < 0 {
            return tcp_recv_error(handle, inner, libc::EMSGSIZE);
        } else if remain == 0 {
            return tcp_deliver(handle, inner, len);
        }
        nread = remain as usize;
        if len > 0 {
            inner.i_remain = nread as i32;
        }
    }
}

/// The peer socket has closed: a blocked sender gets `{error, closed}`, a passive socket's
/// receivers get `{error, closed}`, an active one `{tcp_closed, S}`; the socket closes
/// (`exit_on_close`) or stops reading.
// Port of erts/emulator/drivers/common/inet_drv.c:12783 (tcp_recv_closed), OTP-29.1.1.
fn tcp_recv_closed(handle: Port, inner: &mut TcpDescriptor) -> i32 {
    let mut blocking_send = false;
    if is_busy(&inner.inet) {
        // A send is blocked.
        tcp_clear_output(handle, inner);
        cancel_send_timer(handle, inner);
        inner.inet.state &= !INET_F_BUSY;
        handle.set_busy_port(false);
        inet_reply_error_am(handle, &mut inner.inet, "closed");
        blocking_send = true;
    }
    if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 {
        tcp_sendfile_aborted(handle, libc::ENOTCONN);
        blocking_send = true;
    }
    if !blocking_send {
        // No blocking send op to reply to right now: the next send returns {error, closed}
        // rather than {error, enotconn}.
        inner.tcp_add_flags |= TCP_ADDF_DELAYED_CLOSE_SEND;
    }
    if inner.inet.active == INET_PASSIVE {
        // We must cancel any timer here; a passive socket does not terminate the port.
        clean_multi_timers(handle, inner);
        tcp_clear_input(inner);
        if inner.inet.exitf != 0 {
            tcp_desc_close(handle, inner);
        } else {
            desc_close_read(handle, inner);
        }
        async_error_am_all(handle, &mut inner.inet, "closed");
    } else {
        tcp_clear_input(inner);
        tcp_closed_message(handle, inner);
        if inner.inet.exitf != 0 {
            handle.driver_exit(0);
        } else {
            desc_close_read(handle, inner);
        }
    }
    -1
}

/// A read error (or a packet error, EMSGSIZE): reported as the close is, with the error.
// Port of erts/emulator/drivers/common/inet_drv.c:12849 (tcp_recv_error), OTP-29.1.1.
fn tcp_recv_error(handle: Port, inner: &mut TcpDescriptor, err: i32) -> i32 {
    if err == libc::EWOULDBLOCK {
        return 0;
    }
    if is_busy(&inner.inet) {
        // A send is blocked.
        tcp_clear_output(handle, inner);
        cancel_send_timer(handle, inner);
        inner.inet.state &= !INET_F_BUSY;
        handle.set_busy_port(false);
        inet_reply_error_am(handle, &mut inner.inet, "closed");
    }
    if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 {
        tcp_sendfile_aborted(handle, err);
    }
    if inner.inet.active == INET_PASSIVE {
        clean_multi_timers(handle, inner);
        tcp_clear_input(inner);
        if inner.inet.exitf != 0 {
            tcp_desc_close(handle, inner);
        } else {
            desc_close_read(handle, inner);
        }
        async_error_am_all(handle, &mut inner.inet, &errno_str(err));
    } else {
        tcp_clear_input(inner);
        // First the error, then the close.
        tcp_error_message(handle, &errno_str(err));
        tcp_closed_message(handle, inner);
        if inner.inet.exitf != 0 {
            handle.driver_exit(err);
        } else {
            desc_close_read(handle, inner);
        }
    }
    -1
}

/// `{tcp_closed, S}`, once (`TCP_ADDF_CLOSE_SENT`).
// Port of erts/emulator/drivers/common/inet_drv.c:4058 (tcp_closed_message), OTP-29.1.1.
fn tcp_closed_message(handle: Port, inner: &mut TcpDescriptor) {
    if inner.tcp_add_flags & TCP_ADDF_CLOSE_SENT == 0 {
        inner.tcp_add_flags |= TCP_ADDF_CLOSE_SENT;
        let mut spec = Spec::<6>::new();
        spec.atom(am().tcp_closed).port(handle.id()).tuple(2);
        erl_drv_output_term(handle, &spec);
    }
}

/// `tcp_clear_output`: the output queue is dropped and its empty-queue subscribers told.
// Port of erts/emulator/drivers/common/inet_drv.c:11718 (tcp_clear_output), OTP-29.1.1.
fn tcp_clear_output(handle: Port, inner: &mut TcpDescriptor) {
    handle.driver_deq(handle.driver_sizeq());
    send_empty_out_q_msgs(handle, inner);
}

/// `tcp_desc_close`: input and output dropped, the socket closed (`erl_inet_close`).
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_desc_close, erl_inet_close),
// OTP-29.1.1.
fn tcp_desc_close(handle: Port, inner: &mut TcpDescriptor) {
    tcp_clear_input(inner);
    tcp_clear_output(handle, inner);
    erl_inet_close(handle, &mut inner.inet);
}

/// `desc_close_read`: stop selecting for input; the socket stays connected for sending.
// Port of erts/emulator/drivers/common/inet_drv.c:5083 (desc_close_read), OTP-29.1.1.
fn desc_close_read(handle: Port, inner: &mut TcpDescriptor) {
    if inner.inet.s.as_raw_fd() != -1 {
        sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
    }
}

/// Deliver all ready packets; with `len == 0`, first check for a ready packet. Returns the
/// number of packets delivered or a negative status from framing or delivery.
// Port of erts/emulator/drivers/common/inet_drv.c:13042 (tcp_deliver), OTP-29.1.1.
fn tcp_deliver(handle: Port, inner: &mut TcpDescriptor, mut len: usize) -> i32 {
    let mut count = 0;
    // Poll for a ready packet.
    if len == 0 {
        // Empty buffer or waiting for more input.
        if inner.i_buf.is_none() || inner.i_remain > 0 {
            return 0;
        }
        let n = tcp_remain(inner, &mut len);
        if n < 0 {
            return n as i32;
        } else if n > 0 {
            if len > 0 {
                inner.i_remain = n as i32;
            }
            return 0;
        }
    }
    while len > 0 {
        // tcp_reply_data: deliver = port goes to the owner; a passive socket answers the
        // queued receive (deq_async).
        let who = if inner.inet.active != INET_PASSIVE || inner.inet.deliver == DELIVER_PORT {
            DataWho::Active
        } else {
            // inet_async_data: deq_async.
            let Some(op) = deq_async(&mut inner.inet) else {
                std::hint::cold_path();
                return -1;
            };
            DataWho::Async(op.caller, op.id)
        };
        inet_input_count(&mut inner.inet, len);
        let orig_size = inner.i_buf.as_ref().map_or(0, |bin| bin.len());
        // Deliver binary? (>= 75% of the buffer.)
        let binary = len >= orig_size - (orig_size >> 2);
        let code = tcp_reply_data(handle, inner, who, len, binary);
        if code < 0 {
            std::hint::cold_path();
            return code;
        }
        if binary {
            let ptr_end = inner.i_ptr_start.wrapping_add(len);
            if ptr_end == inner.i_ptr {
                // Nothing after it.
                tcp_clear_input(inner);
            } else {
                // Move the trail to the beginning of a new buffer.
                std::hint::cold_path();
                let Some(mut bin) = alloc_buffer(inner.i_bufsz as usize) else {
                    return -1;
                };
                let sz = inner.i_ptr.addr() - ptr_end.addr();
                let old = inner.i_buf.as_ref().expect("tcp_deliver has a buffer");
                let offset = ptr_end.addr() - old.bytes_ptr().addr();
                bin.bytes_mut_unique().expect("a fresh driver binary")[..sz]
                    .write_copy_of_slice(old.bytes(offset..offset + sz));
                inner.i_ptr_start = bin.bytes_ptr();
                inner.i_ptr = inner.i_ptr_start.wrapping_add(sz);
                if let Some(old) = inner.i_buf.replace(bin) {
                    free_buffer(old);
                }
                inner.i_remain = 0;
            }
        } else {
            inner.i_ptr_start = inner.i_ptr_start.wrapping_add(len);
            if inner.i_ptr_start == inner.i_ptr {
                tcp_clear_input(inner);
            } else {
                inner.i_remain = 0;
            }
        }
        count += 1;
        if inner.inet.active == INET_PASSIVE {
            cancel_multi_timer(handle, inner, tcp_inet_recv_timeout);
            sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
            if inner.i_buf.is_some() {
                tcp_restart_input(inner);
            }
            len = 0;
        } else if inner.i_buf.is_none() {
            len = 0;
        } else {
            let n = tcp_remain(inner, &mut len);
            if n < 0 {
                return n as i32;
            } else if n > 0 {
                if len > 0 {
                    inner.i_remain = n as i32;
                }
                len = 0;
            }
        }
    }
    count
}

#[derive(Clone, Copy)]
enum DataWho {
    Active,
    Async(Pid, i32),
}

/// Deliver the `len`-byte packet at `i_ptr_start`: the body to a `deliver = port` owner, else
/// `packet_parse` with `packet_callbacks_inetdrv`, and the plain body when the packet type has
/// no parsing. `binary` is `tcp_reply_binary_data`: the body is a sub-binary of `i_buf`.
// Port of erts/emulator/drivers/common/inet_drv.c:4279 (tcp_reply_data) and :4305
// (tcp_reply_binary_data), OTP-29.1.1.
fn tcp_reply_data(
    handle: Port,
    inner: &mut TcpDescriptor,
    who: DataWho,
    len: usize,
    binary: bool,
) -> i32 {
    let ty = packet_type(inner.inet.htype).expect("tcp_remain found a packet");
    let bin = inner.i_buf.as_ref().expect("tcp_deliver has a buffer");
    let start = inner.i_ptr_start.addr() - bin.bytes_ptr().addr();
    let buf = bin.bytes(start..start + len);
    let body = packet_get_body(ty, buf);
    let offs = start + (body.as_ptr() as usize - buf.as_ptr() as usize);
    let code = if inner.inet.deliver == DELIVER_PORT {
        if binary {
            let mode = (inner.inet.mode == INET_MODE_BINARY, inner.inet.hsz as usize);
            inet_port_binary_data(handle, mode, bin, offs, body.len())
        } else {
            inet_port_data(handle, inner, body)
        }
    } else {
        let mut desc = TcpPacketCallbacks {
            handle,
            who,
            string_as_bin: matches!(ty, PacketType::HttpBin | PacketType::HttphBin),
        };
        let parsed = packet_parse(ty, buf, &mut inner.http_state, &mut desc);
        if parsed == 0 {
            match (who, binary) {
                (DataWho::Active, false) => tcp_message(handle, &inner.inet, body),
                (DataWho::Active, true) => tcp_binary_message(handle, &inner.inet, bin, offs, body),
                (DataWho::Async(caller, aref), false) => {
                    return inet_async_data(handle, &inner.inet, caller, aref, body);
                }
                (DataWho::Async(caller, aref), true) => {
                    return inet_async_binary_data(
                        handle,
                        &inner.inet,
                        (caller, aref),
                        bin,
                        offs,
                        body,
                    );
                }
            }
        } else {
            parsed
        }
    };
    if code >= 0 {
        note_active(handle, inner);
    }
    code
}

/// `inet_port_data`: `driver_output2` of the body, the first `hsz` bytes as list header
/// (all of it in list mode or when shorter).
// Port of erts/emulator/drivers/common/inet_drv.c:2753 (inet_port_data), OTP-29.1.1.
fn inet_port_data(handle: Port, inner: &TcpDescriptor, buf: &[u8]) -> i32 {
    let hsz = inner.inet.hsz as usize;
    if inner.inet.mode != INET_MODE_BINARY || hsz > buf.len() {
        handle.driver_output2(buf, None)
    } else if hsz > 0 {
        handle.driver_output2(&buf[..hsz], Some(&buf[hsz..]))
    } else {
        handle.driver_output(Some(buf))
    }
}

/// `inet_port_binary_data`: `driver_output_binary` of the body after the `hsz`-byte list
/// header, referencing `bin`.
// Port of erts/emulator/drivers/common/inet_drv.c:2772 (inet_port_binary_data), OTP-29.1.1.
pub(crate) fn inet_port_binary_data(
    handle: Port,
    (binary, hsz): (bool, usize),
    bin: &DrvBinary,
    offs: usize,
    len: usize,
) -> i32 {
    let buf = bin.bytes(offs..offs + len);
    if !binary || hsz > len {
        handle.driver_output2(buf, None)
    } else {
        handle.driver_output_binary(&buf[..hsz], bin.as_ptr(), offs + hsz, len - hsz)
    }
}

/// `{tcp, S, Data}` with a copied packet body.
// Port of erts/emulator/drivers/common/inet_drv.c:3987 (tcp_message), OTP-29.1.1.
fn tcp_message(handle: Port, desc: &InetDescriptor, buf: &[u8]) -> i32 {
    tcp_data_message(handle, desc, buf, None)
}

/// `{tcp, S, Data}` with a body referencing the receive binary.
// Port of erts/emulator/drivers/common/inet_drv.c:4026 (tcp_binary_message), OTP-29.1.1.
fn tcp_binary_message(
    handle: Port,
    desc: &InetDescriptor,
    bin: &DrvBinary,
    offs: usize,
    buf: &[u8],
) -> i32 {
    tcp_data_message(handle, desc, buf, Some((bin, offs)))
}

fn tcp_data_message(
    handle: Port,
    desc: &InetDescriptor,
    buf: &[u8],
    bin: Option<(&DrvBinary, usize)>,
) -> i32 {
    if desc.mode == INET_MODE_BINARY && desc.hsz == 0 {
        return match crate::port::io::deliver_term_check_port(handle.id(), true) {
            Ok((prt, owner)) => {
                crate::port::io::driver_deliver_inet_data(prt, owner, buf, bin, 4, |b, data| {
                    b.tuple3(am().tcp, desc.dport, data)
                })
            }
            Err(result) => result,
        };
    }
    let mut spec = Spec::<20>::new();
    spec.atom(am().tcp).port(desc.dport);
    let binary = desc.mode == INET_MODE_BINARY;
    load_packet_data(&mut spec, buf, bin, binary, desc.hsz as usize);
    spec.tuple(3);
    erl_drv_output_term(handle, &spec)
}

/// `{inet_async, S, Ref, {ok, Data}}` with a copied packet body.
// Port of erts/emulator/drivers/common/inet_drv.c:3162 (inet_async_data), OTP-29.1.1.
fn inet_async_data(handle: Port, desc: &InetDescriptor, caller: Pid, aref: i32, buf: &[u8]) -> i32 {
    inet_async_result(handle, desc, (caller, aref), buf, None)
}

/// `{inet_async, S, Ref, {ok, Data}}` with a body referencing the receive binary.
// Port of erts/emulator/drivers/common/inet_drv.c:3870 (inet_async_binary_data), OTP-29.1.1.
fn inet_async_binary_data(
    handle: Port,
    desc: &InetDescriptor,
    op: (Pid, i32),
    bin: &DrvBinary,
    offs: usize,
    buf: &[u8],
) -> i32 {
    inet_async_result(handle, desc, op, buf, Some((bin, offs)))
}

fn inet_async_result(
    handle: Port,
    desc: &InetDescriptor,
    (caller, aref): (Pid, i32),
    buf: &[u8],
    bin: Option<(&DrvBinary, usize)>,
) -> i32 {
    let ok = Term::atom(arinsal_term::atoms::OK);
    if desc.mode == INET_MODE_BINARY && desc.hsz == 0 {
        return match crate::port::io::deliver_term_check_port(handle.id(), false) {
            Ok((prt, _)) => {
                let (to, words) = (Some(caller), 5 + 3);
                let aref = Term::make_small(i64::from(aref));
                crate::port::io::driver_deliver_inet_data(prt, to, buf, bin, words, |b, data| {
                    let result = b.tuple2(ok, data);
                    b.tuple4(am().inet_async, desc.dport, aref, result)
                })
            }
            Err(result) => result,
        };
    }
    let mut spec = Spec::<PACKET_ERL_DRV_TERM_DATA_LEN>::new();
    spec.atom(am().inet_async)
        .port(desc.dport)
        .int(i64::from(aref))
        .atom(ok);
    let binary = desc.mode == INET_MODE_BINARY;
    load_packet_data(&mut spec, buf, bin, binary, desc.hsz as usize);
    spec.tuple(2).tuple(4);
    erl_drv_send_term(handle, caller, &spec)
}

/// `free_buffer`: a buffer nothing else references goes back to the stack; one a delivered
/// sub-binary still references only loses this reference.
// Port of erts/emulator/drivers/common/inet_drv.c:2163 (free_buffer), OTP-29.1.1.
pub(crate) fn free_buffer(buf: DrvBinary) {
    if buf.refc() == 1 {
        release_buffer(buf);
    }
}

/// Grow the buffer so `len` bytes fit from `i_ptr_start`, keeping `i_ptr_start` and the bytes
/// before it.
// Port of erts/emulator/drivers/common/inet_drv.c:11631 (tcp_expand_buffer), OTP-29.1.1.
fn tcp_expand_buffer(inner: &mut TcpDescriptor, len: usize) -> Result<(), ()> {
    let bin = inner.i_buf.as_mut().expect("tcp_expand_buffer needs i_buf");
    let used = inner.i_ptr_start.addr() - bin.bytes_ptr().addr();
    if len > i32::MAX as usize - used {
        return Err(());
    }
    let ulen = used + len;
    if inner.i_bufsz as usize >= ulen {
        // The packet fits.
        return Ok(());
    }
    if bin.len() < ulen {
        let filled = inner.i_ptr.addr() - inner.i_ptr_start.addr();
        if !bin.realloc_fnf(ulen) {
            return Err(());
        }
        inner.i_ptr_start = bin.bytes_ptr().wrapping_add(used);
        inner.i_ptr = inner.i_ptr_start.wrapping_add(filled);
    }
    // A large enough buffer only gets its "virtual" size set.
    inner.i_bufsz = ulen as i32;
    Ok(())
}

/// Put `buf` back in front of the buffered input (`gen_tcp:unrecv/2`).
// Port of erts/emulator/drivers/common/inet_drv.c:11672 (tcp_push_buffer), OTP-29.1.1.
fn tcp_push_buffer(inner: &mut TcpDescriptor, buf: &[u8]) -> i32 {
    let len = buf.len();
    match inner.i_buf.as_mut() {
        None => {
            let mut bin = alloc_buffer(len)
                .unwrap_or_else(|| erts_alloc_enomem(ErtsAlcType::DRV_BINARY, len));
            bin.bytes_mut_unique().expect("a fresh driver binary")[..len].write_copy_of_slice(buf);
            inner.i_bufsz = len as i32;
            inner.i_ptr_start = bin.bytes_ptr();
            inner.i_ptr = inner.i_ptr_start.wrapping_add(len);
            inner.i_buf = Some(bin);
        }
        Some(bin) => {
            let sz_before = inner.i_ptr_start.addr() - bin.bytes_ptr().addr();
            let sz_filled = inner.i_ptr.addr() - inner.i_ptr_start.addr();
            if len <= sz_before {
                let bytes = bin.bytes_mut_unique().expect("i_buf is not shared");
                bytes[sz_before - len..sz_before].write_copy_of_slice(buf);
                inner.i_ptr_start = inner.i_ptr_start.wrapping_sub(len);
            } else {
                let size = inner.i_bufsz as usize + len;
                let mut new = alloc_buffer(size)
                    .unwrap_or_else(|| erts_alloc_enomem(ErtsAlcType::DRV_BINARY, size));
                let bytes = new.bytes_mut_unique().expect("a fresh driver binary");
                bytes[..len].write_copy_of_slice(buf);
                bytes[len..len + sz_filled]
                    .write_copy_of_slice(bin.bytes(sz_before..sz_before + sz_filled));
                inner.i_bufsz += len as i32;
                inner.i_ptr_start = new.bytes_ptr();
                inner.i_ptr = inner.i_ptr_start.wrapping_add(sz_filled + len);
                if let Some(old) = inner.i_buf.replace(new) {
                    free_buffer(old);
                }
            }
        }
    }
    inner.i_remain = 0;
    0
}

/// Clear the current input buffer.
// Port of erts/emulator/drivers/common/inet_drv.c:11706 (tcp_clear_input), OTP-29.1.1.
fn tcp_clear_input(inner: &mut TcpDescriptor) {
    if let Some(buf) = inner.i_buf.take() {
        free_buffer(buf);
    }
    inner.i_remain = 0;
    inner.i_ptr = std::ptr::null_mut();
    inner.i_ptr_start = std::ptr::null_mut();
    inner.i_bufsz = 0;
}

/// Move the buffered bytes so `i_ptr_start` is the start of `i_buf`.
// Port of erts/emulator/drivers/common/inet_drv.c:11729 (tcp_restart_input), OTP-29.1.1.
fn tcp_restart_input(inner: &mut TcpDescriptor) {
    let bin = inner.i_buf.as_mut().expect("tcp_restart_input needs i_buf");
    let base = bin.bytes_ptr();
    if inner.i_ptr_start != base {
        let n = inner.i_ptr.addr() - inner.i_ptr_start.addr();
        let start = inner.i_ptr_start.addr() - base.addr();
        bin.bytes_mut_unique()
            .expect("i_buf is not shared")
            .copy_within(start..start + n, 0);
        inner.i_ptr_start = base;
        inner.i_ptr = base.wrapping_add(n);
    }
}

/// How many more bytes make `packet_get_length` return the length when it could not
/// (`TCP_ADDF_NO_READ_AHEAD`); 0 reads ahead.
// Port of erts/emulator/drivers/common/inet_drv.c:12895 (packet_header_length), OTP-29.1.1.
fn packet_header_length(inner: &TcpDescriptor) -> usize {
    if inner.tcp_add_flags & TCP_ADDF_NO_READ_AHEAD == 0 {
        return 0;
    }
    let hlen = match packet_type(inner.inet.htype) {
        Some(PacketType::Raw) => return 0,
        Some(PacketType::Length1) => 1,
        Some(PacketType::Length2) => 2,
        Some(PacketType::Length4 | PacketType::Sunrm | PacketType::Tpkt) => 4,
        Some(PacketType::Asn1) => 2,
        Some(PacketType::SslTls) => 5,
        Some(PacketType::Cdr) => 12,
        Some(PacketType::Fcgi) => 8,
        _ => return 1,
    };
    let n = inner.i_ptr.addr() - inner.i_ptr_start.addr();
    if hlen > n { hlen - n } else { 1 }
}

/// `packet_get_length` on the buffered input with the socket's options; `i_bufsz` truncates.
fn tcp_packet_get_length(inner: &TcpDescriptor, state: &mut PacketState) -> isize {
    // packet_get_length: an unknown packet type is a packet error.
    let Some(ty) = packet_type(inner.inet.htype) else {
        return -1;
    };
    let opts = PacketOptions {
        packet_size: inner.inet.psize,
        line_length: inner.i_bufsz as u32,
        line_delimiter: inner.inet.delimiter,
    };
    let bytes = inner.i_buf.as_ref().map_or(&[][..], |bin| {
        let base = bin.bytes_ptr().addr();
        bin.bytes(inner.i_ptr_start.addr() - base..inner.i_ptr.addr() - base)
    });
    packet_get_length(ty, bytes, opts, state)
}

/// The bytes still to read before a packet can be delivered: 0 with a complete packet of
/// `*len` bytes buffered, `> 0` bytes to read (`*len` is the packet length, or 0 when it is
/// not known yet), `< 0` on a packet error.
// Port of erts/emulator/drivers/common/inet_drv.c:12967 (tcp_remain), OTP-29.1.1.
fn tcp_remain(inner: &mut TcpDescriptor, len: &mut usize) -> isize {
    let bin = inner.i_buf.as_ref().expect("tcp_remain needs i_buf");
    let nfill = inner.i_ptr.addr() - bin.bytes_ptr().addr();
    let nsz = inner.i_bufsz as isize - nfill as isize;
    let n = inner.i_ptr.addr() - inner.i_ptr_start.addr();
    let mut state = inner.http_state;
    let tlen = tcp_packet_get_length(inner, &mut state);
    inner.http_state = state;
    if tlen > 0 {
        let tlen = tlen as usize;
        *len = tlen;
        if tlen <= n {
            // Got a packet.
            return 0;
        }
        // Need a known amount more.
        if tcp_expand_buffer(inner, tlen).is_err() {
            return -1;
        }
        return (tlen - n) as isize;
    }
    if tlen < 0 {
        return -1;
    }
    // Need an unknown amount more.
    *len = 0;
    let nread = packet_header_length(inner);
    if nread != 0 {
        tcp_restart_input(inner);
        return nread as isize;
    }
    if nsz == 0 {
        // No remaining space: the buffer is full.
        if nfill == n {
            // The current packet itself fills the buffer.
            let psize = inner.inet.psize as usize;
            if psize != 0 && psize > nfill {
                // A max packet size larger than the buffer: expand to it.
                if tcp_expand_buffer(inner, psize).is_err() {
                    return -1;
                }
                return (psize - n) as isize;
            }
            return -1;
        }
        tcp_restart_input(inner);
        // The unused space before i_ptr_start.
        return (nfill - n) as isize;
    }
    tcp_restart_input(inner);
    // Remaining buffer space.
    nsz
}

/// The `tcp_descriptor` argument of `packet_callbacks_inetdrv`: where a parsed packet goes.
struct TcpPacketCallbacks {
    handle: Port,
    /// `desc->inet.active == INET_PASSIVE` (the dequeued async caller) or the owner.
    who: DataWho,
    /// `desc->inet.htype >= TCP_PB_HTTP_BIN`: HTTP strings are binaries.
    string_as_bin: bool,
}

impl TcpPacketCallbacks {
    // Port of erts/emulator/drivers/common/inet_drv.c:2798 (http_load_string), OTP-29.1.1.
    fn http_load_string<'s, const N: usize>(&self, spec: &mut Spec<'s, N>, s: &'s [u8]) {
        if self.string_as_bin {
            spec.buf2binary(s);
        } else {
            spec.string(s);
        }
    }

    // Port of erts/emulator/drivers/common/inet_drv.c:2857 (http_load_uri), OTP-29.1.1.
    fn http_load_uri<'s, const N: usize>(&self, spec: &mut Spec<'s, N>, uri: &PacketHttpUri<'s>) {
        use arinsal_term::atoms;
        match uri.ty {
            UriType::Star => {
                spec.atom(Term::atom(atoms::TIMES));
            }
            UriType::AbsPath => {
                spec.atom(Term::atom(atoms::ABS_PATH));
                self.http_load_string(spec, uri.s1);
                spec.tuple(2);
            }
            UriType::Http | UriType::Https => {
                let scheme = if uri.ty == UriType::Http {
                    atoms::HTTP
                } else {
                    atoms::HTTPS
                };
                spec.atom(Term::atom(atoms::ABSOLUTEURI))
                    .atom(Term::atom(scheme));
                self.http_load_string(spec, uri.s1);
                if uri.port == 0 {
                    spec.atom(Term::atom(atoms::UNDEFINED));
                } else {
                    spec.int(i64::from(uri.port));
                }
                self.http_load_string(spec, uri.s2);
                spec.tuple(5);
            }
            UriType::String => self.http_load_string(spec, uri.s1),
            UriType::Scheme => {
                spec.atom(Term::atom(atoms::SCHEME));
                self.http_load_string(spec, uri.s1);
                self.http_load_string(spec, uri.s2);
                spec.tuple(3);
            }
        }
    }

    /// The head of the message: `{inet_async, S, Ref, {ok, ...` when passive, else
    /// `{Tag, S, ...` (`Tag` is `http`; `ssl_tls` carries its own tag and port).
    fn load_head<const N: usize>(&self, spec: &mut Spec<'_, N>, tag: Option<Term>) {
        match self.who {
            DataWho::Async(_, aref) => {
                spec.atom(am().inet_async)
                    .port(self.handle.id())
                    .int(i64::from(aref))
                    .atom(Term::atom(arinsal_term::atoms::OK));
            }
            DataWho::Active => {
                if let Some(tag) = tag {
                    spec.atom(tag).port(self.handle.id());
                }
            }
        }
    }

    /// Close and send: `erl_drv_send_term` to the dequeued caller, else `erl_drv_output_term`
    /// (`active_size` closes the active tuple; 0 sends the value itself).
    fn send<const N: usize>(&self, spec: &mut Spec<'_, N>, active_size: usize) -> i32 {
        match self.who {
            DataWho::Async(caller, _) => {
                spec.tuple(2).tuple(4);
                erl_drv_send_term(self.handle, caller, spec)
            }
            DataWho::Active => {
                if active_size > 0 {
                    spec.tuple(active_size);
                }
                erl_drv_output_term(self.handle, spec)
            }
        }
    }
}

/// `packet_callbacks` of inet_drv.
// Port of erts/emulator/drivers/common/inet_drv.c:2811-3155 (http_response_inetdrv,
// http_request_inetdrv, http_eoh_inetdrv, http_header_inetdrv, http_error_inetdrv,
// ssl_tls_inetdrv, packet_callbacks), OTP-29.1.1.
impl PacketCallbacks for TcpPacketCallbacks {
    fn http_response(&mut self, major: i32, minor: i32, status: i32, phrase: &[u8]) -> i32 {
        let mut spec = Spec::<27>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_RESPONSE))
            .int(i64::from(major))
            .int(i64::from(minor))
            .tuple(2)
            .int(i64::from(status));
        self.http_load_string(&mut spec, phrase);
        spec.tuple(4);
        self.send(&mut spec, 3)
    }
    fn http_request(
        &mut self,
        meth: Option<&HttpAtom>,
        meth_str: &[u8],
        uri: &PacketHttpUri<'_>,
        major: i32,
        minor: i32,
    ) -> i32 {
        let mut spec = Spec::<43>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_REQUEST));
        match meth {
            Some(atom) => {
                spec.atom(atom.atom());
            }
            None => self.http_load_string(&mut spec, meth_str),
        }
        self.http_load_uri(&mut spec, uri);
        spec.int(i64::from(major))
            .int(i64::from(minor))
            .tuple(2)
            .tuple(4);
        self.send(&mut spec, 3)
    }
    fn http_eoh(&mut self) -> i32 {
        let mut spec = Spec::<14>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_EOH));
        self.send(&mut spec, 3)
    }
    fn http_header(
        &mut self,
        name: Option<&HttpAtom>,
        name_str: &[u8],
        oname: &[u8],
        value: &[u8],
    ) -> i32 {
        let mut spec = Spec::<27>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_HEADER));
        match name {
            Some(atom) => {
                spec.int(atom.index as i64 + 1).atom(atom.atom());
            }
            None => {
                spec.int(0);
                self.http_load_string(&mut spec, name_str);
            }
        }
        self.http_load_string(&mut spec, oname);
        self.http_load_string(&mut spec, value);
        spec.tuple(5);
        self.send(&mut spec, 3)
    }
    fn http_error(&mut self, buf: &[u8]) -> i32 {
        let mut spec = Spec::<19>::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_ERROR));
        self.http_load_string(&mut spec, buf);
        spec.tuple(2);
        self.send(&mut spec, 3)
    }
    fn ssl_tls(&mut self, ty: u32, major: u32, minor: u32, data: &[u8], prefix: &[u8]) -> i32 {
        // driver_alloc_binary(plen + len) holding the prefix and the record.
        let len = prefix.len() + data.len();
        let Some(mut bin) = DrvBinary::alloc(len) else {
            // async_error(&desc->inet, ENOMEM)
            if let DataWho::Async(caller, aref) = self.who {
                return send_async_error(self.handle, aref, caller, &errno_str(libc::ENOMEM));
            }
            return -1;
        };
        {
            let bytes = bin
                .bytes_mut_unique()
                .expect("a new driver binary is unique");
            bytes[..prefix.len()].write_copy_of_slice(prefix);
            bytes[prefix.len()..len].write_copy_of_slice(data);
        }
        let mut spec = Spec::<30>::new();
        self.load_head(&mut spec, None);
        // {ssl_tls,S,ContentType,{Major,Minor},Bin}
        spec.atom(Term::atom(arinsal_term::atoms::SSL_TLS))
            .port(self.handle.id())
            .int(i64::from(ty))
            .int(i64::from(major))
            .int(i64::from(minor))
            .tuple(2)
            .binary(&bin, 0, len)
            .tuple(5);
        // driver_free_binary(bin) when `bin` drops.
        self.send(&mut spec, 0)
    }
}

fn packet_type(htype: i32) -> Option<PacketType> {
    // Port of erts/emulator/beam/packet_parser.h TCP_PB_*, OTP-29.1.1.
    Some(match htype {
        0 => PacketType::Raw,
        1 => PacketType::Length1,
        2 => PacketType::Length2,
        3 => PacketType::Length4,
        4 => PacketType::Asn1,
        5 => PacketType::Sunrm,
        6 => PacketType::Cdr,
        7 => PacketType::Fcgi,
        8 => PacketType::Line,
        9 => PacketType::Tpkt,
        10 => PacketType::Http,
        11 => PacketType::Httph,
        12 => PacketType::SslTls,
        13 => PacketType::HttpBin,
        14 => PacketType::HttphBin,
        _ => return None,
    })
}

fn note_active(handle: Port, inner: &mut TcpDescriptor) {
    // Port of inet_drv.c:1552 (INET_CHECK_ACTIVE_TO_PASSIVE), OTP-29.1.1.
    if inner.inet.active == INET_ONCE {
        inner.inet.active = INET_PASSIVE;
    } else if inner.inet.active == INET_MULTI && {
        inner.inet.active_count -= 1;
        inner.inet.active_count == 0
    } {
        inner.inet.active = INET_PASSIVE;
        packet_passive_message(handle, &inner.inet);
    }
}

// Darwin's SO_BINDTODEVICE is 0x1134 (sys/socket.h); the libc crate does not name it there.
#[cfg(all(have_so_bindtodevice, target_os = "macos"))]
const SO_BINDTODEVICE: i32 = 0x1134;
#[cfg(all(have_so_bindtodevice, not(target_os = "macos")))]
const SO_BINDTODEVICE: i32 = libc::SO_BINDTODEVICE;

/// Finish a non-blocking connect once the poll set reports the socket writable.
///
/// Port of inet_drv.c:14242-14287 (`tcp_inet_output` while `INET_STATE_CONNECTING`),
/// OTP-29.1.1: drop the write selection, cancel the connect timer and read `SO_ERROR`;
/// the queued connect op gets the result.
fn poll_connect(port: Port, inner: &mut TcpDescriptor) {
    sock_select(port, &mut inner.inet, FD_CONNECT, false);
    // Possibly cancel a timer.
    crate::port::io::driver_cancel_timer(&port);
    // `desc->inet.s`, INVALID_SOCKET (-1) once closed.
    let fd = inner.inet.s.as_raw_fd();
    let mut err = 0i32;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    let rc = raw::sock_getopt(
        fd,
        libc::SOL_SOCKET,
        libc::SO_ERROR,
        (&mut err as *mut i32).cast(),
        &mut len,
    );
    // Port of inet_drv.c:14275: any `SO_ERROR` or a failed getsockopt is connect failure.
    if rc < 0 || err != 0 {
        // Restore state.
        inner.inet.state = INET_STATE_OPEN;
        async_error(port, &mut inner.inet, err);
        return;
    }
    inner.inet.state = INET_STATE_CONNECTED;
    if inner.inet.active != INET_PASSIVE {
        sock_select(port, &mut inner.inet, FD_READ | FD_CLOSE, true);
    }
    async_ok(port, &mut inner.inet);
}

// Port of erts/emulator/drivers/common/inet_drv.c:627-631 (the unix FD_* event bits),
// OTP-29.1.1.
const FD_READ: i32 = crate::drv::SELECT_READ;
const FD_WRITE: i32 = crate::drv::SELECT_WRITE;
pub(crate) const FD_CLOSE: i32 = 0;
const FD_CONNECT: i32 = crate::drv::SELECT_WRITE;
const FD_ACCEPT: i32 = crate::drv::SELECT_READ;

/// Turn `flags` on or off in `desc->event_mask` and in the poll set.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:670-680 (`sock_select` and
/// `inet_driver_select`), OTP-29.1.1: `ERL_DRV_USE` only when turning events on. A closed
/// socket (`desc->event` is gone) only updates the mask.
pub(crate) fn sock_select(port: Port, desc: &mut InetDescriptor, flags: i32, on: bool) {
    if on {
        desc.event_mask |= libc::c_long::from(flags);
    } else {
        desc.event_mask &= !libc::c_long::from(flags);
    }
    if desc.event == -1 {
        return;
    }
    // inet_driver_select: ERL_DRV_USE when turning events on.
    let mode = if on {
        flags | crate::drv::SELECT_USE
    } else {
        flags
    };
    crate::drv::driver_select(port, desc.event as RawFd, mode, on);
}

/// Close the socket: deselect it with `ERL_DRV_USE` (the stop_select callback closes it),
/// or for an ignored fd (no longer selected by this driver) `inet_stop_select` at once, and
/// mark the descriptor disconnected.
// Port of erts/emulator/drivers/common/inet_drv.c:5053 (desc_close), OTP-29.1.1.
pub(crate) fn desc_close(port: Port, desc: &mut InetDescriptor) {
    if desc.s.as_raw_fd() != -1 {
        // We should close the fd here, but the other driver might still be selecting on it.
        if !inet_ignored(desc) {
            crate::drv::driver_select(port, desc.event as RawFd, crate::drv::SELECT_USE, false);
        } else {
            inet_stop_select(desc.event as RawFd);
        }
        // closed by the stop_select callback
        desc.event = -1;
        desc.s = SockFd { fd: -1 };
        desc.event_mask = 0;
        // Mark as disconnected in case the socket is left lingering due to
        // {exit_on_close, false}.
        desc.state &= !INET_STATE_CONNECTED;
    }
}

/// Close the socket of a descriptor; a prebound one is only deselected, never closed.
// Port of erts/emulator/drivers/common/inet_drv.c:5101 (erl_inet_close), OTP-29.1.1.
pub(crate) fn erl_inet_close(port: Port, desc: &mut InetDescriptor) {
    // free_subscribers
    free_subscribers(&mut desc.empty_out_q_subs);
    if desc.prebound == 0 && desc.state & INET_F_OPEN != 0 {
        desc_close(port, desc);
        desc.state = INET_STATE_CLOSED;
    } else if desc.prebound != 0 && desc.s.as_raw_fd() != -1 {
        sock_select(
            port,
            desc,
            FD_READ | FD_WRITE | FD_CLOSE | crate::drv::SELECT_USE_NO_CALLBACK,
            false,
        );
        desc.event_mask = 0;
    }
}

/// Release common descriptor resources before the protocol callback frees its allocation.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_stop), OTP-29.1.1.
pub(crate) fn inet_stop(port: Port, desc: &mut InetDescriptor) {
    erl_inet_close(port, desc);
    #[cfg(target_os = "linux")]
    if !desc.netns.is_null() {
        crate::drv::binary::free(desc.netns.cast());
    }
}

/// The port timer expired: by the descriptor's state, the due multi-timers
/// (`fire_multi_timers`), or the connect or single accept timer.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:12547 (tcp_inet_timeout), OTP-29.1.1.
fn tcp_inet_timeout(handle: Port, inner: &mut TcpDescriptor) {
    let state = inner.inet.state;
    if state & INET_F_MULTI_CLIENT != 0 {
        // Multi-client always means multi-timers.
        fire_multi_timers(handle, inner);
    } else if state & INET_STATE_CONNECTED == INET_STATE_CONNECTED {
        // fire_multi_timers may run tcp_inet_send_timeout, which may free the descriptor:
        // it is not touched afterwards.
        fire_multi_timers(handle, inner);
    } else if state & INET_STATE_CONNECTING == INET_STATE_CONNECTING {
        // Assume connect timeout: close the socket since it's not usable.
        tcp_desc_close(handle, inner);
        async_error_am(handle, &mut inner.inet, "timeout");
    } else if state & INET_STATE_ACCEPTING == INET_STATE_ACCEPTING {
        // The timer is set on accept.
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        if let Some(this_op) = inner.inet.async_op() {
            demonitor_op(handle, this_op);
        }
        inner.inet.state = INET_STATE_LISTENING;
        async_error_am(handle, &mut inner.inet, "timeout");
    }
}

/// `MultiTimerFunction`: the callback of a multi-timer.
type MultiTimerFunction = fn(Port, &mut TcpDescriptor, Term) -> i32;

/// One timer of the descriptor's multi-timer list. A multi-acceptor keeps its address.
// Port of erts/emulator/drivers/common/inet_drv.c:1174 (MultiTimerData), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct MultiTimerData {
    /// `erl_drv_monotonic_time(ERL_DRV_MSEC)` of expiry; `i64::MIN` for a zero timeout.
    when: i64,
    /// The waiting process, `am_undefined` for the receive, send and delay timers.
    caller: Term,
    timeout_function: MultiTimerFunction,
    next: *mut MultiTimerData,
    prev: *mut MultiTimerData,
}

/// `ERL_DRV_MSEC`.
const ERL_DRV_MSEC: i32 = 1;

fn erl_drv_monotonic_time_msec() -> i64 {
    crate::erl_process::erl_time_sup::erts_napi_monotonic_time(ERL_DRV_MSEC)
}

/// Run the timer at the head of `desc->mtd` and every further one already due, then set the
/// driver timer to the next one. A callback that frees the descriptor (`driver_exit`,
/// result < 0) ends the run without touching it again.
// Port of erts/emulator/drivers/common/inet_drv.c:15650 (fire_multi_timers), OTP-29.1.1.
fn fire_multi_timers(port: Port, inner: &mut TcpDescriptor) {
    let mut next_timeout;
    loop {
        // The timer leaves the list first, so the callback may clean_multi_timers.
        let Some(&save) = crate::drv::mem::deref(inner.mtd) else {
            return;
        };
        if inner.mtd_cache.is_null() {
            inner.mtd_cache = inner.mtd;
        } else {
            crate::drv::drv_data_free::<MultiTimerData>(ErtsAlcType::DRV, inner.mtd.cast());
        }
        inner.mtd = save.next;
        if let Some(head) = crate::drv::mem::deref_mut(inner.mtd) {
            head.prev = ptr::null_mut();
        }
        if (save.timeout_function)(port, inner, save.caller) < 0 {
            return;
        }
        let Some(head) = crate::drv::mem::deref(inner.mtd) else {
            return;
        };
        next_timeout = head.when.saturating_sub(erl_drv_monotonic_time_msec());
        if next_timeout > 0 {
            break;
        }
    }
    crate::port::io::driver_set_timer(&port, next_timeout as u64);
}

/// Every multi-timer goes, with the driver timer.
// Port of erts/emulator/drivers/common/inet_drv.c:15692 (clean_multi_timers), OTP-29.1.1.
fn clean_multi_timers(port: Port, inner: &mut TcpDescriptor) {
    if !inner.mtd.is_null() {
        crate::port::io::driver_cancel_timer(&port);
    }
    while let Some(timer) = crate::drv::mem::deref(inner.mtd) {
        let current = inner.mtd;
        inner.mtd = timer.next;
        crate::drv::drv_data_free::<MultiTimerData>(ErtsAlcType::DRV, current.cast());
    }
    if !inner.mtd_cache.is_null() {
        let cached = std::mem::replace(&mut inner.mtd_cache, ptr::null_mut());
        crate::drv::drv_data_free::<MultiTimerData>(ErtsAlcType::DRV, cached.cast());
    }
}

/// Unlink `p`. Removing the head re-arms the driver timer for its successor.
// Port of erts/emulator/drivers/common/inet_drv.c:15708 (remove_multi_timer), OTP-29.1.1.
fn remove_multi_timer(port: Port, inner: &mut TcpDescriptor, timer: *mut MultiTimerData) {
    let &MultiTimerData { prev, next, .. } = crate::drv::mem::deref(timer).expect("queued timer");
    if let Some(prev) = crate::drv::mem::deref_mut(prev) {
        prev.next = next;
    } else {
        crate::port::io::driver_cancel_timer(&port);
        inner.mtd = next;
        if let Some(head) = crate::drv::mem::deref(inner.mtd) {
            let ntmo = head
                .when
                .saturating_sub(erl_drv_monotonic_time_msec())
                .max(0);
            crate::port::io::driver_set_timer(&port, ntmo as u64);
        }
    }
    if let Some(next) = crate::drv::mem::deref_mut(next) {
        next.prev = prev;
    }
    if inner.mtd_cache.is_null() {
        inner.mtd_cache = timer;
    } else {
        crate::drv::drv_data_free::<MultiTimerData>(ErtsAlcType::DRV, timer.cast());
    }
}

/// Remove the first timer running `timeout_fun`.
// Port of erts/emulator/drivers/common/inet_drv.c:15732 (cancel_multi_timer), OTP-29.1.1.
fn cancel_multi_timer(port: Port, inner: &mut TcpDescriptor, timeout_fun: MultiTimerFunction) {
    let mut timer = inner.mtd;
    while let Some(node) = crate::drv::mem::deref(timer) {
        if ptr::fn_addr_eq(node.timeout_function, timeout_fun) {
            remove_multi_timer(port, inner, timer);
            return;
        }
        timer = node.next;
    }
}

/// Insert a timer before the first one expiring at or after it; a new head sets the driver
/// timer.
// Port of erts/emulator/drivers/common/inet_drv.c:15744 (add_multi_timer), OTP-29.1.1.
fn add_multi_timer(
    port: Port,
    inner: &mut TcpDescriptor,
    caller: Term,
    timeout: u32,
    timeout_fun: MultiTimerFunction,
) -> *mut MultiTimerData {
    let data = MultiTimerData {
        when: i64::MIN,
        caller,
        timeout_function: timeout_fun,
        next: ptr::null_mut(),
        prev: ptr::null_mut(),
    };
    let timer = if inner.mtd_cache.is_null() {
        let new = crate::drv::drv_data_alloc(ErtsAlcType::DRV, data).cast::<MultiTimerData>();
        if new.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, std::mem::size_of::<MultiTimerData>());
        }
        new
    } else {
        let cached = std::mem::replace(&mut inner.mtd_cache, ptr::null_mut());
        *crate::drv::drv_data_mut(cached.cast()) = data;
        cached
    };
    let new = crate::drv::drv_data_mut::<MultiTimerData>(timer.cast());
    if timeout != 0 {
        new.when = erl_drv_monotonic_time_msec() + i64::from(timeout);
    }
    let mut at = inner.mtd;
    while let Some(node) = crate::drv::mem::deref(at) {
        if node.when >= new.when {
            break;
        }
        new.prev = at;
        at = node.next;
    }
    if let Some(prev) = crate::drv::mem::deref_mut(new.prev) {
        prev.next = timer;
    } else {
        inner.mtd = timer;
    }
    new.next = at;
    if let Some(next) = crate::drv::mem::deref_mut(at) {
        next.prev = timer;
    }
    if new.prev.is_null() {
        crate::port::io::driver_set_timer(&port, u64::from(timeout));
    }
    timer
}

/// A multi-acceptor's timer fired: its op leaves the queue (the listener returns to
/// `INET_STATE_LISTENING` once it is empty) and it gets `{error, timeout}`.
// Port of erts/emulator/drivers/common/inet_drv.c:12593 (tcp_inet_multi_timeout), OTP-29.1.1.
fn tcp_inet_multi_timeout(handle: Port, inner: &mut TcpDescriptor, caller: Term) -> i32 {
    let caller = Pid::from_internal(caller);
    let Some(op) = remove_multi_op(inner, caller) else {
        return 1;
    };
    demonitor_op(handle, &op);
    if inner.multi_first.is_null() {
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        // Restore state.
        inner.inet.state = INET_STATE_LISTENING;
    }
    send_async_error(handle, op.id, caller, "timeout");
    1
}

/// The receive's timer fired: the read of known length is dropped and it gets
/// `{error, timeout}`.
// Port of erts/emulator/drivers/common/inet_drv.c:11941 (tcp_inet_recv_timeout), OTP-29.1.1.
fn tcp_inet_recv_timeout(handle: Port, inner: &mut TcpDescriptor, _caller: Term) -> i32 {
    sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
    inner.i_remain = 0;
    async_error_am(handle, &mut inner.inet, "timeout");
    1
}

/// The busy sender's timer fired: it gets `{error, timeout}`; with `send_timeout_close` the
/// socket closes. -1 when the port exited (the descriptor is gone).
// Port of erts/emulator/drivers/common/inet_drv.c:12458 (tcp_inet_send_timeout), OTP-29.1.1.
fn tcp_inet_send_timeout(handle: Port, inner: &mut TcpDescriptor, _caller: Term) -> i32 {
    inner.inet.state &= !INET_F_BUSY;
    inner.busy_on_send = 0;
    handle.set_busy_port(false);
    inet_reply_error_am(handle, &mut inner.inet, "timeout");
    if inner.send_timeout_close == 0 {
        return 1;
    }
    if inner.inet.active != INET_PASSIVE {
        tcp_closed_message(handle, inner);
        if inner.inet.exitf != 0 {
            handle.driver_exit(0);
            return -1;
        }
    }
    tcp_desc_close(handle, inner);
    1
}

// Port of erts/emulator/drivers/common/inet_drv.c:13727 (tcp_inet_delay_send), OTP-29.1.1.
fn tcp_inet_delay_send(handle: Port, inner: &mut TcpDescriptor, _caller: Term) -> i32 {
    tcp_inet_drv_output(handle, inner)
}

#[cfg(test)]
mod layout_tests {
    use super::{
        CallerRef, InetAsyncMultiOp, InetAsyncOp, InetDescriptor, MultiTimerData, Sendfile,
        TcpDescriptor,
    };
    use std::mem::{offset_of, size_of};

    #[test]
    fn reports_tcp_socket_layout() {
        eprintln!(
            "tcp_descriptor={} inet_descriptor={} {}",
            size_of::<TcpDescriptor>(),
            size_of::<InetDescriptor>(),
            crate::port::layout_sizes().join(" "),
        );
    }

    #[test]
    fn tcp_descriptor_layout() {
        // Offsets relative to the common descriptor in 64-bit inet_drv.c.
        let inet = size_of::<InetDescriptor>();
        assert_eq!(offset_of!(TcpDescriptor, inet), 0);
        assert_eq!(offset_of!(TcpDescriptor, high), inet);
        assert_eq!(offset_of!(TcpDescriptor, low), inet + 4);
        assert_eq!(offset_of!(TcpDescriptor, send_timeout), inet + 8);
        assert_eq!(offset_of!(TcpDescriptor, send_timeout_close), inet + 12);
        assert_eq!(offset_of!(TcpDescriptor, busy_on_send), inet + 16);
        assert_eq!(offset_of!(TcpDescriptor, i_bufsz), inet + 20);
        assert_eq!(offset_of!(TcpDescriptor, i_buf), inet + 24);
        assert_eq!(offset_of!(TcpDescriptor, i_ptr), inet + 32);
        assert_eq!(offset_of!(TcpDescriptor, i_ptr_start), inet + 40);
        assert_eq!(offset_of!(TcpDescriptor, i_remain), inet + 48);
        assert_eq!(offset_of!(TcpDescriptor, tcp_add_flags), inet + 52);
        assert_eq!(offset_of!(TcpDescriptor, http_state), inet + 56);
        assert_eq!(offset_of!(TcpDescriptor, multi_first), inet + 64);
        assert_eq!(offset_of!(TcpDescriptor, multi_last), inet + 72);
        assert_eq!(offset_of!(TcpDescriptor, mtd), inet + 80);
        assert_eq!(offset_of!(TcpDescriptor, mtd_cache), inet + 88);
        assert_eq!(offset_of!(TcpDescriptor, sendfile), inet + 96);
        assert_eq!(size_of::<TcpDescriptor>(), inet + 136);
        assert_eq!(offset_of!(Sendfile, ioq_skip), 0);
        assert_eq!(offset_of!(Sendfile, dup_file_fd), 8);
        assert_eq!(offset_of!(Sendfile, bytes_sent), 16);
        assert_eq!(offset_of!(Sendfile, offset), 24);
        assert_eq!(offset_of!(Sendfile, length), 32);
        assert_eq!(size_of::<Sendfile>(), 40);
        assert_eq!(offset_of!(MultiTimerData, when), 0);
        assert_eq!(offset_of!(MultiTimerData, caller), 8);
        assert_eq!(offset_of!(MultiTimerData, timeout_function), 16);
        assert_eq!(offset_of!(MultiTimerData, next), 24);
        assert_eq!(offset_of!(MultiTimerData, prev), 32);
        assert_eq!(size_of::<MultiTimerData>(), 40);
        assert_eq!(offset_of!(InetAsyncMultiOp, op), 0);
        assert_eq!(offset_of!(InetAsyncMultiOp, next), 64);
        assert_eq!(size_of::<InetAsyncMultiOp>(), 72);
        assert_eq!(offset_of!(InetAsyncOp, id), 0);
        assert_eq!(offset_of!(InetAsyncOp, caller), 8);
        assert_eq!(offset_of!(InetAsyncOp, req), 16);
        assert_eq!(offset_of!(InetAsyncOp, tmo), 24);
        assert_eq!(offset_of!(InetAsyncOp, monitor), 32);
        assert_eq!(size_of::<InetAsyncOp>(), 64);
        assert_eq!(size_of::<CallerRef>(), 16);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inet_descriptor_layout() {
        // Offsets from the OTP 29.1.1 inet_drv.c record on 64-bit Linux.
        macro_rules! fields {
            ($($field:ident = $offset:literal),+ $(,)?) => {
                $(assert_eq!(offset_of!(InetDescriptor, $field), $offset, stringify!($field));)+
            };
        }
        fields!(
            s = 0,
            event = 8,
            event_mask = 16,
            port = 24,
            dport = 32,
            state = 40,
            prebound = 44,
            mode = 48,
            exitf = 52,
            deliver = 56,
            caller = 64,
            caller_ref = 72,
            oph = 88,
            opt = 96,
            op_queue = 104,
            op_ref = 168,
            active = 172,
            active_count = 176,
            stype = 180,
            sprotocol = 184,
            sfamily = 188,
            htype = 192,
            psize = 196,
            remote = 200,
            peer_addr = 312,
            name_addr = 424,
            peer_ptr = 536,
            name_ptr = 544,
            peer_addr_len = 552,
            name_addr_len = 556,
            bufsz = 560,
            hsz = 564,
            recv_oct = 568,
            recv_cnt = 576,
            recv_max = 584,
            recv_avg = 592,
            recv_dvi = 600,
            send_oct = 608,
            delimiter = 616,
            send_cnt = 624,
            send_max = 632,
            send_avg = 640,
            empty_out_q_subs = 648,
            flags = 664,
            netns = 672,
            recv_cmsgflags = 680,
            debug = 684,
        );
        assert_eq!(size_of::<InetDescriptor>(), 688);
    }
}
