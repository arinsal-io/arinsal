//! `tcp_inet_ctl`: the control requests of `tcp_inet` that open the socket or answer from the
//! descriptor, and the service-name lookups.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_ctl, inet_ctl_open, inet_ctl_fdopen),
//! OTP-29.1.1.

use super::close::{tcp_close_check, tcp_desc_close};
#[cfg(target_os = "linux")]
use super::codes::INET_PROTO_MPTCP;
use super::codes::{
    AF_INET_CODE, AF_INET6_CODE, AF_LOCAL_CODE, INET_PROTO_DEFAULT, INET_PROTO_TCP,
    INET_STATE_CLOSED, INET_STATE_CONNECTED, INET_STATE_OPEN, INET_TYPE_DGRAM, INET_TYPE_STREAM,
    REQ_ACCEPT, REQ_CLOSE, REQ_CONNECT, REQ_FDOPEN, REQ_LISTEN, REQ_OPEN, TCP_REQ_RECV,
    TCP_REQ_SENDFILE, TCP_REQ_SHUTDOWN, TCP_REQ_UNRECV,
};
use super::connect::{accept_socket, connect_socket, listen_socket};
use super::descriptor::{InetDescriptor, SockFd, TcpDescriptor, is_open};
use super::inet_ctl::inet_ctl;
use super::raw::{self, InetDescPtr, set_nonblock};
use super::recv::{recv_req, unrecv_req};
use super::reply::{INET_REP_OK, ctl_error, ctl_reply, ctl_reply_ok, ctl_xerror};
use super::send::shutdown_sock;
use super::sendfile::sendfile_req;
use super::socket::{last_errno, open_inet_socket};
use crate::Pid;
use crate::drv::Port;
use std::ffi::c_char;
use std::os::fd::{AsRawFd, RawFd};

// Port of erts/emulator/drivers/common/inet_drv.c:11956 (tcp_inet_ctl), OTP-29.1.1.
pub(super) fn tcp_inet_ctl(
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
pub(super) fn servbyname_req(data: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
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
pub(super) fn servbyport_req(data: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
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

pub(super) fn get_int32(buf: &[u8]) -> i32 {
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
pub(super) fn inet_getfd(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    if !is_open(desc) {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let s = desc.s.as_raw_fd();
    ctl_reply(INET_REP_OK, &s.to_be_bytes(), rbuf, rsize)
}

/// `INET_REQ_GETTYPE`: the `INET_AF_*` of `sfamily` and the `INET_TYPE_*` of `stype`.
// Port of erts/emulator/drivers/common/inet_drv.c:11165 (inet_ctl INET_REQ_GETTYPE),
// OTP-29.1.1.
pub(super) fn inet_gettype(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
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
