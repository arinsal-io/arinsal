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
use crate::drv::{ControlBytes, ControlReply, ErlIOVec, NativeDriver, Port, layout};
use arinsal_packet::{
    HttpAtom, PacketCallbacks, PacketHttpUri, PacketOptions, PacketState, PacketType, UriType,
    packet_get_body, packet_get_length, packet_parse,
};
use arinsal_term::Term;
use std::collections::VecDeque;

#[cfg(target_os = "linux")]
use std::os::fd::IntoRawFd;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

// Port of inet_drv.c ERTS_INET_DRV_CONTROL_MAGIC_NUMBER, OTP-29.1.1.
// g_inet_udp
pub(crate) const MAGIC: i64 = 0x03f1_a300;
const INFINITY: u32 = 0xffff_ffff;
const TCP_MAX_PACKET: i32 = 0x400_0000;

// Port of erts/emulator/drivers/common/inet_drv.c:853-866 (tcp_add_flags bits), OTP-29.1.1.
/// Close sent (active mode only).
const TCP_ADDF_CLOSE_SENT: u16 = 2;
/// If receive fails, report `{error, closed}` (passive mode).
const TCP_ADDF_DELAYED_CLOSE_RECV: u16 = 4;
/// If send fails, report `{error, closed}` (passive mode).
const TCP_ADDF_DELAYED_CLOSE_SEND: u16 = 8;
/// An ECONNRESET error occurred on send or shutdown.
const TCP_ADDF_DELAYED_ECONNRESET: u16 = 128;
/// Discard driver queue on port close.
const TCP_ADDF_LINGER_ZERO: u16 = 512;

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
const OPT_RAW: u8 = 34;
const OPT_SEND_TIMEOUT_CLOSE: u8 = 35;
const OPT_MSGQ_HIGH: u8 = 36;
const OPT_MSGQ_LOW: u8 = 37;
const OPT_NETNS: u8 = 38;
const OPT_SHOW_ECONNRESET: u8 = 39;
const OPT_LINE: u8 = 40;
const OPT_TCLASS: u8 = 41;
const OPT_BIND_TO_DEVICE: u8 = 42;
const OPT_RECVTOS: u8 = 43;
const OPT_RECVTCLASS: u8 = 44;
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

const IFOPT_ADDR: u8 = 1;
const IFOPT_BROADADDR: u8 = 2;
const IFOPT_DSTADDR: u8 = 3;
const IFOPT_NETMASK: u8 = 5;
const IFOPT_FLAGS: u8 = 6;
const IFOPT_HWADDR: u8 = 7;

const IFF_UP: i32 = 0x0001;
const IFF_BROADCAST: i32 = 0x0002;
const IFF_LOOPBACK: i32 = 0x0004;
const IFF_POINTTOPOINT: i32 = 0x0008;
const IFF_RUNNING: i32 = 0x0010;
const IFF_MULTICAST: i32 = 0x0020;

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
/// Port of erts/emulator/drivers/common/inet_drv.c (`tcp_inet_driver_entry`), OTP-29.1.1.
pub(crate) static TCP_INET_DRIVER_ENTRY: crate::drv::NativeEntry = crate::drv::NativeEntry {
    name: "tcp_inet",
    flags: DRIVER_FLAGS,
    init: None,
    driver: &TcpInet,
};

/// `inet_driver_entry`: the dummy `inet` driver of `driver_tab`. Its `init` adds the TCP
/// and UDP drivers and then removes the dummy.
// Port of erts/emulator/drivers/common/inet_drv.c:1636-1661 (inet_driver_entry), OTP-29.1.1.
pub(crate) static INET_DRIVER_ENTRY: crate::drv::NativeEntry = crate::drv::NativeEntry {
    name: "inet",
    flags: 0,
    init: Some(inet_init),
    driver: &Inet,
};

/// The callbacks of `inet_driver_entry`: none.
struct Inet;

impl crate::drv::NativeDriver for Inet {}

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
    crate::drv::io::add_driver_entry(crate::drv::DriverEntry::Native(&TCP_INET_DRIVER_ENTRY));
    crate::drv::io::add_driver_entry(crate::drv::DriverEntry::Native(
        &crate::inet_udp::UDP_INET_DRIVER_ENTRY,
    ));
    crate::drv::io::remove_driver_entry(crate::drv::DriverEntry::Native(&INET_DRIVER_ENTRY));
    0
}

/// The callbacks of `tcp_inet_driver_entry`.
struct TcpInet;

/// The `tcp_descriptor` of a port (`prt->drv_data`).
fn sock_of(port: &Port) -> Option<Arc<Sock>> {
    port.native_data::<Sock>()
}

impl NativeDriver for TcpInet {
    fn has_outputv(&self) -> bool {
        true
    }

    // Port of inet_drv.c (tcp_inet_stop).
    fn stop(&self, port: &Port) {
        if let Some(sock) = sock_of(port) {
            tcp_inet_stop(port, &mut sock.inner.borrow_mut(port));
        }
    }

    // Port of inet_drv.c:12708 (tcp_inet_flush).
    fn flush(&self, port: &Port) {
        if let Some(sock) = sock_of(port) {
            tcp_inet_flush(port, &mut sock.inner.borrow_mut(port));
        }
    }

    // Port of inet_drv.c:12657 (tcp_inet_commandv): refc binaries of the command stay referenced.
    fn outputv(&self, port: &Port, ev: &mut ErlIOVec) {
        if let Some(sock) = sock_of(port) {
            commandv(
                port,
                &mut sock.inner.borrow_mut(port),
                port.caller_data().map(Pid::from_data),
                ev,
            );
        }
    }

    // Port of inet_drv.c (tcp_inet_ctl).
    fn control(&self, port: &Port, op: u32, data: &[u8]) -> Option<ControlReply> {
        let sock = sock_of(port)?;
        let mut inner = sock.inner.borrow_mut(port);
        let reply = control(port, &mut inner, Pid::from_data(port.caller()), op, data);
        Some(ControlReply::List(reply))
    }

    // Port of inet_drv.c (tcp_inet_drv_input).
    fn ready_input(&self, port: &Port, _fd: i32) {
        if let Some(sock) = sock_of(port) {
            tcp_inet_input(port, &mut sock.inner.borrow_mut(port));
        }
    }

    // Port of inet_drv.c (tcp_inet_drv_output).
    fn ready_output(&self, port: &Port, _fd: i32) {
        if let Some(sock) = sock_of(port) {
            tcp_inet_drv_output(port, &mut sock.inner.borrow_mut(port));
        }
    }

    // Port of inet_drv.c (tcp_inet_timeout).
    fn timeout(&self, port: &Port) {
        if let Some(sock) = sock_of(port) {
            tcp_inet_timeout(port, &mut sock.inner.borrow_mut(port));
        }
    }

    // Port of inet_drv.c (inet_stop_select): the descriptor closes with its `SockFd`.
    fn stop_select(&self, _fd: i32) {}

    // Port of inet_drv.c:12732 (tcp_inet_process_exit).
    fn process_exit(&self, port: &Port, monitor: u64) {
        if let Some(sock) = sock_of(port) {
            tcp_inet_process_exit(port, &mut sock.inner.borrow_mut(port), monitor);
        }
    }
}

/// `driver_exit(desc->inet.port, err)`: the port terminates at once and its `stop`
/// (`tcp_inet_stop`) runs nested with this descriptor; the caller returns without touching
/// the descriptor again, as after `FREE(desc)` in C.
// Port of erts/emulator/beam/io.c:7230 (driver_exit) as inet_drv.c calls it, OTP-29.1.1.
fn driver_exit(port: &Port, inner: &mut Inner, err: i32) {
    lend_desc(port, inner, || port.driver_exit(err));
}

/// `driver_failure_posix(desc->inet.port, err)`: as [`driver_exit`], `stop` runs nested.
fn driver_failure_posix(port: &Port, inner: &mut Inner, err: i32) {
    lend_desc(port, inner, || port.failure_posix(err));
}

