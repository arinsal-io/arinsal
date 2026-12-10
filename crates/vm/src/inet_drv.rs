//! `tcp_inet` / `tcp_inet6` port driver.
//!
//! Erlang `prim_inet` talks to this port with `port_control` (`INET_REQ_*`,
//! `TCP_REQ_*` in `inet_int.hrl`, plus `16#03f1a300`) and `port_command`.
//! Replies are `{inet_reply, …}`, `{inet_async, …}`, `{tcp, S, Data}`,
//! `{tcp_closed, S}` and `{tcp_passive, S}`.
//!
//! Port of `erts/emulator/drivers/common/inet_drv.c` (`tcp_inet_ctl`,
//! `tcp_inet_command`, `tcp_message`, `tcp_closed_message`), OTP-29.1.1.

use crate::Pid;
use crate::drv::{ControlBytes, DrvData, DrvPortPtr, ErlDrvEntry, ErlIOVec, Port, layout};
use arinsal_packet::{
    HttpAtom, PacketCallbacks, PacketHttpUri, PacketOptions, PacketState, PacketType, UriType,
    packet_get_body, packet_get_length, packet_parse,
};
use arinsal_term::Term;
use std::collections::VecDeque;

use std::os::fd::IntoRawFd;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

mod inet_ctl;
pub(crate) use inet_ctl::{
    DrvDesc, INET_ADDRESS_SIZE, INET_AF_UNSPEC, InetAddress, inet_ctl, inet_get_address,
    inet_set_faddress,
};

// Port of inet_drv.c ERTS_INET_DRV_CONTROL_MAGIC_NUMBER, OTP-29.1.1.
// g_inet_udp
pub(crate) const MAGIC: i64 = 0x03f1_a300;
const INFINITY: u32 = 0xffff_ffff;
const TCP_MAX_PACKET: i32 = 0x400_0000;

// Port of erts/emulator/drivers/common/inet_drv.c:853-866 (tcp_add_flags bits), OTP-29.1.1.
/// Send through the delayed-send timer.
const TCP_ADDF_DELAY_SEND: u16 = 1;
/// Close sent (active mode only).
const TCP_ADDF_CLOSE_SENT: u16 = 2;
/// If receive fails, report `{error, closed}` (passive mode).
const TCP_ADDF_DELAYED_CLOSE_RECV: u16 = 4;
/// If send fails, report `{error, closed}` (passive mode).
const TCP_ADDF_DELAYED_CLOSE_SEND: u16 = 8;
/// An ECONNRESET error occurred on send or shutdown.
const TCP_ADDF_DELAYED_ECONNRESET: u16 = 128;
/// Call shutdown(sock, SHUT_WR) when the queue empties.
const TCP_ADDF_PENDING_SHUT_WR: u16 = 16;
/// Call shutdown(sock, SHUT_RDWR) when the queue empties.
const TCP_ADDF_PENDING_SHUT_RDWR: u16 = 32;
const TCP_ADDF_PENDING_SHUTDOWN: u16 = TCP_ADDF_PENDING_SHUT_WR | TCP_ADDF_PENDING_SHUT_RDWR;
/// Tell the user about an incoming RST.
const TCP_ADDF_SHOW_ECONNRESET: u16 = 64;
/// A shutdown(sock, SHUT_WR) or SHUT_RDWR was made.
const TCP_ADDF_SHUTDOWN_WR_DONE: u16 = 256;
/// Discard driver queue on port close.
const TCP_ADDF_LINGER_ZERO: u16 = 512;
/// Don't read ahead in packet modes.
const TCP_ADDF_NO_READ_AHEAD: u16 = 2048;
// Port of erts/emulator/drivers/common/inet_drv.c:1062-1067, OTP-29.1.1.
const INET_HIGH_WATERMARK: i32 = 1024 * 8;
const INET_LOW_WATERMARK: i32 = 1024 * 4;
const INET_INFINITY: i32 = -1;
const INET_HIGH_MSGQ_WATERMARK: usize = 1024 * 8;
const INET_LOW_MSGQ_WATERMARK: usize = 1024 * 4;

const REQ_OPEN: i64 = 1;
const REQ_CLOSE: i64 = 2;
const REQ_CONNECT: i64 = 3;
const REQ_PEER: i64 = 4;
const REQ_NAME: i64 = 5;
const REQ_BIND: i64 = 6;
const REQ_SETOPTS: i64 = 7;
const REQ_GETOPTS: i64 = 8;
const REQ_GETSTAT: i64 = 11;
const REQ_FDOPEN: i64 = 13;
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
const REQ_LISTEN: i64 = 27;
const TCP_REQ_RECV: i64 = 42;
const TCP_REQ_UNRECV: i64 = 43;
const TCP_REQ_SHUTDOWN: i64 = 44;
const TCP_REQ_SENDFILE: i64 = 45;

// Port of erts/emulator/drivers/common/inet_drv.c:766-775 (INET_TYPE_*, INET_PROTO_*),
// OTP-29.1.1.
pub(crate) const INET_TYPE_STREAM: u8 = 1;
pub(crate) const INET_TYPE_DGRAM: u8 = 2;
const INET_PROTO_DEFAULT: u8 = 0;
const INET_PROTO_TCP: u8 = 1;
#[cfg(target_os = "linux")]
const INET_PROTO_MPTCP: u8 = 4;
const AF_INET_CODE: u8 = 1;
const AF_INET6_CODE: u8 = 2;
const AF_ANY: u8 = 3;
const AF_LOOPBACK: u8 = 4;
const AF_LOCAL_CODE: u8 = 5;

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
const OPT_TOS: u8 = 9;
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
const OPT_TCLASS: u8 = 41;
#[cfg(have_so_bindtodevice)]
const OPT_BIND_TO_DEVICE: u8 = 42;
const OPT_RECVTOS: u8 = 43;
const OPT_RECVTCLASS: u8 = 44;
const OPT_PKTOPTIONS: u8 = 45;
const OPT_TTL: u8 = 46;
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

/// The inet driver's atoms ([`InetAtoms`]).
pub(crate) fn am() -> &'static InetAtoms {
    static AM: std::sync::OnceLock<InetAtoms> = std::sync::OnceLock::new();
    AM.get_or_init(|| InetAtoms {
        inet_reply: crate::atom_cache::put("inet_reply"),
        udp_passive: crate::atom_cache::put("udp_passive"),
        udp_error: crate::atom_cache::put("udp_error"),
        inet_async: crate::atom_cache::put("inet_async"),
        udp: crate::atom_cache::put("udp"),
        tcp: crate::atom_cache::put("tcp"),
        tcp_closed: crate::atom_cache::put("tcp_closed"),
        tcp_error: crate::atom_cache::put("tcp_error"),
        tcp_passive: crate::atom_cache::put("tcp_passive"),
        empty_out_q: crate::atom_cache::put("empty_out_q"),
        sendfile: crate::atom_cache::put("sendfile"),
    })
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
    let mut key = -1;
    if arinsal_drv::erl_drv_thread::erl_drv_tsd_key_create(
        c"inet_buffer_stack_key".as_ptr().cast_mut(),
        &mut key,
    ) != 0
    {
        return -1;
    }
    BUFFER_STACK_KEY.store(key, Ordering::Relaxed);
    crate::drv::io::add_driver_entry(&TCP_INET_DRIVER_ENTRY);
    crate::drv::io::add_driver_entry(&crate::inet_udp::UDP_INET_DRIVER_ENTRY);
    crate::drv::io::remove_driver_entry(&INET_DRIVER_ENTRY);
    0
}

/// `(tcp_descriptor *) e`: the descriptor behind `drv_data`.
fn sock_of<'a>(data: DrvData) -> &'a mut Sock {
    crate::drv::drv_data_mut(data)
}

/// The `ErlDrvEntry` callbacks of `inet` and `tcp_inet` over the `tcp_descriptor` in
/// `drv_data`; each runs with the port lock held.
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_*), OTP-29.1.1.
mod entry {
    use super::{DrvData, DrvPortPtr, Pid, Sock, sock_of};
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
        super::inet_emergency_close(&sock_of(data).inner.inet);
    }

    // Port of inet_drv.c:11702 (tcp_inet_start).
    pub(super) extern "C" fn tcp_inet_start(
        port: DrvPortPtr,
        _args: *mut c_char,
        _opts: *mut c_void,
    ) -> DrvData {
        // prep_tcp_inet_start: inet_start ALLOCs the descriptor.
        let mut desc =
            crate::drv::drv_data_alloc(arinsal_alloc::typed::ErtsAlcType::DRV, Sock::new(port));
        if desc.is_null() {
            desc = crate::drv::ERL_DRV_ERROR_ERRNO;
        }
        super::set_default_msgq_limits(drvport2port(port));
        desc
    }

    // Port of inet_drv.c:11895 (tcp_inet_stop) and :10847 (inet_stop: FREE(desc)).
    pub(super) extern "C" fn tcp_inet_stop(data: DrvData) {
        let sock = sock_of(data);
        let port = sock.port();
        super::tcp_inet_stop(port, &mut sock.inner);
        crate::drv::drv_data_free::<Sock>(arinsal_alloc::typed::ErtsAlcType::DRV, data);
    }

    // Port of inet_drv.c:12708 (tcp_inet_flush).
    pub(super) extern "C" fn tcp_inet_flush(data: DrvData) {
        let sock = sock_of(data);
        let port = sock.port();
        super::tcp_inet_flush(port, &mut sock.inner);
    }

    // Port of inet_drv.c:12629 (tcp_inet_command).
    pub(super) extern "C" fn tcp_inet_command(data: DrvData, buf: *mut c_char, len: usize) {
        let sock = sock_of(data);
        let port = sock.port();
        super::tcp_inet_command(
            port,
            &mut sock.inner,
            port.caller_data().map(Pid::from_data),
            crate::drv::output_bytes(buf, len),
        );
    }

    // Port of inet_drv.c:12657 (tcp_inet_commandv): refc binaries of the command stay
    // referenced.
    pub(super) extern "C" fn tcp_inet_commandv(data: DrvData, ev: *mut ErlIOVec) {
        let sock = sock_of(data);
        let port = sock.port();
        super::tcp_inet_commandv(
            port,
            &mut sock.inner,
            port.caller_data().map(Pid::from_data),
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
        let port = sock.port();
        let reply = super::control(
            port,
            &mut sock.inner,
            Pid::from_data(port.caller()),
            cmd,
            crate::drv::control_bytes(buf, len),
        );
        crate::drv::ctl_reply(&reply, rbuf, rsize)
    }

    // Port of inet_drv.c (tcp_inet_drv_input).
    pub(super) extern "C" fn tcp_inet_drv_input(data: DrvData, _event: *mut c_void) {
        let sock = sock_of(data);
        let port = sock.port();
        super::tcp_inet_input(port, &mut sock.inner);
    }

    // Port of inet_drv.c (tcp_inet_drv_output).
    pub(super) extern "C" fn tcp_inet_drv_output(data: DrvData, _event: *mut c_void) {
        let sock = sock_of(data);
        let port = sock.port();
        super::tcp_inet_drv_output(port, &mut sock.inner);
    }

    // Port of inet_drv.c (tcp_inet_timeout).
    pub(super) extern "C" fn tcp_inet_timeout(data: DrvData) {
        let sock = sock_of(data);
        let port = sock.port();
        super::tcp_inet_timeout(port, &mut sock.inner);
    }

    // Port of inet_drv.c (inet_stop_select).
    pub(super) extern "C" fn inet_stop_select(event: *mut c_void, _reserved: *mut c_void) {
        super::inet_stop_select(crate::drv::event_fd(event));
    }

    // Port of inet_drv.c:12732 (tcp_inet_process_exit).
    pub(super) extern "C" fn tcp_inet_process_exit(data: DrvData, monitor: *mut ErlDrvMonitor) {
        let sock = sock_of(data);
        let port = sock.port();
        let monitor = crate::drv::mem::deref(monitor.cast_const())
            .expect("process_exit passes its monitor")
            .id();
        super::tcp_inet_process_exit(port, &mut sock.inner, monitor);
    }
}

// g_inet_udp
pub(crate) fn set_nonblock(fd: RawFd) {
    // SAFETY: fcntl only changes flags on a descriptor this driver owns.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
}

// g_inet_udp
pub(crate) fn zeroed<T>() -> T {
    // SAFETY: callers use this for C structs whose all-zero bit pattern is valid.
    unsafe { std::mem::zeroed() }
}

// g_inet_udp
#[cfg(not(target_os = "macos"))]
pub(crate) fn set_nosigpipe(_fd: RawFd) {
    // Linux has no SO_NOSIGPIPE; erts ignores SIGPIPE process-wide and sends with MSG_NOSIGNAL.
}

#[cfg(target_os = "macos")]
pub(crate) fn set_nosigpipe(fd: RawFd) {
    let one = 1i32;
    // SAFETY: the descriptor is a socket this driver just created.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&one as *const i32).cast(),
            std::mem::size_of::<i32>() as libc::socklen_t,
        );
    }
}

/// The busy message queue limits of a new inet port.
// Port of erts/emulator/drivers/common/inet_drv.c:10875 (set_default_msgq_limits), OTP-29.1.1.
pub(crate) fn set_default_msgq_limits(port: &Port) {
    let mut q_high = INET_HIGH_MSGQ_WATERMARK;
    let mut q_low = INET_LOW_MSGQ_WATERMARK;
    port.busy_msgq_limits(Some(&mut q_low), Some(&mut q_high));
}

/// The port terminates: waiting operations fail with `closed`, input is dropped, a sendfile's
/// dup'ed descriptor closes and the socket closes. The output queue is already empty or
/// discarded (the port waited in `ERTS_PORT_SFLG_CLOSING`, `tcp_inet_flush`).
// Port of erts/emulator/drivers/common/inet_drv.c:11895 (tcp_inet_stop) and :10847
// (inet_stop, erl_inet_close), OTP-29.1.1.
fn tcp_inet_stop(handle: &Port, inner: &mut Inner) {
    tcp_close_check(handle, inner);
    tcp_clear_input(inner);
    // TCP_ADDF_SENDFILE: close the dup'ed file descriptor.
    inner.sendfile = None;
    // inet_stop
    erl_inet_close(handle, &mut inner.inet);
}

/// The port is closing with output queued: discard the queue unless it is being written
/// (FD_WRITE selected), `{linger, {true, 0}}` is set or a sendfile is in progress.
// Port of erts/emulator/drivers/common/inet_drv.c:12708 (tcp_inet_flush), OTP-29.1.1.
fn tcp_inet_flush(handle: &Port, inner: &mut Inner) {
    // Discard send queue to avoid hanging port (OTP-7615).
    let discard_output = inner.inet.event_mask & FD_WRITE == 0
        || inner.tcp_add_flags & TCP_ADDF_LINGER_ZERO != 0
        || inner.sendfile.is_some();
    if discard_output {
        tcp_clear_output(handle, inner);
    }
}

