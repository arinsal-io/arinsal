//! `udp_inet` port driver (`gen_udp`, inet / inet6 / local).
//!
//! `prim_inet` uses the same `port_control` opcodes as TCP (`INET_REQ_*` plus
//! `PACKET_REQ_RECV`) and `port_command` for `sendto`. Replies are
//! `{inet_reply, …}`, `{inet_async, …}`, `{udp, S, IP, Port, Data}` and the
//! ancillary-data form of that tuple.
//!
//! Port of `erts/emulator/drivers/common/inet_drv.c` (`udp_inet_start`,
//! `packet_inet_ctl`, `packet_inet_command`, `packet_inet_input`,
//! `packet_binary_message`), OTP-29.1.1.
//!
//! `sctp_inet` is not registered. On macOS erts has no SCTP driver, so
//! `open_port({spawn_driver, "sctp_inet"}, …)` is `badarg` and `prim_inet`
//! turns that into `{error, eprotonosupport}`.

use crate::Pid;
use crate::drv::ports::raw::PortLocked;
use crate::drv::{ControlReply, NativeDriver, Port};
use crate::inet_drv::{
    self, err_bytes, errno_name, last_errno, ok_bytes, set_nonblock, set_nosigpipe, split_caller,
    zeroed,
};
use arinsal_term::Term;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;

const REQ_OPEN: i64 = 1;
const REQ_FDOPEN: i64 = 13;
const REQ_CONNECT: i64 = 3;
const REQ_PEER: i64 = 4;
const REQ_NAME: i64 = 5;
const REQ_BIND: i64 = 6;
const REQ_SETOPTS: i64 = 7;
const REQ_GETOPTS: i64 = 8;
const REQ_GETSTAT: i64 = 11;
const REQ_GETHOSTNAME: i64 = 12;
const REQ_GETTYPE: i64 = 15;
const REQ_GETSTATUS: i64 = 16;
const REQ_GETFD: i64 = 14;
const REQ_GETIFLIST: i64 = 21;
const REQ_IFGET: i64 = 22;
const REQ_SUBSCRIBE: i64 = 24;
const REQ_GETIFADDRS: i64 = 25;
const PACKET_REQ_RECV: i64 = 60;

const AF_INET_CODE: u8 = 1;
const AF_INET6_CODE: u8 = 2;
const AF_ANY: u8 = 3;
const AF_LOOPBACK: u8 = 4;
const AF_LOCAL_CODE: u8 = 5;

const TYPE_DGRAM: u8 = 2;
const PROTO_DEFAULT: u8 = 0;
const PROTO_UDP: u8 = 2;

const OPT_REUSEADDR: u8 = 0;
const OPT_DONTROUTE: u8 = 2;
const OPT_BROADCAST: u8 = 4;
const OPT_SNDBUF: u8 = 6;
const OPT_RCVBUF: u8 = 7;
const OPT_PRIORITY: u8 = 8;
const OPT_TOS: u8 = 9;
const OPT_REUSEPORT_LB: u8 = 18;
const OPT_EXCLUSIVEADDRUSE: u8 = 19;
const OPT_MSGQ_HIGH: u8 = 36;
const OPT_MSGQ_LOW: u8 = 37;
const OPT_NETNS: u8 = 38;
const OPT_MULTICAST_IF: u8 = 11;
const OPT_MULTICAST_TTL: u8 = 12;
const OPT_MULTICAST_LOOP: u8 = 13;
const OPT_ADD_MEMBERSHIP: u8 = 14;
const OPT_DROP_MEMBERSHIP: u8 = 15;
const OPT_IPV6_V6ONLY: u8 = 16;
const OPT_REUSEPORT: u8 = 17;
const OPT_BUFFER: u8 = 20;
const OPT_HEADER: u8 = 21;
const OPT_ACTIVE: u8 = 22;
const OPT_PACKET: u8 = 23;
const OPT_MODE: u8 = 24;
const OPT_DELIVER: u8 = 25;
const OPT_EXIT: u8 = 26;
const OPT_PACKET_SIZE: u8 = 32;
const OPT_READ_PACKETS: u8 = 33;
const OPT_TCLASS: u8 = 41;
const OPT_RECVTOS: u8 = 43;
const OPT_RECVTCLASS: u8 = 44;
const OPT_TTL: u8 = 46;
const OPT_RECVTTL: u8 = 47;
const OPT_DEBUG: u8 = 99;

const INFINITY: u32 = 0xffff_ffff;

/// `driver_flags` of `udp_inet_driver_entry`: `ERL_DRV_FLAG_USE_PORT_LOCKING`.
const DRIVER_FLAGS: i32 = 1 << 0;

/// The linked-in `udp_inet` driver, added to the driver list by `inet_init`; see
/// [`crate::inet_drv::TCP_INET_DRIVER_ENTRY`].
///
/// Port of erts/emulator/drivers/common/inet_drv.c (`udp_inet_driver_entry`), OTP-29.1.1.
pub(crate) static UDP_INET_DRIVER_ENTRY: crate::drv::NativeEntry = crate::drv::NativeEntry {
    name: "udp_inet",
    flags: DRIVER_FLAGS,
    init: None,
    driver: &UdpInet,
};

/// The callbacks of `udp_inet_driver_entry`.
struct UdpInet;

/// The `udp_descriptor` of a port (`prt->drv_data`).
fn sock_of(port: &Port) -> Option<Arc<Sock>> {
    port.native_data::<Sock>()
}

impl NativeDriver for UdpInet {
    // Port of inet_drv.c (packet_inet_stop).
    fn stop(&self, port: &Port) {
        if let Some(sock) = sock_of(port) {
            packet_inet_stop(port, &mut sock.inner.borrow_mut(port));
        }
    }

    // Port of inet_drv.c (packet_inet_command).
    fn output(&self, port: &Port, data: &[u8]) {
        if let Some(sock) = sock_of(port) {
            packet_inet_command(
                port,
                &mut sock.inner.borrow_mut(port),
                Pid::from_data(port.caller()),
                data,
            );
        }
    }

    // Port of inet_drv.c (packet_inet_ctl).
    fn control(&self, port: &Port, op: u32, data: &[u8]) -> Option<ControlReply> {
        let sock = sock_of(port)?;
        // Port of inet_drv.c:14574 (packet_inet_ctl subtracts the magic), OTP-29.1.1.
        let cmd = i64::from(op).wrapping_sub(inet_drv::MAGIC);
        let reply = packet_inet_ctl(port, &mut sock.inner.borrow_mut(port), cmd, data);
        Some(ControlReply::List(reply.into()))
    }

    // Port of inet_drv.c (packet_inet_drv_input → packet_inet_input).
    fn ready_input(&self, port: &Port, _fd: i32) {
        if let Some(sock) = sock_of(port) {
            packet_inet_input(port, &mut sock.inner.borrow_mut(port));
        }
    }

    // Port of inet_drv.c (packet_inet_timeout).
    fn timeout(&self, port: &Port) {
        if let Some(sock) = sock_of(port) {
            packet_inet_timeout(port, &mut sock.inner.borrow_mut(port));
        }
    }

    fn stop_select(&self, _fd: i32) {}
}

/// Install the driver state of a `udp_inet` port.
pub(crate) fn attach(port: &crate::drv::PortRef) {
    let sock = Arc::new(Sock::new(port));
    port.start_native(sock);
}

/// The port terminates: a waiting `recv` sees `{error, closed}`, then the socket closes.
// Port of erts/emulator/drivers/common/inet_drv.c (packet_inet_stop, inet_stop), OTP-29.1.1.
fn packet_inet_stop(port: &Port, inner: &mut Inner) {
    inet_drv::async_error_am_all(port, &mut inner.inet, "closed");
    // inet_stop → erl_inet_close
    drop(inner.take_fd(Some(port)));
    inner.inet.state = inet_drv::INET_STATE_CLOSED;
}

// Port of inet_drv.c:15037 (packet_inet_command), OTP-29.1.1.
fn packet_inet_command(port: &Port, inner: &mut Inner, caller: Pid, data: &[u8]) {
    let Some((tag, payload)) = split_caller(data) else {
        driver_failure_posix(port, inner, libc::EINVAL);
        return;
    };
    let error = send_command(inner, payload);
    inet_drv::inet_reply_status(port, (caller, tag), error);
}

// Port of erts/emulator/drivers/common/inet_drv.c:14574 (packet_inet_ctl), OTP-29.1.1.
fn packet_inet_ctl(port: &Port, inner: &mut Inner, cmd: i64, data: &[u8]) -> Vec<u8> {
    match cmd {
        REQ_OPEN => open_socket(port, inner, data),
        REQ_FDOPEN => fdopen_socket(port, inner, data),
        2 => {
            // INET_REQ_CLOSE. Port of inet_drv.c:14701 (packet_inet_ctl CLOSE) and
            // :5101 (erl_inet_close), OTP-29.1.1: only the descriptor closes; a queued
            // receive is answered by `packet_inet_stop` (async_error_am_all).
            drop(inner.take_fd(Some(port)));
            inner.fd_external = None;
            inner.inet.state = inet_drv::INET_STATE_CLOSED;
            ok_bytes(&[])
        }
        REQ_BIND => bind_socket(inner, data),
        REQ_CONNECT => connect_socket(inner, data),
        REQ_NAME => name_of(inner, true),
        REQ_PEER => name_of(inner, false),
        REQ_SETOPTS => setopts(port, inner, data),
        REQ_GETOPTS => getopts(inner, data),
        REQ_GETSTAT => getstat(inner, data),
        REQ_GETHOSTNAME => gethostname(data),
        REQ_GETFD => getfd(inner),
        // Port of inet_drv.c:11067-11086 (common inet_ctl), OTP-29.1.1.
        REQ_GETIFLIST if inet_drv::is_open(&inner.inet) => inet_drv::getiflist(),
        REQ_IFGET if inet_drv::is_open(&inner.inet) => inet_drv::ifget(data),
        REQ_GETIFADDRS if inet_drv::is_open(&inner.inet) => inet_drv::getifaddrs_reply(),
        REQ_GETIFLIST | REQ_IFGET | REQ_GETIFADDRS => err_bytes("exbadport"),
        REQ_GETTYPE => gettype(inner),
        REQ_GETSTATUS => getstatus(inner),
        REQ_SUBSCRIBE => subscribe(data),
        PACKET_REQ_RECV => recv_req(port, inner, data),
        _ => match inet_drv::interface_control(cmd, data, inet_drv::is_open(&inner.inet)) {
            Some(reply) => reply,
            None => err_bytes("exbadport"),
        },
    }
}

