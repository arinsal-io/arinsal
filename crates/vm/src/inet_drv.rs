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

mod close;
mod codes;
mod connect;
mod ctl;
mod descriptor;
mod driver;
mod inet_ctl;
#[allow(unsafe_code)]
pub(crate) mod raw;
mod send;
mod subscribe;
pub(crate) use self::close::*;
pub(crate) use self::codes::*;
use self::connect::*;
pub(crate) use self::ctl::*;
pub(crate) use self::descriptor::*;
pub(crate) use self::driver::*;
pub(crate) use self::send::*;
use self::subscribe::*;
pub(crate) use inet_ctl::{
    INET_ADDRESS_SIZE, INET_AF_UNSPEC, InetAddress, inet_ctl, inet_get_address, inet_set_faddress,
};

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

// Port of erts/emulator/drivers/common/inet_drv.c:1549 (NEW_ASYNC_ID), OTP-29.1.1.
fn new_async_id(desc: &mut InetDescriptor) -> i32 {
    let id = desc.op_ref & 0xffff;
    desc.op_ref = desc.op_ref.wrapping_add(1);
    id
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

// Darwin's SO_BINDTODEVICE is 0x1134 (sys/socket.h); the libc crate does not name it there.
#[cfg(all(have_so_bindtodevice, target_os = "macos"))]
const SO_BINDTODEVICE: i32 = 0x1134;
#[cfg(all(have_so_bindtodevice, not(target_os = "macos")))]
const SO_BINDTODEVICE: i32 = libc::SO_BINDTODEVICE;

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