/// Run a driver API call that terminates the port with the callback's descriptor lent to
/// the nested `stop` / `flush` (one `drv_data` pointer, as in C).
fn lend_desc(port: &Port, inner: &mut Inner, f: impl FnOnce()) {
    match port.native_data::<Sock>() {
        Some(sock) => sock.inner.lend(inner, f),
        None => f(),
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

/// Install the driver state of a `tcp_inet` port (`tcp_inet_start` /
/// `tcp_inet_copy` for `driver_create_port`).
pub(crate) fn attach(port: &crate::drv::PortRef) {
    let sock = Arc::new(Sock::new(port));
    port.start_native(sock);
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
    // erl_inet_close: free_subscribers, then the socket closes.
    inner.empty_out_q_subs = None;
    inner.take_fd(Some(handle));
    inner.inet.state = INET_STATE_CLOSED;
}

/// The port is closing with output queued: discard the queue unless it is being written
/// (FD_WRITE selected), `{linger, {true, 0}}` is set or a sendfile is in progress.
// Port of erts/emulator/drivers/common/inet_drv.c:12708 (tcp_inet_flush), OTP-29.1.1.
fn tcp_inet_flush(handle: &Port, inner: &mut Inner) {
    // Discard send queue to avoid hanging port (OTP-7615).
    let discard_output = inner.event_mask & FD_WRITE == 0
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
        sock_select(handle, inner, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
        if let Some(this_op) = &inner.inet.opt {
            demonitor_op(handle, this_op);
        }
        async_error_am(handle, &mut inner.inet, "closed");
    } else if state == INET_STATE_MULTI_ACCEPTING {
        sock_select(handle, inner, FD_ACCEPT, false);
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

/// `tcp_inet_commandv`: the caller reference prefix is in `ev.iov[1]`, the packet is
/// everything after it, with refc binaries referenced (`tcp_sendv` over an `ErlIOVec`).
// Port of erts/emulator/drivers/common/inet_drv.c:12657 (tcp_inet_commandv), OTP-29.1.1.
fn commandv(handle: &Port, inner: &mut Inner, caller: Option<Pid>, ev: &mut ErlIOVec) {
    // init_caller_iov: a caller that is not an internal pid (`prt->caller = NIL` of
    // dist.c dist_port_commandv) leaves `desc->caller` and the data as they are.
    if let Some(caller) = caller {
        let Some(first) = crate::drv::mem::iovec_first_payload(ev) else {
            return;
        };
        let Some((tag, payload)) = split_caller(first) else {
            driver_failure_posix(handle, inner, libc::EINVAL);
            return;
        };
        let tag: CallerRef = tag.into();
        let start = first.len() - payload.len();
        crate::drv::mem::iovec_advance_first(ev, start);
        // init_caller_iov overwrites `desc->caller` and `desc->caller_ref`.
        inner.caller = Some(Box::new((caller, tag)));
    }
    let outcome = accept_send(handle, inner, ev);
    finish_command(handle, inner, outcome);
}

/// What a send does once `tcp_sendv` decided: reply, keep the reply pending on the busy
/// port, or fail the socket.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:12657 (tcp_inet_commandv), OTP-29.1.1:
/// `tcp_sendv` returning 0 replies `ok`; returning 1 leaves `desc->caller` set, and the reply
/// goes out when the queue drops to the low watermark or the send timer fires.
fn finish_command(handle: &Port, inner: &mut Inner, outcome: SendOutcome) {
    if let SendOutcome::Reply(error) = outcome {
        inet_reply(handle, inner, error);
    }
}

/// `{inet_reply, S, ok | {error, Reason}, CallerTag}` to `desc->caller`, which is then
/// forgotten. `caller` is the caller of the running command, whose reply goes out before
/// the callback returns, so it is not stored in the descriptor.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:2618 (inet_reply_finish), OTP-29.1.1.
fn inet_reply(handle: &Port, inner: &mut Inner, error: Option<&str>) {
    if let Some(caller) = inner.caller.take() {
        let (caller, tag) = *caller;
        inet_reply_status(handle, (caller, &tag), error);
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

enum SendOutcome {
    Reply(Option<&'static str>),
    /// `tcp_sendv` returned 1: the port is busy and the reply waits in `desc->caller`.
    Busy,
    /// `tcp_send_error` / `tcp_shutdown_error` ran (`tcp_sendv` returned -1): the socket
    /// closed, or the port exited.
    Failed,
}

// Port of erts/emulator/drivers/common/inet_drv.c:12657 (tcp_inet_commandv) and :13736-13847
// (tcp_sendv), OTP-29.1.1.
fn accept_send(handle: &Port, inner: &mut Inner, ev: &mut ErlIOVec) -> SendOutcome {
    let port = Some(handle);
    if !is_connected(&inner.inet) {
        if inner.tcp_add_flags & TCP_ADDF_DELAYED_CLOSE_SEND != 0 {
            inner.tcp_add_flags &= !TCP_ADDF_DELAYED_CLOSE_SEND;
            // With a delayed ECONNRESET the flag stays for the next receive.
            if inner.tcp_add_flags & TCP_ADDF_DELAYED_ECONNRESET != 0 {
                return SendOutcome::Reply(Some("econnreset"));
            }
            return SendOutcome::Reply(Some("closed"));
        }
        return SendOutcome::Reply(Some("enotconn"));
    }
    if inner.pending_shut != 0 {
        return tcp_shutdown_error(handle, inner, libc::EPIPE);
    }
    let len = ev.size;
    // inet_drv.c:13745-13761: TCP_PB_1/2/4 headers; htype 3 is TCP_PB_4.
    let mut hdr = [0u8; 4];
    let h_len = match inner.htype {
        1 => {
            hdr[0] = len as u8;
            1
        }
        2 => {
            hdr[..2].copy_from_slice(&(len as u16).to_be_bytes());
            2
        }
        3 => {
            hdr.copy_from_slice(&(len as u32).to_be_bytes());
            4
        }
        _ => 0,
    };
    output_count(inner, len + h_len);
    crate::drv::mem::iovec_with_header(ev, &hdr[..h_len], |ev| {
        let sz = handle.sizeq();
        if inner.sendfile.is_some() || sz > 0 {
            // Port of inet_drv.c:13773-13793, OTP-29.1.1: queue behind pending output, and
            // behind the file while a sendfile (TCP_ADDF_SENDFILE) is in progress; busy at `high`.
            handle.driver_enqv(ev, 0, false);
            if sz + ev.size >= inner.high.max(0) as usize {
                if inner.send_timeout == 0 {
                    return SendOutcome::Reply(Some("timeout"));
                }
                // INET_F_BUSY marks the sender for the low watermark.
                inner.inet.state |= INET_F_BUSY;
                if let Some(port) = port {
                    port.set_busy_port(true);
                }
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
                return SendOutcome::Busy;
            }
            return SendOutcome::Reply(None);
        }
        if h_len == 0 && len == 0 {
            return SendOutcome::Reply(None);
        }
        if inner.delay_send {
            // inet_drv.c:13810-13814: queue; add_multi_timer(.., 0, tcp_inet_delay_send)
            // runs tcp_inet_output.
            handle.driver_enqv(ev, 0, false);
            add_multi_timer(handle, inner, None, 0, MultiTimerFunction::DelaySend);
            return SendOutcome::Reply(None);
        }
        let Some(fd) = inner.fd.as_ref().map(AsRawFd::as_raw_fd) else {
            return SendOutcome::Reply(Some("enotconn"));
        };
        // inet_drv.c:13815-13844: one sock_sendv of header and payload, then queue
        // whatever was not written (driver_enqv with skip = bytes sent).
        let iov = crate::drv::mem::iovec_send_slice(ev, max_vsize());
        let n = sock_sendv(fd, iov);
        let n = if n < 0 {
            let err = last_errno();
            if err != libc::EAGAIN && err != libc::EWOULDBLOCK && err != libc::EINTR {
                return tcp_send_error(handle, inner, err);
            }
            0
        } else {
            n as usize
        };
        if n == ev.size {
            return SendOutcome::Reply(None);
        }
        handle.driver_enqv(ev, n, false);
        sock_select(handle, inner, FD_WRITE | FD_CLOSE, true);
        SendOutcome::Reply(None)
    })
}

/// An EPIPE that is not the result of our own shutdown(write) is a reset by the peer.
// Port of erts/emulator/drivers/common/inet_drv.c:13690 (tcp_send_error), OTP-29.1.1.
fn tcp_send_error(handle: &Port, inner: &mut Inner, err: i32) -> SendOutcome {
    let err = if err == libc::EPIPE && !inner.shutdown_wr_done {
        libc::ECONNRESET
    } else {
        err
    };
    tcp_send_or_shutdown_error(handle, inner, err)
}

// Port of erts/emulator/drivers/common/inet_drv.c:13722 (tcp_shutdown_error), OTP-29.1.1.
fn tcp_shutdown_error(handle: &Port, inner: &mut Inner, err: i32) -> SendOutcome {
    tcp_send_or_shutdown_error(handle, inner, err)
}

/// A failed send or shutdown: an active socket reports `tcp_closed` (after `tcp_error` with
/// show_econnreset) and replies; a passive one closes and leaves `{error, closed}` (or
/// `econnreset`) for the next send or receive. `caller` is the running command's
/// `desc->caller` (`init_caller`), else the busy sender's.
// Port of erts/emulator/drivers/common/inet_drv.c:13613 (tcp_send_or_shutdown_error),
// OTP-29.1.1.
fn tcp_send_or_shutdown_error(handle: &Port, inner: &mut Inner, err: i32) -> SendOutcome {
    let show_econnreset = err == libc::ECONNRESET && inner.show_econnreset;
    // If the port is busy, we must do some clean-up before proceeding.
    if is_busy(&inner.inet) {
        cancel_send_timer(handle, inner);
        inner.inet.state &= !INET_F_BUSY;
        handle.set_busy_port(false);
    }
    if active_is(&inner.active) {
        let err_atom = if show_econnreset {
            tcp_error_message(handle, errno_name(err));
            errno_name(err)
        } else {
            "closed"
        };
        tcp_closed_message(handle, inner);
        if inner.sendfile.is_none() {
            inet_reply_error_am(handle, inner, err_atom);
        }
        if inner.exit_on_close {
            driver_exit(handle, inner, 0);
        } else {
            tcp_desc_close(handle, inner);
        }
    } else {
        // tcp_close_check: a connected socket has no accept to fail.
        if inner.caller.is_none() {
            // No blocking send op to reply to right now: the next send returns
            // {error, closed} rather than {error, enotconn}.
            inner.tcp_add_flags |= TCP_ADDF_DELAYED_CLOSE_SEND;
        } else if inner.sendfile.is_none() {
            let reason = if show_econnreset {
                errno_name(err)
            } else {
                "closed"
            };
            inet_reply_error_am(handle, inner, reason);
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
    SendOutcome::Failed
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
        REQ_GETFD => getfd(inner).into(),
        REQ_CLOSE => {
            // Port of inet_drv.c:12259 (INET_REQ_CLOSE: tcp_close_check, tcp_desc_close),
            // OTP-29.1.1.
            tcp_close_check(handle, inner);
            tcp_desc_close(handle, inner);
            ok_small()
        }
        REQ_BIND => bind_socket(inner, data).into(),
        REQ_LISTEN => listen_socket(inner, data).into(),
        REQ_CONNECT => connect_socket(handle, inner, data).into(),
        REQ_ACCEPT => accept_socket(handle, inner, caller, data).into(),
        REQ_NAME => sockname(inner).into(),
        REQ_PEER => peername(inner).into(),
        REQ_SETOPTS => setopts_req(handle, inner, data),
        REQ_GETOPTS => getopts(inner, data).into(),
        REQ_GETSTAT => getstat(handle, inner, data).into(),
        REQ_GETIFLIST | REQ_IFGET | REQ_GETIFADDRS => {
            interface_control(cmd, data, is_open(&inner.inet))
                .unwrap_or_else(|| err_bytes("exbadport"))
                .into()
        }
        REQ_GETSERVBYNAME | REQ_GETSERVBYPORT => interface_control(cmd, data, true)
            .unwrap_or_else(|| err_bytes("exbadport"))
            .into(),
        REQ_SUBSCRIBE => subscribe(handle, inner, caller, data).into(),
        REQ_GETTYPE => gettype(inner).into(),
        REQ_GETSTATUS => getstatus(inner).into(),
        TCP_REQ_RECV => recv_req(handle, inner, data).into(),
        TCP_REQ_UNRECV => unrecv_req(handle, inner, data),
        TCP_REQ_SHUTDOWN => shutdown_sock(handle, inner, data).into(),
        TCP_REQ_SENDFILE => sendfile_req(handle, inner, data).into(),
        _ => err_bytes("exbadport").into(),
    }
}

/// `INET_REQ_SETOPTS`: `inet_set_opts`, then by its result `tcp_deliver(desc, 0)` (1) or
/// `tcp_recv(desc, 0)` and the read selection (2).
// Port of erts/emulator/drivers/common/inet_drv.c:12117-12142 (INET_REQ_SETOPTS),
// OTP-29.1.1.
fn setopts_req(handle: &Port, inner: &mut Inner, data: &[u8]) -> ControlBytes {
    let (reply, action) = setopts(handle, inner, data);
    match action {
        SetoptsAction::None | SetoptsAction::Exited => {}
        SetoptsAction::Deliver => {
            tcp_deliver(handle, inner, 0);
        }
        SetoptsAction::Recv => {
            if tcp_recv(handle, inner, 0) >= 0 && active_is(&inner.active) {
                sock_select(handle, inner, FD_READ | FD_CLOSE, true);
            }
        }
    }
    reply
}

// Port of erts/emulator/drivers/common/inet_drv.c:11067-11100,
// OTP-29.1.1. Both TCP and UDP inet ports handle these interface requests.
pub(crate) fn interface_control(cmd: i64, data: &[u8], open: bool) -> Option<Vec<u8>> {
    let reply = match cmd {
        REQ_GETIFLIST if open => getiflist(),
        REQ_IFGET if open => ifget(data),
        REQ_GETIFADDRS if open => getifaddrs_reply(),
        REQ_GETIFLIST | REQ_IFGET | REQ_GETIFADDRS => err_bytes("exbadport"),
        REQ_GETSERVBYNAME => servbyname_req(data),
        REQ_GETSERVBYPORT => servbyport_req(data),
        _ => return None,
    };
    Some(reply)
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

fn open_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:11961 (INET_REQ_OPEN), OTP-29.1.1.
    if data.len() != 3 {
        return err_bytes("einval");
    }
    let domain = match data[0] {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        _ => return err_bytes("eafnosupport"),
    };
    if data[1] != 1 {
        return err_bytes("einval");
    }
    if data[2] != 0 && data[2] != 1 {
        return err_bytes("eprotonosupport");
    }
    // Port of erts/emulator/drivers/common/inet_drv.c:5130 (inet_ctl_open), OTP-29.1.1.
    if inner.inet.state != INET_STATE_CLOSED {
        return err_bytes("exbadseq");
    }
    let fd = match open_inet_socket(
        domain,
        libc::SOCK_STREAM,
        0,
        inner.netns.as_ref().map(|ns| ns.as_slice()),
    ) {
        Ok(fd) => fd,
        Err(error) => return err_bytes(errno_name(error)),
    };
    set_nonblock(fd.as_raw_fd());
    set_nosigpipe(fd.as_raw_fd());
    inner.fd = Some(SockFd::new(fd));
    inner.domain = domain;
    inner.family_code = data[0];
    inner.inet.state = INET_STATE_OPEN;
    apply_saved(inner);
    ok_bytes(&[])
}

fn fdopen_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_ctl_fdopen and tcp_inet_ctl INET_REQ_FDOPEN, OTP-29.1.1.
    if (data.len() != 6 && data.len() < 10) || inner.fd.is_some() {
        return err_bytes("einval");
    }
    let domain = match data[0] {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        _ => return err_bytes("eafnosupport"),
    };
    if data[1] != 1 {
        return err_bytes("einval");
    }
    let raw_fd = i32::from_be_bytes(data[2..6].try_into().unwrap());
    if raw_fd < 0 {
        return err_bytes("einval");
    }
    let bound = data.len() == 6 || i32::from_be_bytes(data[6..10].try_into().unwrap()) != 0;
    let fd = match crate::port::duplicate_fd(raw_fd) {
        Ok(fd) => fd,
        Err(error) => return err_bytes(errno_name(error.raw_os_error().unwrap_or(libc::EINVAL))),
    };
    if bound {
        let addr = match rustix::net::getsockname(&fd) {
            Ok(addr) => addr,
            Err(error) => return err_bytes(errno_name(error.raw_os_error())),
        };
        if addr.address_family() != rustix::net::AddressFamily::from_raw(domain as _) {
            return err_bytes("einval");
        }
    }
    let connected = rustix::net::getpeername(&fd).is_ok();
    set_nonblock(fd.as_raw_fd());
    set_nosigpipe(fd.as_raw_fd());
    inner.fd = Some(SockFd::new(fd));
    // Port of inet_drv.c:5269 (inet_fdopen, `prebound`): the port selects on the descriptor
    // number it was given, so a later port on it steals the selection from the earlier one.
    if let Some(fd) = inner.fd.as_mut() {
        fd.select_fd = raw_fd;
    }
    inner.domain = domain;
    inner.family_code = data[0];
    inner.inet.state = if connected {
        INET_STATE_CONNECTED
    } else {
        INET_STATE_OPEN
    };
    ok_bytes(&[])
}

fn getfd(inner: &Inner) -> Vec<u8> {
    // Port of inet_ctl INET_REQ_GETFD, OTP-29.1.1.
    let Some(fd) = inner.fd.as_ref() else {
        return err_bytes("einval");
    };
    // `select_fd` is the number the socket was opened with: the caller's for `{fd, Fd}`.
    let raw = fd.select_fd;
    ok_bytes(&(raw as u32).to_be_bytes())
}

fn bind_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c inet_ctl INET_REQ_BIND, OTP-29.1.1.
    if inner.fd.is_none() {
        return err_bytes("exbadport");
    }
    let dest = match parse_dest(inner.domain, data) {
        Ok(dest) => dest,
        Err(reason) => return err_bytes(reason),
    };
    let fd = inner.fd.as_ref().unwrap().as_raw_fd();
    let rc = dest.call(|ptr, len| {
        // SAFETY: ptr/len is the sockaddr this driver built; fd is its socket.
        unsafe { libc::bind(fd, ptr, len) }
    });
    if rc < 0 {
        return err_bytes(errno_name(last_errno()));
    }
    // INET_REQ_BIND leaves desc->state as it is (INET_F_BOUND is gone).
    // Port of inet_drv.c:11444 (inet_address_port; AF_UNIX yields 0), OTP-29.1.1.
    if inner.domain == libc::AF_UNIX {
        return ok_bytes(&[0, 0]);
    }
    // Port of prim_inet.erl:309 (do_bind expects the bound port), OTP-29.1.1.
    match name_of(inner, true) {
        Ok(bytes) if bytes.len() >= 3 => ok_bytes(&bytes[1..3]),
        Ok(_) => err_bytes("einval"),
        Err(reason) => err_bytes(reason),
    }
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
    let fd = inner.fd.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    // SAFETY: fd is the socket this descriptor owns.
    let rc = unsafe { libc::listen(fd, backlog) };
    if rc < 0 {
        return err_bytes(errno_name(last_errno()));
    }
    inner.inet.state = INET_STATE_LISTENING;
    inner.backlog = backlog;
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
    let dest = match parse_dest(inner.domain, &data[4..]) {
        Ok(dest) => dest,
        Err(reason) => return err_bytes(reason),
    };
    let fd = inner.fd.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let rc = dest.call(|ptr, len| {
        // SAFETY: ptr/len is the sockaddr this driver built; fd is its socket.
        unsafe { libc::connect(fd, ptr, len) }
    });
    if rc == 0 {
        inner.inet.state = INET_STATE_CONNECTED;
        if active_is(&inner.active) {
            sock_select(handle, inner, FD_READ | FD_CLOSE, true);
        }
        return ok_bytes(&[]);
    }
    let err = last_errno();
    // Port of inet_drv.c:12098-12114 (EINPROGRESS → sock_select FD_CONNECT and
    // driver_set_timer), OTP-29.1.1. Completion is tcp_inet_output when the
    // poll set reports the socket writable, not a wait inside this call.
    if err == libc::EINPROGRESS || err == libc::EAGAIN || err == libc::EWOULDBLOCK {
        sock_select(handle, inner, FD_CONNECT, true);
        inner.inet.state = INET_STATE_CONNECTING;
        if timeout != INFINITY {
            handle.set_timer(i64::from(timeout));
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
                    let time_left = handle.read_timer();
                    handle.cancel_timer();
                    let time_left = if time_left <= 0 { 1 } else { time_left };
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
                sock_select(handle, inner, FD_ACCEPT, true);
                if timeout != INFINITY {
                    handle.set_timer(i64::from(timeout));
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
            sock_select(handle, inner, FD_ACCEPT, false);
            // Restore state.
            inner.inet.state = INET_STATE_LISTENING;
        }
    } else if state & INET_STATE_ACCEPTING == INET_STATE_ACCEPTING {
        deq_async(&mut inner.inet);
        handle.cancel_timer();
        sock_select(handle, inner, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
    }
}

/// `sock_accept` on the listening socket, the accepted socket non-blocking.
fn sock_accept(inner: &Inner) -> Result<OwnedFd, i32> {
    let listening = inner.fd.as_ref().ok_or(libc::EBADF)?;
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
        let fd = fd.take().expect("accepted descriptor");
        // `active` is not copied here; prim_inet:accept_opts sets it afterwards.
        let born = Inner {
            fd: Some(SockFd::new(fd)),
            domain: inner.domain,
            family_code: inner.family_code,
            inet: InetDescriptor {
                state: INET_STATE_CONNECTED,
                ..InetDescriptor::default()
            },
            binary: inner.binary,
            htype: inner.htype,
            header: inner.header,
            buffer: inner.buffer,
            buffer_set: inner.buffer_set,
            deliver: inner.deliver,
            exit_on_close: inner.exit_on_close,
            packet_size: inner.packet_size,
            read_ahead: inner.read_ahead,
            high: inner.high,
            low: inner.low,
            msgq_high: inner.msgq_high,
            msgq_low: inner.msgq_low,
            send_timeout: inner.send_timeout,
            send_timeout_close: inner.send_timeout_close,
            show_econnreset: inner.show_econnreset,
            tcp_add_flags: inner.tcp_add_flags & TCP_ADDF_LINGER_ZERO,
            ..Inner::default()
        };
        let sock = Arc::new(Sock::with_inner(port, born));
        port.start_native(sock);
    });
    created.map(|port| port.id()).ok_or(())
}

fn sockname(inner: &Inner) -> Vec<u8> {
    // Port of inet_drv.c:4890 (inet_get_address), OTP-29.1.1.
    match name_of(inner, true) {
        Ok(bytes) => ok_bytes(&bytes),
        Err(reason) => err_bytes(reason),
    }
}

fn peername(inner: &Inner) -> Vec<u8> {
    // inet_ctl INET_REQ_PEER: `!(desc->state & INET_F_ACTIVE)`.
    if inner.inet.state & INET_F_ACTIVE == 0 {
        return err_bytes("enotconn");
    }
    match name_of(inner, false) {
        Ok(bytes) => ok_bytes(&bytes),
        Err(reason) => err_bytes(reason),
    }
}

fn name_of(inner: &Inner, local: bool) -> Result<Vec<u8>, &'static str> {
    let Some(fd) = inner.fd.as_ref() else {
        return Err("einval");
    };
    let fd = fd.as_raw_fd();
    let mut storage: libc::sockaddr_storage = zeroed();
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: fd is a socket this driver owns; storage is a sockaddr buffer.
    let rc = unsafe {
        if local {
            libc::getsockname(
                fd,
                (&mut storage as *mut libc::sockaddr_storage).cast(),
                &mut len,
            )
        } else {
            libc::getpeername(
                fd,
                (&mut storage as *mut libc::sockaddr_storage).cast(),
                &mut len,
            )
        }
    };
    if rc < 0 {
        return Err(errno_name(last_errno()));
    }
    encode_addr(&storage).ok_or("einval")
}

fn encode_addr(storage: &libc::sockaddr_storage) -> Option<Vec<u8>> {
    // SAFETY: family discriminates the active member of this storage.
    unsafe {
        if storage.ss_family as i32 == libc::AF_INET {
            let addr = &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>();
            let port = u16::from_be(addr.sin_port);
            let ip = addr.sin_addr.s_addr.to_ne_bytes();
            let mut out = vec![AF_INET_CODE];
            out.extend_from_slice(&port.to_be_bytes());
            out.extend_from_slice(&ip);
            Some(out)
        } else if storage.ss_family as i32 == libc::AF_INET6 {
            let addr = &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>();
            let port = u16::from_be(addr.sin6_port);
            let mut out = vec![AF_INET6_CODE];
            out.extend_from_slice(&port.to_be_bytes());
            out.extend_from_slice(&addr.sin6_addr.s6_addr);
            Some(out)
        } else if storage.ss_family as i32 == libc::AF_UNIX {
            // Port of inet_drv.c:4916 (inet_get_address AF_UNIX), OTP-29.1.1.
            let addr = &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_un>();
            let path = addr.sun_path;
            let mut n = 0;
            while n < path.len() && path[n] != 0 {
                n += 1;
            }
            let mut out = vec![AF_LOCAL_CODE, n as u8];
            out.extend(path[..n].iter().map(|c| c.to_ne_bytes()[0]));
            Some(out)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
/// What `inet_set_opts` returned to `INET_REQ_SETOPTS`.
enum SetoptsAction {
    None,
    Deliver,
    Recv,
    /// 0 after `driver_exit`: the descriptor is gone.
    Exited,
}

fn setopts(handle: &Port, inner: &mut Inner, data: &[u8]) -> (ControlBytes, SetoptsAction) {
    // Port of inet_drv.c:6871, 7950-7980 (inet_set_opts), OTP-29.1.1.
    let port = Some(handle);
    let old_active = inner.active_value;
    let old_was_active = active_is(&inner.active);
    let old_htype = inner.htype;
    let mut i = 0;
    while i < data.len() {
        let code = data[i];
        i += 1;
        if i + 4 > data.len() {
            return (err_small("einval"), SetoptsAction::None);
        }
        let val = i32::from_be_bytes(data[i..i + 4].try_into().unwrap());
        i += 4;
        if !apply_opt(port, inner, code, val, data, &mut i) {
            return (err_small("einval"), SetoptsAction::None);
        }
        // Port of inet_drv.c:7001 (INET_LOPT_ACTIVE on a closed stream socket): the close
        // (and a delayed reset) is reported once the socket turns active.
        if code == OPT_ACTIVE
            && active_is(&inner.active)
            && inner.inet.state == INET_STATE_CLOSED
            && let Some(port) = port
        {
            if inner.tcp_add_flags & TCP_ADDF_DELAYED_ECONNRESET != 0 {
                inner.tcp_add_flags &= !TCP_ADDF_DELAYED_ECONNRESET;
                tcp_error_message(port, "econnreset");
            }
            tcp_closed_message(port, inner);
            if inner.exit_on_close {
                driver_exit(handle, inner, 0);
                // Give up on this socket, descriptor lost.
                return (ok_small(), SetoptsAction::Exited);
            }
            desc_close_read(port, inner);
        }
    }
    let action = if !is_connected(&inner.inet) {
        SetoptsAction::None
    } else if !old_was_active && matches!(inner.active_value, 2 | 3) && inner.htype == old_htype {
        SetoptsAction::Recv
    } else if inner.active_value != old_active {
        if let Some(port) = port {
            let on = active_is(&inner.active);
            sock_select(port, inner, FD_READ | FD_CLOSE, on);
        }
        if active_is(&inner.active) && !old_was_active {
            SetoptsAction::Deliver
        } else {
            SetoptsAction::None
        }
    } else if active_is(&inner.active) && inner.htype != old_htype {
        SetoptsAction::Deliver
    } else {
        SetoptsAction::None
    };
    (ok_small(), action)
}

fn apply_opt(
    port: Option<&Port>,
    inner: &mut Inner,
    code: u8,
    val: i32,
    data: &[u8],
    i: &mut usize,
) -> bool {
    match code {
        OPT_REUSEADDR => {
            inner.reuseaddr = val != 0;
            sock_bool(inner, libc::SOL_SOCKET, libc::SO_REUSEADDR, val != 0);
        }
        OPT_KEEPALIVE => {
            inner.keepalive = val != 0;
            sock_bool(inner, libc::SOL_SOCKET, libc::SO_KEEPALIVE, val != 0);
        }
        OPT_LINGER => {
            if *i + 4 > data.len() {
                return false;
            }
            let secs = i32::from_be_bytes(data[*i..*i + 4].try_into().unwrap());
            *i += 4;
            inner.linger_on = val != 0;
            inner.linger_secs = secs;
            sock_linger(inner);
            // inet_drv.c:7379-7385 (inet_set_opts, INET_OPT_LINGER on a TCP socket).
            if val != 0 && secs == 0 {
                inner.tcp_add_flags |= TCP_ADDF_LINGER_ZERO;
            } else {
                inner.tcp_add_flags &= !TCP_ADDF_LINGER_ZERO;
            }
        }
        OPT_SNDBUF => {
            inner.sndbuf = Some(val);
            sock_int(inner, libc::SOL_SOCKET, libc::SO_SNDBUF, val);
        }
        OPT_RCVBUF => {
            // Port of inet_drv.c:7321 (raise buffer when it was not set explicitly).
            inner.recbuf = Some(val);
            if !inner.buffer_set && val > inner.buffer {
                inner.buffer = val;
            }
            sock_int(inner, libc::SOL_SOCKET, libc::SO_RCVBUF, val);
        }
        // SO_PRIORITY is absent on macOS: inet_drv.c:7398 ignores the set.
        #[cfg(not(target_os = "linux"))]
        OPT_PRIORITY => {}
        #[cfg(target_os = "linux")]
        OPT_PRIORITY => {
            if !sock_set(inner, libc::SOL_SOCKET, libc::SO_PRIORITY, val, true) {
                return false;
            }
        }
        // Port of inet_drv.c (TCP_OPT_KEEPCNT .. USER_TIMEOUT, `#if defined(TCP_KEEPCNT)` etc.).
        #[cfg(target_os = "linux")]
        OPT_KEEPCNT => sock_int(inner, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, val),
        #[cfg(target_os = "linux")]
        OPT_KEEPIDLE => sock_int(inner, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, val),
        #[cfg(target_os = "linux")]
        OPT_KEEPINTVL => sock_int(inner, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, val),
        #[cfg(target_os = "linux")]
        OPT_USER_TIMEOUT => sock_int(inner, libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, val),
        OPT_DONTROUTE => sock_bool(inner, libc::SOL_SOCKET, libc::SO_DONTROUTE, val != 0),
        OPT_BROADCAST => sock_bool(inner, libc::SOL_SOCKET, libc::SO_BROADCAST, val != 0),
        OPT_OOBINLINE => sock_bool(inner, libc::SOL_SOCKET, libc::SO_OOBINLINE, val != 0),
        OPT_TOS => {
            inner.tos = val;
            if !sock_set(inner, libc::IPPROTO_IP, libc::IP_TOS, val, true) {
                return false;
            }
        }
        OPT_TCLASS => {
            inner.tclass = val;
            if !sock_set(inner, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, val, true) {
                return false;
            }
        }
        OPT_NODELAY => {
            inner.nodelay = val != 0;
            sock_bool(inner, libc::IPPROTO_TCP, libc::TCP_NODELAY, val != 0);
        }
        // TCP_NOPUSH is not wired on Darwin (inet_drv.c:1103). Set is a no-op.
        #[cfg(not(target_os = "linux"))]
        OPT_NOPUSH => {}
        // INET_TCP_NOPUSH is TCP_CORK on Linux.
        #[cfg(target_os = "linux")]
        OPT_NOPUSH => sock_bool(inner, libc::IPPROTO_TCP, libc::TCP_CORK, val != 0),
        OPT_BUFFER => {
            // Port of inet_drv.c:6963 (bufsz floored at INET_BUFFER_MIN).
            inner.buffer = val.max(1);
            inner.buffer_set = true;
        }
        OPT_HEADER => inner.header = val,
        OPT_ACTIVE => {
            // Port of inet_drv.c:6968 (any integer is stored; only 3 is {active,N}).
            inner.active_value = val;
            if val == 3 {
                if *i + 2 > data.len() {
                    return false;
                }
                let n = i16::from_be_bytes([data[*i], data[*i + 1]]);
                *i += 2;
                let sum = i32::from(inner.active_count) + i32::from(n);
                if sum > i32::from(i16::MAX) || sum < i32::from(i16::MIN) {
                    return false;
                }
                let mut count = sum as i16;
                if count < 0 {
                    count = 0;
                }
                inner.active_count = count;
                if count == 0 {
                    inner.active = Active::Passive;
                    inner.active_value = 0;
                    if let Some(port) = port {
                        packet_passive_message(port, am().tcp_passive);
                    }
                } else {
                    inner.active = Active::Multi;
                }
            } else {
                inner.active_count = 0;
                inner.active = if val == 0 {
                    Active::Passive
                } else if val == 2 {
                    Active::Once
                } else {
                    Active::True
                };
            }
        }
        OPT_PACKET => inner.htype = val,
        OPT_MODE => inner.binary = val == 1,
        OPT_DELIVER => inner.deliver = val,
        OPT_EXIT => inner.exit_on_close = val != 0,
        OPT_HIGH => {
            let val = val.max(0);
            if inner.low > val {
                inner.low = val;
            }
            inner.high = val;
        }
        OPT_LOW => {
            let val = val.max(0);
            if inner.high < val {
                inner.high = val;
            }
            inner.low = val;
        }
        OPT_MSGQ_HIGH | OPT_MSGQ_LOW => {
            // Port of inet_drv.c:7071 (ERL_DRV_BUSY_MSGQ_LIM_MIN/MAX).
            if val < 1 {
                return false;
            }
            if code == OPT_MSGQ_HIGH {
                if inner.msgq_low > val {
                    inner.msgq_low = val;
                }
                inner.msgq_high = val;
            } else {
                if inner.msgq_high < val {
                    inner.msgq_high = val;
                }
                inner.msgq_low = val;
            }
            apply_msgq_limits(port, inner);
        }
        OPT_SEND_TIMEOUT => inner.send_timeout = val,
        OPT_SEND_TIMEOUT_CLOSE => inner.send_timeout_close = val != 0,
        OPT_DELAY_SEND => inner.delay_send = val != 0,
        OPT_PACKET_SIZE => inner.packet_size = val as u32,
        // Port of inet_drv.c:7184 (INET_LOPT_TCP_READ_AHEAD), OTP-29.1.1.
        OPT_READ_AHEAD => inner.read_ahead = val != 0,
        OPT_SHOW_ECONNRESET => inner.show_econnreset = val != 0,
        OPT_LINE => inner.delimiter = val as u8,
        OPT_RECVTOS => {
            inner.recvtos = val != 0;
            if !sock_set(inner, libc::IPPROTO_IP, libc::IP_RECVTOS, val, true) {
                return false;
            }
        }
        // Port of inet_drv.c:7466-7478 (INET_OPT_RECVTCLASS), OTP-29.1.1.
        OPT_RECVTCLASS => {
            inner.recvtclass = val != 0;
            if !sock_set(inner, libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS, val, true) {
                return false;
            }
        }
        OPT_TTL => {
            inner.ttl = val;
            if !sock_set(inner, libc::IPPROTO_IP, libc::IP_TTL, val, true) {
                return false;
            }
        }
        OPT_RECVTTL => {
            inner.recvttl = val != 0;
            if !sock_set(inner, libc::IPPROTO_IP, libc::IP_RECVTTL, val, true) {
                return false;
            }
        }
        OPT_REUSEPORT => {
            inner.reuseport = val != 0;
            sock_bool(inner, libc::SOL_SOCKET, libc::SO_REUSEPORT, val != 0);
        }
        // SO_REUSEPORT_LB is absent on macOS: inet_drv.c:7234 ignores the set.
        #[cfg(not(target_os = "linux"))]
        OPT_REUSEPORT_LB => {}
        // SO_REUSEPORT is load balancing on Linux.
        #[cfg(target_os = "linux")]
        OPT_REUSEPORT_LB => sock_bool(inner, libc::SOL_SOCKET, libc::SO_REUSEPORT, val != 0),
        OPT_V6ONLY => {
            inner.v6only = val != 0;
            if !sock_set(
                inner,
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                i32::from(val != 0),
                true,
            ) {
                return false;
            }
        }
        OPT_NETNS => {
            // Port of inet_drv.c:7151 (INET_LOPT_NETNS, `HAVE_SETNS`), OTP-29.1.1.
            // Linux OTP 29.1.1 defines HAVE_SETNS; Darwin does not, so the option is EINVAL.
            #[cfg(target_os = "linux")]
            {
                if val < 0 || *i + val as usize > data.len() {
                    return false;
                }
                inner.netns = Some(Box::new(data[*i..*i + val as usize].to_vec()));
                *i += val as usize;
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (val, data, i);
                return false;
            }
        }
        #[cfg(have_so_bindtodevice)]
        OPT_BIND_TO_DEVICE => {
            // Port of inet_drv.c:7848 (SO_BINDTODEVICE), OTP-29.1.1.
            if val < 0 || val as usize > libc::IFNAMSIZ || *i + val as usize > data.len() {
                return false;
            }
            let name = data[*i..*i + val as usize].to_vec();
            *i += val as usize;
            if !set_bind_device(inner, &name) {
                return false;
            }
        }
        OPT_RAW => {
            if *i + 8 > data.len() {
                return false;
            }
            let opt = i32::from_be_bytes(data[*i..*i + 4].try_into().unwrap());
            *i += 4;
            let size = i32::from_be_bytes(data[*i..*i + 4].try_into().unwrap());
            *i += 4;
            if size < 0 || *i + size as usize > data.len() {
                return false;
            }
            let bytes = &data[*i..*i + size as usize];
            *i += size as usize;
            if !sock_set_raw(inner, val, opt, bytes) {
                return false;
            }
        }
        OPT_DEBUG => inner.debug = val != 0,
        // Port of inet_drv.c (inet_set_opts): Windows only / SCTP only, ignored elsewhere.
        OPT_EXCLUSIVEADDRUSE | OPT_NON_BLOCK_SEND => {}
        _ => return false,
    }
    true
}

fn getopts(inner: &Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:9071 (inet_fill_opts), OTP-29.1.1.
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let code = data[i];
        i += 1;
        if !push_opt(inner, code, data, &mut i, &mut out) {
            return err_bytes("einval");
        }
    }
    ok_bytes(&out)
}

fn push_opt(inner: &Inner, code: u8, data: &[u8], i: &mut usize, out: &mut Vec<u8>) -> bool {
    let write_i32 = |out: &mut Vec<u8>, value: i32| {
        out.push(code);
        put_i32(out, value);
    };
    match code {
        OPT_REUSEADDR => write_i32(
            out,
            i32::from(sock_get_bool(
                inner,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                inner.reuseaddr,
            )),
        ),
        OPT_KEEPALIVE => write_i32(
            out,
            i32::from(sock_get_bool(
                inner,
                libc::SOL_SOCKET,
                libc::SO_KEEPALIVE,
                inner.keepalive,
            )),
        ),
        OPT_LINGER => {
            let (on, secs) = sock_get_linger(inner);
            out.push(code);
            put_i32(out, i32::from(on));
            put_i32(out, secs);
        }
        OPT_SNDBUF => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_SNDBUF) {
                write_i32(out, value);
            }
        }
        OPT_RCVBUF => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_RCVBUF) {
                write_i32(out, value);
            }
        }
        // inet_drv.c:9321 returns 0 when SO_PRIORITY is missing.
        #[cfg(not(target_os = "linux"))]
        OPT_PRIORITY => write_i32(out, 0),
        #[cfg(target_os = "linux")]
        OPT_PRIORITY => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_PRIORITY) {
                write_i32(out, value);
            }
        }
        #[cfg(target_os = "linux")]
        OPT_KEEPCNT => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_TCP, libc::TCP_KEEPCNT) {
                write_i32(out, value);
            }
        }
        #[cfg(target_os = "linux")]
        OPT_KEEPIDLE => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_TCP, libc::TCP_KEEPIDLE) {
                write_i32(out, value);
            }
        }
        #[cfg(target_os = "linux")]
        OPT_KEEPINTVL => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL) {
                write_i32(out, value);
            }
        }
        #[cfg(target_os = "linux")]
        OPT_USER_TIMEOUT => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT) {
                write_i32(out, value);
            }
        }
        OPT_DONTROUTE => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_DONTROUTE) {
                write_i32(out, value);
            }
        }
        OPT_BROADCAST => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_BROADCAST) {
                write_i32(out, value);
            }
        }
        OPT_OOBINLINE => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_OOBINLINE) {
                write_i32(out, value);
            }
        }
        OPT_TOS => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IP, libc::IP_TOS) {
                write_i32(out, value);
            }
        }
        OPT_TCLASS => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IPV6, libc::IPV6_TCLASS) {
                write_i32(out, value);
            }
        }
        OPT_NODELAY => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_TCP, libc::TCP_NODELAY) {
                write_i32(out, i32::from(value != 0));
            }
        }
        // inet_drv.c:9457 returns 0 when INET_TCP_NOPUSH is not defined.
        #[cfg(not(target_os = "linux"))]
        OPT_NOPUSH => write_i32(out, 0),
        #[cfg(target_os = "linux")]
        OPT_NOPUSH => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_TCP, libc::TCP_CORK) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_BUFFER => write_i32(out, inner.buffer),
        OPT_HEADER => write_i32(out, inner.header),
        OPT_ACTIVE => {
            // Port of inet_drv.c:9176 (inet_fill_opts active), OTP-29.1.1.
            write_i32(out, inner.active_value);
            if inner.active_value == 3 {
                out.extend_from_slice(&inner.active_count.to_be_bytes());
            }
        }
        OPT_PACKET => write_i32(out, inner.htype),
        OPT_MODE => write_i32(out, i32::from(inner.binary)),
        OPT_DELIVER => write_i32(out, inner.deliver),
        OPT_EXIT => write_i32(out, i32::from(inner.exit_on_close)),
        OPT_HIGH => write_i32(out, inner.high),
        OPT_LOW => write_i32(out, inner.low),
        OPT_MSGQ_HIGH => write_i32(out, inner.msgq_high),
        OPT_MSGQ_LOW => write_i32(out, inner.msgq_low),
        OPT_SEND_TIMEOUT => write_i32(out, inner.send_timeout),
        OPT_SEND_TIMEOUT_CLOSE => write_i32(out, i32::from(inner.send_timeout_close)),
        OPT_DELAY_SEND => write_i32(out, i32::from(inner.delay_send)),
        OPT_PACKET_SIZE => write_i32(out, inner.packet_size as i32),
        // Port of inet_drv.c:9305 (INET_LOPT_TCP_READ_AHEAD), OTP-29.1.1.
        OPT_READ_AHEAD => write_i32(out, i32::from(inner.read_ahead)),
        OPT_SHOW_ECONNRESET => write_i32(out, i32::from(inner.show_econnreset)),
        // inet_fill_opts has no LINE_DELIM case, so getopts returns einval.
        OPT_LINE => return false,
        OPT_RECVTOS => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IP, libc::IP_RECVTOS) {
                write_i32(out, i32::from(value != 0));
            }
        }
        // Port of inet_drv.c:9362-9368 (INET_OPT_RECVTCLASS), OTP-29.1.1.
        OPT_RECVTCLASS => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_TTL => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IP, libc::IP_TTL) {
                write_i32(out, value);
            }
        }
        OPT_RECVTTL => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IP, libc::IP_RECVTTL) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_REUSEPORT => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_REUSEPORT) {
                write_i32(out, i32::from(value != 0));
            }
        }
        // inet_drv.c:9400 returns 0 when SO_REUSEPORT_LB is missing.
        #[cfg(not(target_os = "linux"))]
        OPT_REUSEPORT_LB => write_i32(out, 0),
        #[cfg(target_os = "linux")]
        OPT_REUSEPORT_LB => {
            if let Some(value) = sock_get_int(inner, libc::SOL_SOCKET, libc::SO_REUSEPORT) {
                write_i32(out, i32::from(value != 0));
            }
        }
        // inet_fill_opts answers 0 where SO_EXCLUSIVEADDRUSE does not exist (not Windows).
        OPT_EXCLUSIVEADDRUSE => write_i32(out, 0),
        OPT_V6ONLY => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_RAW => {
            if *i + 13 > data.len() {
                return false;
            }
            let proto = i32::from_be_bytes(data[*i..*i + 4].try_into().unwrap());
            *i += 4;
            let opt = i32::from_be_bytes(data[*i..*i + 4].try_into().unwrap());
            *i += 4;
            let provided = data[*i];
            *i += 1;
            let size = i32::from_be_bytes(data[*i..*i + 4].try_into().unwrap());
            *i += 4;
            // PLACE_FOR(13 + arg_sz) fails once the reply would pass INET_MAX_OPT_BUFFER.
            if size < 0
                || size as usize > MAX_OPT_BUFFER
                || out.len() + 13 + size as usize > MAX_OPT_BUFFER
            {
                return false;
            }
            if provided != 0 {
                if *i + size as usize > data.len() {
                    return false;
                }
                *i += size as usize;
            }
            // A failed getsockopt omits the option (inet_drv.c:9584).
            if let Some(bytes) = sock_get_raw(inner, proto, opt, size as usize) {
                out.push(code);
                put_i32(out, proto);
                put_i32(out, opt);
                put_i32(out, bytes.len() as i32);
                out.extend_from_slice(&bytes);
            }
        }
        OPT_DEBUG => write_i32(out, i32::from(inner.debug)),
        #[cfg(have_so_bindtodevice)]
        OPT_BIND_TO_DEVICE => {
            // Port of inet_drv.c:9599 (getsockopt SO_BINDTODEVICE), OTP-29.1.1.
            if let Some(name) = get_bind_device(inner) {
                out.push(code);
                put_i32(out, name.len() as i32);
                out.extend_from_slice(&name);
            }
        }
        OPT_NETNS => {
            // Port of inet_drv.c:9278 (INET_LOPT_NETNS): omit when `desc->netns` is NULL.
            #[cfg(target_os = "linux")]
            {
                if let Some(ns) = inner.netns.as_deref() {
                    let bytes = ns.split(|b| *b == 0).next().unwrap_or(ns.as_slice());
                    if out.len() + 5 + bytes.len() > MAX_OPT_BUFFER {
                        return false;
                    }
                    out.push(code);
                    put_i32(out, bytes.len() as i32);
                    out.extend_from_slice(bytes);
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                return false;
            }
        }
        _ => return false,
    }
    true
}