fn open_socket(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:14577 (packet_inet_ctl INET_REQ_OPEN), OTP-29.1.1.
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
    if data[1] != TYPE_DGRAM {
        return err_bytes("einval");
    }
    let mut protocol = match data[2] {
        PROTO_DEFAULT => 0,
        PROTO_UDP => libc::IPPROTO_UDP,
        _ => return err_bytes("eprotonosupport"),
    };
    // Port of inet_drv.c:5167 (inet_ctl_open): Unix sockets take protocol 0.
    if domain == libc::AF_UNIX {
        protocol = 0;
    }
    let fd = match inet_drv::open_inet_socket(
        domain,
        libc::SOCK_DGRAM,
        protocol,
        inner.netns.as_ref().map(|ns| ns.as_slice()),
    ) {
        Ok(fd) => fd,
        Err(error) => return err_bytes(errno_name(error)),
    };
    set_nonblock(fd.as_raw_fd());
    set_nosigpipe(fd.as_raw_fd());
    inner.fd = Some(UdpFd::new(fd));
    inner.domain = domain;
    inner.family_code = data[0];
    inner.inet.state = inet_drv::INET_STATE_OPEN;
    // Port of inet_drv.c:14620 (packet_inet_ctl INET_REQ_OPEN), OTP-29.1.1.
    if active_is(&inner.active) {
        sock_select(port, inner, FD_READ, true);
    }
    ok_bytes(&[])
}

fn fdopen_socket(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:14639-14678 (packet_inet_ctl INET_REQ_FDOPEN), OTP-29.1.1.
    if (data.len() != 6 && data.len() != 10) || inner.fd.is_some() {
        return err_bytes("einval");
    }
    let domain = match data[0] {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        _ => return err_bytes("eafnosupport"),
    };
    if data[1] != TYPE_DGRAM {
        return err_bytes("einval");
    }
    let raw_fd = i32::from_be_bytes(data[2..6].try_into().unwrap());
    if raw_fd < 0 {
        return err_bytes("einval");
    }
    let bound = if data.len() == 6 {
        true
    } else {
        i32::from_be_bytes(data[6..10].try_into().unwrap()) != 0
    };
    let fd = match crate::port::duplicate_fd(raw_fd) {
        Ok(fd) => fd,
        Err(error) => return err_bytes(errno_name(error.raw_os_error().unwrap_or(libc::EINVAL))),
    };
    if bound {
        let addr = match rustix::net::getsockname(&fd) {
            Ok(addr) => addr,
            Err(error) => return err_bytes(errno_name(error.raw_os_error())),
        };
        let family = rustix::net::AddressFamily::from_raw(domain as _);
        if addr.address_family() != family {
            return err_bytes("einval");
        }
    }
    set_nonblock(fd.as_raw_fd());
    set_nosigpipe(fd.as_raw_fd());
    inner.fd = Some(UdpFd::new(fd));
    // Port of inet_drv.c:5269 (inet_fdopen, `prebound`): the port selects on the descriptor
    // number it was given, so a later port on it steals the selection from the earlier one.
    if let Some(fd) = inner.fd.as_mut() {
        fd.select_fd = raw_fd;
    }
    inner.fd_external = Some(raw_fd);
    inner.domain = domain;
    inner.family_code = data[0];
    inner.inet.state = inet_drv::INET_STATE_OPEN;
    // Port of inet_drv.c:14681 (packet_inet_ctl INET_REQ_FDOPEN), OTP-29.1.1.
    if active_is(&inner.active) {
        sock_select(port, inner, FD_READ, true);
    }
    ok_bytes(&[])
}

fn bind_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:11409 (INET_REQ_BIND), OTP-29.1.1.
    if !inet_drv::is_open(&inner.inet) || inner.fd.is_none() {
        return err_bytes("exbadport");
    }
    let Ok((dest, _)) = parse_addr(inner.domain, data) else {
        return err_bytes("einval");
    };
    let fd = inner.fd.as_ref().unwrap().as_raw_fd();
    let rc = dest.call(|ptr, len| {
        // SAFETY: ptr/len is the sockaddr this driver built; fd is its socket.
        unsafe { libc::bind(fd, ptr, len) }
    });
    if rc < 0 {
        return err_bytes(errno_name(last_errno()));
    }
    let port = match &dest {
        Dest::V4(addr) => u16::from_be(addr.sin_port),
        Dest::V6(addr) => u16::from_be(addr.sin6_port),
        Dest::Unix(_, _) => 0,
    };
    let port = if port == 0 {
        match sock_port(inner) {
            Ok(p) => p,
            Err(reason) => return err_bytes(reason),
        }
    } else {
        port
    };
    ok_bytes(&port.to_be_bytes())
}

// BSDs spell the IPv6 membership options JOIN/LEAVE_GROUP, Linux ADD/DROP_MEMBERSHIP;
// erts maps both onto IPV6_ADD_MEMBERSHIP / IPV6_DROP_MEMBERSHIP.
#[cfg(target_os = "macos")]
const IPV6_ADD_MEMBERSHIP: i32 = libc::IPV6_JOIN_GROUP;
#[cfg(target_os = "macos")]
const IPV6_DROP_MEMBERSHIP: i32 = libc::IPV6_LEAVE_GROUP;
#[cfg(target_os = "linux")]
const IPV6_ADD_MEMBERSHIP: i32 = libc::IPV6_ADD_MEMBERSHIP;
#[cfg(target_os = "linux")]
const IPV6_DROP_MEMBERSHIP: i32 = libc::IPV6_DROP_MEMBERSHIP;

/// `connect(desc->s, &disassoc_sa, disassoc_sa_size)`: dissolve the association of a
/// datagram socket. `disassoc_sa` is a zeroed `sockaddr` with family `AF_UNSPEC`, its size
/// `offsetof(struct sockaddr, sa_data)`.
// Port of erts/emulator/drivers/common/inet_drv.c:14484 (packet_inet_init, disassoc_sa),
// OTP-29.1.1.
fn disassociate(fd: RawFd) {
    let mut sa: libc::sockaddr = zeroed();
    sa.sa_family = libc::AF_UNSPEC as libc::sa_family_t;
    let size = std::mem::offset_of!(libc::sockaddr, sa_data) as libc::socklen_t;
    // SAFETY: fd is the datagram socket this driver owns; `sa` outlives the call.
    unsafe { libc::connect(fd, &sa, size) };
}

fn connect_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:14800-14841 (packet_inet_ctl INET_REQ_CONNECT, UDP), OTP-29.1.1:
    // UDP connect only sets the default peer locally, so it is synchronous.
    if !inet_drv::is_open(&inner.inet) || inner.fd.is_none() {
        return err_bytes("exbadport");
    }
    let fd = inner.fd.as_ref().unwrap().as_raw_fd();
    if data.is_empty() {
        disassociate(fd);
        inner.inet.state &= !inet_drv::INET_F_ACTIVE;
        return ok_bytes(&[]);
    }
    if data.len() < 6 {
        return err_bytes("einval");
    }
    // Ignore timeout.
    let Ok((dest, _)) = parse_addr(inner.domain, &data[4..]) else {
        return err_bytes("einval");
    };
    inner.remote = dest.inet_address();
    // Workaround for Linux's misbehaviour to not change the source address when connecting
    // a datagram socket to a new destination: dissolve the association first.
    if cfg!(target_os = "linux") && (inner.inet.state & inet_drv::INET_F_ACTIVE != 0) {
        disassociate(fd);
    }
    let rc = dest.call(|ptr, len| {
        // SAFETY: ptr/len is the sockaddr this driver built; fd is its socket.
        unsafe { libc::connect(fd, ptr, len) }
    });
    if rc < 0 {
        let err = last_errno();
        disassociate(fd);
        inner.inet.state &= !inet_drv::INET_F_ACTIVE;
        return err_bytes(errno_name(err));
    }
    inner.inet.state |= inet_drv::INET_F_ACTIVE;
    ok_bytes(&[])
}

fn name_of(inner: &Inner, local: bool) -> Vec<u8> {
    // Port of inet_drv.c:4890 (inet_get_address), OTP-29.1.1.
    let Some(fd) = inner.fd.as_ref() else {
        return err_bytes("einval");
    };
    if !local && (inner.inet.state & inet_drv::INET_F_ACTIVE == 0) {
        return err_bytes("enotconn");
    }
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
        return err_bytes(errno_name(last_errno()));
    }
    match encode_addr(&storage, len) {
        Some(bytes) => ok_bytes(&bytes),
        None => err_bytes("einval"),
    }
}