/// Fail the operations waiting on a socket that closes: the accepts of a listening socket,
/// a connect, or every queued operation of a connected one.
// Port of erts/emulator/drivers/common/inet_drv.c:11859 (tcp_close_check), OTP-29.1.1.
fn tcp_close_check(handle: &Port, inner: &mut Inner) {
    // XXX:PaN - multiple clients to handle!
    let state = inner.inet.state;
    if state == INET_STATE_ACCEPTING {
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
        if let Some(this_op) = &inner.inet.opt {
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

fn control(handle: &Port, inner: &mut Inner, caller: Pid, op: u32, data: &[u8]) -> ControlBytes {
    // Port of inet_drv.c:11956 (tcp_inet_ctl subtracts the magic), OTP-29.1.1.
    let cmd = i64::from(op).wrapping_sub(MAGIC);
    tcp_inet_ctl(handle, inner, caller, cmd, data)
}

/// The `output` entry: the caller tag prefix, then one packet sent with `tcp_send`.
/// Normal sockets use `tcp_inet_commandv`; distribution still uses this one.
// Port of erts/emulator/drivers/common/inet_drv.c:12629 (tcp_inet_command), OTP-29.1.1.
fn tcp_inet_command(handle: &Port, inner: &mut Inner, caller: Option<Pid>, buf: &[u8]) {
    let Some(buf) = init_caller(&mut inner.inet, caller, buf) else {
        handle.failure_posix(libc::EINVAL);
        return;
    };
    if !is_connected(&inner.inet) {
        inet_reply_error(handle, &mut inner.inet, libc::ENOTCONN);
    } else if tcp_send(handle, inner, buf) == 0 {
        inet_reply_ok(handle, &mut inner.inet);
    }
}

/// The `outputv` entry: the caller tag prefix is in `ev.iov[1]`, the packet is everything
/// after it, with refc binaries referenced.
// Port of erts/emulator/drivers/common/inet_drv.c:12657 (tcp_inet_commandv), OTP-29.1.1.
fn tcp_inet_commandv(handle: &Port, inner: &mut Inner, caller: Option<Pid>, ev: &mut ErlIOVec) {
    if !init_caller_iov(&mut inner.inet, caller, ev) {
        handle.failure_posix(libc::EINVAL);
        return;
    }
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
        tcp_shutdown_error(handle, inner, libc::EPIPE);
    } else if tcp_sendv(handle, inner, ev) == 0 {
        inet_reply_ok(handle, &mut inner.inet);
    }
}

/// `if (desc->busy_on_send) { cancel_multi_timer(desc, port, &tcp_inet_send_timeout);
/// desc->busy_on_send = 0; }`.
fn cancel_send_timer(port: &Port, inner: &mut Inner) {
    if inner.busy_on_send {
        cancel_multi_timer(port, inner, MultiTimerFunction::SendTimeout);
        inner.busy_on_send = false;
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
fn tcp_check_high(handle: &Port, inner: &mut Inner, queued: usize) -> i32 {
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
        inner.busy_on_send = true;
        add_multi_timer(
            handle,
            inner,
            None,
            inner.send_timeout as u32,
            MultiTimerFunction::SendTimeout,
        );
    }
    1
}

/// Send an `ErlIOVec` without blocking: 0 when sent or queued, 1 when the port became busy
/// (the reply waits in `desc->caller`) or `{error, timeout}` was sent, -1 when the send
/// failed and `tcp_send_error` ran.
// Port of erts/emulator/drivers/common/inet_drv.c:13736 (tcp_sendv), OTP-29.1.1.
fn tcp_sendv(handle: &Port, inner: &mut Inner, ev: &mut ErlIOVec) -> i32 {
    let len = ev.size;
    let (buf, h_len) = tcp_packet_header(inner.inet.htype, len);
    inet_output_count(&mut inner.inet, len + h_len);
    crate::drv::mem::iovec_with_header(ev, &buf[..h_len], |ev| {
        let sz = handle.sizeq();
        if inner.sendfile.is_some() || sz > 0 {
            handle.driver_enqv(ev, 0, false);
            return tcp_check_high(handle, inner, sz + ev.size);
        }
        // Shortcut for an empty send.
        if h_len == 0 && len == 0 {
            return 0;
        }
        let n = if inet_ignored(&inner.inet) {
            inner.inet.flags |= INET_IGNORE_WRITE;
            0
        } else if inner.tcp_add_flags & TCP_ADDF_DELAY_SEND != 0 {
            handle.driver_enqv(ev, 0, false);
            add_multi_timer(handle, inner, None, 0, MultiTimerFunction::DelaySend);
            return 0;
        } else {
            let fd = inner.inet.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
            let n = sock_sendv(fd, crate::drv::mem::iovec_send_slice(ev, max_vsize()));
            if n < 0 {
                let err = last_errno();
                if err != libc::EAGAIN && err != libc::EWOULDBLOCK && err != libc::EINTR {
                    return tcp_send_error(handle, inner, err);
                }
                0
            } else if n as usize == ev.size {
                return 0;
            } else {
                n as usize
            }
        };
        handle.driver_enqv(ev, n, false);
        if !inet_ignored(&inner.inet) {
            sock_select(handle, &mut inner.inet, FD_WRITE | FD_CLOSE, true);
        }
        0
    })
}

/// Send one buffer without blocking; returns as `tcp_sendv`.
// Port of erts/emulator/drivers/common/inet_drv.c:13852 (tcp_send), OTP-29.1.1.
fn tcp_send(handle: &Port, inner: &mut Inner, ptr: &[u8]) -> i32 {
    let len = ptr.len();
    let (buf, h_len) = tcp_packet_header(inner.inet.htype, len);
    let buf = &buf[..h_len];
    inet_output_count(&mut inner.inet, len + h_len);
    let sz = handle.sizeq();
    if inner.sendfile.is_some() || sz > 0 {
        if h_len > 0 {
            handle.enq(buf);
        }
        handle.enq(ptr);
        return tcp_check_high(handle, inner, sz + h_len + len);
    }
    // Shortcut for an empty send.
    if h_len == 0 && len == 0 {
        return 0;
    }
    let fd = inner.inet.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let n = if inet_ignored(&inner.inet) {
        inner.inet.flags |= INET_IGNORE_WRITE;
        0
    } else if inner.tcp_add_flags & TCP_ADDF_DELAY_SEND != 0 {
        crate::inet_drv_raw::sock_send(fd, &buf[..0]);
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
        let n = sock_sendv(fd, &iov);
        if n < 0 {
            let err = last_errno();
            if err != libc::EAGAIN && err != libc::EWOULDBLOCK && err != libc::EINTR {
                return tcp_send_error(handle, inner, err);
            }
            0
        } else if n as usize == len + h_len {
            return 0;
        } else {
            n as usize
        }
    };
    if n < h_len {
        handle.enq(&buf[n..]);
        handle.enq(ptr);
    } else {
        handle.enq(&ptr[n - h_len..]);
    }
    if !inet_ignored(&inner.inet) {
        sock_select(handle, &mut inner.inet, FD_WRITE | FD_CLOSE, true);
    }
    0
}

/// An EPIPE that is not the result of our own shutdown(write) is a reset by the peer.
// Port of erts/emulator/drivers/common/inet_drv.c:13690 (tcp_send_error), OTP-29.1.1.
fn tcp_send_error(handle: &Port, inner: &mut Inner, err: i32) -> i32 {
    let err = if err == libc::EPIPE && inner.tcp_add_flags & TCP_ADDF_SHUTDOWN_WR_DONE == 0 {
        libc::ECONNRESET
    } else {
        err
    };
    tcp_send_or_shutdown_error(handle, inner, err)
}

// Port of erts/emulator/drivers/common/inet_drv.c:13722 (tcp_shutdown_error), OTP-29.1.1.
fn tcp_shutdown_error(handle: &Port, inner: &mut Inner, err: i32) -> i32 {
    tcp_send_or_shutdown_error(handle, inner, err)
}

/// A failed send or shutdown: an active socket reports `tcp_closed` (after `tcp_error` with
/// show_econnreset) and replies; a passive one closes and leaves `{error, closed}` (or
/// `econnreset`) for the next send or receive. `caller` is the running command's
/// `desc->caller` (`init_caller`), else the busy sender's.
// Port of erts/emulator/drivers/common/inet_drv.c:13613 (tcp_send_or_shutdown_error),
// OTP-29.1.1.
fn tcp_send_or_shutdown_error(handle: &Port, inner: &mut Inner, err: i32) -> i32 {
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
            tcp_error_message(handle, errno_name(err));
            errno_name(err)
        } else {
            "closed"
        };
        tcp_closed_message(handle, inner);
        if inner.sendfile.is_none() {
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
        if inner.inet.caller.is_none() {
            // No blocking send op to reply to right now: the next send returns
            // {error, closed} rather than {error, enotconn}.
            inner.tcp_add_flags |= TCP_ADDF_DELAYED_CLOSE_SEND;
        } else if inner.sendfile.is_none() {
            let reason = if show_econnreset {
                errno_name(err)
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
    handle: &Port,
    inner: &mut Inner,
    caller: Pid,
    cmd: i64,
    data: &[u8],
) -> ControlBytes {
    match cmd {
        REQ_OPEN => open_socket(inner, data).into(),
        REQ_FDOPEN => fdopen_socket(inner, data).into(),
        REQ_CLOSE => {
            // Port of inet_drv.c:12259 (INET_REQ_CLOSE: tcp_close_check, tcp_desc_close),
            // OTP-29.1.1.
            tcp_close_check(handle, inner);
            tcp_desc_close(handle, inner);
            ok_small()
        }
        REQ_LISTEN => listen_socket(inner, data).into(),
        REQ_CONNECT => connect_socket(handle, inner, data).into(),
        REQ_ACCEPT => accept_socket(handle, inner, caller, data).into(),
        TCP_REQ_RECV => recv_req(handle, inner, data).into(),
        TCP_REQ_UNRECV => unrecv_req(handle, inner, data),
        TCP_REQ_SHUTDOWN => shutdown_sock(handle, inner, data).into(),
        TCP_REQ_SENDFILE => sendfile_req(handle, inner, data).into(),
        _ => inet_ctl(handle, DrvDesc::Tcp(inner), caller, cmd, data),
    }
}

/// Port of inet_drv.c (inet_ctl INET_REQ_GETSERVBYNAME), OTP-29.1.1: `L1 Name L2 Proto`.
fn servbyname_req(data: &[u8]) -> Vec<u8> {
    if data.len() < 2 {
        return err_bytes("einval");
    }
    let n = usize::from(data[0]);
    // The `=` makes the test include the next length byte.
    if n >= data.len() - 1 {
        return err_bytes("einval");
    }
    let name = &data[1..1 + n];
    let rest = &data[1 + n..];
    let m = usize::from(rest[0]);
    if m > rest.len() - 1 {
        return err_bytes("einval");
    }
    let proto = &rest[1..1 + m];
    let (Ok(name), Ok(proto)) = (std::ffi::CString::new(name), std::ffi::CString::new(proto))
    else {
        return err_bytes("einval");
    };
    match arinsal_nif_socket::servbyname(&name, &proto) {
        Some(port) => ok_bytes(&port.to_be_bytes()),
        None => err_bytes("einval"),
    }
}

/// Port of inet_drv.c (inet_ctl INET_REQ_GETSERVBYPORT), OTP-29.1.1: `P1 P0 L1 Proto`.
fn servbyport_req(data: &[u8]) -> Vec<u8> {
    if data.len() < 3 {
        return err_bytes("einval");
    }
    let port = u16::from_be_bytes([data[0], data[1]]);
    let n = usize::from(data[2]);
    if n > data.len() - 3 {
        return err_bytes("einval");
    }
    let Ok(proto) = std::ffi::CString::new(&data[3..3 + n]) else {
        return err_bytes("einval");
    };
    match arinsal_nif_socket::servbyport(port, &proto) {
        Some(name) => ok_bytes(name.as_bytes()),
        None => err_bytes("einval"),
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:11961 (tcp_inet_ctl INET_REQ_OPEN),
// OTP-29.1.1.
fn open_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    if data.len() != 3 {
        return err_bytes("einval");
    }
    let domain = match data[0] {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        _ => return err_bytes("eafnosupport"),
    };
    if data[1] != INET_TYPE_STREAM {
        return err_bytes("einval");
    }
    let protocol = match data[2] {
        INET_PROTO_DEFAULT => 0,
        INET_PROTO_TCP => libc::IPPROTO_TCP,
        #[cfg(target_os = "linux")]
        INET_PROTO_MPTCP => libc::IPPROTO_MPTCP,
        _ => return err_bytes("eprotonosupport"),
    };
    inet_ctl_open(&mut inner.inet, domain, libc::SOCK_STREAM, protocol)
}

// Port of erts/emulator/drivers/common/inet_drv.c:12003 (tcp_inet_ctl INET_REQ_FDOPEN),
// OTP-29.1.1.
fn fdopen_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    if data.len() != 6 && data.len() != 10 {
        return err_bytes("einval");
    }
    let domain = match data[0] {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        _ => return err_bytes("eafnosupport"),
    };
    if data[1] != INET_TYPE_STREAM {
        return err_bytes("einval");
    }
    let bound = data.len() == 6 || get_int32(&data[6..]) != 0;
    inet_ctl_fdopen(
        &mut inner.inet,
        domain,
        libc::SOCK_STREAM,
        get_int32(&data[2..]),
        bound,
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
) -> Vec<u8> {
    if desc.state != INET_STATE_CLOSED {
        return err_bytes("exbadseq");
    }
    let fd = match open_inet_socket(
        domain,
        ty,
        protocol,
        desc.netns.as_deref().map(Vec::as_slice),
    ) {
        Ok(fd) => fd,
        Err(error) => return err_bytes(errno_name(error)),
    };
    set_nonblock(fd.as_raw_fd());
    set_nosigpipe(fd.as_raw_fd());
    desc.s = Some(SockFd::new(fd));
    desc.state = INET_STATE_OPEN;
    desc.stype = ty;
    desc.sfamily = domain;
    ok_bytes(&[])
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
) -> Vec<u8> {
    if bound {
        // Check that it is a socket and that the socket is bound.
        let mut name: libc::sockaddr_storage = zeroed();
        let rc = crate::inet_drv_raw::sock_name(s, &mut name);
        if rc < 0 {
            return err_bytes(errno_name(last_errno()));
        }
        if i32::from(name.ss_family) != domain {
            return err_bytes("einval");
        }
    }
    // `desc->s = s` replaces the socket without closing the one before (C keeps no other
    // reference to it).
    desc.s = None;
    // sock_create_event: the socket itself, INVALID_EVENT for INVALID_SOCKET.
    if s == -1 {
        return err_bytes(errno_name(last_errno()));
    }
    set_nonblock(s);
    set_nosigpipe(s);
    desc.s = Some(SockFd { fd: s });
    desc.state = INET_STATE_OPEN;
    if ty == libc::SOCK_STREAM {
        // Check if connected.
        let mut name: libc::sockaddr_storage = zeroed();
        let rc = crate::inet_drv_raw::sock_peer(s, &mut name);
        if rc == 0 {
            desc.state = INET_STATE_CONNECTED;
        }
    }
    // Used to prevent a real close since the fd probably comes from an external wrapper
    // program, so it is not certain that we can open it again.
    desc.prebound = true;
    desc.stype = ty;
    desc.sfamily = domain;
    ok_bytes(&[])
}

/// `INET_REQ_GETFD`.
// Port of erts/emulator/drivers/common/inet_drv.c:11205 (inet_ctl INET_REQ_GETFD), OTP-29.1.1.
pub(crate) fn inet_getfd(desc: &InetDescriptor) -> Vec<u8> {
    if !is_open(desc) {
        return err_bytes("einval");
    }
    let s = desc.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    ok_bytes(&s.to_be_bytes())
}

/// `INET_REQ_GETTYPE`: the `INET_AF_*` of `sfamily` and the `INET_TYPE_*` of `stype`.
// Port of erts/emulator/drivers/common/inet_drv.c:11165 (inet_ctl INET_REQ_GETTYPE),
// OTP-29.1.1.
pub(crate) fn inet_gettype(desc: &InetDescriptor) -> Vec<u8> {
    let family = match desc.sfamily {
        libc::AF_INET => AF_INET_CODE,
        libc::AF_INET6 => AF_INET6_CODE,
        libc::AF_UNIX => AF_LOCAL_CODE,
        _ => return err_bytes("einval"),
    };
    let ty = match desc.stype {
        libc::SOCK_STREAM => INET_TYPE_STREAM,
        libc::SOCK_DGRAM => INET_TYPE_DGRAM,
        _ => return err_bytes("einval"),
    };
    let mut out = Vec::with_capacity(8);
    put_u32(&mut out, u32::from(family));
    put_u32(&mut out, u32::from(ty));
    ok_bytes(&out)
}

fn listen_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:12042 (INET_REQ_LISTEN), OTP-29.1.1.
    if inner.inet.state == INET_STATE_CLOSED || !is_open(&inner.inet) {
        return err_bytes("exbadport");
    }
    if data.len() != 2 {
        return err_bytes("einval");
    }
    let backlog = i16::from_be_bytes([data[0], data[1]]) as i32;
    // `desc->inet.s`: an open descriptor has its socket.
    let fd = inner.inet.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    // SAFETY: fd is the socket this descriptor owns.
    let rc = unsafe { libc::listen(fd, backlog) };
    if rc < 0 {
        return err_bytes(errno_name(last_errno()));
    }
    inner.inet.state = INET_STATE_LISTENING;
    ok_bytes(&[])
}

fn connect_socket(handle: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:12064 (INET_REQ_CONNECT), OTP-29.1.1.
    if !is_open(&inner.inet) {
        return err_bytes("exbadport");
    }
    if is_connected(&inner.inet) {
        return err_bytes("eisconn");
    }
    if is_connecting(&inner.inet) {
        return err_bytes("einval");
    }
    if data.len() < 6 {
        return err_bytes("einval");
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let mut buf = &data[4..];
    let len = match inet_set_faddress(inner.inet.sfamily, &mut inner.inet.remote, &mut buf) {
        Ok(len) => len,
        Err(xerror) => return err_bytes(xerror),
    };
    let fd = inner.inet.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let rc = crate::inet_drv_raw::sock_connect(fd, &inner.inet.remote, len);
    if rc == 0 {
        inner.inet.state = INET_STATE_CONNECTED;
        if inner.inet.active != INET_PASSIVE {
            sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, true);
        }
        return ok_bytes(&[]);
    }
    let err = last_errno();
    // Port of inet_drv.c:12098-12114 (EINPROGRESS → sock_select FD_CONNECT and
    // driver_set_timer), OTP-29.1.1. Completion is tcp_inet_output when the
    // poll set reports the socket writable, not a wait inside this call.
    if err == libc::EINPROGRESS || err == libc::EAGAIN || err == libc::EWOULDBLOCK {
        sock_select(handle, &mut inner.inet, FD_CONNECT, true);
        inner.inet.state = INET_STATE_CONNECTING;
        if timeout != INFINITY {
            crate::port::io::driver_set_timer(handle, u64::from(timeout));
        }
        // erts ignores the result: an open socket that is not connecting has no queued op,
        // so the queue is never full here (C leaves the reply id unset if it were).
        let id = enq_async(handle, &mut inner.inet).unwrap_or_default();
        return ok_bytes(&id.to_be_bytes());
    }
    err_bytes(errno_name(err))
}

/// `INET_REQ_ACCEPT`: a listening socket accepts at once or enters `INET_STATE_ACCEPTING`
/// with the caller as its one async op; a second acceptor moves both into the `multi_*`
/// queue (`INET_STATE_MULTI_ACCEPTING`), where every further one is appended. Each waiting
/// acceptor is monitored.
// Port of erts/emulator/drivers/common/inet_drv.c:12144-12256 (INET_REQ_ACCEPT), OTP-29.1.1.
fn accept_socket(handle: &Port, inner: &mut Inner, caller: Pid, data: &[u8]) -> Vec<u8> {
    let state = inner.inet.state;
    if (state != INET_STATE_LISTENING
        && state != INET_STATE_ACCEPTING
        && state != INET_STATE_MULTI_ACCEPTING)
        || data.len() != 4
    {
        return err_bytes("einval");
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    match state {
        INET_STATE_ACCEPTING => {
            let Some(monitor) = handle.monitor(caller.data()) else {
                return err_bytes("noproc");
            };
            // deq_async_w_tmo + enq_old_multi_op: the single acceptor heads the queue with
            // the time its driver timer has left as its multi-timer.
            if let Some(mut old) = deq_async(&mut inner.inet) {
                let mut omtd = None;
                if old.tmo != Tmo::Value(INFINITY) {
                    let time_left = crate::port::io::driver_read_timer(handle);
                    crate::port::io::driver_cancel_timer(handle);
                    let time_left = if time_left == 0 { 1 } else { time_left };
                    omtd = Some(add_multi_timer(
                        handle,
                        inner,
                        Some(old.caller),
                        u32::try_from(time_left).unwrap_or(u32::MAX),
                        MultiTimerFunction::MultiTimeout,
                    ));
                }
                old.tmo = Tmo::Mtd(omtd);
                enq_old_multi_op(inner, old);
            }
            let mut mtd = None;
            if timeout != INFINITY {
                mtd = Some(add_multi_timer(
                    handle,
                    inner,
                    Some(caller),
                    timeout,
                    MultiTimerFunction::MultiTimeout,
                ));
            }
            let id = enq_multi_op(inner, caller, mtd, monitor);
            inner.inet.state = INET_STATE_MULTI_ACCEPTING;
            ok_bytes(&id.to_be_bytes())
        }
        INET_STATE_MULTI_ACCEPTING => {
            let Some(monitor) = handle.monitor(caller.data()) else {
                return err_bytes("noproc");
            };
            let mut mtd = None;
            if timeout != INFINITY {
                mtd = Some(add_multi_timer(
                    handle,
                    inner,
                    Some(caller),
                    timeout,
                    MultiTimerFunction::MultiTimeout,
                ));
            }
            let id = enq_multi_op(inner, caller, mtd, monitor);
            ok_bytes(&id.to_be_bytes())
        }
        _ => match sock_accept(inner) {
            Err(err) if err == libc::EAGAIN || err == libc::EWOULDBLOCK => {
                let Some(monitor) = handle.monitor(caller.data()) else {
                    return err_bytes("noproc");
                };
                // A listening socket has no queued op: the queue is never full here.
                let id = enq_async_w_tmo(handle, &mut inner.inet, timeout, Some(monitor))
                    .unwrap_or_default();
                inner.inet.state = INET_STATE_ACCEPTING;
                sock_select(handle, &mut inner.inet, FD_ACCEPT, true);
                if timeout != INFINITY {
                    crate::port::io::driver_set_timer(handle, u64::from(timeout));
                }
                ok_bytes(&id.to_be_bytes())
            }
            Err(err) => err_bytes(errno_name(err)),
            Ok(fd) => {
                let Ok(port2) = tcp_inet_copy(handle, inner, fd, caller) else {
                    return err_bytes("system_limit");
                };
                let id = enq_async(handle, &mut inner.inet).unwrap_or_default();
                async_ok_port(handle, &mut inner.inet, port2);
                ok_bytes(&id.to_be_bytes())
            }
        },
    }
}

/// `driver_get_monitored_process`: the process a fired driver monitor watched.
fn monitored_process(handle: &Port, monitor: u64) -> Option<Pid> {
    crate::port::io::monitored_process(handle, monitor).map(Pid::from_internal)
}

/// A monitored acceptor exited: a multi-acceptor leaves the queue (the listener returns to
/// `INET_STATE_LISTENING` once it is empty); the single acceptor's op and timer go.
// Port of erts/emulator/drivers/common/inet_drv.c:12732 (tcp_inet_process_exit), OTP-29.1.1.
fn tcp_inet_process_exit(handle: &Port, inner: &mut Inner, monitor: u64) {
    let state = inner.inet.state;
    if state & INET_STATE_MULTI_ACCEPTING == INET_STATE_MULTI_ACCEPTING {
        let Some(who) = monitored_process(handle, monitor) else {
            return;
        };
        let Some(op) = remove_multi_op(inner, who) else {
            return;
        };
        if let Tmo::Mtd(Some(timeout)) = op.tmo {
            remove_multi_timer(handle, inner, timeout);
        }
        if inner.multi.is_none() {
            sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
            // Restore state.
            inner.inet.state = INET_STATE_LISTENING;
        }
    } else if state & INET_STATE_ACCEPTING == INET_STATE_ACCEPTING {
        deq_async(&mut inner.inet);
        crate::port::io::driver_cancel_timer(handle);
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
    }
}

/// `sock_accept` on the listening socket, the accepted socket non-blocking.
fn sock_accept(inner: &Inner) -> Result<OwnedFd, i32> {
    let listening = inner.inet.s.as_ref().ok_or(libc::EBADF)?;
    match crate::port::accept_cloexec(listening) {
        Ok(accepted) => {
            set_nonblock(accepted.as_raw_fd());
            set_nosigpipe(accepted.as_raw_fd());
            Ok(accepted)
        }
        Err(error) => Err(error.raw_os_error().unwrap_or(libc::EIO)),
    }
}

/// A port for an accepted socket, owned by `owner`, with the listener's options; its id.
/// `Err` is `INET_ERRNO_SYSTEM_LIMIT` (`driver_create_port` failed; the socket closes).
// Port of erts/emulator/drivers/common/inet_drv.c:11795 (tcp_inet_copy), OTP-29.1.1.
fn tcp_inet_copy(handle: &Port, inner: &Inner, fd: OwnedFd, owner: Pid) -> Result<Term, ()> {
    let name = handle.port_name();
    let mut fd = Some(fd);
    let created = crate::port::io::create_port(handle, owner.data(), &name, |port| {
        // prep_tcp_inet_start, then the inherited flags.
        let mut copy_desc = Inner::default();
        copy_desc.inet.s = fd.take().map(SockFd::new);
        copy_desc.inet.state = INET_STATE_CONNECTED;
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
        // Read the busy msgq limits of the parent, write the same to the child.
        let (mut q_low, mut q_high) = (0, 0);
        handle.busy_msgq_limits(Some(&mut q_low), Some(&mut q_high));
        port.busy_msgq_limits(Some(&mut q_low), Some(&mut q_high));
        // driver_create_port(..., (ErlDrvData) copy_desc).
        let desc = crate::drv::drv_data_alloc(
            arinsal_alloc::typed::ErtsAlcType::DRV,
            Sock::with_inner(port.handle(), copy_desc),
        );
        port.adopt(desc as usize);
    });
    created.map(|port| port.id()).ok_or(())
}

/// `INET_REQ_GETSTAT`: `put_int32` keeps the low 32 bits of each `unsigned long`.
// Port of erts/emulator/drivers/common/inet_drv.c:10732 (inet_fill_stat), OTP-29.1.1.
pub(crate) fn inet_fill_stat(port: &Port, desc: &InetDescriptor, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &op in data {
        out.push(op);
        let val: u64 = match op {
            1 => desc.recv_cnt,
            2 => desc.recv_max,
            3 => desc.recv_avg as u64,
            4 => desc.recv_dvi.abs() as u64,
            5 => desc.send_cnt,
            6 => desc.send_max,
            7 => desc.send_avg as u64,
            8 => port.sizeq() as u64,
            9 => {
                put_u64(&mut out, desc.recv_oct);
                continue;
            }
            10 => {
                put_u64(&mut out, desc.send_oct);
                continue;
            }
            _ => return err_bytes("einval"),
        };
        put_u32(&mut out, val as u32);
    }
    ok_bytes(&out)
}

/// `save_subscriber`: the first subscriber stays at the head, later ones go right behind it.
fn save_subscriber(subs: &mut Vec<Pid>, pid: Pid) {
    if subs.is_empty() {
        subs.push(pid);
    } else {
        subs.insert(1, pid);
    }
}

/// `send_empty_out_q_msgs`: `{empty_out_q, S}` to every subscriber, which are then freed
/// (`send_to_subscribers(.., free_subs = 1, ..)`).
// Port of erts/emulator/drivers/common/inet_drv.c:10794 (send_empty_out_q_msgs) and
// send_to_subscribers, OTP-29.1.1.
fn send_empty_out_q_msgs(handle: &Port, inner: &mut Inner) {
    let Some(subs) = inner.inet.empty_out_q_subs.take() else {
        return;
    };
    let mut spec = Spec::new();
    spec.atom(am().empty_out_q).port(handle.id()).tuple(2);
    for subscriber in *subs {
        erl_drv_send_term(handle, subscriber, &spec);
    }
}

/// `INET_REQ_GETIFLIST`: the names of the interfaces with an IPv4 or IPv6 address, from
/// `SIOCGIFCONF` on the port's socket.
// Port of erts/emulator/drivers/common/inet_drv.c:5671 (inet_ctl_getiflist), OTP-29.1.1.
pub(crate) fn inet_ctl_getiflist(desc: &InetDescriptor) -> Vec<u8> {
    let s = desc.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let buf = match get_ifconf(s) {
        Ok(buf) => buf,
        Err(err) => return err_bytes(errno_name(err)),
    };
    let mut out = Vec::new();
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
            out.extend_from_slice(&name[..end]);
            out.push(0);
        }
        i += n;
        if i >= buf.len() {
            break;
        }
    }
    ok_bytes(&out)
}

/// `get_ifconf`: `SIOCGIFCONF` into a buffer grown until the kernel's answer stops growing.
// Port of erts/emulator/drivers/common/inet_drv.c:5643 (get_ifconf), OTP-29.1.1.
fn get_ifconf(s: RawFd) -> Result<Vec<u8>, i32> {
    let mut ifc_len = 0;
    let mut buflen = 100 * std::mem::size_of::<libc::ifreq>();
    let mut buf = vec![0u8; buflen];
    loop {
        match crate::inet_drv_raw::sock_ifconf(s, &mut buf) {
            Err(res) => {
                if res != libc::EINVAL || ifc_len != 0 {
                    return Err(res);
                }
            }
            Ok(len) => {
                if len == ifc_len {
                    // buf large enough
                    buf.truncate(len);
                    return Ok(buf);
                }
                ifc_len = len;
            }
        }
        buflen += 10 * std::mem::size_of::<libc::ifreq>();
        buf.resize(buflen, 0);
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
fn recv_req(handle: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:12268 (TCP_REQ_RECV), OTP-29.1.1.
    if !is_connected(&inner.inet) {
        if inner.tcp_add_flags & TCP_ADDF_DELAYED_CLOSE_RECV != 0 {
            inner.tcp_add_flags &= !(TCP_ADDF_DELAYED_CLOSE_RECV | TCP_ADDF_DELAYED_CLOSE_SEND);
            if inner.tcp_add_flags & TCP_ADDF_DELAYED_ECONNRESET != 0 {
                inner.tcp_add_flags &= !TCP_ADDF_DELAYED_ECONNRESET;
                return err_bytes("econnreset");
            }
            return err_bytes("closed");
        }
        return err_bytes("enotconn");
    }
    if inner.inet.active != INET_PASSIVE || data.len() != 8 {
        return err_bytes("einval");
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let length = i32::from_be_bytes(data[4..8].try_into().unwrap());
    if inner.inet.htype != 0 && length != 0 {
        return err_bytes("einval");
    }
    if !(0..=TCP_MAX_PACKET).contains(&length) {
        return err_bytes("enomem");
    }
    let Some(id) = enq_async(handle, &mut inner.inet) else {
        return err_bytes("ealready");
    };
    tcp_inet_recv(handle, inner, length as usize, timeout);
    ok_bytes(&id.to_be_bytes())
}

fn shutdown_sock(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:12339 (TCP_REQ_SHUTDOWN), OTP-29.1.1.
    if !is_connected(&inner.inet) {
        return err_bytes("enotconn");
    }
    if data.len() != 1 {
        return err_bytes("einval");
    }
    let how = i32::from(data[0]);
    if how != libc::SHUT_RD && port.sizeq() > 0 {
        if how == libc::SHUT_WR {
            inner.tcp_add_flags |= TCP_ADDF_PENDING_SHUT_WR;
        } else if how == libc::SHUT_RDWR {
            inner.tcp_add_flags |= TCP_ADDF_PENDING_SHUT_RDWR;
        }
        return ok_bytes(&[]);
    }
    let fd = inner.inet.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    // SAFETY: fd is the connected socket this driver owns.
    let rc = unsafe { libc::shutdown(fd, how) };
    if rc < 0 {
        if how != libc::SHUT_RD {
            inner.tcp_add_flags |= TCP_ADDF_SHUTDOWN_WR_DONE;
        }
        return err_bytes(errno_name(last_errno()));
    }
    ok_bytes(&[])
}

/// Shutdown on the socket once the queue has emptied.
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_shutdown_async), OTP-29.1.1.
fn tcp_shutdown_async(handle: &Port, inner: &mut Inner) {
    let how = if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUT_WR != 0 {
        libc::SHUT_WR
    } else {
        libc::SHUT_RDWR
    };
    let fd = inner.inet.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    // SAFETY: fd is the connected socket this driver owns.
    if unsafe { libc::shutdown(fd, how) } < 0 {
        tcp_shutdown_error(handle, inner, last_errno());
    } else {
        inner.tcp_add_flags |= TCP_ADDF_SHUTDOWN_WR_DONE;
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:1549 (NEW_ASYNC_ID), OTP-29.1.1.
pub(crate) fn new_async_id(desc: &mut InetDescriptor) -> u16 {
    let id = desc.op_ref;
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

/// `sock_sendv`: one `writev` of `iov`. Port of erts/emulator/drivers/common/inet_drv.c:649-650, OTP-29.1.1.
///
/// Every `iovec` must point into memory that stays alive and unmodified for the call.
fn sock_sendv(fd: RawFd, iov: &[libc::iovec]) -> isize {
    // SAFETY: fd is a socket this driver owns; the callers build `iov` from borrowed
    // slices (the send header and payload, or segments held by `sendq`) that outlive
    // this call and are only read by `writev`.
    unsafe { libc::writev(fd, iov.as_ptr(), iov.len() as libc::c_int) }
}

/// `MAX_VSIZE`: the most entries one `sock_sendv` passes.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:1319-1321 and :4532-4537
/// (`iov_max = sysconf(_SC_IOV_MAX)`, POSIX minimum 16), OTP-29.1.1.
fn max_vsize() -> usize {
    static IOV_MAX: OnceLock<usize> = OnceLock::new();
    *IOV_MAX.get_or_init(|| {
        // SAFETY: sysconf only reads a system limit.
        let n = unsafe { libc::sysconf(libc::_SC_IOV_MAX) };
        if n > 0 { n as usize } else { 16 }
    })
}

/// The send queue of a socket (`ErtsIOQueue`, allocated on first queued byte; an idle
/// connection holds only the pointer, matching `prt->ioq` in erts).
/// The queue dropped to the low watermark: a busy sender is released and gets `ok`.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14350-14360 (tcp_inet_output) and
/// :14006-14021 (tcp_sendfile_completed), OTP-29.1.1.
fn release_unbusy(handle: &Port, inner: &mut Inner) {
    if is_busy(&inner.inet) && handle.sizeq() <= inner.low.max(0) as usize {
        inner.inet.state &= !INET_F_BUSY;
        handle.set_busy_port(false);
        // If we have a timer then cancel it, and send ok to the client.
        cancel_send_timer(handle, inner);
        inet_reply_ok(handle, &mut inner.inet);
    }
}

/// Port of erts/emulator/drivers/common/inet_drv.c:1498-1511 (`tcp_descriptor.sendfile`),
/// OTP-29.1.1.
struct Sendfile {
    /// Bytes queued when sendfile was issued; they go out before the file.
    ioq_skip: usize,
    /// The file handle to send from, duplicated when sendfile is issued.
    dup_file_fd: OwnedFd,
    bytes_sent: u64,
    offset: u64,
    length: u64,
}

// Port of erts/emulator/drivers/common/inet_drv.c:12380-12441 (TCP_REQ_SENDFILE with
// HAVE_SENDFILE), OTP-29.1.1.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sendfile_req(handle: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    const REQUIRED_LEN: usize = std::mem::size_of::<i32>() + std::mem::size_of::<u64>() * 2;
    if data.len() != REQUIRED_LEN {
        return err_bytes("einval");
    } else if !is_connected(&inner.inet) || inner.inet.s.is_none() {
        return err_bytes("enotconn");
    } else if inner.sendfile.is_some() {
        // prim_inet.erl lets only the controlling process sendfile; erts checks anyway.
        return err_bytes("einval");
    }
    let raw_file_fd = i32::from_ne_bytes(data[0..4].try_into().unwrap());
    // inet_drv.c:12409 dups the handle with close-on-exec already set.
    let dup_file_fd = match crate::port::duplicate_fd(raw_file_fd) {
        Ok(fd) => fd,
        Err(error) => return err_bytes(errno_name(error.raw_os_error().unwrap_or(libc::EINVAL))),
    };
    let offset = u64::from_be_bytes(data[4..12].try_into().unwrap());
    let length = u64::from_be_bytes(data[12..20].try_into().unwrap());
    inner.sendfile = Some(Box::new(Sendfile {
        ioq_skip: handle.sizeq(),
        dup_file_fd,
        bytes_sent: 0,
        offset,
        length,
    }));
    // See if we can finish sending without selecting & rescheduling.
    if tcp_inet_sendfile(handle, inner) == 0
        && inner.sendfile.as_ref().is_some_and(|sf| sf.length > 0)
    {
        sock_select(handle, &mut inner.inet, FD_WRITE, true);
    }
    ok_bytes(&[])
}

// Port of erts/emulator/drivers/common/inet_drv.c:12442-12444 (TCP_REQ_SENDFILE without
// HAVE_SENDFILE), OTP-29.1.1: configure checks sendfile only on Linux, the BSDs and Darwin.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sendfile_req(_handle: &Port, _inner: &mut Inner, _data: &[u8]) -> Vec<u8> {
    err_bytes("enotsup")
}

/// Send the queue's head and then the file: 0 while the socket would block, else the
/// completion's or the error's result (`-1` after a socket error).
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14077-14227 (tcp_inet_sendfile),
/// OTP-29.1.1.
fn tcp_inet_sendfile(port: &Port, inner: &mut Inner) -> i32 {
    enum Step {
        Blocked,
        Completed,
        SocketError(i32),
    }
    let Some(s) = inner.inet.s.as_ref().map(AsRawFd::as_raw_fd) else {
        return 0;
    };
    let step = 'done: {
        let Some(sf) = inner.sendfile.as_mut() else {
            return 0;
        };
        // If there was any data in the queue by the time sendfile was issued, it goes
        // first. Busy status is not cleared until the file is sent.
        while sf.ioq_skip > 0 {
            assert!(
                port.sizeq() >= sf.ioq_skip,
                "ioq smaller than sendfile.ioq_skip"
            );
            let n = port.with_ioq(|queue| {
                let Some(head) = queue.head_bytes() else {
                    panic!("ioq empty when sendfile.ioq_skip > 0");
                };
                let bytes_to_send = sf.ioq_skip.min(head.len());
                // SAFETY: s is the connected socket this driver owns and head holds at
                // least bytes_to_send initialized bytes.
                unsafe { libc::send(s, head.as_ptr().cast(), bytes_to_send, 0) }
            });
            if n >= 0 {
                sf.ioq_skip -= n as usize;
                port.deq(n as usize);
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
            let (n, err) = sendfile_chunk(s, sf.dup_file_fd.as_raw_fd(), sf.offset, bytes_to_send);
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

/// One sendfile(2) call: `(bytes, errno)`, with bytes `-1` on error.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14123-14125 (Linux), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn sendfile_chunk(s: RawFd, file: RawFd, offset: u64, bytes_to_send: u64) -> (i64, i32) {
    let mut offset = offset as libc::off_t;
    // SAFETY: s is the connected socket, file the dup'ed descriptor this socket owns,
    // and offset a live local.
    let n = unsafe { libc::sendfile(s, file, &mut offset, bytes_to_send as usize) };
    let err = if n < 0 { last_errno() } else { 0 };
    (n as i64, err)
}

/// One sendfile(2) call: `(bytes, errno)`, with bytes `-1` on error.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14126-14153 (`__DARWIN__`), OTP-29.1.1.
#[cfg(target_os = "macos")]
fn sendfile_chunk(s: RawFd, file: RawFd, offset: u64, bytes_to_send: u64) -> (i64, i32) {
    let mut bytes_sent = bytes_to_send as libc::off_t;
    // SAFETY: file is the dup'ed descriptor this socket owns, s the connected socket,
    // bytes_sent a live local, and no header/trailer vector is passed.
    let error = unsafe {
        libc::sendfile(
            file,
            s,
            offset as libc::off_t,
            &mut bytes_sent,
            std::ptr::null_mut(),
            0,
        )
    };
    let err = if error < 0 { last_errno() } else { 0 };
    let mut n = bytes_sent as i64;
    // EAGAIN/EINTR report partial success by setting bytes_sent, so error handling is
    // skipped if nonzero, and EOF handling if zero.
    if error < 0 && ((err != libc::EAGAIN && err != libc::EINTR) || bytes_sent == 0) {
        n = -1;
    }
    (n, err)
}

/// Port of erts/emulator/drivers/common/inet_drv.c:13987-14046 (tcp_sendfile_completed),
/// OTP-29.1.1.
fn tcp_sendfile_completed(handle: &Port, inner: &mut Inner) -> i32 {
    // Clears TCP_ADDF_SENDFILE and closes the dup'ed descriptor.
    let bytes_sent = inner.sendfile.take().map_or(0, |sf| sf.bytes_sent);
    // Busy status was deferred until now; more data may have been queued meanwhile.
    release_unbusy(handle, inner);
    if handle.sizeq() == 0 {
        sock_select(handle, &mut inner.inet, FD_WRITE, false);
        send_empty_out_q_msgs(handle, inner);
        // tcp_shutdown_async
        if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUTDOWN != 0 {
            tcp_shutdown_async(handle, inner);
        }
    }
    let mut spec = Spec::new();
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
fn tcp_sendfile_aborted(handle: &Port, socket_error: i32) -> i32 {
    let reason = match socket_error {
        libc::ECONNRESET | libc::ENOTCONN | libc::EPIPE => "closed",
        _ => errno_name(socket_error),
    };
    let mut spec = Spec::new();
    spec.atom(am().sendfile)
        .port(handle.id())
        .atom(Term::atom(arinsal_term::atoms::ERROR))
        .atom(crate::atom_cache::put(reason))
        .tuple(2)
        .tuple(3);
    erl_drv_output_term(handle, &spec)
}

/// The `tcp_descriptor` that `tcp_inet_start` allocates as the port's `drv_data`.
pub(crate) struct Sock {
    /// `desc->inet.port`.
    port: DrvPortPtr,
    inner: Inner,
}

impl Sock {
    fn new(port: DrvPortPtr) -> Self {
        Self::with_inner(port, Inner::default())
    }

    fn with_inner(port: DrvPortPtr, inner: Inner) -> Self {
        Self { port, inner }
    }

    /// `desc->inet.port`, from a callback of this descriptor's port.
    fn port<'a>(&self) -> &'a Port {
        crate::drv::drvport2port(self.port)
    }
}

/// `desc->s`: the socket of an inet port (`INVALID_SOCKET` is `None`). The descriptor does
/// not close it: `desc_close` deselects it with `ERL_DRV_USE` and `inet_stop_select` closes
/// it once check_io lets go of it; a prebound socket (`inet_ctl_fdopen`) is never closed.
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
        crate::inet_drv_raw::sock_borrow(&self.fd)
    }
}

/// `inet_emergency_close`: close the socket of any (UDP or TCP) descriptor before a crash
/// dump, without deselecting it.
// Port of erts/emulator/drivers/common/inet_drv.c:10862 (inet_emergency_close), OTP-29.1.1.
pub(crate) fn inet_emergency_close(desc: &InetDescriptor) {
    if let Some(s) = &desc.s {
        crate::inet_drv_raw::sock_close(s.as_raw_fd());
    }
}

/// `inet_stop_select`: check_io released the socket (or it was never selected, or it is
/// ignored by this driver): close it.
// Port of erts/emulator/drivers/common/inet_drv.c:4625 (inet_stop_select), OTP-29.1.1.
pub(crate) fn inet_stop_select(event: RawFd) {
    crate::inet_drv_raw::sock_close(event);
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
// Port of erts/emulator/drivers/common/inet_drv.c:1215 (inet_descriptor), OTP-29.1.1.
pub(crate) struct InetDescriptor {
    /// `s`: the socket, `None` for `INVALID_SOCKET`.
    pub(crate) s: Option<SockFd>,
    /// `event_mask`: the events `sock_select` turned on.
    pub(crate) event_mask: i32,
    /// `state`: `INET_STATE_*` with `INET_F_BUSY` on top.
    pub(crate) state: u32,
    /// `prebound`: opened by `inet_ctl_fdopen`; the port never closes the socket.
    pub(crate) prebound: bool,
    /// `mode`: `INET_MODE_LIST` / `INET_MODE_BINARY`.
    pub(crate) mode: i32,
    /// `exitf`: exit the port when an active socket closes.
    pub(crate) exitf: i32,
    /// `deliver`: `INET_DELIVER_TERM` / `INET_DELIVER_PORT`.
    pub(crate) deliver: i32,
    /// `caller` and `caller_ref` (allocated, as `caller_ref.tag_buf`) of the sender whose
    /// reply waits on the busy port; reset by the reply (inet_reply_finish).
    pub(crate) caller: Option<Box<(Pid, CallerRef)>>,
    /// `oph` / `opt` over `op_queue[INET_MAX_ASYNC]`: with `INET_MAX_ASYNC` 1 the queue is
    /// its one op or empty.
    pub(crate) opt: Option<InetAsyncOp>,
    /// `op_ref`: the last async id (`NEW_ASYNC_ID`).
    op_ref: u16,
    /// `active`: `INET_PASSIVE`, `INET_ACTIVE`, `INET_ONCE`, `INET_MULTI` (any int is kept).
    pub(crate) active: i32,
    /// `active_count`: the counter of `{active, N}`.
    pub(crate) active_count: i16,
    /// `stype`: `SOCK_STREAM` / `SOCK_DGRAM`, -1 before open.
    pub(crate) stype: i32,
    /// `sprotocol`: `IPPROTO_TCP` / `IPPROTO_UDP`, the driver's protocol from `inet_start`.
    pub(crate) sprotocol: i32,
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
    /// `peer_ptr` / `name_ptr`: C points them at `peer_addr` / `name_addr` or leaves them
    /// NULL; set when the fake address is in use.
    pub(crate) peer_ptr: bool,
    pub(crate) name_ptr: bool,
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
    /// `empty_out_q_subs`, allocated by the first subscriber.
    // Boxed on purpose: the pointer is 8 bytes where an empty `Vec` is 24.
    #[allow(clippy::box_collection)]
    pub(crate) empty_out_q_subs: Option<Box<Vec<Pid>>>,
    /// `flags`: `INET_FLG_*`.
    pub(crate) flags: i32,
    /// `netns` (`HAVE_SETNS`): the path stored by `INET_LOPT_NETNS`.
    #[allow(clippy::box_collection)]
    pub(crate) netns: Option<Box<Vec<u8>>>,
    /// `recv_cmsgflags`: `INET_CMSG_*`, the ancillary data to expect.
    pub(crate) recv_cmsgflags: i32,
    /// `debug`.
    pub(crate) debug: i32,
}

impl InetDescriptor {
    /// The descriptor `inet_start` initialises for a port of `protocol`.
    // Port of erts/emulator/drivers/common/inet_drv.c:10891 (inet_start), OTP-29.1.1.
    pub(crate) fn inet_start(protocol: i32) -> Self {
        Self {
            s: None,
            event_mask: 0,
            state: INET_STATE_CLOSED,
            prebound: false,
            // INET_BUFFER_TCP_DEFAULT and INET_BUFFER_UDP_DEFAULT are both 9216.
            bufsz: INET_BUFFER_DEFAULT,
            hsz: 0,
            htype: 0, // TCP_PB_RAW
            psize: 0,
            remote: InetAddress::zeroed(),
            peer_addr: InetAddress::zeroed(),
            name_addr: InetAddress::zeroed(),
            peer_ptr: false,
            name_ptr: false,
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
            opt: None,
            op_ref: 0,
            caller: None,
            recv_oct: 0,
            recv_cnt: 0,
            recv_max: 0,
            recv_avg: 0.0,
            recv_dvi: 0.0,
            send_oct: 0,
            send_cnt: 0,
            send_max: 0,
            send_avg: 0.0,
            empty_out_q_subs: None,
            flags: 0,
            netns: None,
            recv_cmsgflags: 0,
            debug: 0,
        }
    }
}

/// One queued async request (connect, accept, recv): its reply id, the caller the
/// `inet_async` reply goes to, the request, its timeout and the monitor of an acceptor.
// Port of erts/emulator/drivers/common/inet_drv.c:1194 (inet_async_op), OTP-29.1.1.
pub(crate) struct InetAsyncOp {
    pub(crate) id: u16,
    pub(crate) caller: Pid,
    // `req` is left out: erts writes it and hands it back on dequeue, but never reads it.
    tmo: Tmo,
    /// `driver_monitor_process` of an accepting process.
    monitor: Option<u64>,
}

/// `inet_async_op.tmo`: the request timeout of an op in `desc->opt` (`value`), or the
/// multi-timer of an op in the `multi_first` queue (`mtd`, NULL without a timeout).
#[derive(Clone, Copy, PartialEq)]
enum Tmo {
    Value(u32),
    Mtd(Option<MultiTimerData>),
}

/// `tcp_descriptor`: `inet` plus the TCP fields.
// Port of erts/emulator/drivers/common/inet_drv.c:1480 (tcp_descriptor), OTP-29.1.1.
pub(crate) struct Inner {
    /// `inet`: the common data structure.
    inet: InetDescriptor,
    /// `high` / `low`: the output queue watermarks.
    high: i32,
    low: i32,
    /// `send_timeout` / `send_timeout_close`.
    send_timeout: i32,
    send_timeout_close: i32,
    /// `busy_on_send`: busy on send with a `tcp_inet_send_timeout` multi-timer.
    busy_on_send: bool,
    /// The input buffer fields of `tcp_descriptor`, boxed so the socket record stays in its
    /// allocator size class (`RefcBinary` is four words where erts keeps one pointer).
    inp: Box<TcpInput>,
    /// `tcp_add_flags`: `TCP_ADDF_*`.
    tcp_add_flags: u16,
    /// `http_state`.
    http: PacketState,
    /// `multi_first` .. `multi_last`: the acceptors of `INET_STATE_MULTI_ACCEPTING`, each
    /// with its multi-timer and monitor; allocated by the first multi-acceptor.
    // Boxed on purpose: the pointer is 8 bytes where an empty `VecDeque` is 32.
    #[allow(clippy::box_collection)]
    multi: Option<Box<VecDeque<InetAsyncOp>>>,
    /// `mtd`: the multi-timers sorted by expiry, earliest first. The allocated list
    /// stays while empty, as the node in `mtd_cache`; `clean_multi_timers` frees it.
    // Boxed on purpose: the pointer is 8 bytes where an empty `VecDeque` is 32.
    #[allow(clippy::box_collection)]
    mtd: Option<Box<VecDeque<MultiTimerData>>>,
    /// `sendfile`: `Some` while `TCP_ADDF_SENDFILE` is set.
    sendfile: Option<Box<Sendfile>>,
}

/// `tcp_descriptor`'s input buffer: `i_buf`, `i_ptr_start`, `i_ptr`, `i_remain`, `i_bufsz`.
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_descriptor), OTP-29.1.1.
#[derive(Default)]
struct TcpInput {
    /// `i_buf`: the input buffer, a driver binary `tcp_recv` allocates and `tcp_clear_input`
    /// frees (`None` is NULL).
    i_buf: Option<arinsal_term::RefcBinary>,
    /// `i_ptr_start`: offset in `i_buf` of the first byte not delivered yet.
    i_ptr_start: usize,
    /// `i_ptr`: offset in `i_buf` where the next read goes.
    i_ptr: usize,
    /// `i_remain`: bytes still to read of a packet whose length is known; 0 when unknown.
    i_remain: usize,
    /// `i_bufsz`: the "virtual" size of `i_buf` (`tcp_recv` sets it at allocation,
    /// `tcp_expand_buffer` grows it), 0 without a buffer.
    i_bufsz: usize,
}

impl Default for Inner {
    // Port of erts/emulator/drivers/common/inet_drv.c:11785 (tcp_inet_start), OTP-29.1.1.
    fn default() -> Self {
        Self {
            inet: InetDescriptor::inet_start(libc::IPPROTO_TCP),
            high: INET_HIGH_WATERMARK,
            low: INET_LOW_WATERMARK,
            send_timeout: INET_INFINITY,
            send_timeout_close: 0,
            busy_on_send: false,
            inp: Box::default(),
            tcp_add_flags: 0,
            http: PacketState::default(),
            multi: None,
            mtd: None,
            sendfile: None,
        }
    }
}

pub(crate) fn sock_getopt_int(fd: RawFd, level: i32, name: i32) -> Option<i32> {
    let mut val = 0i32;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    let rc =
        crate::inet_drv_raw::sock_getopt(fd, level, name, (&mut val as *mut i32).cast(), &mut len);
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
        crate::inet_drv_raw::sock_setopt(fd, proto, ty, arg, arg_sz) == 0 || !propagate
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
    let res_prio = crate::inet_drv_raw::sock_getopt(
        fd,
        libc::SOL_SOCKET,
        libc::SO_PRIORITY,
        (&mut prio as *mut i32).cast(),
        &mut prio_sz,
    );
    let mut tos = 0i32;
    let mut tos_sz = std::mem::size_of::<i32>() as libc::socklen_t;
    let res_tos = crate::inet_drv_raw::sock_getopt(
        fd,
        libc::IPPROTO_IP,
        libc::IP_TOS,
        (&mut tos as *mut i32).cast(),
        &mut tos_sz,
    );
    let mut res = crate::inet_drv_raw::sock_setopt(fd, proto, ty, arg, arg_sz);
    if res == 0 && ty != libc::SO_PRIORITY {
        if ty != libc::IP_TOS && res_tos == 0 {
            let restored = crate::inet_drv_raw::sock_setopt(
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
            let restored = crate::inet_drv_raw::sock_setopt(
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
    let current_ns = crate::inet_drv_raw::open_rdonly(b"/proc/self/ns/net")?;
    let new_ns = match crate::inet_drv_raw::open_rdonly(path) {
        Ok(fd) => fd,
        Err(save_errno) => {
            crate::inet_drv_raw::close_eintr(current_ns);
            return Err(save_errno);
        }
    };
    if crate::inet_drv_raw::setns(new_ns, libc::CLONE_NEWNET) != 0 {
        let save_errno = last_errno();
        crate::inet_drv_raw::close_eintr(new_ns);
        crate::inet_drv_raw::close_eintr(current_ns);
        return Err(save_errno);
    }
    crate::inet_drv_raw::close_eintr(new_ns);

    let opened = crate::port::socket_cloexec(domain, ty, proto);
    if crate::inet_drv_raw::setns(current_ns, libc::CLONE_NEWNET) != 0 {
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
            crate::inet_drv_raw::close_eintr(fd.into_raw_fd());
        }
        crate::inet_drv_raw::close_eintr(current_ns);
        return Err(save_errno);
    }
    crate::inet_drv_raw::close_eintr(current_ns);
    opened.map_err(io_errno)
}

#[cfg(target_os = "linux")]
fn io_errno(error: std::io::Error) -> i32 {
    error.raw_os_error().unwrap_or(libc::EIO)
}

// g_inet_udp
pub(crate) fn ok_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + data.len());
    out.push(1);
    out.extend_from_slice(data);
    out
}

/// `ok_bytes(&[])` in the inline control reply buffer.
pub(crate) fn ok_small() -> ControlBytes {
    ControlBytes::from_slice(&[1])
}

/// `err_bytes` in the inline control reply buffer.
fn err_small(reason: &str) -> ControlBytes {
    let mut out = ControlBytes::new();
    out.push(0);
    out.extend_from_slice(reason.as_bytes());
    out
}

// g_inet_udp
/// `INET_REP_ERROR`: the first byte of an error reply.
pub(crate) const INET_REP_ERROR: u8 = 0;
/// `INET_REP_OK`: the first byte of an ok reply.
pub(crate) const INET_REP_OK: u8 = 1;

pub(crate) fn err_bytes(reason: &str) -> Vec<u8> {
    // Port of inet_drv.c:2300 (ctl_error), OTP-29.1.1.
    let mut out = Vec::with_capacity(1 + reason.len());
    out.push(0);
    out.extend_from_slice(reason.as_bytes());
    out
}

fn put_i32(out: &mut Vec<u8>, val: i32) {
    out.extend_from_slice(&val.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, val: u32) {
    out.extend_from_slice(&val.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, val: u64) {
    out.extend_from_slice(&val.to_be_bytes());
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
    let n = usize::from(u16::from_be_bytes(buf.get(..2)?.try_into().unwrap()));
    let tag = buf[2..].get(..n)?;
    desc.caller = Some(Box::new((caller, tag.into())));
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
    if ev.size < 2 {
        return false;
    }
    let mut buf = [0u8; 2];
    crate::drv::mem::iov_memmove(ev, &mut buf);
    ev.size -= 2;
    let n = usize::from(u16::from_be_bytes(buf));
    if ev.size < n {
        return false;
    }
    let mut tag = vec![0u8; n];
    crate::drv::mem::iov_memmove(ev, &mut tag);
    ev.size -= n;
    desc.caller = Some(Box::new((caller, tag.into_boxed_slice())));
    true
}

// g_inet_udp
pub(crate) fn last_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

// g_inet_udp
pub(crate) fn errno_name(code: i32) -> &'static str {
    // Names match erl_errno_id / prim_inet list_to_atom of the driver string.
    match code {
        libc::EAGAIN => "eagain",
        libc::EINPROGRESS => "einprogress",
        libc::EALREADY => "ealready",
        libc::EINVAL => "einval",
        libc::ENOTCONN => "enotconn",
        libc::EISCONN => "eisconn",
        libc::EADDRINUSE => "eaddrinuse",
        libc::EADDRNOTAVAIL => "eaddrnotavail",
        libc::ECONNREFUSED => "econnrefused",
        libc::ECONNRESET => "econnreset",
        libc::ETIMEDOUT => "etimedout",
        libc::EPIPE => "epipe",
        libc::EACCES => "eacces",
        libc::EPERM => "eperm",
        libc::ENOMEM => "enomem",
        libc::ENOBUFS => "enobufs",
        libc::EAFNOSUPPORT => "eafnosupport",
        libc::EPROTONOSUPPORT => "eprotonosupport",
        libc::ENETUNREACH => "enetunreach",
        libc::EHOSTUNREACH => "ehostunreach",
        libc::EMFILE | libc::ENFILE => "emfile",
        libc::ENOENT => "enoent",
        libc::EOPNOTSUPP => "eopnotsupp",
        libc::ENOPROTOOPT => "enoprotoopt",
        libc::EDESTADDRREQ => "edestaddrreq",
        libc::EMSGSIZE => "emsgsize",
        libc::EBADF => "ebadf",
        libc::ENOTSOCK => "enotsock",
        // erl_errno_id names ENOTSUP only where it differs from EOPNOTSUPP.
        code if code == libc::ENOTSUP => "enotsup",
        _ => "einval",
    }
}

/// `ErlDrvTermData spec[]` filled by the `LOAD_*` macros of inet_drv.c. The `STRING`,
/// `BUF2BINARY`, `BINARY` and `EXT2TERM` entries point at data borrowed for `'a`.
// Port of erts/emulator/drivers/common/inet_drv.c:1721-1801 (LOAD_* macros), OTP-29.1.1.
pub(crate) struct Spec<'a> {
    v: smallvec::SmallVec<[usize; 40]>,
    data: std::marker::PhantomData<&'a [u8]>,
}

impl<'a> Spec<'a> {
    pub(crate) fn new() -> Self {
        Self {
            v: smallvec::SmallVec::new(),
            data: std::marker::PhantomData,
        }
    }

    fn load(&mut self, tag: usize, args: &[usize]) -> &mut Self {
        self.v.push(tag);
        self.v.extend_from_slice(args);
        self
    }

    /// `LOAD_ATOM`.
    pub(crate) fn atom(&mut self, atom: Term) -> &mut Self {
        self.load(
            layout::ERL_DRV_ATOM as usize,
            &[atom.tagged_word() as usize],
        )
    }

    /// `LOAD_INT`.
    pub(crate) fn int(&mut self, value: i64) -> &mut Self {
        self.load(layout::ERL_DRV_INT as usize, &[value as isize as usize])
    }

    /// `LOAD_UINT`.
    pub(crate) fn uint(&mut self, value: u64) -> &mut Self {
        self.load(layout::ERL_DRV_UINT as usize, &[value as usize])
    }

    /// `LOAD_PORT`.
    pub(crate) fn port(&mut self, port: Term) -> &mut Self {
        self.load(
            layout::ERL_DRV_PORT as usize,
            &[port.tagged_word() as usize],
        )
    }

    /// `LOAD_BINARY(spec, i, bin, offs, len)`: `bin` is the driver binary's `ErlDrvBinary`.
    pub(crate) fn binary(
        &mut self,
        bin: &'a arinsal_term::RefcBinary,
        offs: usize,
        len: usize,
    ) -> &mut Self {
        let bin = crate::drv::binary::of_refc(bin) as usize;
        self.load(layout::ERL_DRV_BINARY as usize, &[bin, len, offs])
    }

    /// `LOAD_BUF2BINARY`.
    pub(crate) fn buf2binary(&mut self, buf: &'a [u8]) -> &mut Self {
        self.load(
            layout::ERL_DRV_BUF2BINARY as usize,
            &[buf.as_ptr() as usize, buf.len()],
        )
    }

    /// `LOAD_STRING`.
    pub(crate) fn string(&mut self, s: &'a [u8]) -> &mut Self {
        self.load(
            layout::ERL_DRV_STRING as usize,
            &[s.as_ptr() as usize, s.len()],
        )
    }

    /// `LOAD_STRING_CONS`.
    pub(crate) fn string_cons(&mut self, s: &'a [u8]) -> &mut Self {
        self.load(
            layout::ERL_DRV_STRING_CONS as usize,
            &[s.as_ptr() as usize, s.len()],
        )
    }

    /// `LOAD_TUPLE`.
    pub(crate) fn tuple(&mut self, size: usize) -> &mut Self {
        self.load(layout::ERL_DRV_TUPLE as usize, &[size])
    }

    /// `LOAD_NIL`.
    pub(crate) fn nil(&mut self) -> &mut Self {
        self.load(layout::ERL_DRV_NIL as usize, &[])
    }

    /// `LOAD_LIST`.
    pub(crate) fn list(&mut self, size: usize) -> &mut Self {
        self.load(layout::ERL_DRV_LIST as usize, &[size])
    }

    /// `LOAD_EXT`.
    pub(crate) fn ext(&mut self, buf: &'a [u8]) -> &mut Self {
        self.load(
            layout::ERL_DRV_EXT2TERM as usize,
            &[buf.as_ptr() as usize, buf.len()],
        )
    }

    /// The `ERL_DRV_TUPLE` size word of the last entry (`spec[i - 1]`).
    fn last_word(&self) -> usize {
        *self.v.last().expect("a loaded specification")
    }

    /// Drop the last `n` words (`i - n`).
    fn unload(&mut self, n: usize) {
        self.v.truncate(self.v.len() - n);
    }
}

/// `erl_drv_output_term(desc->dport, spec, i)`: the term to the port owner.
// Port of erts/emulator/beam/io.c:6248 (erl_drv_output_term), OTP-29.1.1.
pub(crate) fn erl_drv_output_term(port: &Port, spec: &Spec<'_>) -> i32 {
    port.send_spec(None, &spec.v)
}

/// `erl_drv_send_term(desc->dport, to, spec, i)`.
// Port of erts/emulator/beam/io.c:6283 (erl_drv_send_term), OTP-29.1.1.
pub(crate) fn erl_drv_send_term(port: &Port, to: Pid, spec: &Spec<'_>) -> i32 {
    port.send_spec(Some(crate::drv::termspec::mk_pid(to.data())), &spec.v)
}

/// `CallerRef.tag_buf`: the external format of the caller tag `prim_inet` puts before the
/// command data (`init_caller`).
pub(crate) type CallerRef = Box<[u8]>;

/// `{inet_async, Port, Ref, ok}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2492 (send_async_ok), OTP-29.1.1.
fn send_async_ok(port: &Port, aref: u16, recipient: Pid) -> i32 {
    let mut spec = Spec::new();
    spec.atom(am().inet_async)
        .port(port.id())
        .int(i64::from(aref))
        .atom(Term::atom(arinsal_term::atoms::OK))
        .tuple(4);
    erl_drv_send_term(port, recipient, &spec)
}

/// `{inet_async, Port, Ref, {ok, Port2}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2514 (send_async_ok_port), OTP-29.1.1.
fn send_async_ok_port(port: &Port, aref: u16, recipient: Pid, port2: Term) -> i32 {
    let mut spec = Spec::new();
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
pub(crate) fn send_async_error(port: &Port, aref: u16, recipient: Pid, reason: &str) -> i32 {
    let mut spec = Spec::new();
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
    port: &Port,
    desc: &mut InetDescriptor,
    timeout: u32,
    monitor: Option<u64>,
) -> Option<u16> {
    if desc.opt.is_some() {
        // Queue full.
        return None;
    }
    let id = new_async_id(desc);
    desc.opt = Some(InetAsyncOp {
        id,
        caller: Pid::from_data(port.caller()),
        tmo: Tmo::Value(timeout),
        monitor,
    });
    Some(id)
}

// Port of erts/emulator/drivers/common/inet_drv.c:2448 (enq_async), OTP-29.1.1.
pub(crate) fn enq_async(port: &Port, desc: &mut InetDescriptor) -> Option<u16> {
    enq_async_w_tmo(port, desc, INFINITY, None)
}

/// `deq_async` / `deq_async_w_tmo`: the op of `desc->opt`, which leaves the queue.
// Port of erts/emulator/drivers/common/inet_drv.c:2453 (deq_async_w_tmo), OTP-29.1.1.
pub(crate) fn deq_async(desc: &mut InetDescriptor) -> Option<InetAsyncOp> {
    desc.opt.take()
}

// Port of erts/emulator/drivers/common/inet_drv.c:2563 (async_ok), OTP-29.1.1.
pub(crate) fn async_ok(port: &Port, desc: &mut InetDescriptor) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_ok(port, op.id, op.caller),
        None => -1,
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:2574 (async_ok_port), OTP-29.1.1.
pub(crate) fn async_ok_port(port: &Port, desc: &mut InetDescriptor, port2: Term) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_ok_port(port, op.id, op.caller, port2),
        None => -1,
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:2585 (async_error_am), OTP-29.1.1.
pub(crate) fn async_error_am(port: &Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_error(port, op.id, op.caller, reason),
        None => -1,
    }
}

/// Dequeue all operations, each gets `{error, Reason}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2597 (async_error_am_all), OTP-29.1.1.
pub(crate) fn async_error_am_all(port: &Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    while let Some(op) = deq_async(desc) {
        send_async_error(port, op.id, op.caller, reason);
    }
    0
}

// Port of erts/emulator/drivers/common/inet_drv.c:2610 (async_error), OTP-29.1.1.
pub(crate) fn async_error(port: &Port, desc: &mut InetDescriptor, err: i32) -> i32 {
    async_error_am(port, desc, errno_name(err))
}

/// Append an op to the `multi_first` .. `multi_last` queue, keeping its id.
// Port of erts/emulator/drivers/common/inet_drv.c:2320 (enq_old_multi_op), OTP-29.1.1.
fn enq_old_multi_op(inner: &mut Inner, op: InetAsyncOp) {
    inner
        .multi
        .get_or_insert_with(Default::default)
        .push_back(op);
}

/// Append an op with a new async id.
// Port of erts/emulator/drivers/common/inet_drv.c:2343 (enq_multi_op), OTP-29.1.1.
fn enq_multi_op(
    inner: &mut Inner,
    caller: Pid,
    timeout: Option<MultiTimerData>,
    monitor: u64,
) -> u16 {
    let id = new_async_id(&mut inner.inet);
    enq_old_multi_op(
        inner,
        InetAsyncOp {
            id,
            caller,
            tmo: Tmo::Mtd(timeout),
            monitor: Some(monitor),
        },
    );
    id
}

/// The head of the multi queue; the queue is freed once empty (`multi_first == NULL`).
// Port of erts/emulator/drivers/common/inet_drv.c:2353 (deq_multi_op), OTP-29.1.1.
fn deq_multi_op(inner: &mut Inner) -> Option<InetAsyncOp> {
    let queue = inner.multi.as_mut()?;
    let op = queue.pop_front();
    if queue.is_empty() {
        inner.multi = None;
    }
    op
}

/// The first queued op of `caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2379 (remove_multi_op), OTP-29.1.1.
fn remove_multi_op(inner: &mut Inner, caller: Pid) -> Option<InetAsyncOp> {
    let queue = inner.multi.as_mut()?;
    let at = queue.iter().position(|op| op.caller == caller)?;
    let op = queue.remove(at);
    if queue.is_empty() {
        inner.multi = None;
    }
    op
}

/// `driver_demonitor_process` of an op's monitor.
fn demonitor_op(port: &Port, op: &InetAsyncOp) {
    if let Some(monitor) = op.monitor {
        port.demonitor(monitor);
    }
}

/// Append the caller tag, then send to `desc->caller`, which is then forgotten
/// (`desc->caller = am_undefined; end_caller_ref`). No caller: nothing is sent.
// Port of erts/emulator/drivers/common/inet_drv.c:2618 (inet_reply_finish), OTP-29.1.1.
fn inet_reply_finish(port: &Port, desc: &mut InetDescriptor, spec: Spec<'_>) -> i32 {
    // is_not_internal_pid(desc->caller): goto done.
    let Some(caller) = desc.caller.take() else {
        return 0;
    };
    let (caller, tag) = &*caller;
    let mut spec = spec;
    let tuple_size = spec.last_word();
    spec.unload(2);
    spec.ext(tag).tuple(tuple_size + 1);
    erl_drv_send_term(port, *caller, &spec)
}

/// `{inet_reply, S, Atom, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2668 (inet_reply_am), OTP-29.1.1.
fn inet_reply_am(port: &Port, desc: &mut InetDescriptor, atom: Term) -> i32 {
    let mut spec = Spec::new();
    spec.atom(am().inet_reply)
        .port(port.id())
        .atom(atom)
        .tuple(3);
    inet_reply_finish(port, desc, spec)
}

/// `{inet_reply, S, ok, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2689 (inet_reply_ok), OTP-29.1.1.
pub(crate) fn inet_reply_ok(port: &Port, desc: &mut InetDescriptor) -> i32 {
    inet_reply_am(port, desc, Term::atom(arinsal_term::atoms::OK))
}

/// `{inet_reply, S, {error, Reason}, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2719 (inet_reply_error_am), OTP-29.1.1.
pub(crate) fn inet_reply_error_am(port: &Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    let mut spec = Spec::new();
    spec.atom(am().inet_reply)
        .port(port.id())
        .atom(Term::atom(arinsal_term::atoms::ERROR))
        .atom(crate::atom_cache::put(reason))
        .tuple(2)
        .tuple(3);
    inet_reply_finish(port, desc, spec)
}

/// `{inet_reply, S, {error, Errno}, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2745 (inet_reply_error), OTP-29.1.1.
pub(crate) fn inet_reply_error(port: &Port, desc: &mut InetDescriptor, err: i32) -> i32 {
    inet_reply_error_am(port, desc, errno_name(err))
}

/// `{tcp_error, S, Error}` to the owner.
// Port of erts/emulator/drivers/common/inet_drv.c:4079 (tcp_error_message), OTP-29.1.1.
fn tcp_error_message(port: &Port, reason: &str) -> i32 {
    let mut spec = Spec::new();
    spec.atom(am().tcp_error)
        .port(port.id())
        .atom(crate::atom_cache::put(reason))
        .tuple(3);
    erl_drv_output_term(port, &spec)
}

/// `{tcp_passive, S}` / `{udp_passive, S}` to the owner, by `sprotocol`.
// Port of erts/emulator/drivers/common/inet_drv.c:4215 (packet_passive_message), OTP-29.1.1.
pub(crate) fn packet_passive_message(port: &Port, desc: &InetDescriptor) -> i32 {
    let passive = if desc.sprotocol == libc::IPPROTO_TCP {
        am().tcp_passive
    } else {
        am().udp_passive
    };
    let mut spec = Spec::new();
    spec.atom(passive).port(port.id()).tuple(2);
    erl_drv_output_term(port, &spec)
}

/// `[H1..Hsz | Data]` of a packet body (`INET_MODE_LIST`, or only headers: a string; else the
/// binary after a `hsz`-byte string head). `bin` set references the driver binary
/// (`LOAD_BINARY`), otherwise the bytes are copied (`LOAD_BUF2BINARY`).
// Port of erts/emulator/drivers/common/inet_drv.c:3987 (tcp_message), 4024 (tcp_binary_message)
// and 3870 (inet_async_binary_data), OTP-29.1.1.
pub(crate) fn load_packet_data<'a>(
    spec: &mut Spec<'a>,
    buf: &'a [u8],
    bin: Option<(&'a arinsal_term::RefcBinary, usize)>,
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
fn tcp_inet_input(handle: &Port, inner: &mut Inner) -> i32 {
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
            if let Some(this_op) = &inner.inet.opt {
                demonitor_op(handle, this_op);
            }
            // Possibly cancel a timer.
            crate::port::io::driver_cancel_timer(handle);
            match s {
                Err(err) => async_error(handle, &mut inner.inet, err),
                Ok(fd) => {
                    let Some(caller) = inner.inet.opt.as_ref().map(|op| op.caller) else {
                        // No caller setup: the accepted socket closes with `fd`.
                        return async_error(handle, &mut inner.inet, libc::EINVAL);
                    };
                    match tcp_inet_copy(handle, inner, fd, caller) {
                        Ok(port2) => async_ok_port(handle, &mut inner.inet, port2),
                        Err(()) => async_error_am(handle, &mut inner.inet, "system_limit"),
                    }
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
                if inner.multi.is_none() {
                    sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
                    // Restore state.
                    inner.inet.state = INET_STATE_LISTENING;
                }
                if let Tmo::Mtd(Some(timeout)) = op.tmo {
                    remove_multi_timer(handle, inner, timeout);
                }
                demonitor_op(handle, &op);
                match s {
                    Err(err) => {
                        return send_async_error(handle, op.id, op.caller, errno_name(err));
                    }
                    Ok(fd) => match tcp_inet_copy(handle, inner, fd, op.caller) {
                        Ok(port2) => ret = send_async_ok_port(handle, op.id, op.caller, port2),
                        Err(()) => {
                            return send_async_error(handle, op.id, op.caller, "system_limit");
                        }
                    },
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
fn tcp_inet_drv_output(handle: &Port, inner: &mut Inner) -> i32 {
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
fn tcp_inet_output(handle: &Port, inner: &mut Inner) -> i32 {
    debug_assert!(!inet_ignored(&inner.inet));
    // Port of erts/emulator/drivers/common/inet_drv.c:14291-14295, OTP-29.1.1: with
    // TCP_ADDF_SENDFILE set, output continues the file instead of the queue.
    if inner.sendfile.is_some() {
        return tcp_inet_sendfile(handle, inner);
    }
    let Some(fd) = inner.inet.s.as_ref().map(AsRawFd::as_raw_fd) else {
        return 0;
    };
    loop {
        if handle.sizeq() == 0 {
            sock_select(handle, &mut inner.inet, FD_WRITE, false);
            send_empty_out_q_msgs(handle, inner);
            if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUTDOWN != 0 {
                tcp_shutdown_async(handle, inner);
            }
            return 0;
        }
        let n = handle.with_ioq(|queue| {
            let iov = queue.peekq_iov(max_vsize());
            let n = sock_sendv(fd, iov);
            if n != 0 {
                return n;
            }
            // inet_drv.c:14331-14346: some kernels return 0 for sizes over the 32-bit
            // signed maximum; send the first non-empty entry with `sock_send`.
            iov.iter().find(|iov| iov.iov_len != 0).map_or(0, |first| {
                let one = libc::iovec {
                    iov_base: first.iov_base,
                    iov_len: first.iov_len.min(0x7FFF_FFFF),
                };
                sock_sendv(fd, std::slice::from_ref(&one))
            })
        });
        if n < 0 {
            let err = last_errno();
            if err != libc::EAGAIN && err != libc::EWOULDBLOCK && err != libc::EINTR {
                return tcp_send_error(handle, inner, err);
            }
            // With delay_send the output may run from the timer without a select, so
            // select to get into the right state.
            if inner.tcp_add_flags & TCP_ADDF_DELAY_SEND != 0 {
                sock_select(handle, &mut inner.inet, FD_WRITE, true);
            }
            return 0;
        }
        handle.deq(n as usize);
        release_unbusy(handle, inner);
    }
}

/// `TCP_REQ_RECV` after `enq_async`: `tcp_recv(desc, n)`; when that delivers nothing, a zero
/// timeout answers `{error, timeout}` at once, else the receive waits for input.
// Port of erts/emulator/drivers/common/inet_drv.c:12309 (TCP_REQ_RECV), OTP-29.1.1.
fn tcp_inet_recv(handle: &Port, inner: &mut Inner, n: usize, timeout: u32) {
    if inet_ignored(&inner.inet) || tcp_recv(handle, inner, n) == 0 {
        if timeout == 0 {
            async_error_am(handle, &mut inner.inet, "timeout");
        } else {
            if timeout != INFINITY {
                add_multi_timer(
                    handle,
                    inner,
                    None,
                    timeout,
                    MultiTimerFunction::RecvTimeout,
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
fn unrecv_req(handle: &Port, inner: &mut Inner, data: &[u8]) -> ControlBytes {
    if !is_connected(&inner.inet) {
        return err_small("enotconn");
    }
    // erts ignores tcp_push_buffer's result here.
    let _ = tcp_push_buffer(inner, data);
    if inner.inet.active != INET_PASSIVE {
        tcp_deliver(handle, inner, 0);
    }
    ok_small()
}

/// Read what the input buffer needs and deliver the packets it then holds.
// Port of erts/emulator/drivers/common/inet_drv.c:13130 (tcp_recv), OTP-29.1.1.
fn tcp_recv(handle: &Port, inner: &mut Inner, request_len: usize) -> i32 {
    // request_len is 0 unless called from TCP_REQ_RECV, and then htype is TCP_PB_RAW and the
    // socket is passive.
    let mut nread;
    if inner.inp.i_buf.is_none() {
        // Allocate a read buffer.
        let sz = if request_len > 0 {
            request_len
        } else {
            inner.inet.bufsz as usize
        };
        let Some(bin) = alloc_buffer(sz) else {
            return -1;
        };
        inner.inp.i_buf = Some(bin);
        // Use i_bufsz, not the binary's size.
        inner.inp.i_bufsz = sz;
        inner.inp.i_ptr_start = 0;
        inner.inp.i_ptr = 0;
        if request_len > 0 {
            inner.inp.i_remain = request_len;
            nread = request_len;
        } else {
            nread = packet_header_length(inner);
            if nread == 0 {
                // Read ahead.
                nread = sz;
            }
            inner.inp.i_remain = 0;
        }
    } else if request_len > 0 {
        // Data in the buffer and a request.
        let n = inner.inp.i_ptr - inner.inp.i_ptr_start;
        if n >= request_len {
            return tcp_deliver(handle, inner, request_len);
        } else if tcp_expand_buffer(inner, request_len).is_err() {
            return tcp_recv_error(handle, inner, libc::ENOMEM);
        }
        nread = request_len - n;
        inner.inp.i_remain = nread;
    } else if inner.inp.i_remain == 0 {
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
            inner.inp.i_remain = nread;
        }
    } else {
        nread = inner.inp.i_remain;
    }
    loop {
        let read = {
            let Inner { inet, inp, .. } = &mut *inner;
            let TcpInput { i_buf, i_ptr, .. } = &mut **inp;
            let fd = inet.s.as_ref().expect("a connected socket has an fd");
            let buf = i_buf
                .as_mut()
                .and_then(|bin| bin.bytes_mut_unique())
                .expect("tcp_recv reads into its own input buffer");
            rustix::io::read(fd, &mut buf[*i_ptr..*i_ptr + nread])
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
        inner.inp.i_ptr += n;
        if inner.inp.i_remain > 0 {
            inner.inp.i_remain -= n;
            if inner.inp.i_remain == 0 {
                let len = inner.inp.i_ptr - inner.inp.i_ptr_start;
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
            inner.inp.i_remain = nread;
        }
    }
}

/// The peer socket has closed: a blocked sender gets `{error, closed}`, a passive socket's
/// receivers get `{error, closed}`, an active one `{tcp_closed, S}`; the socket closes
/// (`exit_on_close`) or stops reading.
// Port of erts/emulator/drivers/common/inet_drv.c:12783 (tcp_recv_closed), OTP-29.1.1.
fn tcp_recv_closed(handle: &Port, inner: &mut Inner) -> i32 {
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
    if inner.sendfile.is_some() {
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
fn tcp_recv_error(handle: &Port, inner: &mut Inner, err: i32) -> i32 {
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
    if inner.sendfile.is_some() {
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
        async_error_am_all(handle, &mut inner.inet, errno_name(err));
    } else {
        tcp_clear_input(inner);
        // First the error, then the close.
        tcp_error_message(handle, errno_name(err));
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
fn tcp_closed_message(handle: &Port, inner: &mut Inner) {
    if inner.tcp_add_flags & TCP_ADDF_CLOSE_SENT == 0 {
        inner.tcp_add_flags |= TCP_ADDF_CLOSE_SENT;
        let mut spec = Spec::new();
        spec.atom(am().tcp_closed).port(handle.id()).tuple(2);
        erl_drv_output_term(handle, &spec);
    }
}

/// `tcp_clear_output`: the output queue is dropped and its empty-queue subscribers told.
// Port of erts/emulator/drivers/common/inet_drv.c:11718 (tcp_clear_output), OTP-29.1.1.
fn tcp_clear_output(handle: &Port, inner: &mut Inner) {
    handle.deq(handle.sizeq());
    send_empty_out_q_msgs(handle, inner);
}

/// `tcp_desc_close`: input and output dropped, the socket closed (`erl_inet_close`).
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_desc_close, erl_inet_close),
// OTP-29.1.1.
fn tcp_desc_close(handle: &Port, inner: &mut Inner) {
    tcp_clear_input(inner);
    tcp_clear_output(handle, inner);
    erl_inet_close(handle, &mut inner.inet);
}

/// `desc_close_read`: stop selecting for input; the socket stays connected for sending.
// Port of erts/emulator/drivers/common/inet_drv.c:5083 (desc_close_read), OTP-29.1.1.
fn desc_close_read(handle: &Port, inner: &mut Inner) {
    if inner.inet.s.is_some() {
        sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
    }
}

/// Deliver all ready packets; with `len == 0`, first check for a ready packet. Returns the
/// number of packets delivered, `< 0` on a packet error or when a passive socket has no
/// receive to answer (`deq_async` fails).
// Port of erts/emulator/drivers/common/inet_drv.c:13042 (tcp_deliver), OTP-29.1.1.
fn tcp_deliver(handle: &Port, inner: &mut Inner, mut len: usize) -> i32 {
    let mut count = 0;
    // Poll for a ready packet.
    if len == 0 {
        // Empty buffer or waiting for more input.
        if inner.inp.i_buf.is_none() || inner.inp.i_remain > 0 {
            return 0;
        }
        let n = tcp_remain(inner, &mut len);
        if n < 0 {
            return n as i32;
        } else if n > 0 {
            if len > 0 {
                inner.inp.i_remain = n as usize;
            }
            return 0;
        }
    }
    while len > 0 {
        let active = inner.inet.active != INET_PASSIVE;
        // tcp_reply_data: deliver = port goes to the owner; a passive socket answers the
        // queued receive (deq_async).
        let who = if active || inner.inet.deliver == DELIVER_PORT {
            DataWho::Active
        } else {
            // inet_async_data: deq_async.
            let Some(op) = deq_async(&mut inner.inet) else {
                return -1;
            };
            DataWho::Async(op.caller, op.id)
        };
        inet_input_count(&mut inner.inet, len);
        let orig_size = inner.inp.i_buf.as_ref().map_or(0, |bin| bin.len());
        // Deliver binary? (>= 75% of the buffer.)
        if len >= orig_size - (orig_size >> 2) {
            tcp_reply_data(handle, inner, who, len, true);
            if inner.inp.i_ptr_start + len == inner.inp.i_ptr {
                // Nothing after it.
                tcp_clear_input(inner);
            } else {
                // Move the trail to the beginning of a new buffer.
                let Some(mut bin) = alloc_buffer(inner.inp.i_bufsz) else {
                    return -1;
                };
                let ptr_end = inner.inp.i_ptr_start + len;
                let sz = inner.inp.i_ptr - ptr_end;
                let old = inner.inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
                bin.bytes_mut_unique().expect("a fresh driver binary")[..sz]
                    .copy_from_slice(&old.bytes()[ptr_end..ptr_end + sz]);
                if let Some(old) = inner.inp.i_buf.replace(bin) {
                    free_buffer(old);
                }
                inner.inp.i_ptr_start = 0;
                inner.inp.i_ptr = sz;
                inner.inp.i_remain = 0;
            }
        } else {
            tcp_reply_data(handle, inner, who, len, false);
            inner.inp.i_ptr_start += len;
            if inner.inp.i_ptr_start == inner.inp.i_ptr {
                tcp_clear_input(inner);
            } else {
                inner.inp.i_remain = 0;
            }
        }
        if active {
            note_active(handle, inner);
        }
        count += 1;
        if inner.inet.active == INET_PASSIVE {
            cancel_multi_timer(handle, inner, MultiTimerFunction::RecvTimeout);
            sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
            if inner.inp.i_buf.is_some() {
                tcp_restart_input(inner);
            }
            len = 0;
        } else if inner.inp.i_buf.is_none() {
            len = 0;
        } else {
            let n = tcp_remain(inner, &mut len);
            if n < 0 {
                return n as i32;
            } else if n > 0 {
                if len > 0 {
                    inner.inp.i_remain = n as usize;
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
    Async(Pid, u16),
}

/// Deliver the `len`-byte packet at `i_ptr_start`: the body to a `deliver = port` owner, else
/// `packet_parse` with `packet_callbacks_inetdrv`, and the plain body when the packet type has
/// no parsing. `binary` is `tcp_reply_binary_data`: the body is a sub-binary of `i_buf`.
// Port of erts/emulator/drivers/common/inet_drv.c:4279 (tcp_reply_data) and :4305
// (tcp_reply_binary_data), OTP-29.1.1.
fn tcp_reply_data(handle: &Port, inner: &mut Inner, who: DataWho, len: usize, binary: bool) {
    let ty = packet_type(inner.inet.htype).expect("tcp_remain found a packet");
    let start = inner.inp.i_ptr_start;
    let (offs, bodylen) = {
        let bin = inner.inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
        let buf = &bin.bytes()[start..start + len];
        let body = packet_get_body(ty, buf);
        (
            start + (body.as_ptr() as usize - buf.as_ptr() as usize),
            body.len(),
        )
    };
    if inner.inet.deliver == DELIVER_PORT {
        let bin = inner.inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
        if binary {
            let mode = (inner.inet.mode == INET_MODE_BINARY, inner.inet.hsz as usize);
            inet_port_binary_data(handle, mode, bin, offs, bodylen);
        } else {
            inet_port_data(handle, inner, &bin.bytes()[offs..offs + bodylen]);
        }
        return;
    }
    let code = {
        let Inner { inp, http, .. } = &mut *inner;
        let bin = inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
        let mut desc = TcpPacketCallbacks {
            handle,
            who,
            string_as_bin: matches!(ty, PacketType::HttpBin | PacketType::HttphBin),
        };
        packet_parse(ty, &bin.bytes()[start..start + len], http, &mut desc)
    };
    if code == 0 {
        // No body parsing, return raw data.
        tcp_message(handle, inner, who, offs, bodylen, binary);
    }
}

/// `inet_port_data`: `driver_output2` of the body, the first `hsz` bytes as list header
/// (all of it in list mode or when shorter).
// Port of erts/emulator/drivers/common/inet_drv.c:2753 (inet_port_data), OTP-29.1.1.
fn inet_port_data(handle: &Port, inner: &Inner, buf: &[u8]) {
    let hsz = inner.inet.hsz as usize;
    if inner.inet.mode != INET_MODE_BINARY || hsz > buf.len() {
        handle.driver_output2(buf, None);
    } else {
        handle.driver_output2(&buf[..hsz], Some(&buf[hsz..]));
    }
}

/// `inet_port_binary_data`: `driver_output_binary` of the body after the `hsz`-byte list
/// header, referencing `bin`.
// Port of erts/emulator/drivers/common/inet_drv.c:2772 (inet_port_binary_data), OTP-29.1.1.
pub(crate) fn inet_port_binary_data(
    handle: &Port,
    (binary, hsz): (bool, usize),
    bin: &arinsal_term::RefcBinary,
    offs: usize,
    len: usize,
) {
    let buf = &bin.bytes()[offs..offs + len];
    if !binary || hsz > len {
        handle.driver_output2(buf, None);
    } else {
        handle.driver_output_binary(&buf[..hsz], bin, offs + hsz, len - hsz);
    }
}

/// `tcp_message` / `inet_async_data` for the packet body at `offs..offs + len` of `i_buf`, and
/// with `binary` set their binary forms (`tcp_binary_message`, `inet_async_binary_data`) that
/// reference `i_buf` itself: `{tcp, S, Data}` or `{inet_async, S, Ref, {ok, Data}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:3987 (tcp_message), :4024
// (tcp_binary_message), :3162 (inet_async_data) and :3870 (inet_async_binary_data),
// OTP-29.1.1.
fn tcp_message(handle: &Port, inner: &Inner, who: DataWho, offs: usize, len: usize, binary: bool) {
    let bin = inner.inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
    let buf = &bin.bytes()[offs..offs + len];
    let source = binary.then_some((bin, offs));
    let hsz = inner.inet.hsz as usize;
    let mut spec = Spec::new();
    match who {
        DataWho::Active => {
            spec.atom(am().tcp).port(handle.id());
            load_packet_data(
                &mut spec,
                buf,
                source,
                inner.inet.mode == INET_MODE_BINARY,
                hsz,
            );
            spec.tuple(3);
            erl_drv_output_term(handle, &spec);
        }
        DataWho::Async(caller, aref) => {
            spec.atom(am().inet_async)
                .port(handle.id())
                .int(i64::from(aref))
                .atom(Term::atom(arinsal_term::atoms::OK));
            load_packet_data(
                &mut spec,
                buf,
                source,
                inner.inet.mode == INET_MODE_BINARY,
                hsz,
            );
            spec.tuple(2).tuple(4);
            erl_drv_send_term(handle, caller, &spec);
        }
    }
}

const BUFFER_STACK_SIZE: usize = 14;
const BUFFER_STACK_MAX_MEM_SIZE: usize = 1024 * 1024;

/// `buffer_stack_key`: the driver thread-specific data key of the per-thread buffer stack,
/// created by `inet_init`.
// Port of erts/emulator/drivers/common/inet_drv.c:2034 (buffer_stack_key), OTP-29.1.1.
static BUFFER_STACK_KEY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// `InetDrvBufStk`: released input buffers kept for reuse by the thread that released them.
// Port of erts/emulator/drivers/common/inet_drv.c:2036 (InetDrvBufStkBase), OTP-29.1.1.
#[derive(Default)]
struct InetDrvBufStk {
    mem_size: usize,
    /// `stk[0..pos]`.
    stk: Vec<arinsal_term::RefcBinary>,
}

fn with_bufstk<R>(f: impl FnOnce(&mut InetDrvBufStk) -> R) -> R {
    crate::inet_drv_raw::with_bufstk(BUFFER_STACK_KEY.load(Ordering::Relaxed), f)
}

/// `alloc_buffer`: the last released buffer of this thread when it holds `minsz` bytes, else a
/// new driver binary.
// Port of erts/emulator/drivers/common/inet_drv.c:2070 (alloc_buffer), OTP-29.1.1.
pub(crate) fn alloc_buffer(minsz: usize) -> Option<arinsal_term::RefcBinary> {
    let reused = with_bufstk(|bs| {
        let buf = bs.stk.pop()?;
        let size = buf.len();
        bs.mem_size -= size;
        // A smaller one is freed.
        (size >= minsz).then_some(buf)
    });
    reused.or_else(|| arinsal_term::RefcBinary::drv_alloc_fnf(minsz))
}

/// `release_buffer`: keep `buf` on this thread's stack while it is within the stack's size
/// limits, else free it.
// Port of erts/emulator/drivers/common/inet_drv.c:2114 (release_buffer), OTP-29.1.1.
pub(crate) fn release_buffer(buf: arinsal_term::RefcBinary) {
    let size = buf.len();
    if size > BUFFER_STACK_MAX_MEM_SIZE {
        return;
    }
    with_bufstk(|bs| {
        if bs.mem_size + size <= BUFFER_STACK_MAX_MEM_SIZE && bs.stk.len() < BUFFER_STACK_SIZE {
            bs.mem_size += size;
            bs.stk.push(buf);
        }
    });
}

/// `free_buffer`: a buffer nothing else references goes back to the stack; one a delivered
/// sub-binary still references only loses this reference.
// Port of erts/emulator/drivers/common/inet_drv.c:2163 (free_buffer), OTP-29.1.1.
pub(crate) fn free_buffer(mut buf: arinsal_term::RefcBinary) {
    if buf.bytes_mut_unique().is_some() {
        release_buffer(buf);
    }
}

/// Grow the buffer so `len` bytes fit from `i_ptr_start`, keeping `i_ptr_start` and the bytes
/// before it.
// Port of erts/emulator/drivers/common/inet_drv.c:11631 (tcp_expand_buffer), OTP-29.1.1.
fn tcp_expand_buffer(inner: &mut Inner, len: usize) -> Result<(), ()> {
    let used = inner.inp.i_ptr_start;
    if len > i32::MAX as usize - used {
        return Err(());
    }
    let ulen = used + len;
    if inner.inp.i_bufsz >= ulen {
        // The packet fits.
        return Ok(());
    }
    let bin = inner
        .inp
        .i_buf
        .as_mut()
        .expect("tcp_expand_buffer needs i_buf");
    if bin.len() < ulen && !bin.realloc_fnf(ulen) {
        return Err(());
    }
    // A large enough buffer only gets its "virtual" size set.
    inner.inp.i_bufsz = ulen;
    Ok(())
}

/// Put `buf` back in front of the buffered input (`gen_tcp:unrecv/2`).
// Port of erts/emulator/drivers/common/inet_drv.c:11672 (tcp_push_buffer), OTP-29.1.1.
fn tcp_push_buffer(inner: &mut Inner, buf: &[u8]) -> Result<(), ()> {
    let len = buf.len();
    match inner.inp.i_buf.as_mut() {
        None => {
            let mut bin = alloc_buffer(len).ok_or(())?;
            bin.bytes_mut_unique().expect("a fresh driver binary")[..len].copy_from_slice(buf);
            inner.inp.i_buf = Some(bin);
            inner.inp.i_bufsz = len;
            inner.inp.i_ptr_start = 0;
            inner.inp.i_ptr = len;
        }
        Some(bin) => {
            let sz_before = inner.inp.i_ptr_start;
            let sz_filled = inner.inp.i_ptr - inner.inp.i_ptr_start;
            if len <= sz_before {
                let bytes = bin.bytes_mut_unique().expect("i_buf is not shared");
                bytes[sz_before - len..sz_before].copy_from_slice(buf);
                inner.inp.i_ptr_start -= len;
            } else {
                let mut new = alloc_buffer(inner.inp.i_bufsz + len).ok_or(())?;
                let bytes = new.bytes_mut_unique().expect("a fresh driver binary");
                bytes[..len].copy_from_slice(buf);
                bytes[len..len + sz_filled]
                    .copy_from_slice(&bin.bytes()[inner.inp.i_ptr_start..inner.inp.i_ptr]);
                inner.inp.i_bufsz += len;
                if let Some(old) = inner.inp.i_buf.replace(new) {
                    free_buffer(old);
                }
                inner.inp.i_ptr_start = 0;
                inner.inp.i_ptr = sz_filled + len;
            }
        }
    }
    inner.inp.i_remain = 0;
    Ok(())
}

/// Clear the current input buffer.
// Port of erts/emulator/drivers/common/inet_drv.c:11706 (tcp_clear_input), OTP-29.1.1.
fn tcp_clear_input(inner: &mut Inner) {
    if let Some(buf) = inner.inp.i_buf.take() {
        free_buffer(buf);
    }
    inner.inp.i_remain = 0;
    inner.inp.i_ptr = 0;
    inner.inp.i_ptr_start = 0;
    inner.inp.i_bufsz = 0;
}

/// Move the buffered bytes so `i_ptr_start` is the start of `i_buf`.
// Port of erts/emulator/drivers/common/inet_drv.c:11729 (tcp_restart_input), OTP-29.1.1.
fn tcp_restart_input(inner: &mut Inner) {
    if inner.inp.i_ptr_start != 0 {
        let n = inner.inp.i_ptr - inner.inp.i_ptr_start;
        let bin = inner
            .inp
            .i_buf
            .as_mut()
            .expect("tcp_restart_input needs i_buf");
        bin.bytes_mut_unique()
            .expect("i_buf is not shared")
            .copy_within(inner.inp.i_ptr_start..inner.inp.i_ptr, 0);
        inner.inp.i_ptr_start = 0;
        inner.inp.i_ptr = n;
    }
}

/// How many more bytes make `packet_get_length` return the length when it could not
/// (`TCP_ADDF_NO_READ_AHEAD`); 0 reads ahead.
// Port of erts/emulator/drivers/common/inet_drv.c:12895 (packet_header_length), OTP-29.1.1.
fn packet_header_length(inner: &Inner) -> usize {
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
    let n = inner.inp.i_ptr - inner.inp.i_ptr_start;
    if hlen > n { hlen - n } else { 1 }
}

/// `packet_get_length` on the buffered input with the socket's options; `i_bufsz` truncates.
fn tcp_packet_get_length(inner: &Inner, state: &mut PacketState) -> isize {
    // packet_get_length: an unknown packet type is a packet error.
    let Some(ty) = packet_type(inner.inet.htype) else {
        return -1;
    };
    let opts = PacketOptions {
        packet_size: inner.inet.psize,
        line_length: inner.inp.i_bufsz as u32,
        line_delimiter: inner.inet.delimiter,
    };
    let inp = &*inner.inp;
    let bytes = inp
        .i_buf
        .as_ref()
        .map_or(&[][..], |bin| &bin.bytes()[inp.i_ptr_start..inp.i_ptr]);
    packet_get_length(ty, bytes, opts, state)
}

/// The bytes still to read before a packet can be delivered: 0 with a complete packet of
/// `*len` bytes buffered, `> 0` bytes to read (`*len` is the packet length, or 0 when it is
/// not known yet), `< 0` on a packet error.
// Port of erts/emulator/drivers/common/inet_drv.c:12967 (tcp_remain), OTP-29.1.1.
fn tcp_remain(inner: &mut Inner, len: &mut usize) -> isize {
    let nfill = inner.inp.i_ptr;
    let nsz = inner.inp.i_bufsz as isize - nfill as isize;
    let n = inner.inp.i_ptr - inner.inp.i_ptr_start;
    let mut state = inner.http;
    let tlen = tcp_packet_get_length(inner, &mut state);
    inner.http = state;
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
struct TcpPacketCallbacks<'a> {
    handle: &'a Port,
    /// `desc->inet.active == INET_PASSIVE` (the dequeued async caller) or the owner.
    who: DataWho,
    /// `desc->inet.htype >= TCP_PB_HTTP_BIN`: HTTP strings are binaries.
    string_as_bin: bool,
}

impl<'a> TcpPacketCallbacks<'a> {
    // Port of erts/emulator/drivers/common/inet_drv.c:2798 (http_load_string), OTP-29.1.1.
    fn http_load_string<'s>(&self, spec: &mut Spec<'s>, s: &'s [u8]) {
        if self.string_as_bin {
            spec.buf2binary(s);
        } else {
            spec.string(s);
        }
    }

    // Port of erts/emulator/drivers/common/inet_drv.c:2857 (http_load_uri), OTP-29.1.1.
    fn http_load_uri<'s>(&self, spec: &mut Spec<'s>, uri: &PacketHttpUri<'s>) {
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
    fn load_head(&self, spec: &mut Spec<'_>, tag: Option<Term>) {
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
    fn send(&self, spec: &mut Spec<'_>, active_size: usize) -> i32 {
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
impl PacketCallbacks for TcpPacketCallbacks<'_> {
    fn http_response(&mut self, major: i32, minor: i32, status: i32, phrase: &[u8]) -> i32 {
        let mut spec = Spec::new();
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
        let mut spec = Spec::new();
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
        let mut spec = Spec::new();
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
        let mut spec = Spec::new();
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
        let mut spec = Spec::new();
        self.load_head(&mut spec, Some(Term::atom(arinsal_term::atoms::HTTP)));
        spec.atom(Term::atom(arinsal_term::atoms::HTTP_ERROR));
        self.http_load_string(&mut spec, buf);
        spec.tuple(2);
        self.send(&mut spec, 3)
    }
    fn ssl_tls(&mut self, ty: u32, major: u32, minor: u32, data: &[u8], prefix: &[u8]) -> i32 {
        // driver_alloc_binary(plen + len) holding the prefix and the record.
        let len = prefix.len() + data.len();
        let Some(mut bin) = arinsal_term::RefcBinary::drv_alloc_fnf(len) else {
            // async_error(&desc->inet, ENOMEM)
            if let DataWho::Async(caller, aref) = self.who {
                return send_async_error(self.handle, aref, caller, errno_name(libc::ENOMEM));
            }
            return -1;
        };
        {
            let bytes = bin
                .bytes_mut_unique()
                .expect("a new driver binary is unique");
            bytes[..prefix.len()].copy_from_slice(prefix);
            bytes[prefix.len()..len].copy_from_slice(data);
        }
        let mut spec = Spec::new();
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

fn note_active(handle: &Port, inner: &mut Inner) {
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
fn poll_connect(port: &Port, inner: &mut Inner) {
    sock_select(port, &mut inner.inet, FD_CONNECT, false);
    // Possibly cancel a timer.
    crate::port::io::driver_cancel_timer(port);
    // `desc->inet.s`, INVALID_SOCKET (-1) once closed.
    let fd = inner.inet.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let mut err = 0i32;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    // SAFETY: fd is the connecting socket this driver owns.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut err as *mut i32).cast(),
            &mut len,
        )
    };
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
pub(crate) fn sock_select(port: &Port, desc: &mut InetDescriptor, flags: i32, on: bool) {
    if on {
        desc.event_mask |= flags;
    } else {
        desc.event_mask &= !flags;
    }
    let Some(fd) = desc.s.as_ref() else {
        return;
    };
    // inet_driver_select: ERL_DRV_USE when turning events on.
    let mode = if on {
        flags | crate::drv::SELECT_USE
    } else {
        flags
    };
    port.select(fd.as_raw_fd(), mode, on);
}

/// Close the socket: deselect it with `ERL_DRV_USE` (the stop_select callback closes it),
/// or for an ignored fd (no longer selected by this driver) `inet_stop_select` at once, and
/// mark the descriptor disconnected.
// Port of erts/emulator/drivers/common/inet_drv.c:5053 (desc_close), OTP-29.1.1.
pub(crate) fn desc_close(port: &Port, desc: &mut InetDescriptor) {
    if let Some(fd) = desc.s.take() {
        // We should close the fd here, but the other driver might still be selecting on it.
        if !inet_ignored(desc) {
            port.select(fd.as_raw_fd(), crate::drv::SELECT_USE, false);
        } else {
            inet_stop_select(fd.as_raw_fd());
        }
        // closed by the stop_select callback
        desc.event_mask = 0;
        // Mark as disconnected in case the socket is left lingering due to
        // {exit_on_close, false}.
        desc.state &= !INET_STATE_CONNECTED;
    }
}

/// Close the socket of a descriptor; a prebound one is only deselected, never closed.
// Port of erts/emulator/drivers/common/inet_drv.c:5101 (erl_inet_close), OTP-29.1.1.
pub(crate) fn erl_inet_close(port: &Port, desc: &mut InetDescriptor) {
    // free_subscribers
    desc.empty_out_q_subs = None;
    if !desc.prebound && desc.state & INET_F_OPEN != 0 {
        desc_close(port, desc);
        desc.state = INET_STATE_CLOSED;
    } else if desc.prebound && desc.s.is_some() {
        sock_select(
            port,
            desc,
            FD_READ | FD_WRITE | FD_CLOSE | crate::drv::SELECT_USE_NO_CALLBACK,
            false,
        );
        desc.event_mask = 0;
    }
}

/// The port timer expired: by the descriptor's state, the due multi-timers
/// (`fire_multi_timers`), or the connect or single accept timer.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:12547 (tcp_inet_timeout), OTP-29.1.1.
fn tcp_inet_timeout(handle: &Port, inner: &mut Inner) {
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
        if let Some(this_op) = &inner.inet.opt {
            demonitor_op(handle, this_op);
        }
        inner.inet.state = INET_STATE_LISTENING;
        async_error_am(handle, &mut inner.inet, "timeout");
    }
}

/// `MultiTimerFunction`: the callback of a multi-timer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MultiTimerFunction {
    /// `tcp_inet_multi_timeout`.
    MultiTimeout,
    /// `tcp_inet_recv_timeout`.
    RecvTimeout,
    /// `tcp_inet_send_timeout`.
    SendTimeout,
    /// `tcp_inet_delay_send`.
    DelaySend,
}

/// One timer of the descriptor's multi-timer list (`desc->mtd`). A multi-acceptor's op keeps
/// a copy as its handle (`tmo.mtd`): equal entries are interchangeable, so the first equal
/// one stands for the pointer.
// Port of erts/emulator/drivers/common/inet_drv.c:1174 (MultiTimerData), OTP-29.1.1.
#[derive(Clone, Copy, PartialEq)]
struct MultiTimerData {
    /// `erl_drv_monotonic_time(ERL_DRV_MSEC)` of expiry; `i64::MIN` for a zero timeout.
    when: i64,
    /// The waiting process, `am_undefined` (`None`) for the receive, send and delay timers.
    caller: Option<Pid>,
    timeout_function: MultiTimerFunction,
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
fn fire_multi_timers(port: &Port, inner: &mut Inner) {
    let mut next_timeout;
    loop {
        // The timer leaves the list first, so the callback may clean_multi_timers.
        let Some(save) = inner.mtd.as_mut().and_then(|mtd| mtd.pop_front()) else {
            return;
        };
        let result = match save.timeout_function {
            MultiTimerFunction::MultiTimeout => match save.caller {
                Some(caller) => tcp_inet_multi_timeout(port, inner, caller),
                None => 1,
            },
            MultiTimerFunction::RecvTimeout => tcp_inet_recv_timeout(port, inner),
            MultiTimerFunction::SendTimeout => tcp_inet_send_timeout(port, inner),
            MultiTimerFunction::DelaySend => tcp_inet_drv_output(port, inner),
        };
        if result < 0 {
            return;
        }
        let Some(head) = inner.mtd.as_ref().and_then(|mtd| mtd.front()) else {
            return;
        };
        next_timeout = head.when.saturating_sub(erl_drv_monotonic_time_msec());
        if next_timeout > 0 {
            break;
        }
    }
    crate::port::io::driver_set_timer(port, next_timeout as u64);
}

/// Every multi-timer goes, with the driver timer.
// Port of erts/emulator/drivers/common/inet_drv.c:15692 (clean_multi_timers), OTP-29.1.1.
fn clean_multi_timers(port: &Port, inner: &mut Inner) {
    if inner.mtd.as_ref().is_some_and(|mtd| !mtd.is_empty()) {
        crate::port::io::driver_cancel_timer(port);
    }
    inner.mtd = None;
}

/// Unlink the first timer equal to `p`; removing the head re-arms the driver timer for the
/// new head.
// Port of erts/emulator/drivers/common/inet_drv.c:15708 (remove_multi_timer), OTP-29.1.1.
fn remove_multi_timer(port: &Port, inner: &mut Inner, p: MultiTimerData) {
    let Some(mtd) = inner.mtd.as_mut() else {
        return;
    };
    let Some(at) = mtd.iter().position(|t| *t == p) else {
        return;
    };
    mtd.remove(at);
    if at == 0 {
        crate::port::io::driver_cancel_timer(port);
        if let Some(head) = mtd.front() {
            let ntmo = head
                .when
                .saturating_sub(erl_drv_monotonic_time_msec())
                .max(0);
            crate::port::io::driver_set_timer(port, ntmo as u64);
        }
    }
}

/// Remove the first timer running `timeout_fun`.
// Port of erts/emulator/drivers/common/inet_drv.c:15732 (cancel_multi_timer), OTP-29.1.1.
fn cancel_multi_timer(port: &Port, inner: &mut Inner, timeout_fun: MultiTimerFunction) {
    let timer = inner.mtd.as_ref().and_then(|mtd| {
        mtd.iter()
            .find(|t| t.timeout_function == timeout_fun)
            .copied()
    });
    if let Some(timer) = timer {
        remove_multi_timer(port, inner, timer);
    }
}

/// Insert a timer before the first one expiring at or after it; a new head sets the driver
/// timer.
// Port of erts/emulator/drivers/common/inet_drv.c:15744 (add_multi_timer), OTP-29.1.1.
fn add_multi_timer(
    port: &Port,
    inner: &mut Inner,
    caller: Option<Pid>,
    timeout: u32,
    timeout_fun: MultiTimerFunction,
) -> MultiTimerData {
    let when = if timeout != 0 {
        erl_drv_monotonic_time_msec() + i64::from(timeout)
    } else {
        // Don't have to get the time for 0 msec timeouts.
        i64::MIN
    };
    let timer = MultiTimerData {
        when,
        caller,
        timeout_function: timeout_fun,
    };
    let mtd = inner.mtd.get_or_insert_with(Default::default);
    let at = mtd.iter().position(|p| p.when >= when).unwrap_or(mtd.len());
    mtd.insert(at, timer);
    if at == 0 {
        crate::port::io::driver_set_timer(port, u64::from(timeout));
    }
    timer
}

/// A multi-acceptor's timer fired: its op leaves the queue (the listener returns to
/// `INET_STATE_LISTENING` once it is empty) and it gets `{error, timeout}`.
// Port of erts/emulator/drivers/common/inet_drv.c:12593 (tcp_inet_multi_timeout), OTP-29.1.1.
fn tcp_inet_multi_timeout(handle: &Port, inner: &mut Inner, caller: Pid) -> i32 {
    let Some(op) = remove_multi_op(inner, caller) else {
        return 1;
    };
    demonitor_op(handle, &op);
    if inner.multi.is_none() {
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
fn tcp_inet_recv_timeout(handle: &Port, inner: &mut Inner) -> i32 {
    sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
    inner.inp.i_remain = 0;
    async_error_am(handle, &mut inner.inet, "timeout");
    1
}

/// The busy sender's timer fired: it gets `{error, timeout}`; with `send_timeout_close` the
/// socket closes. -1 when the port exited (the descriptor is gone).
// Port of erts/emulator/drivers/common/inet_drv.c:12458 (tcp_inet_send_timeout), OTP-29.1.1.
fn tcp_inet_send_timeout(handle: &Port, inner: &mut Inner) -> i32 {
    inner.inet.state &= !INET_F_BUSY;
    inner.busy_on_send = false;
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

#[cfg(test)]
mod layout_tests {
    #[test]
    fn reports_tcp_socket_layout() {
        eprintln!(
            "Sock={} Inner={} SockFd={} Port={} Port={}",
            std::mem::size_of::<super::Sock>(),
            std::mem::size_of::<super::Inner>(),
            std::mem::size_of::<super::SockFd>(),
            std::mem::size_of::<crate::port::Port>(),
            std::mem::size_of::<crate::drv::Port>(),
        );
        eprintln!(
            "PacketState={} InetDescriptor={} Option<SockFd>={} Option<RefcBinary>={} \
             {} Inner={}",
            std::mem::size_of::<super::PacketState>(),
            std::mem::size_of::<super::InetDescriptor>(),
            std::mem::size_of::<Option<super::SockFd>>(),
            std::mem::size_of::<Option<arinsal_term::RefcBinary>>(),
            crate::port::layout_sizes().join(" "),
            std::mem::size_of::<super::Inner>(),
        );
    }
}