fn getstat(port: &Port, inner: &Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:10732 (inet_fill_stat), OTP-29.1.1.
    let mut out = Vec::new();
    for &code in data {
        out.push(code);
        match code {
            1 => put_u32(&mut out, inner.recv_cnt),
            2 => put_u32(&mut out, inner.recv_max as u32),
            3 => put_u32(&mut out, trunc_stat(inner.recv_avg)),
            4 => put_u32(&mut out, trunc_stat(inner.recv_dvi.abs())),
            5 => put_u32(&mut out, inner.send_cnt),
            6 => put_u32(&mut out, inner.send_max as u32),
            7 => put_u32(&mut out, trunc_stat(inner.send_avg)),
            8 => put_u32(&mut out, port.sizeq() as u32),
            9 => put_u64(&mut out, inner.recv_oct),
            10 => put_u64(&mut out, inner.send_oct),
            _ => return err_bytes("einval"),
        }
    }
    ok_bytes(&out)
}

fn trunc_stat(value: f64) -> u32 {
    if value <= 0.0 {
        0
    } else if value >= u32::MAX as f64 {
        u32::MAX
    } else {
        value as u32
    }
}

fn gettype(inner: &Inner) -> Vec<u8> {
    // Port of inet_drv.c:11165 (INET_REQ_GETTYPE), OTP-29.1.1.
    if inner.fd.is_none() {
        return err_bytes("exbadport");
    }
    let mut out = Vec::with_capacity(8);
    put_u32(&mut out, u32::from(inner.family_code));
    put_u32(&mut out, 1);
    ok_bytes(&out)
}