fn sock_port(inner: &Inner) -> Result<u16, &'static str> {
    let Some(fd) = inner.fd.as_ref() else {
        return Err("einval");
    };
    let mut storage: libc::sockaddr_storage = zeroed();
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: fd is a socket this driver owns.
    let rc = unsafe {
        libc::getsockname(
            fd.as_raw_fd(),
            (&mut storage as *mut libc::sockaddr_storage).cast(),
            &mut len,
        )
    };
    if rc < 0 {
        return Err(errno_name(last_errno()));
    }
    // SAFETY: family discriminates the active member.
    unsafe {
        if storage.ss_family as i32 == libc::AF_INET {
            let addr = &*(&storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>();
            Ok(u16::from_be(addr.sin_port))
        } else if storage.ss_family as i32 == libc::AF_INET6 {
            let addr = &*(&storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>();
            Ok(u16::from_be(addr.sin6_port))
        } else {
            Ok(0)
        }
    }
}

fn setopts(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:6871 (inet_set_opts) and the UDP cases, OTP-29.1.1.
    let old_active = std::mem::discriminant(&inner.active);
    let mut i = 0;
    while i < data.len() {
        let code = data[i];
        i += 1;
        if i + 4 > data.len() {
            return err_bytes("einval");
        }
        let val = i32::from_be_bytes(data[i..i + 4].try_into().unwrap());
        i += 4;
        if !apply_opt(Some(port), inner, code, val, data, &mut i) {
            return err_bytes("einval");
        }
    }
    // Port of inet_drv.c:7945-7967 (inet_set_opts, SOCK_DGRAM), OTP-29.1.1: a changed
    // `active` turns the read selection on or off; going passive cancels the timer.
    if inet_drv::is_open(&inner.inet) && std::mem::discriminant(&inner.active) != old_active {
        if !active_is(&inner.active) {
            port.cancel_timer();
        }
        sock_select(port, inner, FD_READ, active_is(&inner.active));
    }
    ok_bytes(&[])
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
        OPT_REUSEADDR => sock_bool(inner, libc::SOL_SOCKET, libc::SO_REUSEADDR, val != 0, false),
        OPT_DONTROUTE => sock_bool(inner, libc::SOL_SOCKET, libc::SO_DONTROUTE, val != 0, false),
        OPT_BROADCAST => sock_bool(inner, libc::SOL_SOCKET, libc::SO_BROADCAST, val != 0, false),
        OPT_REUSEPORT => sock_bool(inner, libc::SOL_SOCKET, libc::SO_REUSEPORT, val != 0, false),
        // Port of inet_drv.c (inet_set_opts): load balancing is SO_REUSEPORT on Linux and
        // absent elsewhere; SO_PRIORITY and SO_EXCLUSIVEADDRUSE likewise.
        #[cfg(target_os = "linux")]
        OPT_REUSEPORT_LB => sock_bool(inner, libc::SOL_SOCKET, libc::SO_REUSEPORT, val != 0, false),
        #[cfg(not(target_os = "linux"))]
        OPT_REUSEPORT_LB => true,
        OPT_EXCLUSIVEADDRUSE => true,
        #[cfg(target_os = "linux")]
        OPT_PRIORITY => sock_int(inner, libc::SOL_SOCKET, libc::SO_PRIORITY, val, true),
        #[cfg(not(target_os = "linux"))]
        OPT_PRIORITY => true,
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
            true
        }
        OPT_SNDBUF => sock_int(inner, libc::SOL_SOCKET, libc::SO_SNDBUF, val, false),
        OPT_RCVBUF => {
            if !inner.buffer_set {
                // Port of inet_drv.c:7328-7348 (UDP rcvbuf buffer cap), OTP-29.1.1.
                inner.buffer = if val > (1 << 16) {
                    1 << 16
                } else {
                    inner.buffer.max(val)
                };
            }
            sock_int(inner, libc::SOL_SOCKET, libc::SO_RCVBUF, val, false)
        }
        OPT_TOS => {
            inner.tos = val;
            sock_int(inner, libc::IPPROTO_IP, libc::IP_TOS, val, true)
        }
        // Port of inet_drv.c:7428-7438 (INET_OPT_TCLASS), OTP-29.1.1.
        OPT_TCLASS => {
            inner.tclass = val;
            sock_int(inner, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, val, true)
        }
        OPT_TTL => {
            inner.ttl = val;
            sock_int(inner, libc::IPPROTO_IP, libc::IP_TTL, val, true)
        }
        OPT_MULTICAST_TTL => {
            // Port of inet_drv.c:7571. Always IP_MULTICAST_TTL; propagate stays 0.
            inner.multicast_ttl = val;
            sock_int(inner, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, val, false)
        }
        OPT_MULTICAST_LOOP => {
            // Port of inet_drv.c:7580. Always IP_MULTICAST_LOOP; propagate stays 0.
            inner.multicast_loop = val != 0;
            sock_int(inner, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, val, false)
        }
        OPT_MULTICAST_IF => set_multicast_if(inner, val),
        OPT_ADD_MEMBERSHIP | OPT_DROP_MEMBERSHIP => {
            set_membership(inner, code == OPT_DROP_MEMBERSHIP, val, data, i)
        }
        OPT_IPV6_V6ONLY => {
            inner.v6only = val != 0;
            if inner.domain == libc::AF_INET6 {
                sock_bool(inner, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, val != 0, true)
            } else {
                // No fd yet: the option is remembered. With an fd, inet4 rejects it.
                inner.fd.is_none()
            }
        }
        OPT_BUFFER => {
            // Port of inet_drv.c:6963 (bufsz floored at INET_BUFFER_MIN).
            inner.buffer = val.max(1);
            inner.buffer_set = true;
            true
        }
        OPT_HEADER => {
            // Port of inet_drv.c:6936 (`desc->hsz = ival`): any integer is stored.
            inner.header = val as usize;
            true
        }
        OPT_ACTIVE => set_active(port, inner, val, data, i),
        OPT_PACKET => {
            inner.htype = val;
            true
        }
        OPT_MODE => {
            inner.binary = val == 1;
            true
        }
        OPT_DELIVER => {
            inner.deliver = val;
            true
        }
        OPT_EXIT => {
            inner.exit_on_close = val != 0;
            true
        }
        OPT_PACKET_SIZE => {
            inner.packet_size = val.max(0) as u32;
            true
        }
        OPT_READ_PACKETS => {
            // Port of inet_drv.c:7138 (INET_LOPT_UDP_READ_PACKETS), OTP-29.1.1.
            if val <= 0 {
                return false;
            }
            inner.read_packets = val;
            true
        }
        OPT_RECVTOS => {
            inner.recvtos = val != 0;
            sock_bool(inner, libc::IPPROTO_IP, libc::IP_RECVTOS, val != 0, true)
        }
        // Port of inet_drv.c:7466-7478 (INET_OPT_RECVTCLASS), OTP-29.1.1.
        OPT_RECVTCLASS => {
            inner.recvtclass = val != 0;
            sock_bool(
                inner,
                libc::IPPROTO_IPV6,
                libc::IPV6_RECVTCLASS,
                val != 0,
                true,
            )
        }
        OPT_RECVTTL => {
            inner.recvttl = val != 0;
            sock_bool(inner, libc::IPPROTO_IP, libc::IP_RECVTTL, val != 0, true)
        }
        OPT_DEBUG => {
            inner.debug = val != 0;
            true
        }
        OPT_NETNS => {
            // Port of inet_drv.c:7151 (INET_LOPT_NETNS, `HAVE_SETNS`), OTP-29.1.1.
            #[cfg(target_os = "linux")]
            {
                if val < 0 || *i + val as usize > data.len() {
                    return false;
                }
                inner.netns = Some(Box::new(data[*i..*i + val as usize].to_vec()));
                *i += val as usize;
                true
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (val, data, i);
                false
            }
        }
        _ => false,
    }
}

fn set_active(
    port: Option<&Port>,
    inner: &mut Inner,
    val: i32,
    data: &[u8],
    i: &mut usize,
) -> bool {
    // Port of inet_drv.c:6968 (inet_set_opts, INET_LOPT_ACTIVE), OTP-29.1.1.
    if val == 3 {
        if *i + 2 > data.len() {
            return false;
        }
        let n = i16::from_be_bytes([data[*i], data[*i + 1]]);
        *i += 2;
        let current = match inner.active {
            Active::Multi(count) => count,
            _ => 0,
        };
        let sum = i32::from(current) + i32::from(n);
        if sum > i32::from(i16::MAX) || sum < i32::from(i16::MIN) {
            return false;
        }
        if sum <= 0 {
            inner.active = Active::Passive;
            if let Some(port) = port {
                inet_drv::packet_passive_message(port, inet_drv::am().udp_passive);
            }
        } else {
            inner.active = Active::Multi(sum as i16);
        }
    } else {
        // Port of inet_drv.c:6968: any integer is stored; only 3 is `{active,N}`.
        inner.active = if val == 0 {
            Active::Passive
        } else if val == 2 {
            Active::Once
        } else {
            Active::True
        };
    }
    true
}

fn set_multicast_if(inner: &mut Inner, val: i32) -> bool {
    // Port of inet_drv.c:7589 (UDP_OPT_MULTICAST_IF), OTP-29.1.1.
    // The option word is already host-order; htonl restores network order.
    // `propagate` stays 0, so a setsockopt failure is still success.
    inner.multicast_if = val;
    let net = val.to_be();
    if inner.domain == libc::AF_INET {
        sock_int(inner, libc::IPPROTO_IP, libc::IP_MULTICAST_IF, net, false)
    } else if inner.domain == libc::AF_INET6 {
        sock_int(
            inner,
            libc::IPPROTO_IPV6,
            libc::IPV6_MULTICAST_IF,
            net,
            false,
        )
    } else {
        inner.fd.is_none()
    }
}

fn set_membership(
    inner: &mut Inner,
    drop: bool,
    domain_code: i32,
    data: &[u8],
    i: &mut usize,
) -> bool {
    // Port of inet_drv.c:7619 (UDP_OPT_ADD_MEMBERSHIP / L_init_mreq), OTP-29.1.1.
    if *i + 4 > data.len() {
        return false;
    }
    let ifindex = i32::from_be_bytes(data[*i..*i + 4].try_into().unwrap());
    *i += 4;
    if domain_code == i32::from(AF_INET_CODE) {
        if inner.domain != libc::AF_INET || *i + 8 > data.len() {
            return false;
        }
        let multi = be_addr(&data[*i..*i + 4]);
        *i += 4;
        let iface = be_addr(&data[*i..*i + 4]);
        *i += 4;
        let name = if drop {
            libc::IP_DROP_MEMBERSHIP
        } else {
            libc::IP_ADD_MEMBERSHIP
        };
        // Port of inet_drv.c:7696 (`HAVE_STRUCT_IP_MREQN`) / else `ip_mreq`.
        // propagate stays 0 (inet_drv.c:7923): a kernel refusal is still ok.
        #[cfg(target_os = "linux")]
        {
            let req = libc::ip_mreqn {
                imr_multiaddr: libc::in_addr { s_addr: multi },
                imr_address: libc::in_addr { s_addr: iface },
                imr_ifindex: ifindex,
            };
            sock_bytes(
                inner,
                libc::IPPROTO_IP,
                name,
                (&req as *const libc::ip_mreqn).cast(),
                std::mem::size_of::<libc::ip_mreqn>() as libc::socklen_t,
                false,
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = ifindex;
            let req = libc::ip_mreq {
                imr_multiaddr: libc::in_addr { s_addr: multi },
                imr_interface: libc::in_addr { s_addr: iface },
            };
            sock_bytes(
                inner,
                libc::IPPROTO_IP,
                name,
                (&req as *const libc::ip_mreq).cast(),
                std::mem::size_of::<libc::ip_mreq>() as libc::socklen_t,
                false,
            )
        }
    } else if domain_code == i32::from(AF_INET6_CODE) {
        if inner.domain != libc::AF_INET6 || *i + 16 > data.len() {
            return false;
        }
        let mut addr = libc::in6_addr { s6_addr: [0; 16] };
        addr.s6_addr.copy_from_slice(&data[*i..*i + 16]);
        *i += 16;
        let req = libc::ipv6_mreq {
            ipv6mr_multiaddr: addr,
            ipv6mr_interface: ifindex as u32,
        };
        let name = if drop {
            IPV6_DROP_MEMBERSHIP
        } else {
            IPV6_ADD_MEMBERSHIP
        };
        sock_bytes(
            inner,
            libc::IPPROTO_IPV6,
            name,
            (&req as *const libc::ipv6_mreq).cast(),
            std::mem::size_of::<libc::ipv6_mreq>() as libc::socklen_t,
            false,
        )
    } else {
        false
    }
}

fn be_addr(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap()).to_be()
}

