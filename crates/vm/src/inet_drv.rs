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
use crate::drv::{ControlBytes, ControlReply, ErlIOVec, NativeDriver, Port};
use crate::process::{Message, MessageNode};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_drv::erl_io_queue::ErtsIOQueue;
use arinsal_packet::{
    HttpAtom, PacketCallbacks, PacketHttpUri, PacketOptions, PacketState, PacketType, UriType,
    packet_get_body, packet_get_length, packet_parse,
};
use arinsal_term::{HeapAlloc, Term, TermBuilder};
use parking_lot::Mutex;
use std::collections::VecDeque;

#[cfg(target_os = "linux")]
use std::os::fd::IntoRawFd;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

// Port of inet_drv.c ERTS_INET_DRV_CONTROL_MAGIC_NUMBER, OTP-29.1.1.
// g_inet_udp
pub(crate) const MAGIC: i64 = 0x03f1_a300;
const INFINITY: u32 = 0xffff_ffff;
const TCP_MAX_PACKET: i32 = 0x400_0000;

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

const F_OPEN: u32 = 0x0001;
const F_ACTIVE: u32 = 0x0004;
const F_LISTEN: u32 = 0x0008;
const F_CON: u32 = 0x0010;
const F_ACC: u32 = 0x0020;
const F_BUSY: u32 = 0x0080;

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

/// The socket of a port together with its port handle, which stays alive for the whole
/// callback: the callback may close the port (`driver_exit`) and still emits after that.
fn sock_of(port: &Port) -> Option<(Arc<Sock>, crate::drv::PortRef)> {
    let sock = port.native_data::<Sock>()?;
    let handle = sock.handle.upgrade()?;
    Some((sock, handle))
}

impl NativeDriver for TcpInet {
    fn has_outputv(&self) -> bool {
        true
    }

    // Port of inet_drv.c (tcp_inet_stop).
    fn stop(&self, port: &Port) {
        if let Some((sock, _handle)) = sock_of(port) {
            tcp_inet_stop(&sock);
        }
    }

    // Port of inet_drv.c:12657 (tcp_inet_commandv): refc binaries of the command stay referenced.
    fn outputv(&self, port: &Port, ev: &mut ErlIOVec) {
        if let Some((sock, _handle)) = sock_of(port) {
            commandv(&sock, Pid::from_data(port.caller()), ev);
        }
    }

    // Port of inet_drv.c (tcp_inet_ctl).
    fn control(&self, port: &Port, op: u32, data: &[u8]) -> Option<ControlReply> {
        let (sock, _handle) = sock_of(port)?;
        let reply = control(&sock, Pid::from_data(port.caller()), op, data);
        Some(ControlReply::List(reply))
    }

    // Port of inet_drv.c (tcp_inet_input).
    fn ready_input(&self, port: &Port, _fd: i32) {
        if let Some((sock, _handle)) = sock_of(port) {
            try_io(&sock, false);
            settle(&sock);
        }
    }

    // Port of inet_drv.c (tcp_inet_output).
    fn ready_output(&self, port: &Port, _fd: i32) {
        if let Some((sock, _handle)) = sock_of(port) {
            try_io(&sock, true);
            settle(&sock);
        }
    }

    // Port of inet_drv.c (tcp_inet_timeout).
    fn timeout(&self, port: &Port) {
        if let Some((sock, _handle)) = sock_of(port) {
            sock.inner.lock().timer_at = None;
            expire(&sock);
            settle(&sock);
        }
    }

    // Port of inet_drv.c (inet_stop_select): the descriptor closes with its `SockFd`.
    fn stop_select(&self, _fd: i32) {}

    // Port of inet_drv.c (tcp_inet_process_exit).
    fn process_exit(&self, port: &Port, monitor: u64) {
        if let Some((sock, _handle)) = sock_of(port) {
            acceptor_exited(&sock, monitor);
        }
    }
}

/// Bring selection, port timer and busy state in line with the socket after a callback.
fn settle(sock: &Arc<Sock>) {
    let Some(port) = sock.port() else {
        return;
    };
    let timer = {
        let mut inner = sock.inner.lock();
        select_locked(&port, &mut inner);
        timer_change(&mut inner)
    };
    set_port_timer(&port, timer);
}

/// `driver_exit(port, 0)`: the peer closed an `{exit_on_close, true}` socket.
fn driver_exit(sock: &Sock) {
    if let Some(port) = sock.port() {
        port.driver_exit();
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
    let sock = Arc::new(Sock::new(port.id(), port));
    port.start_native(sock);
}

/// Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_stop and tcp_desc_close),
/// OTP-29.1.1: the port terminates; waiters receive `{error, closed}`.
fn tcp_inet_stop(sock: &Arc<Sock>) {
    sock.stopped.store(true, Ordering::Release);
    let pending = {
        let mut inner = sock.inner.lock();
        // Port of erts/emulator/drivers/common/inet_drv.c:12718-12725 (tcp_inet_flush)
        // and :11906-11918 (tcp_inet_stop), OTP-29.1.1: a port stopped during sendfile
        // discards its queue and closes the dup'ed file descriptor.
        if inner.sendfile.is_some() {
            inner.sendq.clear();
            inner.sendfile = None;
        } else {
            flush_send(sock, &mut inner);
            inner.sendq.clear();
        }
        inner.take_fd(sock.port().as_deref());
        inner.phase = Phase::Closed;
        tcp_clear_input(&mut inner);
        // Port of inet_drv.c (tcp_inet_stop, tcp_clear_output): a sender blocked on the
        // queue is released by the port's exit, not by a reply.
        inner
            .pending
            .take()
            .map(|pending| *pending)
            .unwrap_or_default()
    };
    send_empty_out_q_msgs(sock);
    for (caller, aref) in pending {
        emit(
            sock,
            Out::AsyncError {
                caller,
                aref,
                reason: "closed",
            },
        );
    }
}

/// Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_ctl), OTP-29.1.1.
fn control(sock: &Arc<Sock>, caller: Pid, op: u32, data: &[u8]) -> ControlBytes {
    // Port of inet_drv.c:11956 (tcp_inet_ctl subtracts the magic), OTP-29.1.1.
    let cmd = i64::from(op).wrapping_sub(MAGIC);
    let reply = dispatch(sock, caller, cmd, data);
    settle(sock);
    reply
}

/// `tcp_inet_commandv`: the caller reference prefix is in `ev.iov[1]`, the packet is
/// everything after it, with refc binaries referenced (`tcp_sendv` over an `ErlIOVec`).
// Port of erts/emulator/drivers/common/inet_drv.c:12657 (tcp_inet_commandv), OTP-29.1.1.
fn commandv(sock: &Arc<Sock>, caller: Pid, ev: &mut ErlIOVec) {
    let Some(first) = crate::drv::mem::iovec_first_payload(ev) else {
        return;
    };
    let Some((ids, payload)) = split_caller(first) else {
        return;
    };
    let start = first.len() - payload.len();
    crate::drv::mem::iovec_advance_first(ev, start);
    let outcome = {
        let mut inner = sock.inner.lock();
        // init_caller_iov overwrites `desc->caller` and `desc->caller_ref`.
        inner.caller = None;
        accept_send(sock.port().as_deref(), &mut inner, ev)
    };
    finish_command(sock, outcome, Some((caller, ids)));
}

/// What a send does once `tcp_sendv` decided: reply, keep the reply pending on the busy
/// port, or fail the socket.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:12657 (tcp_inet_commandv), OTP-29.1.1:
/// `tcp_sendv` returning 0 replies `ok`; returning 1 leaves `desc->caller` set, and the reply
/// goes out when the queue drops to the low watermark or the send timer fires. `caller` is
/// this command's `init_caller`; `None` (`dist_port_commandv`, `prt->caller` is NIL) keeps
/// `desc->caller`.
fn finish_command(sock: &Arc<Sock>, outcome: SendOutcome, caller: Option<(Pid, [u32; 3])>) {
    match outcome {
        SendOutcome::Reply(error) => inet_reply(sock, &mut sock.inner.lock(), caller, error),
        SendOutcome::Busy => {
            if let Some(caller) = caller {
                sock.inner.lock().caller = Some(Box::new(caller));
            }
        }
        SendOutcome::Failed { error, active } => {
            send_error_reported(sock, caller, error, active);
        }
    }
    settle(sock);
}

/// Report a failed send or shutdown: the messages of the active socket, then the reply to
/// the sender.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:13613 (tcp_send_or_shutdown_error),
/// OTP-29.1.1, after the descriptor state changed (`send_or_shutdown_failed`).
fn send_error_reported(
    sock: &Arc<Sock>,
    caller: Option<(Pid, [u32; 3])>,
    error: &'static str,
    active: bool,
) {
    if active {
        let owner = sock.handle().owner_pid();
        if error == "econnreset" {
            emit(
                sock,
                Out::TcpError {
                    owner,
                    reason: "econnreset",
                },
            );
        }
        emit(sock, Out::TcpClosed { owner });
        let exit_on_close = {
            let mut inner = sock.inner.lock();
            if inner.sendfile.is_none() {
                inet_reply(sock, &mut inner, caller, Some(error));
            }
            inner.exit_on_close
        };
        if exit_on_close {
            driver_exit(sock);
        }
    } else {
        let mut inner = sock.inner.lock();
        if inner.sendfile.is_none() {
            inet_reply(sock, &mut inner, caller, Some(error));
        }
    }
    send_empty_out_q_msgs(sock);
}

/// `{inet_reply, S, ok | {error, Reason}, CallerTag}` to `desc->caller`, which is then
/// forgotten. `caller` is the caller of the running command, whose reply goes out before
/// the callback returns, so it is not stored in the descriptor.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:2618 (inet_reply_finish), OTP-29.1.1.
fn inet_reply(
    sock: &Sock,
    inner: &mut Inner,
    caller: Option<(Pid, [u32; 3])>,
    error: Option<&'static str>,
) {
    if let Some((caller, ids)) = caller.or_else(|| inner.caller.take().map(|caller| *caller)) {
        emit(sock, Out::InetReply { caller, ids, error });
    }
}

/// `cancel_multi_timer(desc, port, &tcp_inet_send_timeout)` and `busy_on_send = 0`.
fn cancel_send_timer(inner: &mut Inner) {
    inner.send_timer = None;
}

/// `dist_port_commandv`: the driver's `outputv` with a distribution output buffer's I/O
/// vector (no caller-ref prefix, no `inet_reply`), its binaries referenced, with the port
/// locked as the dist command task does. A send at the high watermark sets the port busy
/// (`ERTS_PTS_FLG_BUSY_PORT`), which the caller reads from the port's flags.
///
/// Port of dist.c (`dist_port_commandv`) calling `tcp_inet_commandv` with
/// `prt->caller = NIL`, so `init_caller` skips the ref header, OTP-29.1.1.
pub(crate) fn dist_outputv(sock: &Arc<Sock>, eiov: &mut ErlIOVec) {
    let outcome = {
        let mut inner = sock.inner.lock();
        accept_send(sock.port().as_deref(), &mut inner, eiov)
    };
    finish_command(sock, outcome, None);
}

enum SendOutcome {
    Reply(Option<&'static str>),
    /// `tcp_sendv` returned 1: the port is busy and the reply waits in `desc->caller`.
    Busy,
    Failed {
        error: &'static str,
        active: bool,
    },
}

fn accept_send(port: Option<&Port>, inner: &mut Inner, ev: &mut ErlIOVec) -> SendOutcome {
    // Port of erts/emulator/drivers/common/inet_drv.c:13736-13847 (tcp_sendv), OTP-29.1.1.
    // With `{exit_on_close, false}` an EOF only closes the read side (desc_close_read); the
    // socket stays connected for sending until the send fails or it is closed.
    if inner.peer_closed && inner.fd.is_none() {
        return SendOutcome::Reply(Some(close_atom(inner)));
    }
    if inner.phase != Phase::Connected {
        return SendOutcome::Reply(Some("enotconn"));
    }
    // Port of inet_drv.c (tcp_inet_commandv): a send after a pending shutdown(write).
    if inner.pending_shut != 0 {
        return send_or_shutdown_failed(port, inner, libc::EPIPE);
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
        let sz = inner.sendq.size();
        if inner.sendfile.is_some() || sz > 0 {
            // Port of inet_drv.c:13773-13793, OTP-29.1.1: queue behind pending output, and
            // behind the file while a sendfile (TCP_ADDF_SENDFILE) is in progress; busy at `high`.
            inner.sendq.enqv(ev, 0);
            if sz + ev.size >= inner.high.max(0) as usize {
                if inner.send_timeout == 0 {
                    return SendOutcome::Reply(Some("timeout"));
                }
                // INET_F_BUSY marks the sender for the low watermark.
                inner.busy = true;
                if let Some(port) = port {
                    port.set_busy_port(true);
                }
                if inner.send_timeout >= 0 {
                    // busy_on_send = 1; add_multi_timer(.., tcp_inet_send_timeout).
                    inner.send_timer = Some(Box::new(
                        Instant::now() + Duration::from_millis(inner.send_timeout as u64),
                    ));
                }
                return SendOutcome::Busy;
            }
            return SendOutcome::Reply(None);
        }
        if h_len == 0 && len == 0 {
            return SendOutcome::Reply(None);
        }
        if inner.delay_send {
            // inet_drv.c:13810-13814: queue; output runs on the next write event.
            inner.sendq.enqv(ev, 0);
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
                return send_failed(port, inner, err);
            }
            0
        } else {
            n as usize
        };
        if n == ev.size {
            return SendOutcome::Reply(None);
        }
        inner.sendq.enqv(ev, n);
        SendOutcome::Reply(None)
    })
}