/// `INET_REQ_GETSTATUS`: `desc->state`.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl INET_REQ_GETSTATUS), OTP-29.1.1.
fn getstatus(inner: &Inner) -> Vec<u8> {
    ok_bytes(&inner.inet.state.to_be_bytes())
}

fn subscribe(port: &Port, inner: &mut Inner, caller: Pid, data: &[u8]) -> Vec<u8> {
    // Port of prim_inet.erl subs_empty_out_q / inet_drv INET_REQ_SUBSCRIBE, OTP-29.1.1.
    let mut out = Vec::new();
    for &code in data {
        if code != 1 {
            return err_bytes("einval");
        }
        out.push(1);
        let queued = port.sizeq();
        if queued > 0 {
            save_subscriber(
                inner.empty_out_q_subs.get_or_insert_with(Default::default),
                caller,
            );
        }
        put_u32(&mut out, queued as u32);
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
    let Some(subs) = inner.empty_out_q_subs.take() else {
        return;
    };
    let mut spec = Spec::new();
    spec.atom(am().empty_out_q).port(handle.id()).tuple(2);
    for subscriber in *subs {
        erl_drv_send_term(handle, subscriber, &spec);
    }
}

pub(crate) fn getiflist() -> Vec<u8> {
    // Port of inet_drv.c:5671 (inet_ctl_getiflist), OTP-29.1.1.
    let Ok(buf) = ifconf_buf() else {
        return err_bytes("einval");
    };
    let mut out = Vec::new();
    let mut i = 0;
    let ifreq = std::mem::size_of::<libc::ifreq>();
    let name_len = libc::IFNAMSIZ;
    while i + name_len + 2 <= buf.len() {
        // BSD sockaddrs carry sa_len (struct entries vary in size) and a one-byte family;
        // Linux entries are all sizeof(struct ifreq) with a native-endian u16 family.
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
        if family == libc::AF_INET || family == libc::AF_INET6 {
            let name = &buf[i..i + name_len];
            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
            out.extend_from_slice(&name[..end]);
            out.push(0);
        }
        i += n;
    }
    ok_bytes(&out)
}

fn ifconf_buf() -> Result<Vec<u8>, i32> {
    let socket = crate::port::socket_cloexec(libc::AF_INET, libc::SOCK_DGRAM, 0)
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
    let fd = socket.as_raw_fd();
    let mut buflen = 100 * std::mem::size_of::<libc::ifreq>();
    let mut buf = vec![0u8; buflen];
    let mut prev = 0i32;
    loop {
        let mut ifc = libc::ifconf {
            ifc_len: buf.len() as i32,
            ifc_ifcu: libc::__c_anonymous_ifc_ifcu {
                ifcu_buf: buf.as_mut_ptr().cast(),
            },
        };
        // SAFETY: fd is the socket just opened; ifc points at buf.
        let rc = unsafe { libc::ioctl(fd, libc::SIOCGIFCONF, &mut ifc) };
        if rc < 0 {
            let err = last_errno();
            if err != libc::EINVAL || prev != 0 {
                break Err(err);
            }
        } else if ifc.ifc_len == prev {
            buf.truncate(ifc.ifc_len as usize);
            break Ok(buf);
        } else {
            prev = ifc.ifc_len;
        }
        buflen += 10 * std::mem::size_of::<libc::ifreq>();
        buf.resize(buflen, 0);
    }
}

pub(crate) fn ifget(data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:5821 (inet_ctl_ifget), OTP-29.1.1.
    if data.is_empty() {
        return err_bytes("einval");
    }
    let namlen = data[0] as usize;
    if namlen + 1 > data.len() {
        return err_bytes("einval");
    }
    let name = &data[1..1 + namlen];
    let mut out = Vec::new();
    for &opt in &data[1 + namlen..] {
        match opt {
            IFOPT_ADDR => {
                if let Some(bytes) = ifreq_sockaddr(name, libc::SIOCGIFADDR) {
                    out.push(opt);
                    out.extend_from_slice(&bytes);
                }
            }
            IFOPT_BROADADDR => {
                if let Some(bytes) = ifreq_sockaddr(name, libc::SIOCGIFBRDADDR) {
                    out.push(opt);
                    out.extend_from_slice(&bytes);
                }
            }
            IFOPT_DSTADDR => {
                if let Some(bytes) = ifreq_sockaddr(name, libc::SIOCGIFDSTADDR) {
                    out.push(opt);
                    out.extend_from_slice(&bytes);
                }
            }
            IFOPT_NETMASK => {
                if let Some(bytes) = ifreq_sockaddr(name, libc::SIOCGIFNETMASK) {
                    out.push(opt);
                    out.extend_from_slice(&bytes);
                }
            }
            IFOPT_FLAGS => {
                if let Some(flags) = ifreq_flags(name) {
                    out.push(opt);
                    put_i32(&mut out, flags);
                }
            }
            IFOPT_HWADDR => {
                if let Some(hw) = hwaddr(name) {
                    out.push(opt);
                    put_i32(&mut out, hw.len() as i32);
                    // inet_drv.c:5911 writes a big-endian int16 length, not int32.
                    out.truncate(out.len() - 4);
                    out.extend_from_slice(&(hw.len() as u16).to_be_bytes());
                    out.extend_from_slice(&hw);
                }
            }
            _ => {}
        }
    }
    ok_bytes(&out)
}

fn ifreq_sockaddr(name: &[u8], req: u64) -> Option<Vec<u8>> {
    let mut storage = zeroed::<libc::sockaddr_storage>();
    ifreq_ioctl(name, req, |ifr| {
        // SAFETY: ioctl wrote a sockaddr into the ifreq union.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&ifr.ifr_ifru.ifru_addr as *const libc::sockaddr).cast::<u8>(),
                (&mut storage as *mut libc::sockaddr_storage).cast(),
                std::mem::size_of::<libc::sockaddr>(),
            );
        }
    })?;
    sockaddr_body(&storage)
}