fn sock_bool(inner: &Inner, level: i32, name: i32, on: bool, propagate: bool) -> bool {
    sock_int(inner, level, name, i32::from(on), propagate)
}

fn sock_int(inner: &Inner, level: i32, name: i32, val: i32, propagate: bool) -> bool {
    inet_drv::inet_setopt_int(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        level,
        name,
        val,
        propagate,
    )
}

fn sock_bytes(
    inner: &Inner,
    level: i32,
    name: i32,
    ptr: *const u8,
    len: libc::socklen_t,
    propagate: bool,
) -> bool {
    inet_drv::inet_setopt(
        inner.fd.as_ref().map(AsRawFd::as_raw_fd),
        level,
        name,
        ptr,
        len,
        propagate,
    )
}

fn sock_get_int(inner: &Inner, level: i32, name: i32) -> Option<i32> {
    inet_drv::sock_getopt_int(inner.fd.as_ref()?.as_raw_fd(), level, name)
}

fn apply_msgq_limits(port: Option<&Port>, inner: &Inner) {
    let Some(port) = port else {
        return;
    };
    port.set_msgq_limits(inner.msgq_low as usize, inner.msgq_high as usize);
}

fn write_sock_int(inner: &Inner, code: u8, out: &mut Vec<u8>, level: i32, name: i32) {
    // Port of inet_drv.c:9071: a failed getsockopt omits the option (`TRUNCATE_TO(0)`).
    if let Some(value) = sock_get_int(inner, level, name) {
        out.push(code);
        put_i32(out, value);
    }
}

fn getopts(inner: &Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:9071 (inet_fill_opts), OTP-29.1.1.
    let mut out = Vec::new();
    for &code in data {
        if !push_opt(inner, code, &mut out) {
            return err_bytes("einval");
        }
    }
    ok_bytes(&out)
}