fn send_failed(port: Option<&Port>, inner: &mut Inner, err: i32) -> SendOutcome {
    // Port of inet_drv.c:13690 (tcp_send_error), OTP-29.1.1: an EPIPE that is not the result
    // of our own shutdown(write) is a reset by the peer.
    let err = if err == libc::EPIPE && !inner.shutdown_wr_done {
        libc::ECONNRESET
    } else {
        err
    };
    send_or_shutdown_failed(port, inner, err)
}

/// Port of inet_drv.c:13613 (tcp_send_or_shutdown_error), OTP-29.1.1.
fn send_or_shutdown_failed(port: Option<&Port>, inner: &mut Inner, err: i32) -> SendOutcome {
    let show = inner.show_econnreset && err == libc::ECONNRESET;
    // If the port is busy, the sender's busy state and its send timer go first.
    if inner.busy {
        cancel_send_timer(inner);
        inner.busy = false;
        if let Some(port) = port {
            port.set_busy_port(false);
        }
    }
    inner.reset = show;
    inner.peer_closed = true;
    inner.sendq.clear();
    inner.take_fd(port);
    let active = active_is(&inner.active);
    if active {
        inner.closed_sent = true;
    }
    SendOutcome::Failed {
        error: if show { "econnreset" } else { "closed" },
        active,
    }
}