fn ifreq_flags(name: &[u8]) -> Option<i32> {
    let mut flags = 0i16;
    ifreq_ioctl(name, libc::SIOCGIFFLAGS, |ifr| {
        // SAFETY: SIOCGIFFLAGS writes ifr_flags into the ifreq union.
        flags = unsafe { ifr.ifr_ifru.ifru_flags };
    })?;
    Some(ifget_flags(flags as u32))
}

fn ifreq_ioctl(name: &[u8], req: u64, read: impl FnOnce(libc::ifreq)) -> Option<()> {
    let socket = crate::port::socket_cloexec(libc::AF_INET, libc::SOCK_DGRAM, 0).ok()?;
    let fd = socket.as_raw_fd();
    let mut ifr = zeroed::<libc::ifreq>();
    let n = name.len().min(libc::IFNAMSIZ - 1);
    // SAFETY: ifr_name is IFNAMSIZ bytes and n leaves a trailing NUL.
    unsafe {
        std::ptr::copy_nonoverlapping(name.as_ptr(), ifr.ifr_name.as_mut_ptr().cast(), n);
    }
    // SAFETY: fd is the socket just opened; ifr is a writable ifreq.
    let rc = unsafe { libc::ioctl(fd, req, &mut ifr) };
    if rc < 0 {
        return None;
    }
    read(ifr);
    Some(())
}

fn ifget_flags(cflags: u32) -> i32 {
    // Port of inet_drv.c:5476 (IFGET_FLAGS), OTP-29.1.1.
    let mut flags = 0i32;
    if cflags & libc::IFF_UP as u32 != 0 {
        flags |= IFF_UP | IFF_RUNNING;
    }
    if cflags & libc::IFF_BROADCAST as u32 != 0 {
        flags |= IFF_BROADCAST;
    }
    if cflags & libc::IFF_LOOPBACK as u32 != 0 {
        flags |= IFF_LOOPBACK;
    }
    if cflags & libc::IFF_POINTOPOINT as u32 != 0 {
        flags |= IFF_POINTTOPOINT;
    }
    if cflags & libc::IFF_MULTICAST as u32 != 0 {
        flags |= IFF_MULTICAST;
    }
    flags
}

/// Link-layer addresses by interface name, from the `AF_PACKET` rows of getifaddrs (the data
/// `SIOCGIFHWADDR` returns, six bytes per interface), read through nix's safe wrapper.
#[cfg(target_os = "linux")]
fn hw_table() -> std::collections::HashMap<Vec<u8>, Vec<u8>> {
    nix::ifaddrs::getifaddrs()
        .map(|rows| {
            rows.filter_map(|row| {
                let hw = row.address?.as_link_addr()?.addr()?;
                Some((row.interface_name.into_bytes(), hw.to_vec()))
            })
            .collect()
        })
        .unwrap_or_default()
}

// Port of inet_drv.c (INET_IFOPT_HWADDR with SIOCGIFHWADDR), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn hwaddr(name: &[u8]) -> Option<Vec<u8>> {
    hw_table().remove(name)
}

#[cfg(target_os = "linux")]
fn link_addr_of(
    table: &std::collections::HashMap<Vec<u8>, Vec<u8>>,
    name: &[u8],
    _addr: *const libc::sockaddr,
) -> Option<Vec<u8>> {
    table.get(name).cloned()
}

/// macOS reads the `sockaddr_dl` rows themselves, so there is no table.
#[cfg(target_os = "macos")]
fn hw_table() -> std::collections::HashMap<Vec<u8>, Vec<u8>> {
    std::collections::HashMap::new()
}

#[cfg(target_os = "macos")]
fn link_addr_of(
    _table: &std::collections::HashMap<Vec<u8>, Vec<u8>>,
    _name: &[u8],
    addr: *const libc::sockaddr,
) -> Option<Vec<u8>> {
    link_addr(addr)
}