fn push_opt(inner: &Inner, code: u8, out: &mut Vec<u8>) -> bool {
    let write_i32 = |out: &mut Vec<u8>, value: i32| {
        out.push(code);
        put_i32(out, value);
    };
    match code {
        OPT_REUSEADDR => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_REUSEADDR),
        OPT_DONTROUTE => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_DONTROUTE),
        OPT_BROADCAST => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_BROADCAST),
        OPT_REUSEPORT => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_REUSEPORT),
        #[cfg(target_os = "linux")]
        OPT_REUSEPORT_LB => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_REUSEPORT),
        #[cfg(not(target_os = "linux"))]
        OPT_REUSEPORT_LB => write_i32(out, 0),
        OPT_EXCLUSIVEADDRUSE => write_i32(out, 0),
        #[cfg(target_os = "linux")]
        OPT_PRIORITY => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_PRIORITY),
        #[cfg(not(target_os = "linux"))]
        OPT_PRIORITY => write_i32(out, 0),
        OPT_MSGQ_HIGH => write_i32(out, inner.msgq_high),
        OPT_MSGQ_LOW => write_i32(out, inner.msgq_low),
        OPT_SNDBUF => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_SNDBUF),
        OPT_RCVBUF => write_sock_int(inner, code, out, libc::SOL_SOCKET, libc::SO_RCVBUF),
        OPT_TOS => write_sock_int(inner, code, out, libc::IPPROTO_IP, libc::IP_TOS),
        OPT_TCLASS => write_sock_int(inner, code, out, libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
        OPT_TTL => write_sock_int(inner, code, out, libc::IPPROTO_IP, libc::IP_TTL),
        OPT_MULTICAST_TTL => {
            // Port of inet_drv.c:9487: always IPPROTO_IP / IP_MULTICAST_TTL.
            write_sock_int(inner, code, out, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL);
        }
        OPT_MULTICAST_LOOP => {
            // Port of inet_drv.c:9492: always IPPROTO_IP / IP_MULTICAST_LOOP.
            write_sock_int(inner, code, out, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP);
        }
        OPT_MULTICAST_IF => {
            // Decoder wants 4 address/index bytes, then the family code
            // (`prim_inet:dec_value(mif, ...)`).
            // Port of inet_drv.c:9497 (inet_fill_opts multicast-if), OTP-29.1.1.
            let (level, name, family) = if inner.domain == libc::AF_INET6 {
                (
                    libc::IPPROTO_IPV6,
                    libc::IPV6_MULTICAST_IF,
                    i32::from(AF_INET6_CODE),
                )
            } else if inner.domain == libc::AF_INET {
                (
                    libc::IPPROTO_IP,
                    libc::IP_MULTICAST_IF,
                    i32::from(AF_INET_CODE),
                )
            } else {
                return false;
            };
            let mif = sock_get_int(inner, level, name).unwrap_or(inner.multicast_if);
            out.push(code);
            put_i32(out, mif);
            put_i32(out, family);
        }
        OPT_IPV6_V6ONLY => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_BUFFER => write_i32(out, inner.buffer),
        OPT_HEADER => write_i32(out, inner.header as i32),
        OPT_ACTIVE => match inner.active {
            Active::Passive => write_i32(out, 0),
            Active::True => write_i32(out, 1),
            Active::Once => write_i32(out, 2),
            Active::Multi(n) => {
                write_i32(out, 3);
                out.extend_from_slice(&n.to_be_bytes());
            }
        },
        OPT_PACKET => write_i32(out, inner.htype),
        OPT_MODE => write_i32(out, i32::from(inner.binary)),
        OPT_DELIVER => write_i32(out, inner.deliver),
        OPT_EXIT => write_i32(out, i32::from(inner.exit_on_close)),
        OPT_PACKET_SIZE => write_i32(out, inner.packet_size as i32),
        OPT_READ_PACKETS => write_i32(out, inner.read_packets),
        OPT_RECVTOS => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IP, libc::IP_RECVTOS) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_RECVTCLASS => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_RECVTTL => {
            if let Some(value) = sock_get_int(inner, libc::IPPROTO_IP, libc::IP_RECVTTL) {
                write_i32(out, i32::from(value != 0));
            }
        }
        OPT_DEBUG => write_i32(out, i32::from(inner.debug)),
        OPT_NETNS => {
            #[cfg(target_os = "linux")]
            {
                if let Some(ns) = inner.netns.as_deref() {
                    let bytes = ns.split(|b| *b == 0).next().unwrap_or(ns.as_slice());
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

fn put_i32(out: &mut Vec<u8>, val: i32) {
    out.extend_from_slice(&val.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, val: u32) {
    out.extend_from_slice(&val.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, val: u64) {
    out.extend_from_slice(&val.to_be_bytes());
}

fn getstat(inner: &Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:10732 (inet_fill_stat), OTP-29.1.1.
    let mut out = Vec::new();
    for &code in data {
        out.push(code);
        match code {
            1 => put_u32(&mut out, inner.recv_cnt),
            2 => put_u32(&mut out, inner.recv_max),
            3 => put_u32(&mut out, inner.recv_avg as u32),
            4 => put_u32(&mut out, inner.recv_dvi.abs() as u32),
            5 => put_u32(&mut out, inner.send_cnt),
            6 => put_u32(&mut out, inner.send_max),
            7 => put_u32(&mut out, inner.send_avg as u32),
            8 => put_u32(&mut out, 0),
            9 => put_u64(&mut out, inner.recv_oct),
            10 => put_u64(&mut out, inner.send_oct),
            _ => return err_bytes("einval"),
        }
    }
    ok_bytes(&out)
}

fn gethostname(data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:11219 (INET_REQ_GETHOSTNAME), OTP-29.1.1.
    if !data.is_empty() {
        return err_bytes("einval");
    }
    let mut buf = [0u8; 256];
    // SAFETY: buf is a writable 256-byte hostname buffer, the size erts passes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return err_bytes(errno_name(last_errno()));
    }
    let n = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    ok_bytes(&buf[..n])
}

fn gettype(inner: &Inner) -> Vec<u8> {
    // Port of inet_drv.c:11165 (INET_REQ_GETTYPE), OTP-29.1.1.
    if !inet_drv::is_open(&inner.inet) {
        return err_bytes("einval");
    }
    let mut out = Vec::new();
    put_u32(&mut out, u32::from(inner.family_code));
    put_u32(&mut out, u32::from(TYPE_DGRAM));
    ok_bytes(&out)
}

fn getstatus(inner: &Inner) -> Vec<u8> {
    // Port of inet_drv.c:11153 (INET_REQ_GETSTATUS: `desc->state`), OTP-29.1.1.
    ok_bytes(&inner.inet.state.to_be_bytes())
}

fn getfd(inner: &Inner) -> Vec<u8> {
    // Port of inet_drv.c:11205-11213 (INET_REQ_GETFD), OTP-29.1.1.
    let Some(fd) = inner.fd.as_ref() else {
        return err_bytes("einval");
    };
    let raw = inner.fd_external.unwrap_or_else(|| fd.as_raw_fd());
    ok_bytes(&(raw as u32).to_be_bytes())
}

fn subscribe(data: &[u8]) -> Vec<u8> {
    // UDP sends complete inside port_command, so the output queue is empty.
    let mut out = Vec::new();
    for &code in data {
        if code != 1 {
            return err_bytes("einval");
        }
        out.push(1);
        put_u32(&mut out, 0);
    }
    ok_bytes(&out)
}

fn recv_req(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:14968 (PACKET_REQ_RECV), OTP-29.1.1: enqueue the receive, then
    // `packet_inet_input` answers it with a datagram already there; otherwise the timer
    // (`driver_set_timer`, also for a zero timeout) bounds the wait.
    if !inet_drv::is_open(&inner.inet) {
        return err_bytes("exbadport");
    }
    if active_is(&inner.active) || data.len() != 8 {
        return err_bytes("einval");
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let Some(id) = inet_drv::enq_async(port, &mut inner.inet) else {
        return err_bytes("ealready");
    };
    if packet_inet_input(port, inner) == 0 && timeout != INFINITY {
        port.set_timer(i64::from(timeout));
    }
    ok_bytes(&id.to_be_bytes())
}

fn send_command(inner: &mut Inner, payload: &[u8]) -> Option<&'static str> {
    if !inet_drv::is_open(&inner.inet) || inner.fd.is_none() {
        return Some("einval");
    }
    let Ok((dest, used)) = parse_addr(inner.domain, payload) else {
        return Some("einval");
    };
    if payload.len() < used + 4 {
        return Some("einval");
    }
    let anc_len = u32::from_be_bytes(payload[used..used + 4].try_into().unwrap()) as usize;
    if payload.len() < used + 4 + anc_len {
        return Some("einval");
    }
    let anc = &payload[used + 4..used + 4 + anc_len];
    let body = &payload[used + 4 + anc_len..];
    let fd = inner.fd.as_ref().unwrap().as_raw_fd();
    let connected = inner.inet.state & inet_drv::INET_F_ACTIVE != 0;
    let rc = if anc.is_empty() {
        if connected {
            // SAFETY: fd is the connected datagram socket this driver owns.
            unsafe { libc::send(fd, body.as_ptr().cast(), body.len(), 0) }
        } else {
            dest.call(|ptr, len| {
                // SAFETY: ptr/len is the destination this driver parsed; fd is its socket.
                unsafe { libc::sendto(fd, body.as_ptr().cast(), body.len(), 0, ptr, len) }
            })
        }
    } else {
        match send_anc(fd, &dest, connected, anc, body) {
            Ok(n) => n,
            Err(()) => return Some("einval"),
        }
    };
    if rc < 0 {
        return Some(errno_name(last_errno()));
    }
    note_send(inner, body.len() as u64);
    None
}

fn send_anc(fd: RawFd, dest: &Dest, connected: bool, anc: &[u8], body: &[u8]) -> Result<isize, ()> {
    // Port of inet_drv.c:3784 (compile_ancillary_data) and :15184 (sendmsg), OTP-29.1.1.
    let mut ctrl = Aligned([0u8; 256]);
    let mut used = 0usize;
    let mut cursor = anc;
    while !cursor.is_empty() {
        let code = cursor[0];
        cursor = &cursor[1..];
        if cursor.len() < 4 {
            return Err(());
        }
        let val = i32::from_be_bytes(cursor[..4].try_into().unwrap());
        cursor = &cursor[4..];
        let (level, opt) = match code {
            OPT_TOS => (libc::IPPROTO_IP, libc::IP_TOS),
            OPT_TTL => (libc::IPPROTO_IP, libc::IP_TTL),
            OPT_TCLASS => (libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
            _ => return Err(()),
        };
        if !write_cmsg(&mut ctrl.0, &mut used, level, opt, val) {
            return Err(());
        }
    }
    let mut iov = libc::iovec {
        iov_base: body.as_ptr() as *mut libc::c_void,
        iov_len: body.len(),
    };
    let mut msg: libc::msghdr = zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = used as _;
    // The destination has to stay alive for the duration of sendmsg.
    let rc = if connected {
        // SAFETY: fd is the connected datagram socket; msg describes caller buffers.
        unsafe { libc::sendmsg(fd, &msg, 0) }
    } else {
        dest.call(|ptr, len| {
            msg.msg_name = ptr as *mut libc::c_void;
            msg.msg_namelen = len;
            // SAFETY: ptr/len is the parsed destination; fd is this driver's socket.
            unsafe { libc::sendmsg(fd, &msg, 0) }
        })
    };
    Ok(rc)
}

fn note_send(inner: &mut Inner, len: u64) {
    // Port of inet_drv.c:11560 (inet_output_count), OTP-29.1.1.
    let mut n = inner.send_cnt.wrapping_add(1);
    if n == 0 {
        n = 1;
    }
    let len_f = len as f64;
    inner.send_avg += (len_f - inner.send_avg) / f64::from(n);
    if len > u64::from(inner.send_max) {
        inner.send_max = len as u32;
    }
    inner.send_cnt = n;
    inner.send_oct = inner.send_oct.wrapping_add(len);
}

fn note_recv(inner: &mut Inner, len: u64) {
    // Port of inet_drv.c:11585 (inet_input_count), OTP-29.1.1.
    let mut n = inner.recv_cnt.wrapping_add(1);
    if n == 0 {
        n = 1;
    }
    let len_f = len as f64;
    let avg = inner.recv_avg + (len_f - inner.recv_avg) / f64::from(n);
    inner.recv_avg = avg;
    if len > u64::from(inner.recv_max) {
        inner.recv_max = len as u32;
    }
    inner.recv_dvi += ((len_f - avg) - inner.recv_dvi) / f64::from(n);
    inner.recv_cnt = n;
    inner.recv_oct = inner.recv_oct.wrapping_add(len);
}

/// `sizeof(inet_address)`: the union of the socket address types `packet_inet_input` reserves
/// in front of each datagram for its formatted source address.
// Port of erts/emulator/drivers/common/inet_drv.c:1110 (inet_address), OTP-29.1.1.
/// Kept as the bytes the kernel writes, aligned as the union; `inet_get_address` reads the
/// members' fields at their C offsets.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct InetAddress([u8; INET_ADDRESS_SIZE]);

const INET_ADDRESS_SIZE: usize = {
    let sa = std::mem::size_of::<libc::sockaddr>();
    let sai = std::mem::size_of::<libc::sockaddr_in>();
    let sai6 = std::mem::size_of::<libc::sockaddr_in6>();
    let sal = std::mem::size_of::<libc::sockaddr_un>();
    let mut max = sa;
    if sai > max {
        max = sai;
    }
    if sai6 > max {
        max = sai6;
    }
    if sal > max {
        max = sal;
    }
    // Rounded to the union's alignment.
    max.div_ceil(8) * 8
};

/// `BIN_REALLOC_MARGIN(x)`: 25%.
// Port of erts/emulator/drivers/common/inet_drv.c:1107 (BIN_REALLOC_MARGIN), OTP-29.1.1.
const fn bin_realloc_margin(x: usize) -> usize {
    x / 4
}

const INET_AF_UNSPEC: u8 = 0;
/// `INET_DELIVER_PORT`: `{deliver, port}`.
// Port of erts/emulator/drivers/common/inet_drv.c (INET_DELIVER_PORT), OTP-29.1.1.
const INET_DELIVER_PORT: i32 = 0;
const INET_AF_UNDEFINED: u8 = 6;

/// Read up to `read_packets` datagrams, each into a buffer of the thread's buffer stack with
/// its formatted source address in front, and deliver them; a passive socket takes one.
/// Returns the number of packets delivered.
// Port of erts/emulator/drivers/common/inet_drv.c:15361 (packet_inet_input), OTP-29.1.1.
fn packet_inet_input(handle: &Port, inner: &mut Inner) -> i32 {
    let mut packet_count = inner.read_packets;
    let mut count = 0;
    let Some(fd) = inner.fd.as_ref().map(AsRawFd::as_raw_fd) else {
        return 0;
    };
    let bufsz = inner.buffer.max(0) as usize;
    while packet_count > 0 {
        packet_count -= 1;
        let mut other: InetAddress = zeroed();
        let mut len = INET_ADDRESS_SIZE;
        let i_bufsz = bufsz + len;
        let Some(mut i_buf) = inet_drv::alloc_buffer(i_bufsz) else {
            return packet_error(handle, inner, libc::ENOMEM);
        };
        // The message starts after the room reserved for the address.
        let mut i_ptr = len;
        let mut ancd = Aligned([0u8; 256]);
        let want_cmsg = inner.recvtos || inner.recvtclass || inner.recvttl;
        // `desc->state & INET_F_ACTIVE`: a connected socket reads with recv() and takes the
        // source from `desc->remote`; `recv_cmsgflags` reads with recvmsg(), else recvfrom().
        let connected = inner.inet.state & inet_drv::INET_F_ACTIVE != 0;
        let (n, msg_controllen) = {
            let buf = i_buf
                .bytes_mut_unique()
                .expect("alloc_buffer hands out an unshared buffer");
            let data: *mut libc::c_void = buf[i_ptr..].as_mut_ptr().cast();
            let mut iov = libc::iovec {
                iov_base: data,
                iov_len: bufsz,
            };
            let mut mhdr: libc::msghdr = zeroed();
            mhdr.msg_name = (&mut other as *mut InetAddress).cast();
            mhdr.msg_namelen = len as libc::socklen_t;
            mhdr.msg_iov = &mut iov;
            mhdr.msg_iovlen = 1;
            mhdr.msg_control = ancd.0.as_mut_ptr().cast();
            mhdr.msg_controllen = ancd.0.len() as _;
            let mut alen = len as libc::socklen_t;
            let name: *mut libc::sockaddr = (&mut other as *mut InetAddress).cast();
            // SAFETY: fd is the datagram socket this driver owns; `data` and the iovec cover
            // the `bufsz` bytes of `i_buf` past the reserved address room, and `other`,
            // `alen`, `mhdr` and `ancd` outlive the call.
            let n = unsafe {
                if connected {
                    libc::recv(fd, data, bufsz, 0)
                } else if want_cmsg {
                    libc::recvmsg(fd, &mut mhdr, 0)
                } else {
                    libc::recvfrom(fd, data, bufsz, 0, name, &mut alen)
                }
            };
            if connected {
                other = inner.remote;
            } else if want_cmsg {
                len = mhdr.msg_namelen as usize;
            } else {
                len = alen as usize;
            }
            #[allow(clippy::unnecessary_cast)] // msg_controllen is u32 on macOS, usize on Linux
            (
                n,
                if want_cmsg && !connected {
                    mhdr.msg_controllen as usize
                } else {
                    0
                },
            )
        };
        if n < 0 {
            let err = last_errno();
            inet_drv::release_buffer(i_buf);
            if err != libc::EWOULDBLOCK && err != libc::EAGAIN {
                // A real error.
                if !active_is(&inner.active) {
                    inet_drv::async_error(handle, &mut inner.inet, err);
                    handle.cancel_timer();
                    sock_select(handle, inner, FD_READ, false);
                } else {
                    // This is for an active desc only.
                    packet_error_message(handle, err);
                }
                return count;
            }
            // Would block: a passive socket waits for the next datagram.
            if !active_is(&inner.active) {
                sock_select(handle, inner, FD_READ, true);
            }
            return count;
        }
        let n = n as usize;
        // Message received.
        note_recv(inner, n as u64);
        i_ptr += n;
        let mut abuf = [0u8; 2 + 255];
        len = inet_get_address(&mut abuf, &other, len);
        // The formatted address goes right before the data, so the two are contiguous from
        // `ptr`.
        let ptr = INET_ADDRESS_SIZE - len;
        i_buf
            .bytes_mut_unique()
            .expect("alloc_buffer hands out an unshared buffer")[ptr..INET_ADDRESS_SIZE]
            .copy_from_slice(&abuf[..len]);
        let nsz = i_ptr - ptr;
        // Shrink the binary when the datagram fills it poorly; a failed realloc keeps it.
        if inner.binary && inner.header < nsz - len && nsz + bin_realloc_margin(bufsz) < i_bufsz {
            let _ = i_buf.realloc_fnf(i_ptr);
        }
        // The control buffer of the `recvmsg`, walked into the message by
        // `udp_parse_ancillary_data`.
        let anc = want_cmsg.then(|| &ancd.0[..msg_controllen]);
        let code = packet_reply_binary_data(handle, inner, len, (&i_buf, ptr, nsz), anc);
        inet_drv::free_buffer(i_buf);
        if code < 0 {
            return count;
        }
        count += 1;
        if !active_is(&inner.active) {
            // Passive mode reads one packet only.
            handle.cancel_timer();
            sock_select(handle, inner, FD_READ, false);
            return count;
        }
    }
    count
}

/// `inet_get_address`: the source address of a datagram in the driver's address format,
/// written to `dst`; returns its length. `len` is the address length `recvmsg` reported.
// Port of erts/emulator/drivers/common/inet_drv.c:4890 (inet_get_address), OTP-29.1.1.
fn inet_get_address(dst: &mut [u8], src: &InetAddress, len: usize) -> usize {
    use std::mem::{offset_of, size_of};
    let src = &src.0;
    // `sa_family`, the members' common prefix, tells the member the kernel wrote.
    let fam_off = offset_of!(libc::sockaddr, sa_family);
    let family = match size_of::<libc::sa_family_t>() {
        1 => i32::from(src[fam_off]),
        _ => i32::from(u16::from_ne_bytes([src[fam_off], src[fam_off + 1]])),
    };
    if family == libc::AF_INET && len >= size_of::<libc::sockaddr_in>() {
        let port = offset_of!(libc::sockaddr_in, sin_port);
        let addr = offset_of!(libc::sockaddr_in, sin_addr);
        dst[0] = AF_INET_CODE;
        // sin_port and sin_addr are in network byte order already.
        dst[1..3].copy_from_slice(&src[port..port + 2]);
        dst[3..7].copy_from_slice(&src[addr..addr + 4]);
        return 7;
    }
    if family == libc::AF_INET6 && len >= size_of::<libc::sockaddr_in6>() {
        let port = offset_of!(libc::sockaddr_in6, sin6_port);
        let addr = offset_of!(libc::sockaddr_in6, sin6_addr);
        dst[0] = AF_INET6_CODE;
        dst[1..3].copy_from_slice(&src[port..port + 2]);
        dst[3..19].copy_from_slice(&src[addr..addr + 16]);
        return 19;
    }
    if family == libc::AF_UNIX {
        let off = offset_of!(libc::sockaddr_un, sun_path);
        if len < off || len - off > 255 {
            // erts returns -1 and leaves `len` as reported.
            return len;
        }
        let path_len = size_of::<libc::sockaddr_un>() - off;
        let path = &src[off..off + path_len];
        let n = (len - off).min(path_len);
        let mut m = path[..n].iter().position(|c| *c == 0).unwrap_or(n);
        // Linux abstract addresses start with a zero byte: the reported length counts.
        if cfg!(target_os = "linux") && m == 0 {
            m = n;
        }
        dst[0] = AF_LOCAL_CODE;
        dst[1] = m as u8;
        dst[2..2 + m].copy_from_slice(&path[..m]);
        return 2 + m;
    }
    dst[0] = if family == libc::AF_UNSPEC {
        INET_AF_UNSPEC
    } else {
        INET_AF_UNDEFINED
    };
    1
}

/// Deliver the datagram at `offs..offs + len` of `bin` (its first `hsz` bytes the formatted
/// address): to the queued receive of a passive socket, else as an active message, which
/// may turn the socket passive.
// Port of erts/emulator/drivers/common/inet_drv.c:4335 (packet_reply_binary_data), OTP-29.1.1.
fn packet_reply_binary_data(
    handle: &Port,
    inner: &mut Inner,
    hsz: usize,
    (bin, offs, len): (&arinsal_term::RefcBinary, usize, usize),
    anc: Option<&[u8]>,
) -> i32 {
    if !active_is(&inner.active) {
        return inet_async_binary_data(handle, inner, hsz, (bin, offs, len), anc);
    }
    // INET_ACTIVE or INET_ONCE.
    if inner.deliver == INET_DELIVER_PORT {
        let mode = (inner.binary, inner.header);
        inet_drv::inet_port_binary_data(handle, mode, bin, offs, len);
    } else {
        packet_binary_message(handle, inner, (bin, offs, len), anc);
    }
    // INET_CHECK_ACTIVE_TO_PASSIVE
    match inner.active {
        Active::Once => inner.active = Active::Passive,
        Active::Multi(n) => {
            if n - 1 == 0 {
                inner.active = Active::Passive;
                inet_drv::packet_passive_message(handle, inet_drv::am().udp_passive);
            } else {
                inner.active = Active::Multi(n - 1);
            }
        }
        Active::True | Active::Passive => {}
    }
    0
}

/// `{inet_async, S, Ref, {ok, Data}}` (`{ok, {Data, AncData}}` with ancillary data) to the
/// queued receive, `Data` being `[Addr..., H1..Hsz | Binary]` that references `bin`.
// Port of erts/emulator/drivers/common/inet_drv.c:3870 (inet_async_binary_data), OTP-29.1.1.
fn inet_async_binary_data(
    handle: &Port,
    inner: &mut Inner,
    phsz: usize,
    (bin, offs, len): (&arinsal_term::RefcBinary, usize, usize),
    anc: Option<&[u8]>,
) -> i32 {
    let hsz = inner.header + phsz;
    let Some(op) = inet_drv::deq_async(&mut inner.inet) else {
        return -1;
    };
    let buf = &bin.bytes()[offs..offs + len];
    let mut spec = inet_drv::Spec::new();
    spec.atom(inet_drv::am().inet_async)
        .port(handle.id())
        .int(i64::from(op.id))
        .atom(Term::atom(arinsal_term::atoms::OK));
    inet_drv::load_packet_data(&mut spec, buf, Some((bin, offs)), inner.binary, hsz);
    if let Some(anc) = anc {
        // Insert an additional tuple level {[F|AddrData], AncData}.
        udp_parse_ancillary_data(&mut spec, anc);
        spec.tuple(2);
    }
    spec.tuple(2).tuple(4);
    inet_drv::erl_drv_send_term(handle, op.caller, &spec)
}

/// `{udp, S, IP, Port, Data}` (`{udp, S, IP, Port, AncData, Data}` with ancillary data) to the
/// owner, `Data` being `[H1..Hsz | Binary]` that references `bin`.
// Port of erts/emulator/drivers/common/inet_drv.c:4106 (packet_binary_message), OTP-29.1.1.
fn packet_binary_message(
    handle: &Port,
    inner: &Inner,
    (bin, offs, len): (&arinsal_term::RefcBinary, usize, usize),
    anc: Option<&[u8]>,
) -> i32 {
    let data = &bin.bytes()[offs..offs + len];
    let mut spec = inet_drv::Spec::new();
    spec.atom(inet_drv::am().udp).port(handle.id());
    let alen = addrlen(data);
    load_address(&mut spec, &data[..alen]);
    let (offs, len) = (offs + alen, len - alen);
    if let Some(anc) = anc {
        udp_parse_ancillary_data(&mut spec, anc);
    }
    let buf = &bin.bytes()[offs..offs + len];
    inet_drv::load_packet_data(
        &mut spec,
        buf,
        Some((bin, offs)),
        inner.binary,
        inner.header,
    );
    // Close up the outer 5-or-6-tuple.
    spec.tuple(if anc.is_some() { 6 } else { 5 });
    inet_drv::erl_drv_output_term(handle, &spec)
}

/// `{udp_error, S, Error}` to the owner.
// Port of erts/emulator/drivers/common/inet_drv.c:4245 (packet_error_message), OTP-29.1.1.
fn packet_error_message(handle: &Port, err: i32) -> i32 {
    let mut spec = inet_drv::Spec::new();
    spec.atom(inet_drv::am().udp_error)
        .port(handle.id())
        .atom(crate::atom_cache::put(errno_name(err)))
        .tuple(3);
    inet_drv::erl_drv_output_term(handle, &spec)
}

/// `packet_error`: a passive receive gets the error, then the port fails with it
/// (`driver_failure_posix`; `packet_inet_stop` runs nested with this descriptor).
// Port of erts/emulator/drivers/common/inet_drv.c:14552 (packet_error), OTP-29.1.1.
fn packet_error(handle: &Port, inner: &mut Inner, err: i32) -> i32 {
    if !active_is(&inner.active) {
        inet_drv::async_error(handle, &mut inner.inet, err);
    }
    driver_failure_posix(handle, inner, err);
    -1
}

/// `driver_failure_posix(desc->port, err)`: the port terminates at once and
/// `packet_inet_stop` runs nested with this descriptor (one `drv_data` pointer, as in C).
fn driver_failure_posix(port: &Port, inner: &mut Inner, err: i32) {
    match port.native_data::<Sock>() {
        Some(sock) => sock.inner.lend(inner, || port.failure_posix(err)),
        None => port.failure_posix(err),
    }
}

/// `addrlen`: the length of the formatted address at the start of `data`.
// Port of erts/emulator/drivers/common/inet_drv.c (addrlen), OTP-29.1.1.
fn addrlen(data: &[u8]) -> usize {
    match data.first().copied() {
        Some(AF_INET_CODE) => 7,
        Some(AF_INET6_CODE) => 19,
        Some(AF_LOCAL_CODE) => 2 + usize::from(data[1]),
        _ => 1,
    }
}

fn active_is(active: &Active) -> bool {
    !matches!(active, Active::Passive)
}

enum Dest {
    V4(libc::sockaddr_in),
    V6(libc::sockaddr_in6),
    Unix(libc::sockaddr_un, libc::socklen_t),
}

impl Dest {
    fn call<R>(&self, mut f: impl FnMut(*const libc::sockaddr, libc::socklen_t) -> R) -> R {
        match self {
            Dest::V4(addr) => f(
                (addr as *const libc::sockaddr_in).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            ),
            Dest::V6(addr) => f(
                (addr as *const libc::sockaddr_in6).cast(),
                std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
            ),
            Dest::Unix(addr, len) => f((addr as *const libc::sockaddr_un).cast(), *len),
        }
    }

    /// The address as `inet_set_faddress` stores it in `desc->remote`: the fields
    /// `inet_get_address` reads, written at their C offsets.
    // Port of erts/emulator/drivers/common/inet_drv.c (inet_set_faddress into desc->remote),
    // OTP-29.1.1.
    fn inet_address(&self) -> InetAddress {
        use std::mem::{offset_of, size_of};
        fn put(dst: &mut [u8], off: usize, bytes: &[u8]) {
            dst[off..off + bytes.len()].copy_from_slice(bytes);
        }
        fn put_family(dst: &mut [u8], family: libc::sa_family_t) {
            let off = offset_of!(libc::sockaddr, sa_family);
            let bytes = family.to_ne_bytes();
            put(dst, off, &bytes[..size_of::<libc::sa_family_t>()]);
        }
        let mut out = InetAddress([0; INET_ADDRESS_SIZE]);
        let dst = &mut out.0;
        match self {
            Dest::V4(addr) => {
                put_family(dst, addr.sin_family);
                put(
                    dst,
                    offset_of!(libc::sockaddr_in, sin_port),
                    &addr.sin_port.to_ne_bytes(),
                );
                put(
                    dst,
                    offset_of!(libc::sockaddr_in, sin_addr),
                    &addr.sin_addr.s_addr.to_ne_bytes(),
                );
            }
            Dest::V6(addr) => {
                put_family(dst, addr.sin6_family);
                put(
                    dst,
                    offset_of!(libc::sockaddr_in6, sin6_port),
                    &addr.sin6_port.to_ne_bytes(),
                );
                put(
                    dst,
                    offset_of!(libc::sockaddr_in6, sin6_flowinfo),
                    &addr.sin6_flowinfo.to_ne_bytes(),
                );
                put(
                    dst,
                    offset_of!(libc::sockaddr_in6, sin6_addr),
                    &addr.sin6_addr.s6_addr,
                );
                put(
                    dst,
                    offset_of!(libc::sockaddr_in6, sin6_scope_id),
                    &addr.sin6_scope_id.to_ne_bytes(),
                );
            }
            Dest::Unix(addr, _) => {
                put_family(dst, addr.sun_family);
                let off = offset_of!(libc::sockaddr_un, sun_path);
                for (i, c) in addr.sun_path.iter().enumerate() {
                    dst[off + i] = c.to_ne_bytes()[0];
                }
            }
        }
        out
    }
}

fn parse_addr(domain: i32, data: &[u8]) -> Result<(Dest, usize), ()> {
    // Port of inet_drv.c:4795 (inet_set_faddress) and :4706 (inet_set_address), OTP-29.1.1.
    if data.is_empty() {
        return Err(());
    }
    let tag = data[0];
    let rest = &data[1..];
    match tag {
        AF_INET_CODE => {
            if rest.len() < 6 {
                return Err(());
            }
            let port = u16::from_be_bytes([rest[0], rest[1]]);
            let mut ip = [0u8; 4];
            ip.copy_from_slice(&rest[2..6]);
            Ok((Dest::V4(v4(port, ip)), 7))
        }
        AF_INET6_CODE => {
            if rest.len() < 26 {
                return Err(());
            }
            let port = u16::from_be_bytes([rest[0], rest[1]]);
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&rest[2..18]);
            let flow = u32::from_be_bytes(rest[18..22].try_into().unwrap());
            let scope = u32::from_be_bytes(rest[22..26].try_into().unwrap());
            Ok((Dest::V6(v6(port, ip, flow, scope)), 27))
        }
        AF_ANY | AF_LOOPBACK => {
            if rest.len() < 2 {
                return Err(());
            }
            let port = u16::from_be_bytes([rest[0], rest[1]]);
            let loopback = tag == AF_LOOPBACK;
            if domain == libc::AF_INET6 {
                let mut ip = [0u8; 16];
                if loopback {
                    ip[15] = 1;
                }
                Ok((Dest::V6(v6(port, ip, 0, 0)), 3))
            } else if domain == libc::AF_INET {
                let ip = if loopback {
                    [127, 0, 0, 1]
                } else {
                    [0, 0, 0, 0]
                };
                Ok((Dest::V4(v4(port, ip)), 3))
            } else {
                Err(())
            }
        }
        AF_LOCAL_CODE => {
            if rest.is_empty() {
                return Err(());
            }
            let n = rest[0] as usize;
            if rest.len() < 1 + n {
                return Err(());
            }
            let (addr, len) = unix_addr(&rest[1..1 + n])?;
            Ok((Dest::Unix(addr, len), 2 + n))
        }
        _ => Err(()),
    }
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

fn v6(port: u16, ip: [u8; 16], flow: u32, scope: u32) -> libc::sockaddr_in6 {
    let mut addr: libc::sockaddr_in6 = zeroed();
    #[cfg(target_os = "macos")]
    {
        addr.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
    }
    addr.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    addr.sin6_port = port.to_be();
    addr.sin6_flowinfo = flow;
    addr.sin6_addr.s6_addr = ip;
    addr.sin6_scope_id = scope;
    addr
}

fn unix_addr(path: &[u8]) -> Result<(libc::sockaddr_un, libc::socklen_t), ()> {
    let mut addr: libc::sockaddr_un = zeroed();
    let cap = addr.sun_path.len();
    if path.len() + 1 > cap {
        return Err(());
    }
    let off = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let len = off + path.len();
    #[cfg(target_os = "macos")]
    {
        addr.sun_len = len as u8;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // SAFETY: path.len() is less than sun_path, and the struct was zeroed.
    unsafe {
        std::ptr::copy_nonoverlapping(path.as_ptr(), addr.sun_path.as_mut_ptr().cast(), path.len());
    }
    Ok((addr, len as libc::socklen_t))
}

fn encode_addr(storage: &libc::sockaddr_storage, len: libc::socklen_t) -> Option<Vec<u8>> {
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
            let addr = &*(storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_un>();
            let off = std::mem::offset_of!(libc::sockaddr_un, sun_path);
            let n = (len as usize).saturating_sub(off).min(addr.sun_path.len());
            let bytes = std::slice::from_raw_parts(addr.sun_path.as_ptr().cast::<u8>(), n);
            let m = bytes.iter().position(|b| *b == 0).unwrap_or(n);
            let mut out = vec![AF_LOCAL_CODE, m as u8];
            out.extend_from_slice(&bytes[..m]);
            Some(out)
        } else {
            None
        }
    }
}

#[repr(C, align(8))]
struct Aligned([u8; 256]);

/// `CMSG_ALIGN`: Darwin aligns to 4 bytes, Linux to `sizeof(size_t)`.
fn cmsg_align(len: usize) -> usize {
    const ALIGN: usize = if cfg!(target_os = "macos") {
        4
    } else {
        std::mem::size_of::<usize>()
    };
    len.div_ceil(ALIGN) * ALIGN
}

fn cmsg_space(len: usize) -> usize {
    cmsg_align(std::mem::size_of::<libc::cmsghdr>()) + cmsg_align(len)
}

fn write_cmsg(buf: &mut [u8], used: &mut usize, level: i32, opt: i32, val: i32) -> bool {
    let space = cmsg_space(4);
    if *used + space > buf.len() {
        return false;
    }
    let hdr = libc::cmsghdr {
        cmsg_len: (cmsg_align(std::mem::size_of::<libc::cmsghdr>()) + 4) as _,
        cmsg_level: level,
        cmsg_type: opt,
    };
    // SAFETY: `used` is aligned to the cmsg alignment and space bytes remain.
    unsafe {
        std::ptr::write_unaligned(buf[*used..].as_mut_ptr().cast(), hdr);
        std::ptr::write_unaligned(
            buf[*used + cmsg_align(std::mem::size_of::<libc::cmsghdr>())..]
                .as_mut_ptr()
                .cast(),
            val,
        );
    }
    *used += space;
    true
}

/// `[{tos | ttl | tclass, Value}]` of the `cmsg` headers in `control` (the `recvmsg`
/// control buffer, `CMSG_FIRSTHDR` .. `CMSG_NXTHDR`), loaded into `spec`.
// Port of erts/emulator/drivers/common/inet_drv.c:3769 (udp_parse_ancillary_data), OTP-29.1.1.
fn udp_parse_ancillary_data(spec: &mut inet_drv::Spec<'_>, control: &[u8]) {
    let mut n = 0;
    let mut off = 0;
    let hdr_len = std::mem::size_of::<libc::cmsghdr>();
    while off + hdr_len <= control.len() {
        // SAFETY: off is within control and cmsghdr is a plain integer struct.
        let hdr: libc::cmsghdr =
            unsafe { std::ptr::read_unaligned(control[off..].as_ptr().cast()) };
        let total = hdr.cmsg_len as usize;
        if total < hdr_len || off + total > control.len() {
            break;
        }
        let data_off = off + cmsg_align(hdr_len);
        let data = &control[data_off.min(off + total)..off + total];
        parse_ancillary_data_item(spec, hdr.cmsg_level, hdr.cmsg_type, data, &mut n);
        off += cmsg_align(total).max(cmsg_align(hdr_len));
    }
    spec.nil().list(n + 1);
}

/// `{tos | tclass | ttl, Value}` of one `cmsg` (BSD reports the `RECV*` names); other items
/// are skipped.
// Port of erts/emulator/drivers/common/inet_drv.c:3230 (parse_ancillary_data_item),
// OTP-29.1.1.
fn parse_ancillary_data_item(
    spec: &mut inet_drv::Spec<'_>,
    level: i32,
    ty: i32,
    data: &[u8],
    n: &mut usize,
) {
    let name = if level == libc::IPPROTO_IP && (ty == libc::IP_TOS || ty == libc::IP_RECVTOS) {
        "tos"
    } else if level == libc::IPPROTO_IPV6
        && (ty == libc::IPV6_TCLASS || ty == libc::IPV6_RECVTCLASS)
    {
        "tclass"
    } else if level == libc::IPPROTO_IP && (ty == libc::IP_TTL || ty == libc::IP_RECVTTL) {
        "ttl"
    } else {
        return;
    };
    spec.atom(crate::atom_cache::put(name));
    load_cmsg_int(spec, data);
    spec.tuple(2);
    *n += 1;
}

/// The `cmsg` data as an integer of its own width (0 for any other width).
// Port of erts/emulator/drivers/common/inet_drv.c (load_cmsg_int), OTP-29.1.1.
fn load_cmsg_int(spec: &mut inet_drv::Spec<'_>, data: &[u8]) {
    let value = match data.len() {
        1 => i64::from(data[0]),
        2 => i64::from(u16::from_ne_bytes([data[0], data[1]])),
        4 => i64::from(u32::from_ne_bytes(data[..4].try_into().unwrap())),
        8 => u64::from_ne_bytes(data[..8].try_into().unwrap()) as i64,
        _ => 0,
    };
    spec.int(value);
}

/// `IP, Port` of a formatted address (`{local, Path}, 0` for AF_LOCAL,
/// `{unspec | undefined, <<>>}, 0` otherwise).
// Port of erts/emulator/drivers/common/inet_drv.c:1916 (load_address), OTP-29.1.1.
fn load_address<'a>(spec: &mut inet_drv::Spec<'a>, addr: &'a [u8]) {
    let port = |b: &[u8]| i64::from(u16::from_be_bytes([b[0], b[1]]));
    match addr[0] {
        AF_INET_CODE => {
            for byte in &addr[3..7] {
                spec.int(i64::from(*byte));
            }
            spec.tuple(4).int(port(&addr[1..3]));
        }
        AF_INET6_CODE => {
            for pair in addr[3..19].as_chunks::<2>().0 {
                spec.int(port(pair));
            }
            spec.tuple(8).int(port(&addr[1..3]));
        }
        AF_LOCAL_CODE => {
            let n = addr[1] as usize;
            spec.atom(Term::atom(arinsal_term::atoms::LOCAL))
                .buf2binary(&addr[2..2 + n])
                .tuple(2)
                .int(0);
        }
        family => {
            let name = if family == INET_AF_UNSPEC {
                "unspec"
            } else {
                "undefined"
            };
            spec.atom(crate::atom_cache::put(name))
                .buf2binary(&[])
                .tuple(2)
                .int(0);
        }
    }
}

pub(crate) struct Sock {
    handle: crate::drv::WeakPortRef,
    /// The `udp_descriptor`: driver data protected by the port lock alone.
    inner: PortLocked<Inner>,
}

impl Sock {
    fn new(port: &crate::drv::PortRef) -> Self {
        Self {
            handle: port.downgrade(),
            inner: PortLocked::new(Inner::default()),
        }
    }
}

impl Drop for Sock {
    fn drop(&mut self) {
        let port = self.handle.upgrade();
        drop(self.inner.get_mut().take_fd(port.as_deref()));
    }
}

impl Inner {
    /// Take the descriptor out of the socket, deselecting it first: erts reaches
    /// `inet_stop_select` only after `driver_select(..., ERL_DRV_USE, 0)` took the
    /// descriptor out of the poll set (inet_drv.c, OTP-29.1.1). `port` is `desc->inet.port`.
    fn take_fd(&mut self, port: Option<&Port>) -> Option<UdpFd> {
        let fd = self.fd.take()?;
        // Port of inet_drv.c:5074 (desc_close): `desc->event_mask = 0`.
        self.event_mask = 0;
        if let Some(port) = port {
            use crate::drv::{SELECT_READ, SELECT_USE, SELECT_WRITE};
            port.select(fd.select_fd, SELECT_READ | SELECT_WRITE | SELECT_USE, false);
        }
        Some(fd)
    }
}

#[derive(Clone, Copy)]
enum Active {
    Passive,
    True,
    Once,
    Multi(i16),
}

struct Inner {
    /// `desc->event_mask`: the events `sock_select` turned on.
    event_mask: i32,
    /// `desc->remote`: the peer of a connected socket (`inet_set_faddress`).
    remote: InetAddress,
    fd: Option<UdpFd>,
    fd_external: Option<RawFd>,
    domain: i32,
    family_code: u8,
    binary: bool,
    active: Active,
    htype: i32,
    header: usize,
    buffer: i32,
    buffer_set: bool,
    deliver: i32,
    exit_on_close: bool,
    packet_size: u32,
    read_packets: i32,
    msgq_high: i32,
    msgq_low: i32,
    tos: i32,
    tclass: i32,
    ttl: i32,
    multicast_ttl: i32,
    multicast_loop: bool,
    multicast_if: i32,
    v6only: bool,
    recvtos: bool,
    recvtclass: bool,
    recvttl: bool,
    debug: bool,
    /// `desc->netns` (`HAVE_SETNS`).
    #[allow(clippy::box_collection)]
    netns: Option<Box<Vec<u8>>>,
    /// The `inet_descriptor` fields shared with `tcp_inet`.
    inet: inet_drv::InetDescriptor,
    recv_cnt: u32,
    send_cnt: u32,
    recv_max: u32,
    send_max: u32,
    recv_oct: u64,
    send_oct: u64,
    recv_avg: f64,
    send_avg: f64,
    recv_dvi: f64,
}

impl Default for Inner {
    fn default() -> Self {
        // Port of inet_drv.c:10891 (inet_start) and :14508 (read_packets), OTP-29.1.1.
        Self {
            event_mask: 0,
            remote: zeroed(),
            fd: None,
            fd_external: None,
            domain: libc::AF_INET,
            family_code: AF_INET_CODE,
            binary: false,
            active: Active::Passive,
            htype: 0,
            header: 0,
            buffer: 9216,
            buffer_set: false,
            deliver: 1,
            exit_on_close: true,
            packet_size: 0,
            read_packets: 5,
            msgq_high: 8192,
            msgq_low: 4096,
            tos: 0,
            tclass: 0,
            ttl: 0,
            multicast_ttl: 1,
            multicast_loop: true,
            multicast_if: 0,
            v6only: false,
            recvtos: false,
            recvtclass: false,
            recvttl: false,
            debug: false,
            netns: None,
            inet: inet_drv::InetDescriptor::default(),
            recv_cnt: 0,
            send_cnt: 0,
            recv_max: 0,
            send_max: 0,
            recv_oct: 0,
            send_oct: 0,
            recv_avg: 0.0,
            send_avg: 0.0,
            recv_dvi: 0.0,
        }
    }
}

/// `FD_READ`: the read event of `sock_select` (`ERL_DRV_READ`).
// Port of erts/emulator/drivers/common/inet_drv.c:627 (FD_READ), OTP-29.1.1.
const FD_READ: i32 = crate::drv::SELECT_READ;

/// `sock_select(desc, flags, onoff)`: record the events in `event_mask` and select them on
/// the descriptor, with `ERL_DRV_USE` when turning them on (`inet_driver_select`).
// Port of erts/emulator/drivers/common/inet_drv.c:670-680 (inet_driver_select, sock_select),
// OTP-29.1.1.
fn sock_select(port: &Port, inner: &mut Inner, flags: i32, on: bool) {
    inner.event_mask = if on {
        inner.event_mask | flags
    } else {
        inner.event_mask & !flags
    };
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

/// The socket of a `udp_inet` port. `Inner::take_fd` deselects it before it closes.
struct UdpFd {
    fd: OwnedFd,
    /// The descriptor number given to `driver_select` (the caller's one for `{fd, Fd}`).
    select_fd: RawFd,
}

impl UdpFd {
    fn new(fd: OwnedFd) -> Self {
        Self {
            select_fd: fd.as_raw_fd(),
            fd,
        }
    }
}

impl AsRawFd for UdpFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// The receive timer ran out: the queued receive gets `{error, timeout}`.
// Port of erts/emulator/drivers/common/inet_drv.c:15013 (packet_inet_timeout), OTP-29.1.1.
fn packet_inet_timeout(port: &Port, inner: &mut Inner) {
    sock_select(port, inner, FD_READ, false);
    inet_drv::async_error_am(port, &mut inner.inet, "timeout");
}