fn dispatch(sock: &Arc<Sock>, caller: Pid, cmd: i64, data: &[u8]) -> ControlBytes {
    let mut accept_now: Option<(OwnedFd, u16)> = None;
    let mut sendfile_end: Option<SendfileEnd> = None;
    let mut setopts_action = SetoptsAction::None;
    let mut emit_passive = false;
    let mut recv_start: Option<(usize, u32)> = None;
    let reply: ControlBytes = {
        let mut inner = sock.inner.lock();
        match cmd {
            REQ_OPEN => open_socket(&mut inner, data).into(),
            REQ_FDOPEN => fdopen_socket(&mut inner, data).into(),
            REQ_GETFD => getfd(&inner).into(),
            REQ_CLOSE => {
                // inet_drv.c:11932 (tcp_desc_close) drops the fd. Write bytes
                // already accepted by tcp_sendv first so FIN cannot overtake them.
                // Port of erts/emulator/drivers/common/inet_drv.c:12718-12725, OTP-29.1.1:
                // during a sendfile the queue is discarded, and the dup'ed file
                // descriptor stays open until the port stops (`detach`).
                if inner.sendfile.is_some() {
                    inner.sendq.clear();
                } else {
                    let _ = flush_send(sock, &mut inner);
                    inner.sendq.clear();
                }
                inner.take_fd(sock.port().as_deref());
                inner.phase = Phase::Closed;
                ok_small()
            }
            REQ_BIND => bind_socket(&mut inner, data).into(),
            REQ_LISTEN => listen_socket(&mut inner, data).into(),
            REQ_CONNECT => connect_socket(sock, &mut inner, caller, data).into(),
            REQ_ACCEPT => match accept_socket(sock, &mut inner, caller, data) {
                Accept::Reply(bytes) => bytes.into(),
                Accept::Now(fd, aref, bytes) => {
                    accept_now = Some((fd, aref));
                    bytes.into()
                }
            },
            REQ_NAME => sockname(&inner).into(),
            REQ_PEER => peername(&inner).into(),
            REQ_SETOPTS => {
                let (reply, action, passive) = setopts(sock.port().as_deref(), &mut inner, data);
                setopts_action = action;
                emit_passive |= passive;
                reply
            }
            REQ_GETOPTS => getopts(&inner, data).into(),
            REQ_GETSTAT => getstat(&inner, data).into(),
            REQ_GETIFLIST | REQ_IFGET | REQ_GETIFADDRS => interface_control(
                cmd,
                data,
                inner.phase != Phase::Closed && inner.fd.is_some(),
            )
            .unwrap_or_else(|| err_bytes("exbadport"))
            .into(),
            REQ_GETSERVBYNAME | REQ_GETSERVBYPORT => interface_control(cmd, data, true)
                .unwrap_or_else(|| err_bytes("exbadport"))
                .into(),
            REQ_SUBSCRIBE => subscribe(&mut inner, caller, data).into(),
            REQ_GETTYPE => gettype(&inner).into(),
            REQ_GETSTATUS => getstatus(&inner).into(),
            TCP_REQ_RECV => recv_req(&mut inner, caller, data, &mut recv_start).into(),
            TCP_REQ_UNRECV => unrecv_req(&mut inner, data),
            TCP_REQ_SHUTDOWN => shutdown_sock(&mut inner, data).into(),
            TCP_REQ_SENDFILE => sendfile_req(
                sock,
                sock.port().as_deref(),
                &mut inner,
                data,
                &mut sendfile_end,
            )
            .into(),
            _ => err_bytes("exbadport").into(),
        }
    };
    if let Some((fd, aref)) = accept_now {
        install_accepted(sock, fd, caller, aref);
    }
    if let Some(end) = sendfile_end {
        finish_sendfile(sock, end);
    }
    if cmd == REQ_CLOSE {
        send_empty_out_q_msgs(sock);
    }
    if cmd == TCP_REQ_UNRECV && active_is(&sock.inner.lock().active) {
        satisfy(sock);
    }
    if cmd == REQ_SETOPTS {
        match setopts_action {
            SetoptsAction::None => {}
            SetoptsAction::Select => sock_select(sock),
            SetoptsAction::Deliver => {
                satisfy(sock);
                sock_select(sock);
            }
            SetoptsAction::Recv => {
                // Port of inet_drv.c:11146 (setopts → tcp_recv(desc, 0)).
                if let Err(fail) = tcp_recv_sock(sock, 0) {
                    recv_failed(sock, fail);
                }
                sock_select(sock);
            }
        }
        // A socket already closed (EOF, send error) reports it once it turns active.
        deliver_pending_close(sock);
    } else if let Some((n, timeout)) = recv_start {
        tcp_inet_recv(sock, n, timeout);
    } else if cmd == REQ_CONNECT {
        // Port of inet_drv.c:12098-12114 (INET_REQ_CONNECT): `sock_select(FD_CONNECT)` right
        // after connect() returns EINPROGRESS, so the completion event is reported ahead of
        // the accept the connection causes on the listening side.
        sock_select(sock);
        try_io(sock, false);
    }
    if emit_passive {
        emit(
            sock,
            Out::TcpPassive {
                owner: sock.handle().owner_pid(),
            },
        );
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
    if inner.fd.is_some() {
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
    inner.phase = Phase::Open;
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
    inner.phase = if connected {
        Phase::Connected
    } else {
        Phase::Open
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
    inner.phase = Phase::Bound;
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
    if inner.phase == Phase::Closed || inner.fd.is_none() {
        return err_bytes("exbadport");
    }
    if data.len() != 2 {
        return err_bytes("einval");
    }
    let backlog = i16::from_be_bytes([data[0], data[1]]) as i32;
    let fd = inner.fd.as_ref().unwrap().as_raw_fd();
    // SAFETY: fd is the socket this descriptor owns.
    let rc = unsafe { libc::listen(fd, backlog) };
    if rc < 0 {
        return err_bytes(errno_name(last_errno()));
    }
    inner.phase = Phase::Listening;
    inner.backlog = backlog;
    ok_bytes(&[])
}

fn connect_socket(sock: &Arc<Sock>, inner: &mut Inner, caller: Pid, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:12064 (INET_REQ_CONNECT), OTP-29.1.1.
    if inner.fd.is_none() || inner.phase == Phase::Closed {
        return err_bytes("exbadport");
    }
    if inner.phase == Phase::Connected {
        return err_bytes("eisconn");
    }
    if inner.phase == Phase::Connecting {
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
    let fd = inner.fd.as_ref().unwrap().as_raw_fd();
    let rc = dest.call(|ptr, len| {
        // SAFETY: ptr/len is the sockaddr this driver built; fd is its socket.
        unsafe { libc::connect(fd, ptr, len) }
    });
    if rc == 0 {
        inner.phase = Phase::Connected;
        return ok_bytes(&[]);
    }
    let err = last_errno();
    // Port of inet_drv.c:12098-12114 (EINPROGRESS → sock_select FD_CONNECT and
    // driver_set_timer), OTP-29.1.1. Completion is tcp_inet_output when the
    // poll set reports the socket writable, not a wait inside this call.
    if err == libc::EINPROGRESS || err == libc::EAGAIN || err == libc::EWOULDBLOCK {
        let aref = alloc_async(inner);
        if timeout == 0 {
            // A zero timer is already due. erts closes the socket
            // (tcp_inet_timeout) and replies `{error, timeout}`.
            inner.take_fd(sock.port().as_deref());
            inner.phase = Phase::Closed;
            emit(
                sock,
                Out::AsyncError {
                    caller,
                    aref,
                    reason: "timeout",
                },
            );
        } else {
            inner.phase = Phase::Connecting;
            inner.connect = Some(Box::new(Waiter {
                monitor: None,
                caller,
                aref,
                deadline: deadline(timeout),
            }));
            inner
                .pending
                .get_or_insert_with(Default::default)
                .push((caller, aref));
        }
        return ok_bytes(&aref.to_be_bytes());
    }
    err_bytes(errno_name(err))
}

enum Accept {
    Reply(Vec<u8>),
    Now(OwnedFd, u16, Vec<u8>),
}

fn accept_socket(sock: &Arc<Sock>, inner: &mut Inner, caller: Pid, data: &[u8]) -> Accept {
    // Port of inet_drv.c:12144 (INET_REQ_ACCEPT), OTP-29.1.1.
    if inner.phase != Phase::Listening || data.len() != 4 {
        return Accept::Reply(err_bytes("einval"));
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let aref = alloc_async(inner);
    match try_accept(inner) {
        Some(Ok(fd)) => {
            let bytes = ok_bytes(&aref.to_be_bytes());
            Accept::Now(fd, aref, bytes)
        }
        Some(Err(err)) => Accept::Reply(err_bytes(errno_name(err))),
        None => {
            if timeout == 0 {
                emit(
                    sock,
                    Out::AsyncError {
                        caller,
                        aref,
                        reason: "timeout",
                    },
                );
            } else {
                // Port of inet_drv.c (INET_REQ_ACCEPT: driver_monitor_process on the caller).
                let monitor = sock.port().and_then(|port| port.monitor(caller.data()));
                inner.accept_q.push_back(Waiter {
                    caller,
                    aref,
                    deadline: deadline(timeout),
                    monitor,
                });
                inner
                    .pending
                    .get_or_insert_with(Default::default)
                    .push((caller, aref));
            }
            Accept::Reply(ok_bytes(&aref.to_be_bytes()))
        }
    }
}

/// A monitored acceptor exited: its accept leaves the queue.
// Port of inet_drv.c (tcp_inet_process_exit), OTP-29.1.1.
fn acceptor_exited(sock: &Arc<Sock>, monitor: u64) {
    {
        let mut inner = sock.inner.lock();
        let (gone, keep): (VecDeque<_>, VecDeque<_>) = inner
            .accept_q
            .take_all()
            .into_iter()
            .partition(|waiter| waiter.monitor == Some(monitor));
        inner.accept_q = keep.into();
        for waiter in &gone {
            drop_pending(&mut inner, waiter.caller, waiter.aref);
        }
    }
    settle(sock);
}

fn try_accept(inner: &Inner) -> Option<Result<OwnedFd, i32>> {
    let listening = inner.fd.as_ref()?;
    match crate::port::accept_cloexec(listening) {
        Ok(accepted) => {
            set_nonblock(accepted.as_raw_fd());
            set_nosigpipe(accepted.as_raw_fd());
            Some(Ok(accepted))
        }
        Err(error) => {
            let err = error.raw_os_error().unwrap_or(libc::EIO);
            if err == libc::EAGAIN || err == libc::EWOULDBLOCK || err == libc::EINTR {
                None
            } else {
                Some(Err(err))
            }
        }
    }
}

fn install_accepted(listen: &Arc<Sock>, fd: OwnedFd, caller: Pid, aref: u16) {
    let _ = listen.id;
    let name = listen.handle().port_name();
    let mut fd = Some(fd);
    // Port of erts/emulator/drivers/common/inet_drv.c:11829-11839 (tcp_inet_copy), OTP-29.1.1.
    let listen_port = listen.handle();
    let created = crate::port::io::create_port(&listen_port, caller.data(), &name, |port| {
        let fd = fd.take().expect("accepted descriptor");
        // Port of inet_drv.c:11795 (tcp_inet_copy), OTP-29.1.1.
        // `active` is not copied here; prim_inet:accept_opts sets it afterwards.
        let born = {
            let inner = listen.inner.lock();
            Inner {
                fd: Some(SockFd::new(fd)),
                domain: inner.domain,
                family_code: inner.family_code,
                phase: Phase::Connected,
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
                ..Inner::default()
            }
        };
        let sock = Arc::new(Sock::with_inner(port.id(), port, born));
        port.start_native(sock);
    });
    let Some(port) = created else {
        // inet_drv.c:11831-11836 (tcp_inet_copy): driver_create_port failed.
        emit(
            listen,
            Out::AsyncError {
                caller,
                aref,
                reason: "system_limit",
            },
        );
        return;
    };
    let id = port.id();
    // Port of inet_drv.c:2514 (send_async_ok_port), OTP-29.1.1.
    emit(
        listen,
        Out::AsyncPort {
            caller,
            aref,
            port: id,
        },
    );
    // The new port stays locked by this thread until the listen port's callback returns
    // (erts_port_handle_xports).
    if let Some(sock) = port.tcp_driver_data() {
        settle(&sock);
    }
}

fn sockname(inner: &Inner) -> Vec<u8> {
    // Port of inet_drv.c:4890 (inet_get_address), OTP-29.1.1.
    match name_of(inner, true) {
        Ok(bytes) => ok_bytes(&bytes),
        Err(reason) => err_bytes(reason),
    }
}

fn peername(inner: &Inner) -> Vec<u8> {
    if inner.phase != Phase::Connected {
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
enum SetoptsAction {
    None,
    Select,
    Deliver,
    Recv,
}

fn setopts(
    port: Option<&Port>,
    inner: &mut Inner,
    data: &[u8],
) -> (ControlBytes, SetoptsAction, bool) {
    // Port of inet_drv.c:6871, 7950-7980 (inet_set_opts), OTP-29.1.1.
    let old_active = inner.active_value;
    let old_was_active = active_is(&inner.active);
    let old_htype = inner.htype;
    let mut emit_passive = false;
    let mut i = 0;
    while i < data.len() {
        let code = data[i];
        i += 1;
        if i + 4 > data.len() {
            return (err_small("einval"), SetoptsAction::None, false);
        }
        let val = i32::from_be_bytes(data[i..i + 4].try_into().unwrap());
        i += 4;
        if !apply_opt(port, inner, code, val, data, &mut i, &mut emit_passive) {
            return (err_small("einval"), SetoptsAction::None, false);
        }
    }
    let action = if inner.phase != Phase::Connected {
        SetoptsAction::None
    } else if !old_was_active && matches!(inner.active_value, 2 | 3) && inner.htype == old_htype {
        SetoptsAction::Recv
    } else if inner.active_value != old_active {
        if active_is(&inner.active) && !old_was_active {
            SetoptsAction::Deliver
        } else {
            SetoptsAction::Select
        }
    } else if active_is(&inner.active) && inner.htype != old_htype {
        SetoptsAction::Deliver
    } else {
        SetoptsAction::None
    };
    (ok_small(), action, emit_passive)
}

fn apply_opt(
    port: Option<&Port>,
    inner: &mut Inner,
    code: u8,
    val: i32,
    data: &[u8],
    i: &mut usize,
    emit_passive: &mut bool,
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
                    *emit_passive = true;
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

fn getstat(inner: &Inner, data: &[u8]) -> Vec<u8> {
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
            8 => put_u32(&mut out, inner.sendq.size() as u32),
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

fn getstatus(inner: &Inner) -> Vec<u8> {
    // Port of inet_drv.c:1026 (INET_STATE_*), OTP-29.1.1.
    let mut flags = 0u32;
    if inner.fd.is_some() {
        flags |= F_OPEN;
    }
    match inner.phase {
        Phase::Listening => flags |= F_LISTEN,
        Phase::Connecting => flags |= F_CON,
        Phase::Connected => flags |= F_ACTIVE,
        Phase::Closed | Phase::Open | Phase::Bound => {}
    }
    if !inner.accept_q.is_empty() {
        flags |= F_ACC;
    }
    if inner.busy {
        flags |= F_BUSY;
    }
    ok_bytes(&flags.to_be_bytes())
}

fn subscribe(inner: &mut Inner, caller: Pid, data: &[u8]) -> Vec<u8> {
    // Port of prim_inet.erl subs_empty_out_q / inet_drv INET_REQ_SUBSCRIBE, OTP-29.1.1.
    let mut out = Vec::new();
    for &code in data {
        if code != 1 {
            return err_bytes("einval");
        }
        out.push(1);
        let queued = inner.sendq.size();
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

/// `send_empty_out_q_msgs`: tell every subscriber that the output queue is empty and forget
/// them. Call it where the queue has just drained or been discarded.
fn send_empty_out_q_msgs(sock: &Sock) {
    let subs = {
        let mut inner = sock.inner.lock();
        if !inner.sendq.is_empty() {
            return;
        }
        inner
            .empty_out_q_subs
            .take()
            .map(|subs| *subs)
            .unwrap_or_default()
    };
    for subscriber in subs {
        emit(sock, Out::EmptyOutQ { subscriber });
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

/// `TCP_REQ_RECV` up to `enq_async`; `start` gets the length and timeout `tcp_recv` then runs
/// with (`tcp_inet_recv`).
fn recv_req(
    inner: &mut Inner,
    caller: Pid,
    data: &[u8],
    start: &mut Option<(usize, u32)>,
) -> Vec<u8> {
    // Port of inet_drv.c:12268 (TCP_REQ_RECV), OTP-29.1.1.
    if inner.peer_closed {
        return err_bytes(close_atom(inner));
    }
    if inner.phase != Phase::Connected {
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
    if inner.recv.is_some() {
        return err_bytes("ealready");
    }
    let aref = alloc_async(inner);
    inner.recv = Some(Recv {
        caller,
        aref,
        deadline: deadline(timeout),
    });
    inner
        .pending
        .get_or_insert_with(Default::default)
        .push((caller, aref));
    *start = Some((length as usize, timeout));
    ok_bytes(&aref.to_be_bytes())
}

fn shutdown_sock(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:12339 (TCP_REQ_SHUTDOWN), OTP-29.1.1.
    if inner.phase != Phase::Connected {
        return err_bytes("enotconn");
    }
    if data.len() != 1 || data[0] > 2 {
        return err_bytes("einval");
    }
    let how = data[0];
    // SHUT_RD is 0, SHUT_WR 1, SHUT_RDWR 2. Output still queued is sent first.
    if how != 0 && inner.sendq.size() > 0 {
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

fn alloc_async(inner: &mut Inner) -> u16 {
    // Port of inet_drv.c:1549 (NEW_ASYNC_ID), OTP-29.1.1.
    let id = inner.op_ref;
    inner.op_ref = inner.op_ref.wrapping_add(1);
    id
}

fn deadline(timeout: u32) -> Option<Instant> {
    if timeout == INFINITY {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(u64::from(timeout)))
    }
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

/// Send queued output until the queue is empty or the socket would block.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14295-14361 (`tcp_inet_output`
/// send loop), OTP-29.1.1: `driver_peekq`, one `sock_sendv` of at most `MAX_VSIZE`
/// entries, then `driver_deq` of the bytes written. Queued bytes are not copied.
fn flush_send(sock: &Sock, inner: &mut Inner) -> Option<i32> {
    // Port of erts/emulator/drivers/common/inet_drv.c:14291-14295, OTP-29.1.1: with
    // TCP_ADDF_SENDFILE set, output goes through tcp_inet_sendfile, which sends only the
    // `ioq_skip` bytes queued before the file; the rest waits for the file to finish.
    if inner.sendfile.is_some() {
        return None;
    }
    let fd = inner.fd.as_ref()?;
    let fd = fd.as_raw_fd();
    while !inner.sendq.is_empty() {
        let n = sock_sendv(fd, inner.sendq.peekq(max_vsize()));
        if n > 0 {
            inner.sendq.deq(n as usize);
        } else if n < 0 {
            let err = last_errno();
            if err == libc::EAGAIN || err == libc::EWOULDBLOCK || err == libc::EINTR {
                break;
            }
            inner.sendq.clear();
            return Some(err);
        } else {
            break;
        }
    }
    release_unbusy(sock, inner);
    None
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
// Port of erts/emulator/beam/erl_io_queue.c (`erts_ioq_enqv`, `erts_ioq_deq`, `erts_ioq_peekq`),
// OTP-29.1.1.
#[derive(Default)]
struct SendQueue(Option<Pin<Box<ErtsIOQueue>>>);

impl SendQueue {
    /// The queue, allocated first when the socket has none.
    fn queue(&mut self) -> Pin<&mut ErtsIOQueue> {
        self.0
            .get_or_insert_with(|| ErtsIOQueue::boxed(ErtsAlcType::IOQ, true))
            .as_mut()
    }

    fn size(&self) -> usize {
        self.0.as_ref().map_or(0, |queue| queue.size())
    }

    fn is_empty(&self) -> bool {
        self.size() == 0
    }

    fn enqv(&mut self, ev: &ErlIOVec, skip: usize) {
        if ev.size > skip {
            let _ = self.queue().enqv(crate::drv::mem::iovec_as_erts(ev), skip);
        }
    }

    fn head(&self) -> Option<&[u8]> {
        self.0.as_ref()?.head_bytes()
    }

    fn peekq(&self, max: usize) -> &[libc::iovec] {
        self.0.as_ref().map_or(&[], |queue| queue.peekq_iov(max))
    }

    fn deq(&mut self, n: usize) {
        if let Some(queue) = self.0.as_mut() {
            let _ = queue.as_mut().deq(n);
        }
    }

    fn clear(&mut self) {
        if let Some(queue) = self.0.as_mut() {
            queue.as_mut().clear();
        }
    }
}

/// The queue dropped to the low watermark: a busy sender is released and gets `ok`.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14350-14360 (tcp_inet_output) and
/// :14006-14021 (tcp_sendfile_completed), OTP-29.1.1.
fn release_unbusy(sock: &Sock, inner: &mut Inner) {
    if inner.busy && inner.sendq.size() <= inner.low.max(0) as usize {
        inner.busy = false;
        if let Some(port) = sock.port() {
            port.set_busy_port(false);
        }
        // If we have a timer then cancel it, and send ok to the client.
        cancel_send_timer(inner);
        inet_reply(sock, inner, None, None);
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

/// How a sendfile ended, reported once the socket lock is released.
enum SendfileEnd {
    Completed {
        bytes_sent: u64,
    },
    Aborted {
        reason: &'static str,
        error: &'static str,
        active: bool,
    },
}

// Port of erts/emulator/drivers/common/inet_drv.c:12380-12441 (TCP_REQ_SENDFILE with
// HAVE_SENDFILE), OTP-29.1.1.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sendfile_req(
    sock: &Sock,
    port: Option<&Port>,
    inner: &mut Inner,
    data: &[u8],
    end: &mut Option<SendfileEnd>,
) -> Vec<u8> {
    const REQUIRED_LEN: usize = std::mem::size_of::<i32>() + std::mem::size_of::<u64>() * 2;
    if data.len() != REQUIRED_LEN {
        return err_bytes("einval");
    } else if inner.phase != Phase::Connected || inner.fd.is_none() {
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
        ioq_skip: inner.sendq.size(),
        dup_file_fd,
        bytes_sent: 0,
        offset,
        length,
    }));
    // See if we can finish sending without selecting & rescheduling. An unfinished
    // file keeps the socket selected for write in `io_loop`.
    *end = tcp_inet_sendfile(sock, port, inner);
    ok_bytes(&[])
}

// Port of erts/emulator/drivers/common/inet_drv.c:12442-12444 (TCP_REQ_SENDFILE without
// HAVE_SENDFILE), OTP-29.1.1: configure checks sendfile only on Linux, the BSDs and Darwin.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sendfile_req(
    _sock: &Sock,
    _port: Option<&Port>,
    _inner: &mut Inner,
    _data: &[u8],
    _end: &mut Option<SendfileEnd>,
) -> Vec<u8> {
    err_bytes("enotsup")
}

/// Send the queue's head and then the file; `None` while the socket would block.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14077-14227 (tcp_inet_sendfile),
/// OTP-29.1.1.
fn tcp_inet_sendfile(sock: &Sock, port: Option<&Port>, inner: &mut Inner) -> Option<SendfileEnd> {
    enum Step {
        Blocked,
        Completed,
        SocketError(i32),
    }
    let s = inner.fd.as_ref()?.as_raw_fd();
    let step = 'done: {
        let sf = inner.sendfile.as_mut()?;
        // If there was any data in the queue by the time sendfile was issued, it goes
        // first. Busy status is not cleared until the file is sent.
        while sf.ioq_skip > 0 {
            assert!(
                inner.sendq.size() >= sf.ioq_skip,
                "ioq smaller than sendfile.ioq_skip"
            );
            let Some(head) = inner.sendq.head() else {
                panic!("ioq empty when sendfile.ioq_skip > 0");
            };
            let bytes_to_send = sf.ioq_skip.min(head.len());
            // SAFETY: s is the connected socket this driver owns and head holds at
            // least bytes_to_send initialized bytes.
            let n = unsafe { libc::send(s, head.as_ptr().cast(), bytes_to_send, 0) };
            if n >= 0 {
                sf.ioq_skip -= n as usize;
                inner.sendq.deq(n as usize);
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
        Step::Blocked => None,
        Step::Completed => Some(tcp_sendfile_completed(sock, inner)),
        Step::SocketError(err) => {
            let reason = tcp_sendfile_aborted(err);
            // tcp_send_error closes the socket; the sendfile state stays until the port
            // stops, as in erts.
            let SendOutcome::Failed { error, active } = send_failed(port, inner, err) else {
                unreachable!("send_failed always fails");
            };
            Some(SendfileEnd::Aborted {
                reason,
                error,
                active,
            })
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
fn tcp_sendfile_completed(sock: &Sock, inner: &mut Inner) -> SendfileEnd {
    // Clears TCP_ADDF_SENDFILE and closes the dup'ed descriptor.
    let bytes_sent = inner.sendfile.take().map_or(0, |sf| sf.bytes_sent);
    // Busy status was deferred until now; more data may have been queued meanwhile.
    release_unbusy(sock, inner);
    // An empty queue deselects FD_WRITE in `io_loop`; `finish_sendfile` sends the
    // empty_out_q messages before the sendfile result.
    SendfileEnd::Completed { bytes_sent }
}

/// Port of erts/emulator/drivers/common/inet_drv.c:14048-14075 (tcp_sendfile_aborted),
/// OTP-29.1.1: the reason in `{sendfile, S, {error, Reason}}`.
fn tcp_sendfile_aborted(socket_error: i32) -> &'static str {
    match socket_error {
        libc::ECONNRESET | libc::ENOTCONN | libc::EPIPE => "closed",
        _ => errno_name(socket_error),
    }
}

/// Deliver the end of a sendfile to the port owner (`desc->inet.dport`).
fn finish_sendfile(sock: &Arc<Sock>, end: SendfileEnd) {
    let owner = sock.handle().owner_pid();
    match end {
        SendfileEnd::Completed { bytes_sent } => {
            // Port of inet_drv.c:14006-14021, OTP-29.1.1: the busy sender's reply first.
            send_empty_out_q_msgs(sock);
            emit(
                sock,
                Out::Sendfile {
                    owner,
                    result: Ok(bytes_sent),
                },
            );
        }
        SendfileEnd::Aborted {
            reason,
            error,
            active,
        } => {
            emit(
                sock,
                Out::Sendfile {
                    owner,
                    result: Err(reason),
                },
            );
            // Port of erts/emulator/drivers/common/inet_drv.c:13638-13653, OTP-29.1.1
            // (tcp_send_or_shutdown_error, active): tcp_error/tcp_closed, but no
            // inet_reply while TCP_ADDF_SENDFILE is set.
            if active {
                if error == "econnreset" {
                    emit(
                        sock,
                        Out::TcpError {
                            owner,
                            reason: "econnreset",
                        },
                    );
                }
                emit(sock, Out::TcpClosed { owner });
                if sock.inner.lock().exit_on_close {
                    driver_exit(sock);
                }
            }
            send_empty_out_q_msgs(sock);
        }
    }
}

fn close_atom(inner: &Inner) -> &'static str {
    if inner.reset { "econnreset" } else { "closed" }
}

// An `Arc<Sock>` should stay within the 384-byte size class of the system allocator.
const _: () = assert!(std::mem::size_of::<Sock>() <= 368);

pub(crate) struct Sock {
    id: Term,
    handle: crate::drv::WeakPortRef,
    /// `tcp_inet_stop` ran: the port no longer has socket data.
    stopped: AtomicBool,
    inner: Mutex<Inner>,
    /// Serializes taking packets from the receive buffer with emitting them, which happens
    /// after `inner` is released.
    ///
    /// Port of erts/emulator/beam/erl_port_task.c:1677 (erts_port_task_execute), OTP-29.1.1:
    /// one thread at a time executes a port's tasks, so the packets a callback takes from
    /// the receive buffer reach the owner (or `erts_net_message`) in buffer order.
    io: Mutex<()>,
}

impl Sock {
    /// `driver_sizeq` of the port's output queue, for `port_info(Port, queue_size)`.
    pub(crate) fn out_queue_size(&self) -> usize {
        self.inner.lock().sendq.size()
    }

    fn new(id: Term, port: &crate::drv::PortRef) -> Self {
        Self::with_inner(id, port, Inner::default())
    }

    fn with_inner(id: Term, handle: &crate::drv::PortRef, inner: Inner) -> Self {
        Self {
            id,
            handle: handle.downgrade(),
            stopped: AtomicBool::new(false),
            inner: Mutex::new(inner),
            io: Mutex::new(()),
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn handle(&self) -> crate::drv::PortRef {
        self.handle.upgrade().expect("live inet port handle")
    }

    /// The `Port` this socket is the driver data of.
    fn port(&self) -> Option<crate::drv::PortRef> {
        self.handle.upgrade()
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
    /// Events selected through `driver_select` (`FD_READ`, `FD_WRITE`).
    readable: bool,
    writable: bool,
}

impl SockFd {
    fn new(fd: OwnedFd) -> Self {
        Self {
            select_fd: fd.as_raw_fd(),
            fd,
            readable: false,
            writable: false,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Closed,
    Open,
    Bound,
    Listening,
    Connecting,
    Connected,
}

#[derive(Clone, Copy)]
enum Active {
    Passive,
    True,
    Once,
    Multi,
}

struct Waiter {
    caller: Pid,
    aref: u16,
    deadline: Option<Instant>,
    /// `driver_monitor_process` of an accepting process (`ar->mon`).
    monitor: Option<u64>,
}

/// `driver_demonitor_process` once an accept no longer waits.
fn demonitor_waiter(port: Option<&Port>, waiter: &Waiter) {
    if let (Some(monitor), Some(port)) = (waiter.monitor, port) {
        port.demonitor(monitor);
    }
}

struct Recv {
    caller: Pid,
    aref: u16,
    deadline: Option<Instant>,
}

/// The acceptors waiting on a listening socket: allocated by the first one, so a connected
/// socket carries only the pointer (erts keeps `tcp_descriptor.inet.acceptor` as a list head).
// Boxed on purpose: an empty `VecDeque` is 32 bytes of every connected socket, the pointer is 8.
#[allow(clippy::box_collection)]
#[derive(Default)]
struct WaiterQueue(Option<Box<VecDeque<Waiter>>>);

impl WaiterQueue {
    fn push_back(&mut self, waiter: Waiter) {
        self.0
            .get_or_insert_with(Default::default)
            .push_back(waiter);
    }

    fn pop_front(&mut self) -> Option<Waiter> {
        self.0.as_mut()?.pop_front()
    }

    fn is_empty(&self) -> bool {
        self.0.as_ref().is_none_or(|queue| queue.is_empty())
    }

    fn iter(&self) -> impl Iterator<Item = &Waiter> {
        self.0.iter().flat_map(|queue| queue.iter())
    }

    fn take_all(&mut self) -> VecDeque<Waiter> {
        self.0.take().map(|queue| *queue).unwrap_or_default()
    }
}

impl From<VecDeque<Waiter>> for WaiterQueue {
    fn from(queue: VecDeque<Waiter>) -> Self {
        Self((!queue.is_empty()).then(|| Box::new(queue)))
    }
}

struct Inner {
    fd: Option<SockFd>,
    /// The deadline the port timer is armed for (`driver_set_timer`).
    timer_at: Option<Instant>,
    domain: i32,
    family_code: u8,
    phase: Phase,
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
    op_ref: u16,
    /// The input buffer fields of `tcp_descriptor`, boxed so the socket record stays in its
    /// allocator size class (`RefcBinary` is four words where erts keeps one pointer).
    inp: Box<TcpInput>,
    sendq: SendQueue,
    // Boxed on purpose: the pointer is 8 bytes where an empty `Vec` is 24.
    #[allow(clippy::box_collection)]
    empty_out_q_subs: Option<Box<Vec<Pid>>>,
    /// `Some` while TCP_ADDF_SENDFILE is set.
    sendfile: Option<Box<Sendfile>>,
    recv: Option<Recv>,
    accept_q: WaiterQueue,
    connect: Option<Box<Waiter>>,
    // Boxed on purpose: the pointer is 8 bytes where an empty `Vec` is 24.
    #[allow(clippy::box_collection)]
    pending: Option<Box<Vec<(Pid, u16)>>>,
    /// `desc->inet.caller` and `caller_ref` (allocated, as `caller_ref.tag_buf`) of the
    /// sender whose reply waits on the busy port (`tcp_sendv` returned 1); reset by the reply
    /// (inet_reply_finish).
    caller: Option<Box<(Pid, [u32; 3])>>,
    /// `INET_F_BUSY`: a sender waits for the queue to drop to the low watermark.
    busy: bool,
    /// `desc->busy_on_send`: the `tcp_inet_send_timeout` multi-timer (`MultiTimerData`) and
    /// when it fires.
    send_timer: Option<Box<Instant>>,
    peer_closed: bool,
    /// `TCP_ADDF_PENDING_SHUT_WR` (1) / `TCP_ADDF_PENDING_SHUT_RDWR` (2): shutdown once the
    /// output queue has drained. The flag stays set afterwards, as in erts.
    pending_shut: u8,
    /// `TCP_ADDF_SHUTDOWN_WR_DONE`.
    shutdown_wr_done: bool,
    /// Read or send observed ECONNRESET (or show_econnreset mapped EPIPE).
    reset: bool,
    closed_sent: bool,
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
            timer_at: None,
            domain: libc::AF_INET,
            family_code: AF_INET_CODE,
            phase: Phase::Closed,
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
            op_ref: 0,
            inp: Box::default(),
            sendq: SendQueue::default(),
            empty_out_q_subs: None,
            sendfile: None,
            recv: None,
            accept_q: WaiterQueue::default(),
            connect: None,
            pending: None,
            caller: None,
            busy: false,
            send_timer: None,
            peer_closed: false,
            pending_shut: 0,
            shutdown_wr_done: false,
            reset: false,
            closed_sent: false,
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

// g_inet_udp
// g_inet_udp
pub(crate) fn split_caller(data: &[u8]) -> Option<([u32; 3], &[u8])> {
    if data.len() < 2 {
        return None;
    }
    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
    if data.len() < 2 + n {
        return None;
    }
    let ids = decode_local_ref(&data[2..2 + n])?;
    Some((ids, &data[2 + n..]))
}

fn decode_local_ref(bytes: &[u8]) -> Option<[u32; 3]> {
    // Port of erts/emulator/beam/external.c LOCAL_EXT + NEW_REFERENCE_EXT, OTP-29.1.1.
    let mut i = 0;
    if bytes.first() == Some(&131) {
        i = 1;
    }
    if bytes.get(i) == Some(&121) {
        i += 5;
    }
    if bytes.get(i) != Some(&90) {
        return None;
    }
    i += 1;
    let n = u16::from_be_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]) as usize;
    i += 2;
    if bytes.get(i) != Some(&106) {
        return None;
    }
    i += 1;
    i += 4;
    if n < 3 || bytes.len() < i + 12 {
        return None;
    }
    let mut ids = [0u32; 3];
    for id in &mut ids {
        *id = u32::from_be_bytes(bytes[i..i + 4].try_into().ok()?);
        i += 4;
    }
    Some(ids)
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

/// The messages one callback delivers, in order; a packet is usually one.
type Outs = smallvec::SmallVec<[Out; 1]>;

enum Out {
    AsyncError {
        caller: Pid,
        aref: u16,
        reason: &'static str,
    },
    AsyncOk {
        caller: Pid,
        aref: u16,
    },
    AsyncPort {
        caller: Pid,
        aref: u16,
        port: Term,
    },
    InetReply {
        caller: Pid,
        ids: [u32; 3],
        error: Option<&'static str>,
    },
    TcpMessage {
        to: Pid,
        message: MessageNode,
    },
    TcpClosed {
        owner: Pid,
    },
    TcpError {
        owner: Pid,
        reason: &'static str,
    },
    TcpPassive {
        owner: Pid,
    },
    PortData {
        owner: Pid,
        bytes: Vec<u8>,
    },
    Sendfile {
        owner: Pid,
        result: Result<u64, &'static str>,
    },
    EmptyOutQ {
        subscriber: Pid,
    },
}

fn output_list_len(sock: &Sock, out: &Out) -> usize {
    match out {
        Out::PortData { bytes, .. } => {
            let inner = sock.inner.lock();
            output_list_len_from_options(bytes.len(), inner.binary, inner.header)
        }
        _ => 0,
    }
}

fn output_list_len_from_options(bytes_len: usize, binary: bool, header: i32) -> usize {
    let header = if header < 0 {
        bytes_len
    } else {
        header as usize
    };
    if !binary || header > bytes_len {
        bytes_len
    } else {
        header
    }
}

fn emit(sock: &Sock, out: Out) {
    let Some((to, message)) = output_message(sock, out) else {
        return;
    };
    let _ = sock.handle().scheduler().send_node(to, message);
}

/// Deliver the messages of one port task. Each receiver's ordered output is published as a
/// block with one wake decision, so a receiver is scheduled once per task, not per message.
///
/// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_execute runs the task to a
/// scheduling boundary) and erl_proc_sig_queue.h (erts_proc_notify_new_message), OTP-29.1.1.
fn emit_block(sock: &Sock, mut outs: Outs) {
    // One message (the usual case of one received packet) goes out as `emit` does.
    if outs.len() == 1 {
        if let Some(out) = outs.pop() {
            emit(sock, out);
        }
        return;
    }
    let mut pending: Vec<(Pid, Vec<MessageNode>)> = Vec::new();
    for out in outs {
        let Some((to, message)) = output_message(sock, out) else {
            continue;
        };
        if let Some((_, messages)) = pending.iter_mut().find(|(current, _)| *current == to) {
            messages.push(message);
        } else {
            pending.push((to, vec![message]));
        }
    }
    if pending.is_empty() {
        return;
    }
    let sched = sock.handle().scheduler();
    for (to, mut messages) in pending {
        if messages.len() == 1 {
            let _ = sched.send_node(to, messages.remove(0));
        } else {
            let _ = sched.send_node_block(to, messages);
        }
    }
}

fn output_message(sock: &Sock, out: Out) -> Option<(Pid, MessageNode)> {
    // Distribution ports feed the emulator decoder, not the port owner.
    // Port of inet_drv.c + dist.c:2017 (erts_net_message), OTP-29.1.1.
    if let Out::PortData { bytes, .. } = &out
        && let Some(dep) = sock
            .handle
            .upgrade()
            .and_then(|handle| handle.dist_entry())
            .filter(|dep| crate::node_tables::dep_controls_port(dep, sock.id))
    {
        crate::dist::ingest_port_data(&dep, sock.id, bytes);
        return None;
    }
    let out = match out {
        Out::TcpMessage { to, message } => return Some((to, message)),
        out => out,
    };
    let port = sock.id;
    // The hot shapes are built in the node's own heap fragment, sized exactly as
    // driver_deliver_term sizes its term specification (io.c erts_factory_message_create).
    if let Out::InetReply {
        caller,
        ids,
        error: None,
    } = &out
    {
        // {inet_reply, Port, ok, Ref}: a 5-word tuple and a 3-word reference.
        let node = Message::node_built(8, |heap| {
            let tag = TermBuilder::new(heap).local_ref(*ids);
            TermBuilder::new(heap)
                .tuple(&[
                    crate::inet_drv::am().inet_reply,
                    port,
                    Term::atom(arinsal_term::atoms::OK),
                    tag,
                ])
                .ok()
                .map(|term| (*caller, term))
        });
        if node.is_some() {
            return node;
        }
    }
    // Port of inet_drv.c:3987-4005 (tcp_message uses LOAD_STRING sized to the
    // complete packet), OTP-29.1.1. List-mode packets need two heap words per byte.
    let words = match out {
        // Fixed-shape status messages, sized as the term specification of driver_deliver_term:
        // {inet_async, Port, Ref, ok | {error, R} | {ok, Port}}, {inet_reply, Port, Status, Ref},
        // {tcp_closed, Port}, {tcp_error, Port, R}, {tcp_passive, Port}, {empty_out_q, Port},
        // {sendfile, Port, {ok, Lo, Hi} | {error, R}}.
        Out::AsyncOk { .. } => 5,
        Out::AsyncError { .. } | Out::AsyncPort { .. } => 8,
        Out::InetReply { .. } => 11,
        Out::TcpClosed { .. } | Out::TcpPassive { .. } | Out::EmptyOutQ { .. } => 3,
        Out::TcpError { .. } => 4,
        Out::Sendfile { .. } => 8,
        _ => 128usize.saturating_add(output_list_len(sock, &out).saturating_mul(2)),
    };
    // The term is built in the fragment that is queued, as driver_deliver_term does
    // (io.c:5658), not copied out of a scratch heap.
    Message::node_built(words, |heap| match &out {
        Out::AsyncError {
            caller,
            aref,
            reason,
        } => error_tuple(heap, reason)
            .and_then(|status| message_async(heap, port, *aref, status))
            .map(|term| (*caller, term)),
        Out::AsyncOk { caller, aref } => {
            message_async(heap, port, *aref, Term::atom(arinsal_term::atoms::OK))
                .map(|term| (*caller, term))
        }
        Out::AsyncPort {
            caller,
            aref,
            port: born,
        } => {
            let born = *born;
            let status = TermBuilder::new(heap)
                .tuple(&[Term::atom(arinsal_term::atoms::OK), born])
                .ok();
            status.and_then(|status| {
                message_async(heap, port, *aref, status).map(|term| (*caller, term))
            })
        }
        Out::InetReply { caller, ids, error } => {
            let status = if let Some(reason) = error {
                error_tuple(heap, reason)
            } else {
                Some(Term::atom(arinsal_term::atoms::OK))
            };
            let tag = TermBuilder::new(heap).local_ref(*ids);
            status.and_then(|status| {
                TermBuilder::new(heap)
                    .tuple(&[crate::inet_drv::am().inet_reply, port, status, tag])
                    .ok()
                    .map(|term| (*caller, term))
            })
        }
        Out::TcpMessage { .. } => unreachable!("TCP message was already dispatched"),
        Out::TcpClosed { owner } => TermBuilder::new(heap)
            .tuple(&[crate::inet_drv::am().tcp_closed, port])
            .ok()
            .map(|term| (*owner, term)),
        Out::TcpError { owner, reason } => TermBuilder::new(heap)
            .tuple(&[
                crate::inet_drv::am().tcp_error,
                port,
                crate::atom_cache::put(reason),
            ])
            .ok()
            .map(|term| (*owner, term)),
        Out::TcpPassive { owner } => TermBuilder::new(heap)
            .tuple(&[crate::inet_drv::am().tcp_passive, port])
            .ok()
            .map(|term| (*owner, term)),
        Out::PortData { owner, bytes } => data_term(sock, heap, bytes)
            .and_then(|data| {
                TermBuilder::new(heap)
                    .tuple(&[Term::atom(arinsal_term::atoms::DATA), data])
                    .ok()
            })
            .and_then(|data| TermBuilder::new(heap).tuple(&[port, data]).ok())
            .map(|term| (*owner, term)),
        Out::EmptyOutQ { subscriber } => TermBuilder::new(heap)
            .tuple(&[crate::inet_drv::am().empty_out_q, port])
            .ok()
            .map(|term| (*subscriber, term)),
        Out::Sendfile { owner, result } => {
            // Port of inet_drv.c:14032-14043 ({sendfile, S, {ok, SentLow, SentHigh}}) and
            // :14055-14072 ({sendfile, S, {error, Reason}}), OTP-29.1.1.
            let status = match result {
                Ok(bytes_sent) => TermBuilder::new(heap)
                    .tuple(&[
                        Term::atom(arinsal_term::atoms::OK),
                        Term::small((bytes_sent & 0xFFFF_FFFF) as i64).unwrap(),
                        Term::small((bytes_sent >> 32) as i64).unwrap(),
                    ])
                    .ok(),
                Err(reason) => error_tuple(heap, reason),
            };
            status
                .and_then(|status| {
                    TermBuilder::new(heap)
                        .tuple(&[crate::inet_drv::am().sendfile, port, status])
                        .ok()
                })
                .map(|term| (*owner, term))
        }
    })
}

fn message_async(
    heap: &mut (impl HeapAlloc + ?Sized),
    port: Term,
    aref: u16,
    status: Term,
) -> Option<Term> {
    // Port of inet_drv.c:2493 (send_async_ok / send_async_error), OTP-29.1.1.
    TermBuilder::new(heap)
        .tuple(&[
            crate::inet_drv::am().inet_async,
            port,
            Term::small(i64::from(aref)).unwrap(),
            status,
        ])
        .ok()
}

fn error_tuple(heap: &mut (impl HeapAlloc + ?Sized), reason: &'static str) -> Option<Term> {
    TermBuilder::new(heap)
        .tuple(&[
            Term::atom(arinsal_term::atoms::ERROR),
            crate::atom_cache::put(reason),
        ])
        .ok()
}

fn data_term(sock: &Sock, heap: &mut (impl HeapAlloc + ?Sized), bytes: &[u8]) -> Option<Term> {
    let (binary, hsz) = {
        let inner = sock.inner.lock();
        (inner.binary, inner.header)
    };
    data_term_with_options(heap, bytes, None, binary, hsz)
}

/// Words of the term `data_term_with_options` builds for `len` packet bytes.
// Port of erts/emulator/beam/io.c (driver_deliver_term sizing of LOAD_STRING / LOAD_BINARY and
// the header list cells), OTP-29.1.1.
fn data_words(len: usize, binary: bool, header: i32) -> usize {
    let hsz = if header < 0 { len } else { header as usize };
    if !binary || hsz > len {
        return 2 * len;
    }
    2 * hsz + drv_binary_words(len - hsz)
}

/// Words of an `ERL_DRV_BINARY` / `ERL_DRV_BUF2BINARY` of `len` bytes: a heap binary is two
/// words and the payload; a larger one is a BinRef and a SubBits.
// Port of erts/emulator/beam/io.c (driver_deliver_term: heap_bits_size / ERL_REFC_BITS_SIZE),
// OTP-29.1.1.
fn drv_binary_words(len: usize) -> usize {
    if len <= crate::drv::ERL_ONHEAP_BINARY_LIMIT {
        2 + len.div_ceil(8)
    } else {
        8
    }
}

/// `{tcp, Port, Data}` built in its own message node.
fn tcp_node(
    to: Pid,
    port: Term,
    bytes: &[u8],
    source: Option<(&arinsal_term::RefcBinary, usize)>,
    binary: bool,
    header: i32,
) -> Option<MessageNode> {
    Message::node_built(4 + data_words(bytes.len(), binary, header), |heap| {
        let data = data_term_with_options(heap, bytes, source, binary, header)?;
        TermBuilder::new(heap)
            .tuple(&[crate::inet_drv::am().tcp, port, data])
            .ok()
            .map(|term| (to, term))
    })
    .map(|(_, node)| node)
}

fn data_term_with_options(
    heap: &mut (impl HeapAlloc + ?Sized),
    bytes: &[u8],
    source: Option<(&arinsal_term::RefcBinary, usize)>,
    binary: bool,
    header: i32,
) -> Option<Term> {
    // Port of inet_drv.c:4000 (list, or [H1..Hsz | Binary]), OTP-29.1.1.
    let mut builder = TermBuilder::new(heap);
    let hsz = if header < 0 {
        bytes.len()
    } else {
        header as usize
    };
    if !binary || hsz > bytes.len() {
        return Some(builder.bytes_to_list(bytes));
    }
    let rest = bytes.len() - hsz;
    let mut tail = match source {
        // Port of io.c (driver_deliver_term, ERL_DRV_BINARY): a large binary is referenced.
        Some((bin, offset)) if rest > crate::drv::ERL_ONHEAP_BINARY_LIMIT => {
            builder.refc_slice(bin, offset + hsz, rest).ok()?
        }
        _ => builder.binary(&bytes[hsz..]),
    };
    for byte in bytes[..hsz].iter().rev() {
        tail = builder.cons(Term::small(i64::from(*byte)).unwrap(), tail);
    }
    Some(tail)
}

fn drop_pending(inner: &mut Inner, caller: Pid, aref: u16) {
    if let Some(pending) = inner.pending.as_mut() {
        pending.retain(|(c, r)| *c != caller || *r != aref);
    }
}

fn try_io(sock: &Arc<Sock>, writable_ready: bool) {
    // Port of erts/emulator/sys/common/erl_check_io.c:2098-2109, OTP-29.1.1: oready
    // runs before iready for one fd.
    if writable_ready {
        tcp_inet_output(sock);
        // The blocked sender's reply goes out when the queue drains (tcp_inet_output), ahead
        // of whatever the input side finds.
    }
    // Port of inet_drv.c:13461 (tcp_inet_input: accept on a listening socket, else
    // tcp_recv(desc, 0)).
    if sock.inner.lock().phase == Phase::Listening {
        pull_accept(sock);
    }
    let result = tcp_recv_sock(sock, 0);
    // `tcp_recv_sock` flushes the output queue too: a sender released by that goes before
    // the close.
    if sock.inner.lock().sendfile.is_none() {
        send_empty_out_q_msgs(sock);
    }
    if let Err(fail) = result {
        recv_failed(sock, fail);
    }
    let connect_done = {
        let mut inner = sock.inner.lock();
        if writable_ready && inner.phase == Phase::Connecting {
            poll_connect(&mut inner)
        } else {
            None
        }
    };
    if let Some(out) = connect_done {
        emit(sock, out);
    }
    // Passive EOF is remembered; `{active, true}` must still emit `{tcp_closed,S}`.
    deliver_pending_close(sock);
}

/// Write queued output once the poll set reports the connected socket writable.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14289-14361, OTP-29.1.1
/// (`tcp_inet_output`, connected branch): send from the driver queue until it is
/// empty or the socket would block, and drop the busy state at the low watermark
/// (`release_unbusy` replies to the busy sender).
/// The output callback runs whether or not the owner has a receive pending, so a
/// passive socket whose owner is blocked in `gen_tcp:send/2` still drains. The
/// write selection follows the queue: `sock_select` selects for write only while
/// `sendq` is non-empty or a sendfile is unfinished (inet_drv.c:14302-14303 deselects
/// when the queue is empty).
fn tcp_inet_output(sock: &Arc<Sock>) {
    let failure = {
        let mut inner = sock.inner.lock();
        // Port of erts/emulator/drivers/common/inet_drv.c:14291-14295, OTP-29.1.1: with
        // TCP_ADDF_SENDFILE set, output continues the file instead of the queue.
        if inner.phase == Phase::Connected && inner.sendfile.is_some() {
            let end = tcp_inet_sendfile(sock, sock.port().as_deref(), &mut inner);
            drop(inner);
            if let Some(end) = end {
                finish_sendfile(sock, end);
            }
            return;
        }
        if inner.phase != Phase::Connected || inner.sendq.is_empty() {
            return;
        }
        let (err, shutdown_error) = match flush_send(sock, &mut inner) {
            Some(err) => (err, false),
            None => {
                let failed = if inner.sendq.is_empty() && inner.pending_shut != 0 {
                    shutdown_async(&mut inner)
                } else {
                    None
                };
                let Some(err) = failed else {
                    drop(inner);
                    send_empty_out_q_msgs(sock);
                    return;
                };
                (err, true)
            }
        };
        // Port of inet_drv.c:13690-13720 (tcp_send_error) and :13613-13688
        // (tcp_send_or_shutdown_error), OTP-29.1.1: the blocked senders get the
        // error reply; an active socket also gets `tcp_closed`.
        let outcome = if shutdown_error {
            send_or_shutdown_failed(sock.port().as_deref(), &mut inner, err)
        } else {
            send_failed(sock.port().as_deref(), &mut inner, err)
        };
        match outcome {
            SendOutcome::Failed { error, active } => (error, active),
            SendOutcome::Reply(_) | SendOutcome::Busy => return,
        }
    };
    let (error, active) = failure;
    send_error_reported(sock, None, error, active);
}

fn deliver_pending_close(sock: &Arc<Sock>) {
    // Port of inet_drv.c:7001 (inet_set_opts active while INET_STATE_CLOSED), OTP-29.1.1.
    let (owner, exit_on_close, delayed_reset) = {
        let mut inner = sock.inner.lock();
        if !inner.peer_closed || inner.closed_sent || !active_is(&inner.active) {
            return;
        }
        inner.closed_sent = true;
        // TCP_ADDF_DELAYED_ECONNRESET: the reset that closed the passive socket is reported
        // once, as `{tcp_error, S, econnreset}` ahead of `tcp_closed`.
        let delayed_reset = std::mem::take(&mut inner.reset);
        (
            sock.handle().owner_pid(),
            inner.exit_on_close,
            delayed_reset,
        )
    };
    if delayed_reset {
        emit(
            sock,
            Out::TcpError {
                owner,
                reason: "econnreset",
            },
        );
    }
    emit(sock, Out::TcpClosed { owner });
    if exit_on_close {
        driver_exit(sock);
    }
}

/// `tcp_deliver(desc, 0)` from a setopts that changed the active mode (`inet_set_opts`
/// returned 1), its messages delivered after it.
// Port of erts/emulator/drivers/common/inet_drv.c:11137 (INET_REQ_SETOPTS → tcp_deliver),
// OTP-29.1.1.
fn satisfy(sock: &Arc<Sock>) {
    let _io = sock.io.lock();
    let outs = {
        let mut inner = sock.inner.lock();
        let mut outs = Outs::new();
        let owner = sock.handle().owner_pid();
        let _ = tcp_deliver(&mut inner, sock.id, owner, &mut outs, 0);
        outs
    };
    emit_block(sock, outs);
}

/// How `tcp_recv` ended when it did not return a count.
enum RecvFail {
    /// `tcp_recv_closed`.
    Closed,
    /// `tcp_recv_error` with a read error (errno).
    Error(i32),
    /// `tcp_recv_error(EMSGSIZE)`, already reported by `packet_error`; `true` when the port
    /// exits.
    Packet(bool),
}

/// `tcp_recv` with the descriptor locked, then its messages, then the close or read error it
/// ended with.
// Port of erts/emulator/drivers/common/inet_drv.c:13599 (tcp_inet_input → tcp_recv),
// :12309 (TCP_REQ_RECV → tcp_recv) and :11146 (INET_REQ_SETOPTS → tcp_recv), OTP-29.1.1.
fn tcp_recv_sock(sock: &Arc<Sock>, request_len: usize) -> Result<i32, RecvFail> {
    let io = sock.io.lock();
    let mut outs = Outs::new();
    let result = {
        let mut inner = sock.inner.lock();
        // Port of inet_drv.c:2819 (sock_select only while active or receiving).
        // A passive socket must leave the FIN unread so `{active, true}` still
        // observes it and emits `{tcp_closed, S}`.
        let want_read = inner.phase == Phase::Connected
            && inner.fd.is_some()
            && !inner.peer_closed
            && (active_is(&inner.active) || inner.recv.is_some());
        if !want_read {
            return Ok(0);
        }
        let handle = sock.handle();
        let result = tcp_recv(&handle, sock.id, &mut inner, request_len, &mut outs);
        let _ = flush_send(sock, &mut inner);
        result
    };
    emit_block(sock, outs);
    drop(io);
    result
}

/// The close or read error `tcp_recv` ended with, reported once its messages are out.
// Port of erts/emulator/drivers/common/inet_drv.c:12783 (tcp_recv_closed) and :12849
// (tcp_recv_error), OTP-29.1.1.
fn recv_failed(sock: &Arc<Sock>, fail: RecvFail) {
    match fail {
        RecvFail::Closed => on_eof(sock, None),
        RecvFail::Error(err) => on_eof(sock, Some(err)),
        RecvFail::Packet(abandon) => {
            if abandon {
                driver_exit(sock);
            }
        }
    }
}

/// `TCP_REQ_RECV` after `enq_async`: `tcp_recv(desc, n)`; when that delivers nothing, a zero
/// timeout answers `{error, timeout}` at once, else the receive waits for input.
// Port of erts/emulator/drivers/common/inet_drv.c:12309 (TCP_REQ_RECV), OTP-29.1.1.
fn tcp_inet_recv(sock: &Arc<Sock>, n: usize, timeout: u32) {
    match tcp_recv_sock(sock, n) {
        Ok(0) => {
            if timeout == 0 {
                // async_error_am(desc, am_timeout)
                let timed_out = {
                    let mut inner = sock.inner.lock();
                    inner.recv.take().inspect(|recv| {
                        drop_pending(&mut inner, recv.caller, recv.aref);
                    })
                };
                if let Some(recv) = timed_out {
                    emit(
                        sock,
                        Out::AsyncError {
                            caller: recv.caller,
                            aref: recv.aref,
                            reason: "timeout",
                        },
                    );
                }
            }
        }
        Ok(_) => {}
        Err(fail) => recv_failed(sock, fail),
    }
    sock_select(sock);
}

/// `TCP_REQ_UNRECV`: the data goes back in front of the input, and an active socket gets the
/// packets it completes.
// Port of erts/emulator/drivers/common/inet_drv.c:12327 (TCP_REQ_UNRECV), OTP-29.1.1.
fn unrecv_req(inner: &mut Inner, data: &[u8]) -> ControlBytes {
    if inner.phase != Phase::Connected {
        return err_small("enotconn");
    }
    if tcp_push_buffer(inner, data).is_err() {
        return err_small("enomem");
    }
    ok_small()
}

/// Read what the input buffer needs and deliver the packets it then holds.
// Port of erts/emulator/drivers/common/inet_drv.c:13130 (tcp_recv), OTP-29.1.1.
fn tcp_recv(
    handle: &Port,
    port: Term,
    inner: &mut Inner,
    request_len: usize,
    outs: &mut Outs,
) -> Result<i32, RecvFail> {
    // request_len is 0 unless called from TCP_REQ_RECV, and then htype is TCP_PB_RAW and the
    // socket is passive.
    let owner = handle.owner_pid();
    let mut nread;
    if inner.inp.i_buf.is_none() {
        // Allocate a read buffer.
        let sz = if request_len > 0 {
            request_len
        } else {
            inner.buffer as usize
        };
        let Some(bin) = alloc_buffer(sz) else {
            return Ok(-1);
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
            return Ok(tcp_deliver(inner, port, owner, outs, request_len));
        } else if tcp_expand_buffer(inner, request_len).is_err() {
            return Err(tcp_recv_error(handle, inner, outs, libc::ENOMEM));
        }
        nread = request_len - n;
        inner.inp.i_remain = nread;
    } else if inner.inp.i_remain == 0 {
        // Poll remain from buffer data.
        let mut len = 0;
        let remain = tcp_remain(inner, &mut len);
        if remain < 0 {
            return Err(tcp_recv_error(handle, inner, outs, libc::EMSGSIZE));
        } else if remain == 0 {
            // A complete packet.
            return Ok(tcp_deliver(inner, port, owner, outs, len));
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
            Ok(0) => return Err(tcp_recv_closed(inner)),
            Ok(n) => n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::CONNRESET) => {
                // Port of inet_drv.c:13190 (tcp_recv): an RST is an error only with
                // show_econnreset, else it reads as a plain close.
                inner.reset = inner.show_econnreset;
                return Err(tcp_recv_closed(inner));
            }
            Err(rustix::io::Errno::WOULDBLOCK) => return Ok(0),
            Err(err) => return Err(tcp_recv_error(handle, inner, outs, err.raw_os_error())),
        };
        inner.inp.i_ptr += n;
        if inner.inp.i_remain > 0 {
            inner.inp.i_remain -= n;
            if inner.inp.i_remain == 0 {
                let len = inner.inp.i_ptr - inner.inp.i_ptr_start;
                return Ok(tcp_deliver(inner, port, owner, outs, len));
            }
            // The whole packet was asked for: no point in reading again immediately.
            return Ok(0);
        }
        let mut len = 0;
        let remain = tcp_remain(inner, &mut len);
        if remain < 0 {
            return Err(tcp_recv_error(handle, inner, outs, libc::EMSGSIZE));
        } else if remain == 0 {
            return Ok(tcp_deliver(inner, port, owner, outs, len));
        }
        nread = remain as usize;
        if len > 0 {
            inner.inp.i_remain = nread;
        }
    }
}

/// `tcp_recv_closed`: the input buffer goes; `on_eof` reports the close.
// Port of erts/emulator/drivers/common/inet_drv.c:12783 (tcp_recv_closed), OTP-29.1.1.
fn tcp_recv_closed(inner: &mut Inner) -> RecvFail {
    tcp_clear_input(inner);
    RecvFail::Closed
}

/// `tcp_recv_error`: the input buffer goes; a packet error is reported here, a read error by
/// `on_eof`.
// Port of erts/emulator/drivers/common/inet_drv.c:12849 (tcp_recv_error), OTP-29.1.1.
fn tcp_recv_error(handle: &Port, inner: &mut Inner, outs: &mut Outs, err: i32) -> RecvFail {
    tcp_clear_input(inner);
    if err == libc::EMSGSIZE {
        RecvFail::Packet(packet_error(handle, inner, outs))
    } else {
        RecvFail::Error(err)
    }
}

fn packet_error(handle: &Port, inner: &mut Inner, outs: &mut Outs) -> bool {
    // Port of inet_drv.c:13170 (tcp_recv → tcp_recv_error EMSGSIZE), OTP-29.1.1.
    if let Some(recv) = inner.recv.take() {
        drop_pending(inner, recv.caller, recv.aref);
        outs.push(Out::AsyncError {
            caller: recv.caller,
            aref: recv.aref,
            reason: "emsgsize",
        });
    }
    inner.take_fd(Some(handle));
    inner.phase = Phase::Closed;
    let active = active_is(&inner.active) && !inner.closed_sent;
    if active {
        inner.closed_sent = true;
        let owner = handle.owner_pid();
        outs.push(Out::TcpError {
            owner,
            reason: "emsgsize",
        });
        outs.push(Out::TcpClosed { owner });
    }
    active && inner.exit_on_close
}

/// Deliver all ready packets; with `len == 0`, first check for a ready packet. Returns the
/// number of packets delivered, `< 0` on a packet error or when a passive socket has no
/// receive to answer (`deq_async` fails).
// Port of erts/emulator/drivers/common/inet_drv.c:13042 (tcp_deliver), OTP-29.1.1.
fn tcp_deliver(inner: &mut Inner, port: Term, owner: Pid, outs: &mut Outs, mut len: usize) -> i32 {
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
            DataWho::Active(owner)
        } else {
            let Some(recv) = inner.recv.take() else {
                return -1;
            };
            drop_pending(inner, recv.caller, recv.aref);
            DataWho::Async(recv.caller, recv.aref)
        };
        input_count(inner, len);
        let orig_size = inner.inp.i_buf.as_ref().map_or(0, |bin| bin.len());
        // Deliver binary? (>= 75% of the buffer.)
        if len >= orig_size - (orig_size >> 2) {
            tcp_reply_data(inner, port, outs, who, len, true);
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
            tcp_reply_data(inner, port, outs, who, len, false);
            inner.inp.i_ptr_start += len;
            if inner.inp.i_ptr_start == inner.inp.i_ptr {
                tcp_clear_input(inner);
            } else {
                inner.inp.i_remain = 0;
            }
        }
        if active {
            note_active(inner, owner, outs);
        }
        count += 1;
        if !active_is(&inner.active) {
            // Port of inet_drv.c:13105 (the passive receive is answered): its timer goes with
            // the taken `Recv`, the read selection follows `sock_select`.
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
    Active(Pid),
    Async(Pid, u16),
}

/// Deliver the `len`-byte packet at `i_ptr_start`: the body to a `deliver = port` owner, else
/// `packet_parse` with `packet_callbacks_inetdrv`, and the plain body when the packet type has
/// no parsing. `binary` is `tcp_reply_binary_data`: the body is a sub-binary of `i_buf`.
// Port of erts/emulator/drivers/common/inet_drv.c:4279 (tcp_reply_data) and :4305
// (tcp_reply_binary_data), OTP-29.1.1.
fn tcp_reply_data(
    inner: &mut Inner,
    port: Term,
    outs: &mut Outs,
    who: DataWho,
    len: usize,
    binary: bool,
) {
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
        // inet_port_data / inet_port_binary_data: `{S, {data, Body}}` to the owner.
        let DataWho::Active(owner) = who else {
            unreachable!("deliver = port has no async receiver")
        };
        let bin = inner.inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
        outs.push(Out::PortData {
            owner,
            bytes: bin.bytes()[offs..offs + bodylen].to_vec(),
        });
        return;
    }
    let code = {
        let Inner { inp, http, .. } = &mut *inner;
        let bin = inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
        let mut desc = TcpPacketCallbacks {
            port,
            who,
            string_as_bin: matches!(ty, PacketType::HttpBin | PacketType::HttphBin),
            outs: &mut *outs,
        };
        packet_parse(ty, &bin.bytes()[start..start + len], http, &mut desc)
    };
    if code == 0 {
        // No body parsing, return raw data.
        let source = binary.then_some(offs);
        tcp_message(inner, port, outs, who, offs, bodylen, source);
    }
}

/// `tcp_message` / `inet_async_data` for the packet body at `offs..offs + len` of `i_buf`, and
/// with `source` set their binary forms (`tcp_binary_message`, `inet_async_binary_data`) that
/// reference `i_buf` itself: `{tcp, S, Data}` or `{inet_async, S, Ref, {ok, Data}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:3987 (tcp_message), :3162 (inet_async_data),
// tcp_binary_message and inet_async_binary_data, OTP-29.1.1.
fn tcp_message(
    inner: &Inner,
    port: Term,
    outs: &mut Outs,
    who: DataWho,
    offs: usize,
    len: usize,
    source: Option<usize>,
) {
    let bin = inner.inp.i_buf.as_ref().expect("tcp_deliver has a buffer");
    let bytes = &bin.bytes()[offs..offs + len];
    let source = source.map(|offs| (bin, offs));
    let (binary, header) = (inner.binary, inner.header);
    let message = match who {
        DataWho::Active(owner) => {
            tcp_node(owner, port, bytes, source, binary, header).map(|node| (owner, node))
        }
        DataWho::Async(caller, aref) => {
            // {inet_async, Port, Ref, {ok, Data}}: a 5-word and a 3-word tuple.
            let words = 8 + data_words(bytes.len(), binary, header);
            Message::node_built(words, |heap| {
                let data = data_term_with_options(heap, bytes, source, binary, header)?;
                let status = TermBuilder::new(heap)
                    .tuple(&[Term::atom(arinsal_term::atoms::OK), data])
                    .ok()?;
                message_async(heap, port, aref, status).map(|term| (caller, term))
            })
        }
    };
    if let Some((to, message)) = message {
        outs.push(Out::TcpMessage { to, message });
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
fn alloc_buffer(minsz: usize) -> Option<arinsal_term::RefcBinary> {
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
fn release_buffer(buf: arinsal_term::RefcBinary) {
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
fn free_buffer(mut buf: arinsal_term::RefcBinary) {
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
    port: Term,
    /// `desc->inet.active == INET_PASSIVE` (the dequeued async caller) or the owner.
    who: DataWho,
    /// `desc->inet.htype >= TCP_PB_HTTP_BIN`: HTTP strings are binaries.
    string_as_bin: bool,
    outs: &'a mut Outs,
}

/// Words of `http_load_string`.
// Port of erts/emulator/beam/io.c (driver_deliver_term sizing of ERL_DRV_STRING and
// ERL_DRV_BUF2BINARY), OTP-29.1.1.
fn http_string_words(len: usize, string_as_bin: bool) -> usize {
    if string_as_bin {
        drv_binary_words(len)
    } else {
        2 * len
    }
}

fn int_term(n: i64) -> Term {
    Term::small(n).expect("an int is a small")
}

impl TcpPacketCallbacks<'_> {
    // Port of erts/emulator/drivers/common/inet_drv.c:2798 (http_load_string), OTP-29.1.1.
    fn http_load_string(&self, heap: &mut (impl HeapAlloc + ?Sized), s: &[u8]) -> Term {
        let mut builder = TermBuilder::new(heap);
        if self.string_as_bin {
            builder.binary(s)
        } else {
            builder.bytes_to_list(s)
        }
    }

    fn uri_words(&self, uri: &PacketHttpUri<'_>) -> usize {
        let s1 = http_string_words(uri.s1.len(), self.string_as_bin);
        let s2 = http_string_words(uri.s2.len(), self.string_as_bin);
        match uri.ty {
            UriType::Star => 0,
            UriType::AbsPath => 3 + s1,
            UriType::Http | UriType::Https => 6 + s1 + s2,
            UriType::String => s1,
            UriType::Scheme => 4 + s1 + s2,
        }
    }

    // Port of erts/emulator/drivers/common/inet_drv.c:2857 (http_load_uri), OTP-29.1.1.
    fn http_load_uri(&self, heap: &mut (impl HeapAlloc + ?Sized), uri: &PacketHttpUri<'_>) -> Term {
        use arinsal_term::atoms;
        match uri.ty {
            UriType::Star => Term::atom(atoms::TIMES),
            UriType::AbsPath => {
                let path = self.http_load_string(heap, uri.s1);
                TermBuilder::new(heap).tuple2(Term::atom(atoms::ABS_PATH), path)
            }
            UriType::Http | UriType::Https => {
                let scheme = if uri.ty == UriType::Http {
                    atoms::HTTP
                } else {
                    atoms::HTTPS
                };
                let host = self.http_load_string(heap, uri.s1);
                let port = if uri.port == 0 {
                    Term::atom(atoms::UNDEFINED)
                } else {
                    int_term(i64::from(uri.port))
                };
                let path = self.http_load_string(heap, uri.s2);
                TermBuilder::new(heap).tuple5(
                    Term::atom(atoms::ABSOLUTEURI),
                    Term::atom(scheme),
                    host,
                    port,
                    path,
                )
            }
            UriType::String => self.http_load_string(heap, uri.s1),
            UriType::Scheme => {
                let scheme = self.http_load_string(heap, uri.s1);
                let rest = self.http_load_string(heap, uri.s2);
                TermBuilder::new(heap).tuple3(Term::atom(atoms::SCHEME), scheme, rest)
            }
        }
    }

    /// Send `{http, S, Value}` to the owner (`erl_drv_output_term`), or
    /// `{inet_async, S, Ref, {ok, Value}}` to the dequeued caller (`erl_drv_send_term`);
    /// `value_words` sizes what `value` builds.
    // Port of erts/emulator/drivers/common/inet_drv.c:2811-3084 (the active / passive halves
    // of http_*_inetdrv), OTP-29.1.1.
    fn http_output(
        &mut self,
        value_words: usize,
        value: impl FnOnce(&Self, &mut arinsal_term::message::FragmentMut<'_>) -> Term,
    ) -> i32 {
        let port = self.port;
        let message = match self.who {
            DataWho::Active(owner) => Message::node_built(4 + value_words, |heap| {
                let value = value(self, heap);
                let term = TermBuilder::new(heap).tuple3(
                    Term::atom(arinsal_term::atoms::HTTP),
                    port,
                    value,
                );
                Some((owner, term))
            }),
            DataWho::Async(caller, aref) => Message::node_built(8 + value_words, |heap| {
                let value = value(self, heap);
                let status =
                    TermBuilder::new(heap).tuple2(Term::atom(arinsal_term::atoms::OK), value);
                message_async(heap, port, aref, status).map(|term| (caller, term))
            }),
        };
        let Some((to, message)) = message else {
            return -1;
        };
        self.outs.push(Out::TcpMessage { to, message });
        1
    }
}

/// `packet_callbacks` of inet_drv.
// Port of erts/emulator/drivers/common/inet_drv.c:2811-3155 (http_response_inetdrv,
// http_request_inetdrv, http_eoh_inetdrv, http_header_inetdrv, http_error_inetdrv,
// ssl_tls_inetdrv, packet_callbacks), OTP-29.1.1.
impl PacketCallbacks for TcpPacketCallbacks<'_> {
    fn http_response(&mut self, major: i32, minor: i32, status: i32, phrase: &[u8]) -> i32 {
        // {http_response,{Major,Minor},Status,Phrase}
        let words = 5 + 3 + http_string_words(phrase.len(), self.string_as_bin);
        self.http_output(words, |desc, heap| {
            let ver = TermBuilder::new(&mut *heap)
                .tuple2(int_term(i64::from(major)), int_term(i64::from(minor)));
            let phrase = desc.http_load_string(heap, phrase);
            TermBuilder::new(heap).tuple4(
                Term::atom(arinsal_term::atoms::HTTP_RESPONSE),
                ver,
                int_term(i64::from(status)),
                phrase,
            )
        })
    }
    fn http_request(
        &mut self,
        meth: Option<&HttpAtom>,
        meth_str: &[u8],
        uri: &PacketHttpUri<'_>,
        major: i32,
        minor: i32,
    ) -> i32 {
        // {http_request,Meth,Uri,{Major,Minor}}
        let meth_words = match meth {
            Some(_) => 0,
            None => http_string_words(meth_str.len(), self.string_as_bin),
        };
        let words = 5 + meth_words + self.uri_words(uri) + 3;
        self.http_output(words, |desc, heap| {
            let meth = match meth {
                Some(atom) => atom.atom(),
                None => desc.http_load_string(heap, meth_str),
            };
            let uri = desc.http_load_uri(heap, uri);
            let ver = TermBuilder::new(&mut *heap)
                .tuple2(int_term(i64::from(major)), int_term(i64::from(minor)));
            TermBuilder::new(heap).tuple4(
                Term::atom(arinsal_term::atoms::HTTP_REQUEST),
                meth,
                uri,
                ver,
            )
        })
    }
    fn http_eoh(&mut self) -> i32 {
        self.http_output(0, |_, _| Term::atom(arinsal_term::atoms::HTTP_EOH))
    }
    fn http_header(
        &mut self,
        name: Option<&HttpAtom>,
        name_str: &[u8],
        oname: &[u8],
        value: &[u8],
    ) -> i32 {
        // {http_header,Bit,Name,Oname,Value}
        let name_words = match name {
            Some(_) => 0,
            None => http_string_words(name_str.len(), self.string_as_bin),
        };
        let words = 6
            + name_words
            + http_string_words(oname.len(), self.string_as_bin)
            + http_string_words(value.len(), self.string_as_bin);
        self.http_output(words, |desc, heap| {
            let (bit, name) = match name {
                Some(atom) => (int_term(atom.index as i64 + 1), atom.atom()),
                None => (int_term(0), desc.http_load_string(heap, name_str)),
            };
            let oname = desc.http_load_string(heap, oname);
            let value = desc.http_load_string(heap, value);
            TermBuilder::new(heap).tuple5(
                Term::atom(arinsal_term::atoms::HTTP_HEADER),
                bit,
                name,
                oname,
                value,
            )
        })
    }
    fn http_error(&mut self, buf: &[u8]) -> i32 {
        // {http_error,Line}
        let words = 3 + http_string_words(buf.len(), self.string_as_bin);
        self.http_output(words, |desc, heap| {
            let line = desc.http_load_string(heap, buf);
            TermBuilder::new(heap).tuple2(Term::atom(arinsal_term::atoms::HTTP_ERROR), line)
        })
    }
    fn ssl_tls(&mut self, ty: u32, major: u32, minor: u32, data: &[u8], prefix: &[u8]) -> i32 {
        // driver_alloc_binary(plen + len) holding the prefix and the record.
        let len = prefix.len() + data.len();
        let Some(mut bin) = arinsal_term::RefcBinary::drv_alloc_fnf(len) else {
            return -1;
        };
        {
            let bytes = bin
                .bytes_mut_unique()
                .expect("a new driver binary is unique");
            bytes[..prefix.len()].copy_from_slice(prefix);
            bytes[prefix.len()..len].copy_from_slice(data);
        }
        // {ssl_tls,S,ContentType,{Major,Minor},Bin}, in {inet_async,S,Ref,{ok,_}} when passive.
        let port = self.port;
        let build = |heap: &mut arinsal_term::message::FragmentMut<'_>| -> Option<Term> {
            let ver = TermBuilder::new(&mut *heap)
                .tuple2(int_term(i64::from(major)), int_term(i64::from(minor)));
            // io.c driver_deliver_term (ERL_DRV_BINARY): a small binary is copied to the heap.
            let data = if len <= crate::drv::ERL_ONHEAP_BINARY_LIMIT {
                TermBuilder::new(&mut *heap).binary(&bin.bytes()[..len])
            } else {
                TermBuilder::new(&mut *heap).refc_slice(&bin, 0, len).ok()?
            };
            Some(TermBuilder::new(heap).tuple5(
                Term::atom(arinsal_term::atoms::SSL_TLS),
                port,
                int_term(i64::from(ty)),
                ver,
                data,
            ))
        };
        let words = 6 + 3 + drv_binary_words(len);
        let message = match self.who {
            DataWho::Active(owner) => {
                Message::node_built(words, |heap| build(heap).map(|term| (owner, term)))
            }
            DataWho::Async(caller, aref) => Message::node_built(8 + words, |heap| {
                let value = build(heap)?;
                let status =
                    TermBuilder::new(&mut *heap).tuple2(Term::atom(arinsal_term::atoms::OK), value);
                message_async(heap, port, aref, status).map(|term| (caller, term))
            }),
        };
        let Some((to, message)) = message else {
            return -1;
        };
        self.outs.push(Out::TcpMessage { to, message });
        1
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

fn note_active(inner: &mut Inner, owner: Pid, outs: &mut Outs) {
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
                outs.push(Out::TcpPassive { owner });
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

fn pull_accept(sock: &Arc<Sock>) {
    loop {
        let accepted = {
            let inner = sock.inner.lock();
            if inner.accept_q.is_empty() {
                return;
            }
            try_accept(&inner)
        };
        match accepted {
            Some(Ok(fd)) => {
                let waiter = {
                    let mut inner = sock.inner.lock();
                    inner.accept_q.pop_front().inspect(|waiter| {
                        drop_pending(&mut inner, waiter.caller, waiter.aref);
                        demonitor_waiter(sock.port().as_deref(), waiter);
                    })
                };
                if let Some(waiter) = waiter {
                    install_accepted(sock, fd, waiter.caller, waiter.aref);
                }
            }
            Some(Err(err)) => {
                let waiter = {
                    let mut inner = sock.inner.lock();
                    inner.accept_q.pop_front().inspect(|waiter| {
                        drop_pending(&mut inner, waiter.caller, waiter.aref);
                        demonitor_waiter(sock.port().as_deref(), waiter);
                    })
                };
                if let Some(waiter) = waiter {
                    emit(
                        sock,
                        Out::AsyncError {
                            caller: waiter.caller,
                            aref: waiter.aref,
                            reason: errno_name(err),
                        },
                    );
                }
            }
            None => return,
        }
    }
}

/// `tcp_recv_closed` (`read_error` is `None`) and `tcp_recv_error` (the errno) once
/// `tcp_recv` has cleared the input.
fn on_eof(sock: &Arc<Sock>, read_error: Option<i32>) {
    // Port of inet_drv.c:12783 (tcp_recv_closed) and :12849 (tcp_recv_error), OTP-29.1.1.
    // A sender blocked on the queue is released first: the queue is dropped, the port is no
    // longer busy and the sender gets `{error, closed}` (tcp_clear_output).
    {
        let mut inner = sock.inner.lock();
        if !inner.peer_closed && inner.busy {
            inner.sendq.clear();
            cancel_send_timer(&mut inner);
            inner.busy = false;
            if let Some(port) = sock.port() {
                port.set_busy_port(false);
            }
            inet_reply(sock, &mut inner, None, Some("closed"));
        }
    }
    let (active, exit_on_close, owner, reason) = {
        let mut inner = sock.inner.lock();
        if inner.peer_closed {
            return;
        }
        inner.peer_closed = true;
        let active = active_is(&inner.active);
        let owner = sock.handle().owner_pid();
        let reason = read_error.map_or_else(|| close_atom(&inner), errno_name);
        // Port of erts/emulator/drivers/common/inet_drv.c:12805-12810 (tcp_recv_closed
        // aborts with ENOTCONN) and :12863-12867 (tcp_recv_error aborts with its err),
        // OTP-29.1.1, before any other close reporting. `tcp_recv` ends the stream on a
        // zero-byte read (closed) or ECONNRESET, which it records in `inner.reset`.
        if inner.sendfile.is_some() {
            let err = if let Some(err) = read_error {
                err
            } else if inner.reset {
                libc::ECONNRESET
            } else {
                libc::ENOTCONN
            };
            drop(inner);
            emit(
                sock,
                Out::Sendfile {
                    owner,
                    result: Err(tcp_sendfile_aborted(err)),
                },
            );
            inner = sock.inner.lock();
        }
        if !active {
            if inner.exit_on_close {
                inner.take_fd(sock.port().as_deref());
            }
            let recv = inner.recv.take();
            if let Some(recv) = recv {
                drop_pending(&mut inner, recv.caller, recv.aref);
                let caller = recv.caller;
                let aref = recv.aref;
                drop(inner);
                emit(
                    sock,
                    Out::AsyncError {
                        caller,
                        aref,
                        reason,
                    },
                );
                return;
            }
        } else if !inner.closed_sent {
            inner.closed_sent = true;
        }
        (active, inner.exit_on_close, owner, reason)
    };
    if active {
        if reason != "closed" {
            emit(sock, Out::TcpError { owner, reason });
        }
        emit(sock, Out::TcpClosed { owner });
        if exit_on_close {
            driver_exit(sock);
        }
    }
}

/// Finish a non-blocking connect once the poll set reports the socket writable.
///
/// Port of inet_drv.c:14242-14287 (`tcp_inet_output` while `INET_STATE_CONNECTING`),
/// OTP-29.1.1: drop the write selection, cancel the connect timer by taking the
/// waiter, and read `SO_ERROR`.
fn poll_connect(inner: &mut Inner) -> Option<Out> {
    inner.connect.as_ref()?;
    let fd = inner.fd.as_ref()?.as_raw_fd();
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
    if rc >= 0 && err == 0 {
        let waiter = inner.connect.take().unwrap();
        drop_pending(inner, waiter.caller, waiter.aref);
        inner.phase = Phase::Connected;
        return Some(Out::AsyncOk {
            caller: waiter.caller,
            aref: waiter.aref,
        });
    }
    let reason = errno_name(err);
    let waiter = inner.connect.take().unwrap();
    drop_pending(inner, waiter.caller, waiter.aref);
    inner.phase = Phase::Open;
    Some(Out::AsyncError {
        caller: waiter.caller,
        aref: waiter.aref,
        reason,
    })
}

/// Bring the poll-set selection of `sock` in line with its state.
///
/// Port of the `sock_select` calls of erts/emulator/drivers/common/inet_drv.c,
/// OTP-29.1.1: FD_ACCEPT while an accept waits (:12224, :12584), FD_CONNECT while
/// connecting (:12109, :14243), FD_READ while active or a receive is pending
/// (:12126, :12317, :13110), FD_WRITE while the output queue is non-empty
/// (:13844, :14303).
fn sock_select(sock: &Arc<Sock>) {
    let Some(port) = sock.port() else {
        return;
    };
    select_locked(&port, &mut sock.inner.lock());
}

fn select_locked(port: &Port, inner: &mut Inner) {
    use crate::drv::{SELECT_READ, SELECT_USE, SELECT_WRITE};
    let readable = match inner.phase {
        Phase::Listening => !inner.accept_q.is_empty(),
        Phase::Connected => {
            !inner.peer_closed && (active_is(&inner.active) || inner.recv.is_some())
        }
        _ => false,
    };
    let writable = inner.phase == Phase::Connecting
        || !inner.sendq.is_empty()
        || (inner.phase == Phase::Connected && inner.sendfile.is_some());
    let Some(fd) = inner.fd.as_mut() else {
        return;
    };
    let raw = fd.select_fd;
    // Port of inet_drv.c (inet_driver_select): `ERL_DRV_USE` only when turning events on.
    if readable != fd.readable {
        let mode = if readable {
            SELECT_READ | SELECT_USE
        } else {
            SELECT_READ
        };
        port.select(raw, mode, readable);
        fd.readable = readable;
    }
    if writable != fd.writable {
        let mode = if writable {
            SELECT_WRITE | SELECT_USE
        } else {
            SELECT_WRITE
        };
        port.select(raw, mode, writable);
        fd.writable = writable;
    }
}

/// The nearest accept, connect, receive or send deadline.
fn next_deadline(inner: &Inner) -> Option<Instant> {
    let waiters = inner
        .accept_q
        .iter()
        .chain(inner.connect.as_deref())
        .filter_map(|waiter| waiter.deadline);
    let recv = inner.recv.as_ref().and_then(|recv| recv.deadline);
    waiters
        .chain(recv)
        .chain(inner.send_timer.as_deref().copied())
        .min()
}

/// Keep the port timer at the nearest deadline.
///
/// Port of the `driver_set_timer`/`driver_cancel_timer` calls of
/// erts/emulator/drivers/common/inet_drv.c, OTP-29.1.1: the timer expires as a port
/// timeout task (`tcp_inet_timeout`) that a scheduler executes.
/// The new port timer deadline when it differs from the armed one.
fn timer_change(inner: &mut Inner) -> Option<Option<Instant>> {
    let next = next_deadline(inner);
    if next == inner.timer_at {
        return None;
    }
    inner.timer_at = next;
    Some(next)
}

fn set_port_timer(port: &Port, timer: Option<Option<Instant>>) {
    match timer {
        None => {}
        Some(Some(at)) => {
            let left = at.saturating_duration_since(Instant::now());
            // Round up so the callback never runs before the deadline.
            let millis = left.as_millis() + u128::from(left.subsec_nanos() % 1_000_000 != 0);
            port.set_timer(i64::try_from(millis).unwrap_or(i64::MAX));
        }
        Some(None) => port.cancel_timer(),
    }
}

/// Expire receive, accept, connect and send timers of `sock`.
///
/// Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_timeout), OTP-29.1.1.
fn expire(sock: &Arc<Sock>) {
    let now = Instant::now();
    let port = sock.port();
    let (due, close) = {
        let mut inner = sock.inner.lock();
        let mut due = Vec::new();
        let mut keep = VecDeque::new();
        while let Some(waiter) = inner.accept_q.pop_front() {
            if waiter.deadline.is_some_and(|at| at <= now) {
                drop_pending(&mut inner, waiter.caller, waiter.aref);
                demonitor_waiter(port.as_deref(), &waiter);
                due.push((waiter.caller, waiter.aref));
            } else {
                keep.push_back(waiter);
            }
        }
        inner.accept_q = keep.into();
        if let Some(recv) = inner.recv.as_ref()
            && recv.deadline.is_some_and(|at| at <= now)
        {
            // Port of inet_drv.c:11941 (tcp_inet_recv_timeout): the read of known length is
            // dropped.
            let recv = inner.recv.take().unwrap();
            inner.inp.i_remain = 0;
            drop_pending(&mut inner, recv.caller, recv.aref);
            due.push((recv.caller, recv.aref));
        }
        if let Some(waiter) = inner.connect.as_ref()
            && waiter.deadline.is_some_and(|at| at <= now)
        {
            // Port of inet_drv.c:12569-12573 (tcp_inet_timeout): a connect
            // timer closes the socket, then replies `{error, timeout}`.
            let waiter = inner.connect.take().unwrap();
            drop_pending(&mut inner, waiter.caller, waiter.aref);
            inner.take_fd(port.as_deref());
            inner.phase = Phase::Closed;
            due.push((waiter.caller, waiter.aref));
        }
        // Port of inet_drv.c:12458 (tcp_inet_send_timeout), OTP-29.1.1: the busy sender
        // gets `{error, timeout}`; with send_timeout_close the socket closes.
        let send_timeout = inner.send_timer.as_deref().is_some_and(|at| *at <= now);
        if send_timeout {
            inner.send_timer = None;
            inner.busy = false;
            if let Some(port) = port.as_deref() {
                port.set_busy_port(false);
            }
            inet_reply(sock, &mut inner, None, Some("timeout"));
        }
        let close = if send_timeout && inner.send_timeout_close {
            inner.take_fd(port.as_deref());
            inner.peer_closed = true;
            let owner = sock.handle().owner_pid();
            let active = active_is(&inner.active) && !inner.closed_sent;
            if active {
                inner.closed_sent = true;
            }
            Some((owner, active, inner.exit_on_close))
        } else {
            None
        };
        (due, close)
    };
    for (caller, aref) in due {
        emit(
            sock,
            Out::AsyncError {
                caller,
                aref,
                reason: "timeout",
            },
        );
    }
    if let Some((owner, active, exit_on_close)) = close
        && active
    {
        emit(sock, Out::TcpClosed { owner });
        if exit_on_close {
            driver_exit(sock);
        }
    }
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
            "PacketState={} Option<Recv>={} SendQueue={} Option<SockFd>={} Option<RefcBinary>={} \
             {} Mutex<Inner>={}",
            std::mem::size_of::<super::PacketState>(),
            std::mem::size_of::<Option<super::Recv>>(),
            std::mem::size_of::<super::SendQueue>(),
            std::mem::size_of::<Option<super::SockFd>>(),
            std::mem::size_of::<Option<arinsal_term::RefcBinary>>(),
            crate::port::layout_sizes().join(" "),
            std::mem::size_of::<parking_lot::Mutex<super::Inner>>(),
        );
    }
}