#[cfg(target_os = "macos")]
fn hwaddr(name: &[u8]) -> Option<Vec<u8>> {
    // Port of inet_drv.c:5888 (HAVE_GETIFADDRS && AF_LINK), OTP-29.1.1.
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    let mut found = None;
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a live ifaddrs node from getifaddrs.
        let ifa = unsafe { &*cur };
        let family = if ifa.ifa_addr.is_null() {
            -1
        } else {
            // SAFETY: ifa_addr is non-null.
            unsafe { (*ifa.ifa_addr).sa_family as i32 }
        };
        if family == AF_HWADDR && name_eq(ifa.ifa_name, name) {
            found = link_addr(ifa.ifa_addr);
            break;
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: head came from getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    found.filter(|hw| hw.len() + 2 > 3)
}

#[cfg(target_os = "macos")]
fn name_eq(ptr: *const libc::c_char, name: &[u8]) -> bool {
    if ptr.is_null() {
        return false;
    }
    // SAFETY: getifaddrs names are NUL-terminated.
    let c = unsafe { std::ffi::CStr::from_ptr(ptr) };
    c.to_bytes() == name
}

/// The link-layer address family of getifaddrs rows (`AF_LINK` / `AF_PACKET` in erts).
#[cfg(target_os = "macos")]
const AF_HWADDR: i32 = libc::AF_LINK;
#[cfg(target_os = "linux")]
const AF_HWADDR: i32 = libc::AF_PACKET;

#[cfg(target_os = "macos")]
fn link_addr(addr: *const libc::sockaddr) -> Option<Vec<u8>> {
    // SAFETY: AF_LINK sockaddr_dl begins with the fixed header before sdl_data.
    unsafe {
        let raw = addr.cast::<u8>();
        let alen = *raw.add(6) as usize;
        let nlen = *raw.add(5) as usize;
        let data = raw.add(8);
        let mut hw = vec![0u8; alen];
        std::ptr::copy_nonoverlapping(data.add(nlen), hw.as_mut_ptr(), alen);
        Some(hw)
    }
}

// Linux names the broadcast/destination union member ifa_ifu.
#[cfg(target_os = "linux")]
fn ifa_dstaddr(item: &libc::ifaddrs) -> *mut libc::sockaddr {
    item.ifa_ifu
}
#[cfg(not(target_os = "linux"))]
fn ifa_dstaddr(item: &libc::ifaddrs) -> *mut libc::sockaddr {
    item.ifa_dstaddr
}

pub(crate) fn getifaddrs_reply() -> Vec<u8> {
    // Port of inet_drv.c:6611 (inet_ctl_getifaddrs), OTP-29.1.1.
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return err_bytes(errno_name(last_errno()));
    }
    let mut out = Vec::new();
    let hw = hw_table();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a live ifaddrs node from getifaddrs.
        let ifa = unsafe { &*cur };
        let mut if_name = Vec::new();
        if !ifa.ifa_name.is_null() {
            // SAFETY: ifa_name is a NUL-terminated C string from getifaddrs.
            let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) };
            if_name = name.to_bytes().to_vec();
            out.extend_from_slice(name.to_bytes());
        }
        out.push(0);
        out.push(IFOPT_FLAGS);
        put_i32(&mut out, ifget_flags(ifa.ifa_flags));
        if !ifa.ifa_addr.is_null() {
            // SAFETY: ifa_addr is non-null.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            if family == libc::AF_INET || family == libc::AF_INET6 || family == 0 {
                push_ifaddr(&mut out, IFOPT_ADDR, ifa.ifa_addr);
                if !ifa.ifa_netmask.is_null() {
                    push_ifaddr(&mut out, IFOPT_NETMASK, ifa.ifa_netmask);
                }
                let p2p = ifa.ifa_flags & libc::IFF_POINTOPOINT as u32 != 0;
                let bcast = ifa.ifa_flags & libc::IFF_BROADCAST as u32 != 0;
                if p2p && !ifa_dstaddr(ifa).is_null() {
                    push_ifaddr(&mut out, IFOPT_DSTADDR, ifa_dstaddr(ifa));
                } else if bcast && !ifa_dstaddr(ifa).is_null() {
                    push_ifaddr(&mut out, IFOPT_BROADADDR, ifa_dstaddr(ifa));
                }
            } else if family == AF_HWADDR
                && let Some(addr) = link_addr_of(&hw, &if_name, ifa.ifa_addr)
                && addr.len() + 2 > 3
            {
                out.push(IFOPT_HWADDR);
                out.extend_from_slice(&(addr.len() as u16).to_be_bytes());
                out.extend_from_slice(&addr);
            }
        }
        out.push(0);
        cur = ifa.ifa_next;
    }
    // SAFETY: head came from getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    ok_bytes(&out)
}

fn push_ifaddr(out: &mut Vec<u8>, opt: u8, addr: *const libc::sockaddr) {
    // SAFETY: addr is a non-null sockaddr from getifaddrs.
    let storage = unsafe {
        let mut storage = zeroed::<libc::sockaddr_storage>();
        std::ptr::copy_nonoverlapping(
            addr.cast::<u8>(),
            (&mut storage as *mut libc::sockaddr_storage).cast(),
            // BSD sockaddrs carry their length; elsewhere it follows from the family.
            {
                #[cfg(target_os = "macos")]
                {
                    (*addr).sa_len as usize
                }
                #[cfg(not(target_os = "macos"))]
                {
                    if i32::from((*addr).sa_family) == libc::AF_INET6 {
                        std::mem::size_of::<libc::sockaddr_in6>()
                    } else {
                        std::mem::size_of::<libc::sockaddr_in>()
                    }
                }
            },
        );
        storage
    };
    if let Some(body) = sockaddr_body(&storage) {
        out.push(opt);
        out.extend_from_slice(&body);
    }
}

fn sockaddr_body(storage: &libc::sockaddr_storage) -> Option<Vec<u8>> {
    // Port of inet_drv.c:5373 (sockaddr_to_buf), OTP-29.1.1.
    // SAFETY: family discriminates the active member of this storage.
    unsafe {
        if storage.ss_family as i32 == libc::AF_INET || storage.ss_family == 0 {
            let addr = &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>();
            let mut out = vec![AF_INET_CODE];
            out.extend_from_slice(&addr.sin_addr.s_addr.to_ne_bytes());
            Some(out)
        } else if storage.ss_family as i32 == libc::AF_INET6 {
            let addr = &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>();
            let mut out = vec![AF_INET6_CODE];
            out.extend_from_slice(&addr.sin6_addr.s6_addr);
            Some(out)
        } else {
            None
        }
    }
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
    if active_is(&inner.active) || data.len() != 8 {
        return err_bytes("einval");
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let length = i32::from_be_bytes(data[4..8].try_into().unwrap());
    if inner.htype != 0 && length != 0 {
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
    if data.len() != 1 || data[0] > 2 {
        return err_bytes("einval");
    }
    let how = data[0];
    // SHUT_RD is 0, SHUT_WR 1, SHUT_RDWR 2. Output still queued is sent first.
    if how != 0 && port.sizeq() > 0 {
        inner.pending_shut = how;
        return ok_bytes(&[]);
    }
    let fd = inner.fd.as_ref().unwrap().as_raw_fd();
    // SAFETY: fd is the connected socket this driver owns.
    let rc = unsafe { libc::shutdown(fd, i32::from(how)) };
    if rc < 0 {
        if how != 0 {
            inner.shutdown_wr_done = true;
        }
        return err_bytes(errno_name(last_errno()));
    }
    ok_bytes(&[])
}

/// Shutdown on the socket once the queue has emptied.
// Port of inet_drv.c (tcp_shutdown_async), OTP-29.1.1. `Some(errno)` when it failed.
fn shutdown_async(inner: &mut Inner) -> Option<i32> {
    let how = if inner.pending_shut == 1 { 1 } else { 2 };
    let fd = inner.fd.as_ref()?.as_raw_fd();
    // SAFETY: fd is the connected socket this driver owns.
    if unsafe { libc::shutdown(fd, how) } < 0 {
        return Some(last_errno());
    }
    inner.shutdown_wr_done = true;
    None
}

fn active_is(active: &Active) -> bool {
    !matches!(active, Active::Passive)
}

// Port of erts/emulator/drivers/common/inet_drv.c:1549 (NEW_ASYNC_ID), OTP-29.1.1.
pub(crate) fn new_async_id(desc: &mut InetDescriptor) -> u16 {
    let id = desc.op_ref;
    desc.op_ref = desc.op_ref.wrapping_add(1);
    id
}

fn output_count(inner: &mut Inner, len: usize) {
    // Port of inet_drv.c:11560 (inet_output_count), OTP-29.1.1.
    let mut n = inner.send_cnt.wrapping_add(1);
    if n == 0 {
        n = 1;
    }
    let len = len as f64;
    let avg = inner.send_avg;
    inner.send_oct = inner.send_oct.wrapping_add(len as u64);
    inner.send_avg = avg + (len - avg) / f64::from(n);
    if len > inner.send_max as f64 {
        inner.send_max = len as u64;
    }
    inner.send_cnt = n;
}

fn input_count(inner: &mut Inner, len: usize) {
    // Port of inet_drv.c:11585 (inet_input_count), OTP-29.1.1.
    let mut n = inner.recv_cnt.wrapping_add(1);
    if n == 0 {
        n = 1;
    }
    let len_f = len as f64;
    let avg = inner.recv_avg + (len_f - inner.recv_avg) / f64::from(n);
    inner.recv_avg = avg;
    inner.recv_oct = inner.recv_oct.wrapping_add(len as u64);
    if len as u64 > inner.recv_max {
        inner.recv_max = len as u64;
    }
    let dvi = inner.recv_dvi;
    inner.recv_dvi = dvi + ((len_f - avg) - dvi) / f64::from(n);
    inner.recv_cnt = n;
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
        inet_reply(handle, inner, None);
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
    } else if !is_connected(&inner.inet) || inner.fd.is_none() {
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
        sock_select(handle, inner, FD_WRITE, true);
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
    let Some(s) = inner.fd.as_ref().map(AsRawFd::as_raw_fd) else {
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
            tcp_send_error(port, inner, err);
            -1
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
        sock_select(handle, inner, FD_WRITE, false);
        send_empty_out_q_msgs(handle, inner);
        // tcp_shutdown_async
        if inner.pending_shut != 0
            && let Some(err) = shutdown_async(inner)
        {
            tcp_shutdown_error(handle, inner, err);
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

// An `Arc<Sock>` should stay within the 384-byte size class of the system allocator.
const _: () = assert!(std::mem::size_of::<Sock>() <= 368);

pub(crate) struct Sock {
    handle: crate::drv::WeakPortRef,
    /// The `tcp_descriptor`: driver data protected by the port lock alone.
    inner: crate::drv::ports::raw::PortLocked<Inner>,
}

impl Sock {
    fn new(port: &crate::drv::PortRef) -> Self {
        Self::with_inner(port, Inner::default())
    }

    fn with_inner(handle: &crate::drv::PortRef, inner: Inner) -> Self {
        Self {
            handle: handle.downgrade(),
            inner: crate::drv::ports::raw::PortLocked::new(inner),
        }
    }
}

impl Drop for Sock {
    fn drop(&mut self) {
        let port = self.handle.upgrade();
        drop(self.inner.get_mut().take_fd(port.as_deref()));
    }
}

/// The socket descriptor and poll-set state stored in `tcp_descriptor`.
struct SockFd {
    fd: OwnedFd,
    /// The descriptor number given to `driver_select` (the caller's one for `{fd, Fd}`).
    select_fd: RawFd,
}

impl SockFd {
    fn new(fd: OwnedFd) -> Self {
        Self {
            select_fd: fd.as_raw_fd(),
            fd,
        }
    }
}

impl AsRawFd for SockFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl AsFd for SockFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[derive(Clone, Copy)]
enum Active {
    Passive,
    True,
    Once,
    Multi,
}

/// The fields of `inet_descriptor` (`desc->inet` of a `tcp_descriptor`, the whole
/// descriptor of `udp_inet`) that the async request queue uses.
// Port of erts/emulator/drivers/common/inet_drv.c:1215 (inet_descriptor), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct InetDescriptor {
    /// `state`: `INET_STATE_*` with `INET_F_BUSY` on top.
    pub(crate) state: u32,
    /// `op_ref`: the last async id (`NEW_ASYNC_ID`).
    op_ref: u16,
    /// `oph` / `opt` over `op_queue[INET_MAX_ASYNC]`: with `INET_MAX_ASYNC` 1 the queue is
    /// its one op or empty.
    pub(crate) opt: Option<InetAsyncOp>,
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

struct Inner {
    fd: Option<SockFd>,
    domain: i32,
    family_code: u8,
    // Port of inet_drv.c:10891 (inet_start defaults), OTP-29.1.1.
    binary: bool,
    active: Active,
    /// Raw `INET_LOPT_ACTIVE` value. Values other than 0..3 stay active.
    active_value: i32,
    active_count: i16,
    htype: i32,
    header: i32,
    buffer: i32,
    buffer_set: bool,
    deliver: i32,
    exit_on_close: bool,
    delimiter: u8,
    packet_size: u32,
    read_ahead: bool,
    reuseaddr: bool,
    reuseport: bool,
    nodelay: bool,
    keepalive: bool,
    v6only: bool,
    sndbuf: Option<i32>,
    recbuf: Option<i32>,
    tos: i32,
    tclass: i32,
    ttl: i32,
    delay_send: bool,
    recvtos: bool,
    recvtclass: bool,
    recvttl: bool,
    show_econnreset: bool,
    debug: bool,
    /// `desc->netns` (`HAVE_SETNS`): path stored by `INET_LOPT_NETNS`.
    #[allow(clippy::box_collection)]
    netns: Option<Box<Vec<u8>>>,
    high: i32,
    low: i32,
    msgq_high: i32,
    msgq_low: i32,
    send_timeout: i32,
    send_timeout_close: bool,
    linger_on: bool,
    linger_secs: i32,
    backlog: i32,
    /// The `inet_descriptor` part shared with `udp_inet`.
    inet: InetDescriptor,
    /// The input buffer fields of `tcp_descriptor`, boxed so the socket record stays in its
    /// allocator size class (`RefcBinary` is four words where erts keeps one pointer).
    inp: Box<TcpInput>,
    // Boxed on purpose: the pointer is 8 bytes where an empty `Vec` is 24.
    #[allow(clippy::box_collection)]
    empty_out_q_subs: Option<Box<Vec<Pid>>>,
    /// `Some` while TCP_ADDF_SENDFILE is set.
    sendfile: Option<Box<Sendfile>>,
    /// `multi_first` .. `multi_last`: the acceptors of `INET_STATE_MULTI_ACCEPTING`, each
    /// with its multi-timer and monitor; allocated by the first multi-acceptor.
    // Boxed on purpose: the pointer is 8 bytes where an empty `VecDeque` is 32.
    #[allow(clippy::box_collection)]
    multi: Option<Box<VecDeque<InetAsyncOp>>>,
    /// `desc->inet.caller` and `caller_ref` (allocated, as `caller_ref.tag_buf`) of the
    /// sender whose reply waits on the busy port (`tcp_sendv` returned 1); reset by the reply
    /// (inet_reply_finish).
    caller: Option<Box<(Pid, CallerRef)>>,
    /// `desc->busy_on_send`: busy on send with a `tcp_inet_send_timeout` multi-timer.
    busy_on_send: bool,
    /// `desc->mtd`: the multi-timers sorted by expiry, earliest first. The allocated list
    /// stays while empty, as the node in `desc->mtd_cache`; `clean_multi_timers` frees it.
    // Boxed on purpose: the pointer is 8 bytes where an empty `VecDeque` is 32.
    #[allow(clippy::box_collection)]
    mtd: Option<Box<VecDeque<MultiTimerData>>>,
    /// `tcp_add_flags`: the `TCP_ADDF_CLOSE_SENT`, `TCP_ADDF_DELAYED_CLOSE_RECV`,
    /// `TCP_ADDF_DELAYED_CLOSE_SEND` and `TCP_ADDF_DELAYED_ECONNRESET` bits.
    tcp_add_flags: u16,
    /// `desc->inet.event_mask`: the events `sock_select` turned on.
    event_mask: i32,
    /// `TCP_ADDF_PENDING_SHUT_WR` (1) / `TCP_ADDF_PENDING_SHUT_RDWR` (2): shutdown once the
    /// output queue has drained. The flag stays set afterwards, as in erts.
    pending_shut: u8,
    /// `TCP_ADDF_SHUTDOWN_WR_DONE`.
    shutdown_wr_done: bool,
    http: PacketState,
    recv_cnt: u32,
    send_cnt: u32,
    recv_max: u64,
    send_max: u64,
    recv_avg: f64,
    recv_dvi: f64,
    send_avg: f64,
    recv_oct: u64,
    send_oct: u64,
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

impl Inner {
    // Port of erts/emulator/drivers/common/inet_drv.c:11473 (tcp_desc_close), OTP-29.1.1.
    fn take_fd(&mut self, port: Option<&Port>) -> Option<SockFd> {
        let fd = self.fd.take()?;
        // sock_select(desc, FD_READ|FD_WRITE|FD_CLOSE|ERL_DRV_USE_NO_CALLBACK, 0).
        self.event_mask &= !(FD_READ | FD_WRITE | FD_CLOSE);
        if let Some(port) = port {
            use crate::drv::{SELECT_READ, SELECT_USE, SELECT_WRITE};
            port.select(fd.select_fd, SELECT_READ | SELECT_WRITE | SELECT_USE, false);
        }
        Some(fd)
    }
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            fd: None,
            domain: libc::AF_INET,
            family_code: AF_INET_CODE,
            binary: false,
            active: Active::Passive,
            active_value: 0,
            active_count: 0,
            htype: 0,
            header: 0,
            buffer: 9216,
            buffer_set: false,
            deliver: 1,
            exit_on_close: true,
            delimiter: b'\n',
            packet_size: 0,
            read_ahead: true,
            reuseaddr: false,
            reuseport: false,
            nodelay: false,
            keepalive: false,
            v6only: false,
            sndbuf: None,
            recbuf: None,
            tos: 0,
            tclass: 0,
            ttl: 0,
            delay_send: false,
            recvtos: false,
            recvtclass: false,
            recvttl: false,
            show_econnreset: false,
            debug: false,
            netns: None,
            high: 8 * 1024,
            low: 4 * 1024,
            msgq_high: 8 * 1024,
            msgq_low: 4 * 1024,
            send_timeout: -1,
            send_timeout_close: false,
            linger_on: false,
            linger_secs: 0,
            backlog: 5,
            inet: InetDescriptor::default(),
            inp: Box::default(),
            empty_out_q_subs: None,
            sendfile: None,
            multi: None,
            caller: None,
            busy_on_send: false,
            mtd: None,
            tcp_add_flags: 0,
            event_mask: 0,
            pending_shut: 0,
            shutdown_wr_done: false,
            http: PacketState::default(),
            recv_cnt: 0,
            send_cnt: 0,
            recv_max: 0,
            send_max: 0,
            recv_avg: 0.0,
            recv_dvi: 0.0,
            send_avg: 0.0,
            recv_oct: 0,
            send_oct: 0,
        }
    }
}

fn apply_saved(inner: &mut Inner) {
    let reuse = inner.reuseaddr;
    let keep = inner.keepalive;
    let nodelay = inner.nodelay;
    let snd = inner.sndbuf;
    let rcv = inner.recbuf;
    let tos = inner.tos;
    let ttl = inner.ttl;
    sock_bool(inner, libc::SOL_SOCKET, libc::SO_REUSEADDR, reuse);
    sock_bool(inner, libc::SOL_SOCKET, libc::SO_KEEPALIVE, keep);
    sock_bool(inner, libc::IPPROTO_TCP, libc::TCP_NODELAY, nodelay);
    if let Some(v) = snd {
        sock_int(inner, libc::SOL_SOCKET, libc::SO_SNDBUF, v);
    }
    if let Some(v) = rcv {
        sock_int(inner, libc::SOL_SOCKET, libc::SO_RCVBUF, v);
    }
    if tos != 0 {
        sock_int(inner, libc::IPPROTO_IP, libc::IP_TOS, tos);
    }
    if ttl != 0 {
        sock_int(inner, libc::IPPROTO_IP, libc::IP_TTL, ttl);
    }
    if inner.linger_on {
        sock_linger(inner);
    }
}

fn sock_bool(inner: &Inner, level: i32, name: i32, on: bool) {
    let _ = inet_setopt_int(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        level,
        name,
        i32::from(on),
        false,
    );
}

fn sock_int(inner: &Inner, level: i32, name: i32, val: i32) {
    let _ = inet_setopt_int(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        level,
        name,
        val,
        false,
    );
}

fn sock_linger(inner: &Inner) {
    let lin = libc::linger {
        l_onoff: i32::from(inner.linger_on),
        l_linger: inner.linger_secs,
    };
    let _ = inet_setopt(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        libc::SOL_SOCKET,
        libc::SO_LINGER,
        (&lin as *const libc::linger).cast(),
        std::mem::size_of::<libc::linger>() as libc::socklen_t,
        false,
    );
}

fn sock_get_int(inner: &Inner, level: i32, name: i32) -> Option<i32> {
    sock_getopt_int(inner.fd.as_ref()?.as_raw_fd(), level, name)
}

pub(crate) fn sock_getopt_int(fd: RawFd, level: i32, name: i32) -> Option<i32> {
    let mut val = 0i32;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    let rc =
        crate::inet_drv_raw::sock_getopt(fd, level, name, (&mut val as *mut i32).cast(), &mut len);
    (rc == 0).then_some(val)
}

fn sock_set(inner: &Inner, level: i32, name: i32, val: i32, propagate: bool) -> bool {
    inet_setopt_int(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        level,
        name,
        val,
        propagate,
    )
}

fn sock_set_raw(inner: &Inner, level: i32, name: i32, bytes: &[u8]) -> bool {
    // RAW options use the default `propagate = 0`; bind-to-device sets it to 1 at the call site.
    inet_setopt(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        level,
        name,
        bytes.as_ptr(),
        bytes.len() as libc::socklen_t,
        false,
    )
}

fn sock_get_raw(inner: &Inner, level: i32, name: i32, size: usize) -> Option<Vec<u8>> {
    let fd = inner.fd.as_ref()?.as_raw_fd();
    let mut buf = vec![0u8; size];
    let mut len = size as libc::socklen_t;
    let rc = crate::inet_drv_raw::sock_getopt(fd, level, name, buf.as_mut_ptr(), &mut len);
    if rc != 0 {
        return None;
    }
    buf.truncate(len as usize);
    Some(buf)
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

fn apply_msgq_limits(port: Option<&Port>, inner: &Inner) {
    // Port of inet_drv.c:7081 (`erl_drv_busy_msgq_limits`), OTP-29.1.1.
    let Some(port) = port else {
        return;
    };
    port.set_msgq_limits(inner.msgq_low as usize, inner.msgq_high as usize);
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

fn sock_get_bool(inner: &Inner, level: i32, name: i32, fallback: bool) -> bool {
    sock_get_int(inner, level, name)
        .map(|value| value != 0)
        .unwrap_or(fallback)
}

fn sock_get_linger(inner: &Inner) -> (bool, i32) {
    let Some(fd) = inner.fd.as_ref() else {
        return (inner.linger_on, inner.linger_secs);
    };
    let mut lin = libc::linger {
        l_onoff: 0,
        l_linger: 0,
    };
    let mut len = std::mem::size_of::<libc::linger>() as libc::socklen_t;
    // SAFETY: fd is a socket this driver owns.
    let rc = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&mut lin as *mut libc::linger).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        (lin.l_onoff != 0, lin.l_linger)
    } else {
        (inner.linger_on, inner.linger_secs)
    }
}

enum Dest {
    V4(libc::sockaddr_in),
    V6(libc::sockaddr_in6),
    Local(libc::sockaddr_un, libc::socklen_t),
}

impl Dest {
    fn call(&self, f: impl FnOnce(*const libc::sockaddr, libc::socklen_t) -> i32) -> i32 {
        match self {
            Dest::V4(addr) => f(
                (addr as *const libc::sockaddr_in).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            ),
            Dest::V6(addr) => f(
                (addr as *const libc::sockaddr_in6).cast(),
                std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
            ),
            Dest::Local(addr, len) => f((addr as *const libc::sockaddr_un).cast(), *len),
        }
    }
}

fn parse_dest(domain: i32, data: &[u8]) -> Result<Dest, &'static str> {
    // Port of inet_drv.c:4795 (inet_set_faddress), OTP-29.1.1.
    if data.is_empty() {
        return Err("einval");
    }
    let family = data[0];
    if family == AF_LOCAL_CODE {
        return parse_local(&data[1..]);
    }
    if data.len() < 3 {
        return Err("einval");
    }
    let port = u16::from_be_bytes([data[1], data[2]]);
    match family {
        AF_INET_CODE if domain == libc::AF_INET && data.len() >= 7 => {
            Ok(Dest::V4(v4(port, data[3..7].try_into().unwrap())))
        }
        AF_INET6_CODE if domain == libc::AF_INET6 && data.len() >= 19 => {
            Ok(Dest::V6(v6(port, data[3..19].try_into().unwrap())))
        }
        AF_ANY if domain == libc::AF_INET => Ok(Dest::V4(v4(port, [0, 0, 0, 0]))),
        AF_ANY if domain == libc::AF_INET6 => Ok(Dest::V6(v6(port, [0; 16]))),
        AF_LOOPBACK if domain == libc::AF_INET => Ok(Dest::V4(v4(port, [127, 0, 0, 1]))),
        AF_LOOPBACK if domain == libc::AF_INET6 => {
            let mut ip = [0u8; 16];
            ip[15] = 1;
            Ok(Dest::V6(v6(port, ip)))
        }
        AF_INET_CODE | AF_INET6_CODE | AF_ANY | AF_LOOPBACK => Err("einval"),
        _ => Err("eafnosupport"),
    }
}

fn parse_local(data: &[u8]) -> Result<Dest, &'static str> {
    // Port of inet_drv.c:4748 (AF_UNIX address), OTP-29.1.1.
    if data.is_empty() {
        return Err("einval");
    }
    let n = data[0] as usize;
    if data.len() < 1 + n {
        return Err("einval");
    }
    if n + 1
        > std::mem::size_of::<libc::sockaddr_un>()
            - std::mem::offset_of!(libc::sockaddr_un, sun_path)
    {
        return Err("einval");
    }
    let mut addr = zeroed::<libc::sockaddr_un>();
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, byte) in data[1..1 + n].iter().enumerate() {
        addr.sun_path[i] = *byte as libc::c_char;
    }
    let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + n) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        addr.sun_len = len as u8;
    }
    Ok(Dest::Local(addr, len))
}

fn v4(port: u16, ip: [u8; 4]) -> libc::sockaddr_in {
    let mut addr: libc::sockaddr_in = zeroed();
    #[cfg(target_os = "macos")]
    {
        addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_port = port.to_be();
    addr.sin_addr.s_addr = u32::from_ne_bytes(ip);
    addr
}

fn v6(port: u16, ip: [u8; 16]) -> libc::sockaddr_in6 {
    let mut addr: libc::sockaddr_in6 = zeroed();
    #[cfg(target_os = "macos")]
    {
        addr.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
    }
    addr.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    addr.sin6_port = port.to_be();
    addr.sin6_addr.s6_addr = ip;
    addr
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

/// `init_caller`: the caller tag (`CallerRef.tag_buf`, `get_int16` length first) and the
/// command data after it; `None` when the data is too short.
// Port of erts/emulator/drivers/common/inet_drv.c:1853 (init_caller), OTP-29.1.1.
pub(crate) fn split_caller(data: &[u8]) -> Option<(&[u8], &[u8])> {
    if data.len() < 2 {
        return None;
    }
    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
    if data.len() < 2 + n {
        return None;
    }
    Some((&data[2..2 + n], &data[2 + n..]))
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

/// Append the caller tag, then send to the caller.
// Port of erts/emulator/drivers/common/inet_drv.c:2618 (inet_reply_finish), OTP-29.1.1.
fn inet_reply_finish<'a>(port: &Port, (caller, tag): (Pid, &'a [u8]), mut spec: Spec<'a>) -> i32 {
    let tuple_size = spec.last_word();
    spec.unload(2);
    spec.ext(tag).tuple(tuple_size + 1);
    erl_drv_send_term(port, caller, &spec)
}

/// `{inet_reply, S, Atom, CallerTag}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2667 (inet_reply_am), OTP-29.1.1.
pub(crate) fn inet_reply_am(port: &Port, caller: (Pid, &[u8]), atom: Term) -> i32 {
    let mut spec = Spec::new();
    spec.atom(am().inet_reply)
        .port(port.id())
        .atom(atom)
        .tuple(3);
    inet_reply_finish(port, caller, spec)
}

/// `{inet_reply, S, {error, Reason}, CallerTag}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2719 (inet_reply_error_am), OTP-29.1.1.
pub(crate) fn inet_reply_error_am_to(port: &Port, caller: (Pid, &[u8]), reason: &str) -> i32 {
    let mut spec = Spec::new();
    spec.atom(am().inet_reply)
        .port(port.id())
        .atom(Term::atom(arinsal_term::atoms::ERROR))
        .atom(crate::atom_cache::put(reason))
        .tuple(2)
        .tuple(3);
    inet_reply_finish(port, caller, spec)
}

/// `{inet_reply, S, ok | {error, Reason}, CallerTag}`.
pub(crate) fn inet_reply_status(port: &Port, caller: (Pid, &[u8]), error: Option<&str>) -> i32 {
    match error {
        None => inet_reply_am(port, caller, Term::atom(arinsal_term::atoms::OK)),
        Some(reason) => inet_reply_error_am_to(port, caller, reason),
    }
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

/// `{tcp_passive, S}` / `{udp_passive, S}` to the owner.
// Port of erts/emulator/drivers/common/inet_drv.c:4227 (packet_passive_message), OTP-29.1.1.
pub(crate) fn packet_passive_message(port: &Port, passive: Term) -> i32 {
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
    match inner.inet.state {
        INET_STATE_ACCEPTING => {
            let s = sock_accept(inner);
            if matches!(s, Err(err) if err == libc::EAGAIN || err == libc::EWOULDBLOCK) {
                // A ghost trigger from poll: try again.
                return 0;
            }
            sock_select(handle, inner, FD_ACCEPT, false);
            // Restore state.
            inner.inet.state = INET_STATE_LISTENING;
            if let Some(this_op) = &inner.inet.opt {
                demonitor_op(handle, this_op);
            }
            // Possibly cancel a timer.
            handle.cancel_timer();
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
                    sock_select(handle, inner, FD_ACCEPT, false);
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
            sock_select(handle, inner, FD_ACCEPT, false);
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
            sock_select(handle, inner, FD_CONNECT, false);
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
    // Port of erts/emulator/drivers/common/inet_drv.c:14291-14295, OTP-29.1.1: with
    // TCP_ADDF_SENDFILE set, output continues the file instead of the queue.
    if inner.sendfile.is_some() {
        return tcp_inet_sendfile(handle, inner);
    }
    let Some(fd) = inner.fd.as_ref().map(AsRawFd::as_raw_fd) else {
        return 0;
    };
    loop {
        if handle.sizeq() == 0 {
            sock_select(handle, inner, FD_WRITE, false);
            send_empty_out_q_msgs(handle, inner);
            if inner.pending_shut != 0
                && let Some(err) = shutdown_async(inner)
            {
                tcp_shutdown_error(handle, inner, err);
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
                tcp_send_error(handle, inner, err);
                return -1;
            }
            // With delay_send the output may run from the timer without a select, so
            // select to get into the right state.
            if inner.delay_send {
                sock_select(handle, inner, FD_WRITE, true);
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
    if tcp_recv(handle, inner, n) == 0 {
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
            sock_select(handle, inner, FD_READ | FD_CLOSE, true);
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
    if active_is(&inner.active) {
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
            inner.buffer as usize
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
            let Inner { fd, inp, .. } = &mut *inner;
            let TcpInput { i_buf, i_ptr, .. } = &mut **inp;
            let fd = &fd.as_ref().expect("a connected socket has an fd").fd;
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
                return if inner.show_econnreset {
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
        inet_reply_error_am(handle, inner, "closed");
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
    if !active_is(&inner.active) {
        // We must cancel any timer here; a passive socket does not terminate the port.
        clean_multi_timers(handle, inner);
        tcp_clear_input(inner);
        if inner.exit_on_close {
            tcp_desc_close(handle, inner);
        } else {
            desc_close_read(handle, inner);
        }
        async_error_am_all(handle, &mut inner.inet, "closed");
    } else {
        tcp_clear_input(inner);
        tcp_closed_message(handle, inner);
        if inner.exit_on_close {
            driver_exit(handle, inner, 0);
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
        inet_reply_error_am(handle, inner, "closed");
    }
    if inner.sendfile.is_some() {
        tcp_sendfile_aborted(handle, err);
    }
    if !active_is(&inner.active) {
        clean_multi_timers(handle, inner);
        tcp_clear_input(inner);
        if inner.exit_on_close {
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
        if inner.exit_on_close {
            driver_exit(handle, inner, err);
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

/// `inet_reply_error_am`: `{inet_reply, S, {error, Reason}, Ref}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_reply_error_am), OTP-29.1.1.
fn inet_reply_error_am(handle: &Port, inner: &mut Inner, reason: &str) {
    if let Some(caller) = inner.caller.take() {
        let (caller, tag) = *caller;
        inet_reply_error_am_to(handle, (caller, &tag), reason);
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
    inner.take_fd(Some(handle));
    inner.inet.state = INET_STATE_CLOSED;
}

/// `desc_close_read`: stop selecting for input; the socket stays connected for sending.
// Port of erts/emulator/drivers/common/inet_drv.c:5083 (desc_close_read), OTP-29.1.1.
fn desc_close_read(handle: &Port, inner: &mut Inner) {
    if inner.fd.is_some() {
        sock_select(handle, inner, FD_READ | FD_CLOSE, false);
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
        let active = active_is(&inner.active);
        // tcp_reply_data: deliver = port goes to the owner; a passive socket answers the
        // queued receive (deq_async).
        let who = if active || inner.deliver == DELIVER_PORT {
            DataWho::Active
        } else {
            // inet_async_data: deq_async.
            let Some(op) = deq_async(&mut inner.inet) else {
                return -1;
            };
            DataWho::Async(op.caller, op.id)
        };
        input_count(inner, len);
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
        if !active_is(&inner.active) {
            cancel_multi_timer(handle, inner, MultiTimerFunction::RecvTimeout);
            sock_select(handle, inner, FD_READ | FD_CLOSE, false);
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
    let ty = packet_type(inner.htype).expect("tcp_remain found a packet");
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
    if inner.deliver == DELIVER_PORT {
        let bin = inner.inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
        if binary {
            let mode = (inner.binary, inner.header as usize);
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
    let hsz = inner.header as usize;
    if !inner.binary || hsz > buf.len() {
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
    let hsz = inner.header as usize;
    let mut spec = Spec::new();
    match who {
        DataWho::Active => {
            spec.atom(am().tcp).port(handle.id());
            load_packet_data(&mut spec, buf, source, inner.binary, hsz);
            spec.tuple(3);
            erl_drv_output_term(handle, &spec);
        }
        DataWho::Async(caller, aref) => {
            spec.atom(am().inet_async)
                .port(handle.id())
                .int(i64::from(aref))
                .atom(Term::atom(arinsal_term::atoms::OK));
            load_packet_data(&mut spec, buf, source, inner.binary, hsz);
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
    if inner.read_ahead {
        return 0;
    }
    let hlen = match packet_type(inner.htype) {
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
    let Some(ty) = packet_type(inner.htype) else {
        return -1;
    };
    let opts = PacketOptions {
        packet_size: inner.packet_size,
        line_length: inner.inp.i_bufsz as u32,
        line_delimiter: inner.delimiter,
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
            let psize = inner.packet_size as usize;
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
    match inner.active {
        Active::Once => {
            inner.active = Active::Passive;
            inner.active_value = 0;
        }
        Active::Multi => {
            inner.active_count -= 1;
            if inner.active_count <= 0 {
                inner.active_count = 0;
                inner.active = Active::Passive;
                inner.active_value = 0;
                packet_passive_message(handle, am().tcp_passive);
            }
        }
        Active::True | Active::Passive => {}
    }
}

// Darwin's SO_BINDTODEVICE is 0x1134 (sys/socket.h); the libc crate does not name it there.
#[cfg(all(have_so_bindtodevice, target_os = "macos"))]
const SO_BINDTODEVICE: i32 = 0x1134;
#[cfg(all(have_so_bindtodevice, not(target_os = "macos")))]
const SO_BINDTODEVICE: i32 = libc::SO_BINDTODEVICE;

#[cfg(have_so_bindtodevice)]
fn set_bind_device(inner: &Inner, name: &[u8]) -> bool {
    // Port of inet_drv.c:7848: `propagate = 1` and `arg_sz = sizeof(ifname)`.
    let mut buf = [0u8; 16];
    let n = name.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&name[..n]);
    inet_setopt(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        libc::SOL_SOCKET,
        SO_BINDTODEVICE,
        buf.as_ptr(),
        buf.len() as libc::socklen_t,
        true,
    )
}

#[cfg(have_so_bindtodevice)]
fn get_bind_device(inner: &Inner) -> Option<Vec<u8>> {
    let bytes = sock_get_raw(inner, libc::SOL_SOCKET, SO_BINDTODEVICE, 16)?;
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    Some(bytes[..end].to_vec())
}

/// Finish a non-blocking connect once the poll set reports the socket writable.
///
/// Port of inet_drv.c:14242-14287 (`tcp_inet_output` while `INET_STATE_CONNECTING`),
/// OTP-29.1.1: drop the write selection, cancel the connect timer and read `SO_ERROR`;
/// the queued connect op gets the result.
fn poll_connect(port: &Port, inner: &mut Inner) {
    sock_select(port, inner, FD_CONNECT, false);
    // Possibly cancel a timer.
    port.cancel_timer();
    // `desc->inet.s`, INVALID_SOCKET (-1) once closed.
    let fd = inner.fd.as_ref().map_or(-1, AsRawFd::as_raw_fd);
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
    if active_is(&inner.active) {
        sock_select(port, inner, FD_READ | FD_CLOSE, true);
    }
    async_ok(port, &mut inner.inet);
}

// Port of erts/emulator/drivers/common/inet_drv.c:627-631 (the unix FD_* event bits),
// OTP-29.1.1.
const FD_READ: i32 = crate::drv::SELECT_READ;
const FD_WRITE: i32 = crate::drv::SELECT_WRITE;
const FD_CLOSE: i32 = 0;
const FD_CONNECT: i32 = crate::drv::SELECT_WRITE;
const FD_ACCEPT: i32 = crate::drv::SELECT_READ;

/// Turn `flags` on or off in `desc->event_mask` and in the poll set.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:670-680 (`sock_select` and
/// `inet_driver_select`), OTP-29.1.1: `ERL_DRV_USE` only when turning events on. A closed
/// socket (`desc->event` is gone) only updates the mask.
fn sock_select(port: &Port, inner: &mut Inner, flags: i32, on: bool) {
    if on {
        inner.event_mask |= flags;
    } else {
        inner.event_mask &= !flags;
    }
    let Some(fd) = inner.fd.as_ref() else {
        return;
    };
    let mode = if on {
        flags | crate::drv::SELECT_USE
    } else {
        flags
    };
    port.select(fd.select_fd, mode, on);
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
        sock_select(handle, inner, FD_ACCEPT, false);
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
    port.set_timer(next_timeout);
}

/// Every multi-timer goes, with the driver timer.
// Port of erts/emulator/drivers/common/inet_drv.c:15692 (clean_multi_timers), OTP-29.1.1.
fn clean_multi_timers(port: &Port, inner: &mut Inner) {
    if inner.mtd.as_ref().is_some_and(|mtd| !mtd.is_empty()) {
        port.cancel_timer();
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
        port.cancel_timer();
        if let Some(head) = mtd.front() {
            let ntmo = head
                .when
                .saturating_sub(erl_drv_monotonic_time_msec())
                .max(0);
            port.set_timer(ntmo);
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
        port.set_timer(i64::from(timeout));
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
        sock_select(handle, inner, FD_ACCEPT, false);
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
    sock_select(handle, inner, FD_READ | FD_CLOSE, false);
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
    inet_reply(handle, inner, Some("timeout"));
    if !inner.send_timeout_close {
        return 1;
    }
    if active_is(&inner.active) {
        tcp_closed_message(handle, inner);
        if inner.exit_on_close {
            driver_exit(handle, inner, 0);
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
