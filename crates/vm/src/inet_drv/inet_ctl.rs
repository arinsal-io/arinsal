//! The control requests `tcp_inet` and `udp_inet` share: `inet_ctl`, with `inet_set_opts`
//! and `inet_fill_opts` on the common `inet_descriptor`.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl, inet_set_opts, inet_fill_opts),
//! OTP-29.1.1.

use super::close::{FD_CLOSE, FD_READ, FD_WRITE, desc_close_read, sock_select, tcp_closed_message};
#[cfg(have_so_bindtodevice)]
use super::codes::OPT_BIND_TO_DEVICE;
use super::codes::{
    AF_ANY, AF_INET_CODE, AF_INET6_CODE, AF_LOCAL_CODE, AF_LOOPBACK, INET_BUFFER_MIN,
    INET_CMSG_RECVTCLASS, INET_CMSG_RECVTOS, INET_CMSG_RECVTTL, INET_F_ACTIVE, INET_FLG_BUFFER_SET,
    INET_IFF_BROADCAST, INET_IFF_DOWN, INET_IFF_NBROADCAST, INET_IFF_NPOINTTOPOINT,
    INET_IFF_POINTTOPOINT, INET_IFF_UP, INET_IFOPT_ADDR, INET_IFOPT_BROADADDR, INET_IFOPT_DSTADDR,
    INET_IFOPT_FLAGS, INET_IFOPT_HWADDR, INET_IFOPT_MTU, INET_IFOPT_NETMASK, INET_IGNORE_PASSIVE,
    INET_IGNORE_READ, INET_IGNORE_WRITE, INET_MULTI, INET_ONCE, INET_PASSIVE, INET_STATE_CLOSED,
    INET_STATE_OPEN, MAX_OPT_BUFFER, OPT_ACTIVE, OPT_ADD_MEMBERSHIP, OPT_BROADCAST, OPT_BUFFER,
    OPT_DEBUG, OPT_DELAY_SEND, OPT_DELIVER, OPT_DONTROUTE, OPT_DROP_MEMBERSHIP,
    OPT_EXCLUSIVEADDRUSE, OPT_EXIT, OPT_HEADER, OPT_HIGH, OPT_KEEPALIVE, OPT_LINE, OPT_LINGER,
    OPT_LOW, OPT_MODE, OPT_MSGQ_HIGH, OPT_MSGQ_LOW, OPT_MULTICAST_IF, OPT_MULTICAST_LOOP,
    OPT_MULTICAST_TTL, OPT_NODELAY, OPT_NON_BLOCK_SEND, OPT_NOPUSH, OPT_OOBINLINE, OPT_PACKET,
    OPT_PACKET_SIZE, OPT_PKTOPTIONS, OPT_PRIORITY, OPT_RAW, OPT_RCVBUF, OPT_READ_AHEAD,
    OPT_READ_PACKETS, OPT_RECVTCLASS, OPT_RECVTOS, OPT_RECVTTL, OPT_REUSEADDR, OPT_REUSEPORT,
    OPT_REUSEPORT_LB, OPT_SEND_TIMEOUT, OPT_SEND_TIMEOUT_CLOSE, OPT_SHOW_ECONNRESET, OPT_SNDBUF,
    OPT_TCLASS, OPT_TOS, OPT_TTL, OPT_V6ONLY, REQ_BIND, REQ_GETFD, REQ_GETIFADDRS, REQ_GETIFLIST,
    REQ_GETOPTS, REQ_GETSERVBYNAME, REQ_GETSERVBYPORT, REQ_GETSTAT, REQ_GETSTATUS, REQ_GETTYPE,
    REQ_IFGET, REQ_NAME, REQ_PEER, REQ_SETOPTS, REQ_SUBSCRIBE, TCP_ADDF_DELAY_SEND,
    TCP_ADDF_DELAYED_ECONNRESET, TCP_ADDF_LINGER_ZERO, TCP_ADDF_NO_READ_AHEAD,
    TCP_ADDF_SHOW_ECONNRESET,
};
#[cfg(target_os = "linux")]
use super::codes::{OPT_KEEPCNT, OPT_KEEPIDLE, OPT_KEEPINTVL, OPT_NETNS, OPT_USER_TIMEOUT};
use super::ctl::{get_int32, inet_getfd, inet_gettype, servbyname_req, servbyport_req};
use super::deliver::{packet_passive_message, tcp_deliver, tcp_error_message};
use super::descriptor::{
    InetDescriptor, inet_fill_stat, inet_ignore_clear, inet_ignored, is_connected, is_open,
};
use super::ifaces::{ifget_flags, inet_ctl_getiflist};
use super::raw::{self, InetDescPtr, write_control};
use super::recv::{tcp_recv, tcp_restart_recv};
use super::reply::{INET_REP_OK, ctl_error, ctl_reply, ctl_reply_ok, ctl_xerror};
#[cfg(have_so_bindtodevice)]
use super::socket::SO_BINDTODEVICE;
use super::socket::{inet_setopt, inet_setopt_int, last_errno, sock_getopt_int};
use super::subscribe::save_subscriber;
use crate::Pid;
use crate::drv::Port;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use std::ffi::c_char;
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::ptr;

// Port of erts/emulator/drivers/common/inet_drv.c:803-834 (INET_REQ_*), OTP-29.1.1.
const REQ_GETHOSTNAME: i64 = 12;
const REQ_SETNAME: i64 = 19;
const REQ_SETPEER: i64 = 20;
const REQ_IFSET: i64 = 23;
const REQ_IGNOREFD: i64 = 28;
const REQ_GETLADDRS: i64 = 29;
const REQ_GETPADDRS: i64 = 30;

/// The requests common to every inet driver; `tcp_inet_ctl` and `packet_inet_ctl` fall
/// through to it.
///
/// Requests with address or interface buffers stay out of line: their 8 KB would be part of
/// this frame, and every `setopts` and `getstat` would touch its pages.
// Port of erts/emulator/drivers/common/inet_drv.c:10981 (inet_ctl), OTP-29.1.1.
pub(crate) fn inet_ctl(
    port: Port,
    mut d: InetDescPtr<'_>,
    caller: Pid,
    cmd: i64,
    buf: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    match cmd {
        REQ_GETSTAT => {
            let dstlen = 1 + buf
                .iter()
                .map(|op| if matches!(op, 9 | 10) { 9 } else { 5 })
                .sum::<usize>();
            if dstlen > MAX_OPT_BUFFER {
                return 0;
            }
            if dstlen > rsize {
                let dst = crate::drv::binary::alloc(dstlen).cast::<c_char>();
                if dst.is_null() {
                    return 0;
                }
                *rbuf = dst;
            }
            inet_fill_stat(port, d.inet(), buf, *rbuf)
        }
        REQ_SUBSCRIBE => {
            let dstlen = 1 + 5 * buf.len();
            if dstlen > MAX_OPT_BUFFER {
                return 0;
            }
            if dstlen > rsize {
                let dst = crate::drv::binary::alloc(dstlen).cast::<c_char>();
                if dst.is_null() {
                    return 0;
                }
                *rbuf = dst;
            }
            inet_subscribe(port, d.inet(), caller, buf, *rbuf)
        }
        REQ_GETOPTS => {
            let replen = inet_fill_opts(port, &mut d, buf, rbuf, rsize);
            if replen < 0 {
                return ctl_error(libc::EINVAL, rbuf, rsize);
            }
            replen
        }
        REQ_GETIFLIST | REQ_GETIFADDRS | REQ_IFGET | REQ_IFSET if !is_open(d.inet()) => {
            ctl_xerror("exbadport", rbuf, rsize)
        }
        REQ_GETIFLIST => inet_ctl_getiflist(d.inet(), rbuf, rsize),
        REQ_GETIFADDRS => inet_ctl_getifaddrs(d.inet(), rbuf, rsize),
        REQ_IFGET => inet_ctl_ifget(d.inet(), buf, rbuf, rsize),
        REQ_IFSET => inet_ctl_ifset(d.inet(), buf, rbuf, rsize),
        REQ_SETOPTS => match inet_set_opts(port, &mut d, buf) {
            -1 => ctl_error(libc::EINVAL, rbuf, rsize),
            0 => ctl_reply_ok(rbuf, rsize),
            1 => {
                // Let's hope that the descriptor really is a tcp_descriptor here.
                if let Some(desc) = d.as_tcp() {
                    tcp_deliver(port, desc, 0);
                }
                ctl_reply_ok(rbuf, rsize)
            }
            3 => {
                if let Some(desc) = d.as_tcp() {
                    tcp_restart_recv(port, desc);
                }
                ctl_reply_ok(rbuf, rsize)
            }
            _ => {
                // Same as above, but active changed to once w/o header type change, so try a
                // read instead of just deliver.
                if let Some(desc) = d.as_tcp()
                    && tcp_recv(port, desc, 0) >= 0
                    && desc.inet.active != INET_PASSIVE
                {
                    sock_select(port, &mut desc.inet, FD_READ | FD_CLOSE, true);
                }
                ctl_reply_ok(rbuf, rsize)
            }
        },
        REQ_GETSTATUS => ctl_reply(INET_REP_OK, &d.inet().state.to_be_bytes(), rbuf, rsize),
        REQ_GETTYPE => inet_gettype(d.inet(), rbuf, rsize),
        REQ_GETFD => inet_getfd(d.inet(), rbuf, rsize),
        REQ_GETHOSTNAME => inet_gethostname(buf, rbuf, rsize),
        REQ_GETPADDRS => inet_getaddrs(d.inet(), buf, raw::sock_peer_addr, rbuf, rsize),
        REQ_PEER => inet_peer(d.inet(), rbuf, rsize),
        REQ_SETPEER => {
            let desc = d.inet();
            match inet_set_fake_address(desc.sfamily, buf) {
                Ok(None) => desc.peer_ptr = ptr::null(),
                Ok(Some((addr, len))) => {
                    desc.peer_addr = addr;
                    desc.peer_addr_len = len;
                    desc.peer_ptr = ptr::from_ref(&desc.peer_addr);
                }
                Err(xerror) => return ctl_xerror(xerror, rbuf, rsize),
            }
            ctl_reply_ok(rbuf, rsize)
        }
        REQ_GETLADDRS => inet_getaddrs(d.inet(), buf, raw::sock_name_addr, rbuf, rsize),
        REQ_NAME => inet_name(d.inet(), rbuf, rsize),
        REQ_SETNAME => {
            let desc = d.inet();
            match inet_set_fake_address(desc.sfamily, buf) {
                Ok(None) => desc.name_ptr = ptr::null(),
                Ok(Some((addr, len))) => {
                    desc.name_addr = addr;
                    desc.name_addr_len = len;
                    desc.name_ptr = ptr::from_ref(&desc.name_addr);
                }
                Err(xerror) => return ctl_xerror(xerror, rbuf, rsize),
            }
            ctl_reply_ok(rbuf, rsize)
        }
        REQ_BIND => inet_bind(d.inet(), buf, rbuf, rsize),
        REQ_IGNOREFD => inet_ignorefd(port, d.inet(), buf, rbuf, rsize),
        REQ_GETSERVBYNAME => servbyname_req(buf, rbuf, rsize),
        REQ_GETSERVBYPORT => servbyport_req(buf, rbuf, rsize),
        _ => ctl_xerror("exbadport", rbuf, rsize),
    }
}

/// `INET_REQ_PEER`: the fake peer address when set, else `sock_peer`.
// Port of erts/emulator/drivers/common/inet_drv.c:11272 (inet_ctl INET_REQ_PEER), OTP-29.1.1.
#[inline(never)]
fn inet_peer(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    if desc.state & INET_F_ACTIVE == 0 {
        return ctl_error(libc::ENOTCONN, rbuf, rsize);
    }
    let mut peer = InetAddress::zeroed();
    let (ptr, sz) = if !desc.peer_ptr.is_null() {
        (&desc.peer_addr, desc.peer_addr_len as usize)
    } else {
        let mut sz = 0;
        if raw::sock_peer_addr(desc_fd(desc), &mut peer, &mut sz) < 0 {
            return ctl_error(last_errno(), rbuf, rsize);
        }
        (&peer, sz)
    };
    inet_address_reply(ptr, sz, rbuf, rsize)
}

/// `INET_REQ_NAME`: the fake local address when set, else `sock_name`.
// Port of erts/emulator/drivers/common/inet_drv.c:11360 (inet_ctl INET_REQ_NAME), OTP-29.1.1.
#[inline(never)]
fn inet_name(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    let mut name = InetAddress::zeroed();
    let (ptr, sz) = if !desc.name_ptr.is_null() {
        (&desc.name_addr, desc.name_addr_len as usize)
    } else {
        let mut sz = 0;
        if raw::sock_name_addr(desc_fd(desc), &mut name, &mut sz) < 0 {
            return ctl_error(last_errno(), rbuf, rsize);
        }
        (&name, sz)
    };
    inet_address_reply(ptr, sz, rbuf, rsize)
}

// Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl INET_REQ_PEER and INET_REQ_NAME), OTP-29.1.1.
fn inet_address_reply(
    addr: &InetAddress,
    sz: usize,
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    let mut tbuf = [0u8; INET_ADDRESS_SIZE];
    let mut sz = sz;
    if inet_get_address(&mut tbuf, addr, &mut sz) < 0 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    ctl_reply(INET_REP_OK, &tbuf[..sz], rbuf, rsize)
}

/// `INET_REQ_SETPEER` / `INET_REQ_SETNAME`: an empty request clears the fake address
/// (`Ok(None)`), else `inet_set_faddress` gives it with its length.
// Port of erts/emulator/drivers/common/inet_drv.c:11301 (INET_REQ_SETPEER) and :11386
// (INET_REQ_SETNAME), OTP-29.1.1.
#[inline(never)]
fn inet_set_fake_address(
    family: i32,
    buf: &[u8],
) -> Result<Option<(InetAddress, u32)>, &'static str> {
    if buf.is_empty() {
        return Ok(None);
    }
    if buf.len() < 2 {
        return Err("einval");
    }
    let mut addr = InetAddress::zeroed();
    let mut buf = buf;
    let len = inet_set_faddress(family, &mut addr, &mut buf)?;
    Ok(Some((addr, len as u32)))
}

/// `INET_REQ_BIND`: bind, then the bound port (looked up with `sock_name` for port 0).
// Port of erts/emulator/drivers/common/inet_drv.c:11409 (inet_ctl INET_REQ_BIND), OTP-29.1.1.
#[inline(never)]
fn inet_bind(desc: &mut InetDescriptor, buf: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
    if buf.len() < 2 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    if desc.state != INET_STATE_OPEN {
        return ctl_xerror("exbadport", rbuf, rsize);
    }
    let mut local = InetAddress::zeroed();
    let mut buf = buf;
    let len = match inet_set_faddress(desc.sfamily, &mut local, &mut buf) {
        Ok(len) => len,
        Err(xerror) => return ctl_xerror(xerror, rbuf, rsize),
    };
    let s = desc_fd(desc);
    if raw::sock_bind(s, &local, len) < 0 {
        return ctl_error(last_errno(), rbuf, rsize);
    }
    desc.state = INET_STATE_OPEN;
    let mut port = inet_address_port(&local);
    if port == 0 {
        let mut local = InetAddress::zeroed();
        let mut adrlen = 0;
        raw::sock_name_addr(s, &mut local, &mut adrlen);
        port = inet_address_port(&local);
    } else if port == -1 {
        port = 0;
    }
    ctl_reply(INET_REP_OK, &(port as u16).to_be_bytes(), rbuf, rsize)
}

/// `inet_address_port`: the port of an IPv4 / IPv6 address, -1 for any other family.
// Port of erts/emulator/drivers/common/inet_drv.c:1142 (inet_address_port), OTP-29.1.1.
fn inet_address_port(addr: &InetAddress) -> i32 {
    use std::mem::offset_of;
    let src = &addr.0;
    let family = addr.family();
    let port = if family == libc::AF_INET {
        offset_of!(libc::sockaddr_in, sin_port)
    } else if family == libc::AF_INET6 {
        offset_of!(libc::sockaddr_in6, sin6_port)
    } else {
        return -1;
    };
    i32::from(u16::from_be_bytes([src[port], src[port + 1]]))
}

/// `INET_REQ_IGNOREFD`: stop (1) or resume (0) selecting on the fd, remembering in
/// `INET_IGNORE_*` which events were wanted meanwhile.
// Port of erts/emulator/drivers/common/inet_drv.c:11456 (inet_ctl INET_REQ_IGNOREFD),
// OTP-29.1.1.
#[inline(never)]
fn inet_ignorefd(
    port: Port,
    desc: &mut InetDescriptor,
    buf: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    // FD can only be ignored for connected TCP connections for now, possible to add UDP and
    // SCTP support if needed.
    if !is_connected(desc) {
        return ctl_error(libc::ENOTCONN, rbuf, rsize);
    }
    if desc.stype != libc::SOCK_STREAM {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    match buf.first() {
        Some(1) if !inet_ignored(desc) => {
            sock_select(
                port,
                desc,
                FD_READ | FD_WRITE | FD_CLOSE | crate::drv::SELECT_USE_NO_CALLBACK,
                false,
            );
            if desc.active != INET_PASSIVE {
                desc.flags |= INET_IGNORE_READ;
            } else {
                desc.flags |= INET_IGNORE_PASSIVE;
            }
        }
        Some(0) if inet_ignored(desc) => {
            // C tests `flags & INET_IGNORE_READ`, which includes INET_FLG_IS_IGNORED: both
            // are always set here.
            let mut flags = FD_CLOSE;
            if desc.flags & INET_IGNORE_READ != 0 {
                flags |= FD_READ;
            }
            if desc.flags & INET_IGNORE_WRITE != 0 {
                flags |= FD_WRITE;
            }
            desc.flags = inet_ignore_clear(desc);
            if flags != FD_CLOSE {
                sock_select(port, desc, flags, true);
            }
        }
        _ => return ctl_error(libc::EINVAL, rbuf, rsize),
    }
    ctl_reply_ok(rbuf, rsize)
}

/// `BUFSIZ`: the reply buffer of `inet_ctl_ifget`.
const IFGET_BUFSIZ: usize = 8192;
/// `IFHWADDRLEN`.
#[cfg(target_os = "linux")]
const IFHWADDRLEN: usize = 6;

/// The `[namlen, name...]` head of an IFGET / IFSET request: the `ifreq` with its name and
/// the options after it; `None` for C's `goto error`.
// Port of erts/emulator/drivers/common/inet_drv.c:5832 (inet_ctl_ifget head), OTP-29.1.1.
fn ifreq_head(buf: &[u8]) -> Option<(raw::IfReq, &[u8])> {
    let namlen = usize::from(*buf.first()?);
    // C checks `namlen > len` and then reads one byte past a request whose name fills it.
    let name = buf.get(1..1 + namlen)?;
    Some((raw::IfReq::new(name), &buf[1 + namlen..]))
}

/// `INET_REQ_IFGET`: the requested options of one interface, each read with an ioctl on
/// the port's socket; one that fails is left out.
// Port of erts/emulator/drivers/common/inet_drv.c:5821 (inet_ctl_ifget), OTP-29.1.1.
#[inline(never)]
fn inet_ctl_ifget(
    desc: &InetDescriptor,
    buf: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    let mut sbuf = [0; IFGET_BUFSIZ];
    match ifget(desc, buf, &mut sbuf) {
        Some(len) => ctl_reply(INET_REP_OK, &sbuf[..len], rbuf, rsize),
        None => ctl_error(libc::EINVAL, rbuf, rsize),
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl_ifget), OTP-29.1.1.
fn ifget(desc: &InetDescriptor, buf: &[u8], sbuf: &mut [u8]) -> Option<usize> {
    let s = desc_fd(desc);
    let (mut ifreq, opts) = ifreq_head(buf)?;
    let mut used = 0;
    let end = sbuf.len();
    for &opt in opts {
        match opt {
            INET_IFOPT_ADDR | INET_IFOPT_BROADADDR | INET_IFOPT_DSTADDR | INET_IFOPT_NETMASK => {
                let request = match opt {
                    INET_IFOPT_ADDR => libc::SIOCGIFADDR,
                    INET_IFOPT_BROADADDR => libc::SIOCGIFBRDADDR,
                    INET_IFOPT_DSTADDR => libc::SIOCGIFDSTADDR,
                    _ => libc::SIOCGIFNETMASK,
                };
                if ifreq.ioctl(s, request) < 0 {
                    continue;
                }
                *sbuf.get_mut(used)? = opt;
                used += 1;
                used += sockaddr_to_buf(ifreq.ifru(), sbuf.as_mut_ptr().cast(), used, end)?;
            }
            INET_IFOPT_HWADDR => {
                #[cfg(target_os = "linux")]
                {
                    if ifreq.ioctl(s, libc::SIOCGIFHWADDR) < 0 {
                        continue;
                    }
                    let row = sbuf.get_mut(used..used + 3 + IFHWADDRLEN)?;
                    row[0] = INET_IFOPT_HWADDR;
                    row[1..3].copy_from_slice(&(IFHWADDRLEN as u16).to_be_bytes());
                    // raw memcpy of ifr_hwaddr.sa_data
                    let data = std::mem::offset_of!(libc::sockaddr, sa_data);
                    row[3..].copy_from_slice(&ifreq.ifru()[data..data + IFHWADDRLEN]);
                    used += row.len();
                }
                #[cfg(target_os = "macos")]
                {
                    // HAVE_GETIFADDRS && AF_LINK
                    let name = &buf[1..1 + usize::from(buf[0])];
                    let name = &name[..name.len().min(libc::IFNAMSIZ - 1)];
                    let ifa = call_getifaddrs(desc).ok()?;
                    let found = ifa.iter().find(|ifp| {
                        ifp.addr.is_some_and(|a| sa_family(a) == libc::AF_LINK) && ifp.name == name
                    });
                    let Some(sdlp) = found.and_then(|ifp| ifp.addr) else {
                        continue;
                    };
                    // put_int16(sdl_alen) and sdl_data + sdl_nlen: sockaddr_to_buf's AF_LINK.
                    *sbuf.get_mut(used)? = INET_IFOPT_HWADDR;
                    used += 1;
                    used += sockaddr_to_buf(sdlp, sbuf.as_mut_ptr().cast(), used, end)?;
                }
            }
            INET_IFOPT_MTU => {
                if ifreq.ioctl(s, libc::SIOCGIFMTU) < 0 {
                    continue;
                }
                let row = sbuf.get_mut(used..used + 5)?;
                row[0] = INET_IFOPT_MTU;
                let n = i32::from_ne_bytes(ifreq.ifru()[..4].try_into().unwrap());
                row[1..].copy_from_slice(&n.to_be_bytes());
                used += row.len();
            }
            INET_IFOPT_FLAGS => {
                let flags = if ifreq.ioctl(s, libc::SIOCGIFFLAGS) < 0 {
                    0
                } else {
                    ifr_flags(&ifreq)
                };
                let row = sbuf.get_mut(used..used + 5)?;
                row[0] = INET_IFOPT_FLAGS;
                row[1..].copy_from_slice(&ifget_flags(flags as u32).to_be_bytes());
                used += row.len();
            }
            _ => return None,
        }
    }
    Some(used)
}

/// `ifreq.ifr_flags` (a `short`), widened as C's `int flags = ifreq.ifr_flags`.
fn ifr_flags(ifreq: &raw::IfReq) -> i32 {
    i32::from(i16::from_ne_bytes([ifreq.ifru()[0], ifreq.ifru()[1]]))
}

/// `sockaddr_to_buf`: an interface address (`sockaddr` bytes) as `[INET_AF_*, addr]`, a
/// link address as `[len16, addr]`, any other family as nothing; `None` when it does not
/// fit before `end` (the size of the buffer `sbuf` fills).
// Port of erts/emulator/drivers/common/inet_drv.c:5373 (sockaddr_to_buf), OTP-29.1.1.
fn sockaddr_to_buf(addr: &[u8], dst: *mut c_char, used: usize, end: usize) -> Option<usize> {
    use std::mem::offset_of;
    let (af, off, len) = match sa_family(addr) {
        libc::AF_INET | 0 => (
            Some(AF_INET_CODE),
            offset_of!(libc::sockaddr_in, sin_addr),
            4,
        ),
        libc::AF_INET6 => (
            Some(AF_INET6_CODE),
            offset_of!(libc::sockaddr_in6, sin6_addr),
            16,
        ),
        #[cfg(target_os = "linux")]
        libc::AF_PACKET => {
            let halen = usize::from(addr[offset_of!(libc::sockaddr_ll, sll_halen)]);
            (None, offset_of!(libc::sockaddr_ll, sll_addr), halen)
        }
        #[cfg(target_os = "macos")]
        libc::AF_LINK => {
            let nlen = usize::from(addr[offset_of!(libc::sockaddr_dl, sdl_nlen)]);
            let alen = usize::from(addr[offset_of!(libc::sockaddr_dl, sdl_alen)]);
            (None, offset_of!(libc::sockaddr_dl, sdl_data) + nlen, alen)
        }
        _ => return Some(0),
    };
    let prefix = if af.is_some() { 1 } else { 2 };
    if used + prefix + len > end {
        return None;
    }
    match af {
        Some(af) => write_control(dst, used, &[af]),
        None => write_control(dst, used, &(len as u16).to_be_bytes()),
    }
    // Darwin's ifreq union may end partway through a sockaddr_in6.
    let data = &addr[off.min(addr.len())..(off + len).min(addr.len())];
    write_control(dst, used + prefix, data);
    write_control(
        dst,
        used + prefix + data.len(),
        &[0; 255][..len - data.len()],
    );
    Some(prefix + len)
}

/// `sockaddr_bufsz_need`: the bytes `sockaddr_to_buf` writes for `addr`.
// Port of erts/emulator/drivers/common/inet_drv.c:5416 (sockaddr_bufsz_need), OTP-29.1.1.
fn sockaddr_bufsz_need(addr: &[u8]) -> usize {
    use std::mem::offset_of;
    match sa_family(addr) {
        libc::AF_INET | 0 => 5,
        libc::AF_INET6 => 17,
        #[cfg(target_os = "linux")]
        libc::AF_PACKET => 2 + usize::from(addr[offset_of!(libc::sockaddr_ll, sll_halen)]),
        #[cfg(target_os = "macos")]
        libc::AF_LINK => 2 + usize::from(addr[offset_of!(libc::sockaddr_dl, sdl_alen)]),
        _ => 0,
    }
}

/// `SOCKADDR_TO_BUF(opt, sa)` of `inet_ctl_getifaddrs`: `opt` and the address, the buffer
/// grown until it fits; the option is taken back when the family writes nothing.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl_getifaddrs SOCKADDR_TO_BUF), OTP-29.1.1.
fn getifaddrs_sockaddr_to_buf(
    buf: &mut *mut c_char,
    size: &mut usize,
    used: usize,
    opt: u8,
    sa: &[u8],
) -> usize {
    write_control(*buf, used, &[opt]);
    loop {
        if let Some(len) = sockaddr_to_buf(sa, *buf, used + 1, *size) {
            return if len == 0 { used } else { used + 1 + len };
        }
        *size += GETIFADDRS_BUFSZ;
        *buf = crate::drv::binary::realloc(buf.cast(), *size).cast();
        if buf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, *size);
        }
    }
}

const GETIFADDRS_BUFSZ: usize = 512;

// Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl_getifaddrs BUF_ENSURE), OTP-29.1.1.
fn getifaddrs_buf_ensure(buf: &mut *mut c_char, size: &mut usize, need: usize) {
    if need > *size {
        *size = need + GETIFADDRS_BUFSZ;
        *buf = crate::drv::binary::realloc(buf.cast(), *size).cast();
        if buf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, *size);
        }
    }
}

/// `INET_REQ_GETIFADDRS`: every getifaddrs entry as `name\0`, `INET_IFOPT_FLAGS`, its
/// IPv4/IPv6 addresses or its link address, then `\0`.
// Port of erts/emulator/drivers/common/inet_drv.c:6611 (inet_ctl_getifaddrs,
// HAVE_GETIFADDRS), OTP-29.1.1.
#[inline(never)]
fn inet_ctl_getifaddrs(desc: &InetDescriptor, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    let ifa = match call_getifaddrs(desc) {
        Ok(ifa) => ifa,
        Err(save_errno) => return ctl_error(save_errno, rbuf, rsize),
    };
    let mut size = GETIFADDRS_BUFSZ;
    let mut buf = crate::drv::binary::alloc(size).cast::<c_char>();
    if buf.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, size);
    }
    write_control(buf, 0, &[INET_REP_OK]);
    let mut used = 1;
    for ifa_p in ifa.iter() {
        let len = ifa_p.name.len() + ifa_p.name.iter().filter(|c| **c >= 0x80).count();
        getifaddrs_buf_ensure(&mut buf, &mut size, used + len + 7);
        utf8_encode(ifa_p.name, buf, used);
        used += len;
        write_control(buf, used, &[0, INET_IFOPT_FLAGS]);
        write_control(buf, used + 2, &ifget_flags(ifa_p.flags).to_be_bytes());
        used += 6;
        if let Some(addr) = ifa_p.addr {
            let family = sa_family(addr);
            if family == libc::AF_INET || family == libc::AF_INET6 {
                used = getifaddrs_sockaddr_to_buf(&mut buf, &mut size, used, INET_IFOPT_ADDR, addr);
                if let Some(netmask) = ifa_p.netmask {
                    getifaddrs_buf_ensure(&mut buf, &mut size, used + 1);
                    used = getifaddrs_sockaddr_to_buf(
                        &mut buf,
                        &mut size,
                        used,
                        INET_IFOPT_NETMASK,
                        netmask,
                    );
                }
                if let Some(dstaddr) = ifa_p.dstaddr {
                    let opt = if ifa_p.flags & libc::IFF_POINTOPOINT as u32 != 0 {
                        Some(INET_IFOPT_DSTADDR)
                    } else if ifa_p.flags & libc::IFF_BROADCAST as u32 != 0 {
                        Some(INET_IFOPT_BROADADDR)
                    } else {
                        None
                    };
                    if let Some(opt) = opt {
                        getifaddrs_buf_ensure(&mut buf, &mut size, used + 1);
                        used = getifaddrs_sockaddr_to_buf(&mut buf, &mut size, used, opt, dstaddr);
                    }
                }
            } else if family == AF_LINK_LAYER {
                let need = sockaddr_bufsz_need(addr);
                if need > 3 {
                    getifaddrs_buf_ensure(&mut buf, &mut size, used + 1 + need);
                    used = getifaddrs_sockaddr_to_buf(
                        &mut buf,
                        &mut size,
                        used,
                        INET_IFOPT_HWADDR,
                        addr,
                    );
                }
            }
        }
        getifaddrs_buf_ensure(&mut buf, &mut size, used + 1);
        write_control(buf, used, &[0]);
        used += 1;
    }
    buf = crate::drv::binary::realloc(buf.cast(), used).cast();
    if buf.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, used);
    }
    drop(ifa);
    *rbuf = buf;
    used as isize
}

/// `AF_LINK` (BSD) / `AF_PACKET` (Linux): the link-layer rows of getifaddrs.
#[cfg(target_os = "macos")]
const AF_LINK_LAYER: i32 = libc::AF_LINK;
#[cfg(target_os = "linux")]
const AF_LINK_LAYER: i32 = libc::AF_PACKET;

/// `utf8_encode(c, -1, p)`: the Latin-1 interface name as UTF-8.
// Port of erts/emulator/drivers/common/inet_drv.c:6178 (utf8_encode), OTP-29.1.1.
fn utf8_encode(c: &[u8], p: *mut c_char, mut used: usize) {
    for &c in c {
        if c & 0x7f != c {
            write_control(p, used, &[0xC0 | (0x03 & (c >> 6)), 0x80 | (0x3F & c)]);
            used += 2;
        } else {
            write_control(p, used, &[c]);
            used += 1;
        }
    }
}

/// `call_getifaddrs`: getifaddrs(3), inside the port's network namespace when it has one;
/// the errno on failure.
// Port of erts/emulator/drivers/common/inet_drv.c:5742 (call_getifaddrs), OTP-29.1.1.
fn call_getifaddrs(desc: &InetDescriptor) -> Result<raw::IfAddrs, i32> {
    #[cfg(target_os = "linux")]
    if let Some(netns) = crate::drv::mem::cstr(desc.netns) {
        use raw::{close_eintr, open_rdonly, setns};
        // Temporarily change network namespace for this thread over the getifaddrs() call.
        let current_ns = open_rdonly(b"/proc/self/ns/net")?;
        let new_ns = match open_rdonly(netns.to_bytes()) {
            Ok(fd) => fd,
            Err(save_errno) => {
                close_eintr(current_ns);
                return Err(save_errno);
            }
        };
        if setns(new_ns, libc::CLONE_NEWNET) != 0 {
            let save_errno = last_errno();
            close_eintr(new_ns);
            close_eintr(current_ns);
            return Err(save_errno);
        }
        close_eintr(new_ns);
        let mut result = raw::getifaddrs();
        // Restore network namespace; a result we cannot return from there is wasted.
        if setns(current_ns, libc::CLONE_NEWNET) != 0 {
            let save_errno = last_errno();
            if result.is_ok() {
                result = Err(save_errno);
            }
        }
        close_eintr(current_ns);
        return result;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = desc;
    raw::getifaddrs()
}

/// `buf_to_sockaddr`: `[INET_AF_INET, A4]` / `[INET_AF_INET6, A16]` at the head of `ptr`
/// into the `sockaddr` at the start of `addr`; the rest of `ptr`, `None` for C's NULL.
// Port of erts/emulator/drivers/common/inet_drv.c:5444 (buf_to_sockaddr), OTP-29.1.1.
fn buf_to_sockaddr<'a>(ptr: &'a [u8], addr: &mut [u8]) -> Option<&'a [u8]> {
    use std::mem::{offset_of, size_of};
    let (&tag, ptr) = ptr.split_first()?;
    let (family, off, n) = match tag {
        AF_INET_CODE => (libc::AF_INET, offset_of!(libc::sockaddr_in, sin_addr), 4),
        AF_INET6_CODE => (
            libc::AF_INET6,
            offset_of!(libc::sockaddr_in6, sin6_addr),
            16,
        ),
        _ => return None,
    };
    let src = ptr.get(..n)?;
    // C writes the member whole, past the union on Darwin for sin6_addr.
    let end = (off + n).min(addr.len());
    addr[off..end].copy_from_slice(&src[..end - off]);
    let fam = offset_of!(libc::sockaddr, sa_family);
    let bytes = (family as libc::sa_family_t).to_ne_bytes();
    addr[fam..fam + size_of::<libc::sa_family_t>()].copy_from_slice(&bytes);
    Some(&ptr[n..])
}

/// `INET_REQ_IFSET`: set the given options of one interface with ioctls on the port's
/// socket; their results are ignored, a malformed option is einval.
// Port of erts/emulator/drivers/common/inet_drv.c:6017 (inet_ctl_ifset), OTP-29.1.1.
#[inline(never)]
fn inet_ctl_ifset(
    desc: &InetDescriptor,
    buf: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    match ifset(desc_fd(desc), buf) {
        Some(()) => ctl_reply_ok(rbuf, rsize),
        None => ctl_error(libc::EINVAL, rbuf, rsize),
    }
}

fn ifset(s: RawFd, buf: &[u8]) -> Option<()> {
    let (mut ifreq, mut buf) = ifreq_head(buf)?;
    while let Some((&opt, rest)) = buf.split_first() {
        buf = rest;
        match opt {
            INET_IFOPT_ADDR => {
                buf = buf_to_sockaddr(buf, ifreq.ifru_mut())?;
                ifreq.ioctl(s, libc::SIOCSIFADDR);
            }
            INET_IFOPT_HWADDR => {
                let hwalen = usize::from(u16::from_be_bytes(buf.get(..2)?.try_into().unwrap()));
                buf = &buf[2..];
                let hw = buf.get(..hwalen)?;
                #[cfg(target_os = "linux")]
                {
                    // raw memcpy into ifr_hwaddr.sa_data
                    let data = std::mem::offset_of!(libc::sockaddr, sa_data);
                    let sa_data = &mut ifreq.ifru_mut()[data..data + 14];
                    sa_data.fill(0);
                    let n = hwalen.min(sa_data.len());
                    sa_data[..n].copy_from_slice(&hw[..n]);
                    ifreq.ioctl(s, libc::SIOCSIFHWADDR);
                }
                #[cfg(not(target_os = "linux"))]
                let _ = hw;
                buf = &buf[hwalen..];
            }
            INET_IFOPT_BROADADDR => {
                buf = buf_to_sockaddr(buf, ifreq.ifru_mut())?;
                ifreq.ioctl(s, libc::SIOCSIFBRDADDR);
            }
            INET_IFOPT_DSTADDR => {
                buf = buf_to_sockaddr(buf, ifreq.ifru_mut())?;
                ifreq.ioctl(s, libc::SIOCSIFDSTADDR);
            }
            INET_IFOPT_NETMASK => {
                buf = buf_to_sockaddr(buf, ifreq.ifru_mut())?;
                ifreq.ioctl(s, libc::SIOCSIFNETMASK);
            }
            INET_IFOPT_MTU => {
                let mtu = i32::from_be_bytes(buf.get(..4)?.try_into().unwrap());
                ifreq.ifru_mut()[..4].copy_from_slice(&mtu.to_ne_bytes());
                ifreq.ioctl(s, libc::SIOCSIFMTU);
                buf = &buf[4..];
            }
            INET_IFOPT_FLAGS => {
                let eflags = i32::from_be_bytes(buf.get(..4)?.try_into().unwrap());
                // read current flags
                let flags0 = if ifreq.ioctl(s, libc::SIOCGIFFLAGS) < 0 {
                    0
                } else {
                    ifr_flags(&ifreq)
                };
                let mut flags = flags0;
                // update flags
                if eflags & INET_IFF_UP != 0 {
                    flags |= libc::IFF_UP;
                }
                if eflags & INET_IFF_DOWN != 0 {
                    flags &= !libc::IFF_UP;
                }
                if eflags & INET_IFF_BROADCAST != 0 {
                    flags |= libc::IFF_BROADCAST;
                }
                if eflags & INET_IFF_NBROADCAST != 0 {
                    flags &= !libc::IFF_BROADCAST;
                }
                if eflags & INET_IFF_POINTTOPOINT != 0 {
                    flags |= libc::IFF_POINTOPOINT;
                }
                if eflags & INET_IFF_NPOINTTOPOINT != 0 {
                    flags &= !libc::IFF_POINTOPOINT;
                }
                if flags != flags0 {
                    ifreq.ifru_mut()[..2].copy_from_slice(&(flags as i16).to_ne_bytes());
                    ifreq.ioctl(s, libc::SIOCSIFFLAGS);
                }
                buf = &buf[4..];
            }
            _ => return None,
        }
    }
    Some(())
}

/// `INET_REQ_SUBSCRIBE`: for `INET_SUBS_EMPTY_OUT_Q` the queue size, and the caller saved as
/// a subscriber while the queue is not empty.
// Port of erts/emulator/drivers/common/inet_drv.c:10678 (inet_subscribe), OTP-29.1.1.
fn inet_subscribe(
    port: Port,
    desc: &mut InetDescriptor,
    caller: Pid,
    buf: &[u8],
    dst: *mut c_char,
) -> isize {
    let mut used = 1;
    write_control(dst, 0, &[INET_REP_OK]);
    for &code in buf {
        write_control(dst, used, &[code]);
        if code != 1 {
            return -1;
        }
        let val = port.driver_sizeq();
        if val > 0 && !save_subscriber(&mut desc.empty_out_q_subs, caller) {
            return 0;
        }
        write_control(dst, used + 1, &(val as u32).to_be_bytes());
        used += 5;
    }
    used as isize
}

/// `INET_REQ_GETHOSTNAME`.
// Port of erts/emulator/drivers/common/inet_drv.c:11219 (inet_ctl INET_REQ_GETHOSTNAME),
// OTP-29.1.1.
#[inline(never)]
fn inet_gethostname(buf: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
    if !buf.is_empty() {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    // gethostname requires len to be max(hostname) + 1.
    let mut tbuf = [0u8; INET_MAXHOSTNAMELEN + 1];
    if raw::sock_hostname(&mut tbuf) != 0 {
        return ctl_error(last_errno(), rbuf, rsize);
    }
    let n = tbuf.iter().position(|b| *b == 0).unwrap_or(tbuf.len());
    ctl_reply(INET_REP_OK, &tbuf[..n], rbuf, rsize)
}

/// `INET_MAXHOSTNAMELEN`.
// Port of erts/emulator/drivers/common/inet_drv.c:1088, OTP-29.1.1.
const INET_MAXHOSTNAMELEN: usize = 255;
/// `INET_UDP_THEORETICAL_MAX_MTU`.
// Port of erts/emulator/drivers/common/inet_drv.c:1059, OTP-29.1.1.
const INET_UDP_THEORETICAL_MAX_MTU: i32 = 1 << 16;
/// `INET_IFNAMSIZ`.
#[cfg(have_so_bindtodevice)]
const INET_IFNAMSIZ: usize = 16;

/// `desc->s` as the C code passes it to the socket calls: `INVALID_SOCKET` when closed.
fn desc_fd(desc: &InetDescriptor) -> RawFd {
    desc.s.as_raw_fd()
}

// BSDs spell the IPv6 membership options JOIN/LEAVE_GROUP, Linux ADD/DROP_MEMBERSHIP;
// inet_drv.c maps both onto INET_ADD_MEMBERSHIP / INET_DROP_MEMBERSHIP.
#[cfg(target_os = "macos")]
const INET_ADD_MEMBERSHIP: i32 = libc::IPV6_JOIN_GROUP;
#[cfg(target_os = "macos")]
const INET_DROP_MEMBERSHIP: i32 = libc::IPV6_LEAVE_GROUP;
#[cfg(target_os = "linux")]
const INET_ADD_MEMBERSHIP: i32 = libc::IPV6_ADD_MEMBERSHIP;
#[cfg(target_os = "linux")]
const INET_DROP_MEMBERSHIP: i32 = libc::IPV6_DROP_MEMBERSHIP;

/// `struct ip_mreqn` where the platform has it (`HAVE_STRUCT_IP_MREQN`), else `ip_mreq`.
#[cfg(target_os = "linux")]
type IpMreq4 = libc::ip_mreqn;
#[cfg(not(target_os = "linux"))]
type IpMreq4 = libc::ip_mreq;

/// What `arg_ptr` / `arg_sz` point at for the `inet_setopt` after the switch.
enum SetoptArg<'a> {
    Int(i32),
    Linger(libc::linger),
    Bytes(&'a [u8]),
    Mreq4(IpMreq4),
    Mreq6(libc::ipv6_mreq),
}

/// Set socket options: returns -1 on error, 0 if ok, 1 if ok and the queued data has to be
/// delivered (`tcp_deliver`), 2 if ok and a read has to be tried (`tcp_recv`), 3 if ok and the
/// queued receive starts again (`tcp_restart_recv`; not in erts).
// Port of erts/emulator/drivers/common/inet_drv.c:6871 (inet_set_opts), OTP-29.1.1.
pub(crate) fn inet_set_opts(port: Port, d: &mut InetDescPtr<'_>, mut ptr: &[u8]) -> i32 {
    let old_htype = d.inet().htype;
    let old_active = d.inet().active;
    while ptr.len() >= 5 {
        let opt = ptr[0];
        let mut ival = get_int32(&ptr[1..]);
        ptr = &ptr[5..];
        let mut proto = libc::SOL_SOCKET;
        let ty: i32;
        let mut arg = SetoptArg::Int(ival);
        // Set if a failure to set this option has to be propagated to erlang (not all
        // errors can be propagated for BC reasons).
        let mut propagate = false;
        let desc = d.inet();
        let mut recv_cmsgflags = desc.recv_cmsgflags;
        match opt {
            OPT_HEADER => {
                desc.hsz = ival as u32;
                continue;
            }
            OPT_MODE => {
                desc.mode = ival;
                continue;
            }
            OPT_DELIVER => {
                desc.deliver = ival;
                continue;
            }
            OPT_BUFFER => {
                desc.bufsz = ival.max(INET_BUFFER_MIN);
                desc.flags |= INET_FLG_BUFFER_SET;
                continue;
            }
            OPT_ACTIVE => {
                desc.active = ival;
                if desc.active == INET_MULTI {
                    if ptr.len() < 2 {
                        return -1;
                    }
                    let nval = i16::from_be_bytes([ptr[0], ptr[1]]);
                    ptr = &ptr[2..];
                    let ac = i32::from(desc.active_count) + i32::from(nval);
                    if ac > i32::from(i16::MAX) || ac < i32::from(i16::MIN) {
                        return -1;
                    }
                    desc.active_count += nval;
                    if desc.active_count < 0 {
                        desc.active_count = 0;
                    }
                    if desc.active_count == 0 {
                        desc.active = INET_PASSIVE;
                        packet_passive_message(port, desc);
                    }
                } else {
                    desc.active_count = 0;
                }
                if desc.stype == libc::SOCK_STREAM
                    && desc.active != INET_PASSIVE
                    && desc.state == INET_STATE_CLOSED
                    && let Some(tdesc) = d.as_tcp()
                {
                    if tdesc.tcp_add_flags & TCP_ADDF_DELAYED_ECONNRESET != 0 {
                        tdesc.tcp_add_flags &= !TCP_ADDF_DELAYED_ECONNRESET;
                        tcp_error_message(port, "econnreset");
                    }
                    tcp_closed_message(port, tdesc);
                    if tdesc.inet.exitf != 0 {
                        port.driver_exit(0);
                        // Give up on this socket, descriptor lost.
                        return 0;
                    }
                    desc_close_read(port, tdesc);
                }
                continue;
            }
            OPT_PACKET => {
                desc.htype = ival;
                continue;
            }
            OPT_PACKET_SIZE => {
                desc.psize = ival as u32;
                continue;
            }
            OPT_EXIT => {
                desc.exitf = ival;
                continue;
            }
            OPT_HIGH => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    let ival = ival.max(0);
                    if tdesc.low > ival {
                        tdesc.low = ival;
                    }
                    tdesc.high = ival;
                }
                continue;
            }
            OPT_LOW => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    let ival = ival.max(0);
                    if tdesc.high < ival {
                        tdesc.high = ival;
                    }
                    tdesc.low = ival;
                }
                continue;
            }
            OPT_MSGQ_HIGH | OPT_MSGQ_LOW => {
                // ERL_DRV_BUSY_MSGQ_LIM_MIN .. ERL_DRV_BUSY_MSGQ_LIM_MAX.
                if ival < 1 {
                    return -1;
                }
                let mut limit = ival as usize;
                if opt == OPT_MSGQ_HIGH {
                    port.busy_msgq_limits(None, Some(&mut limit));
                } else {
                    port.busy_msgq_limits(Some(&mut limit), None);
                }
                continue;
            }
            OPT_SEND_TIMEOUT => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    tdesc.send_timeout = ival;
                }
                continue;
            }
            OPT_SEND_TIMEOUT_CLOSE => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    tdesc.send_timeout_close = ival;
                }
                continue;
            }
            OPT_DELAY_SEND => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    if ival != 0 {
                        tdesc.tcp_add_flags |= TCP_ADDF_DELAY_SEND;
                    } else {
                        tdesc.tcp_add_flags &= !TCP_ADDF_DELAY_SEND;
                    }
                }
                continue;
            }
            OPT_READ_PACKETS => {
                if desc.stype == libc::SOCK_DGRAM
                    && let Some(udesc) = d.as_udp()
                {
                    if ival <= 0 {
                        return -1;
                    }
                    udesc.read_packets = ival;
                }
                continue;
            }
            // HAVE_SETNS: Linux OTP 29.1.1 defines it, Darwin does not (unknown option).
            #[cfg(target_os = "linux")]
            OPT_NETNS => {
                if ival < 0 || ptr.len() < ival as usize {
                    return -1;
                }
                if !desc.netns.is_null() {
                    crate::drv::binary::free(desc.netns.cast());
                }
                let len = ival as usize;
                desc.netns = crate::drv::binary::alloc(len + 1).cast();
                if desc.netns.is_null() {
                    erts_alloc_enomem(ErtsAlcType::DRV, len + 1);
                }
                let path =
                    crate::drv::mem::slice_mut::<MaybeUninit<u8>>(desc.netns.cast(), len + 1);
                path[..len].write_copy_of_slice(&ptr[..len]);
                path[len].write(0);
                ptr = &ptr[len..];
                continue;
            }
            OPT_SHOW_ECONNRESET => {
                if let Some(tdesc) = d.as_tcp() {
                    if ival != 0 {
                        tdesc.tcp_add_flags |= TCP_ADDF_SHOW_ECONNRESET;
                    } else {
                        tdesc.tcp_add_flags &= !TCP_ADDF_SHOW_ECONNRESET;
                    }
                }
                continue;
            }
            OPT_READ_AHEAD => {
                if let Some(tdesc) = d.as_tcp() {
                    if ival == 0 {
                        tdesc.tcp_add_flags |= TCP_ADDF_NO_READ_AHEAD;
                    } else {
                        tdesc.tcp_add_flags &= !TCP_ADDF_NO_READ_AHEAD;
                    }
                }
                continue;
            }
            OPT_LINE => {
                desc.delimiter = ival as u8;
                continue;
            }
            // SO_EXCLUSIVEADDRUSE is Windows only.
            OPT_EXCLUSIVEADDRUSE => continue,
            // SO_REUSEPORT is load balancing on Linux; Darwin has no SO_REUSEPORT_LB.
            #[cfg(target_os = "linux")]
            OPT_REUSEPORT_LB => ty = libc::SO_REUSEPORT,
            #[cfg(not(target_os = "linux"))]
            OPT_REUSEPORT_LB => continue,
            OPT_REUSEPORT => ty = libc::SO_REUSEPORT,
            OPT_REUSEADDR => ty = libc::SO_REUSEADDR,
            OPT_KEEPALIVE => ty = libc::SO_KEEPALIVE,
            OPT_DONTROUTE => ty = libc::SO_DONTROUTE,
            OPT_BROADCAST => ty = libc::SO_BROADCAST,
            OPT_OOBINLINE => ty = libc::SO_OOBINLINE,
            OPT_SNDBUF => ty = libc::SO_SNDBUF,
            OPT_RCVBUF => {
                ty = libc::SO_RCVBUF;
                if desc.flags & INET_FLG_BUFFER_SET == 0 {
                    // BUFFER has not previously been explicitly set. Make sure we have
                    // desc->bufsz >= SO_RCVBUF, except if rcvbuf is larger than max when
                    // type = DGRAM.
                    if ival > INET_UDP_THEORETICAL_MAX_MTU && desc.stype == libc::SOCK_DGRAM {
                        // For UDP we don't want to automatically set the buffer size to be
                        // larger than the theoretical max MTU.
                        desc.bufsz = INET_UDP_THEORETICAL_MAX_MTU;
                    } else if ival > desc.bufsz {
                        desc.bufsz = ival;
                    }
                }
            }
            OPT_LINGER => {
                ty = libc::SO_LINGER;
                if ptr.len() < 4 {
                    return -1;
                }
                let li_val = libc::linger {
                    l_onoff: ival,
                    l_linger: get_int32(ptr),
                };
                ptr = &ptr[4..];
                arg = SetoptArg::Linger(li_val);
                if let Some(tdesc) = d.as_tcp() {
                    if li_val.l_onoff != 0 && li_val.l_linger == 0 {
                        tdesc.tcp_add_flags |= TCP_ADDF_LINGER_ZERO;
                    } else {
                        tdesc.tcp_add_flags &= !TCP_ADDF_LINGER_ZERO;
                    }
                }
            }
            #[cfg(target_os = "linux")]
            OPT_PRIORITY => {
                ty = libc::SO_PRIORITY;
                // We do want to know if this fails.
                propagate = true;
            }
            // inet_fill_opts always returns a value for this option, so we need to ignore it
            // if not implemented.
            #[cfg(not(target_os = "linux"))]
            OPT_PRIORITY => continue,
            OPT_TOS => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_TOS;
                propagate = true;
            }
            OPT_TCLASS => {
                proto = libc::IPPROTO_IPV6;
                ty = libc::IPV6_TCLASS;
                propagate = true;
            }
            OPT_TTL => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_TTL;
                propagate = true;
            }
            OPT_RECVTOS => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_RECVTOS;
                propagate = true;
                recv_cmsgflags = cmsgflag(desc.recv_cmsgflags, INET_CMSG_RECVTOS, ival);
            }
            OPT_RECVTCLASS => {
                proto = libc::IPPROTO_IPV6;
                ty = libc::IPV6_RECVTCLASS;
                propagate = true;
                recv_cmsgflags = cmsgflag(desc.recv_cmsgflags, INET_CMSG_RECVTCLASS, ival);
            }
            OPT_RECVTTL => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_RECVTTL;
                propagate = true;
                recv_cmsgflags = cmsgflag(desc.recv_cmsgflags, INET_CMSG_RECVTTL, ival);
            }
            OPT_NODELAY => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_NODELAY;
            }
            // INET_TCP_NOPUSH is TCP_CORK on Linux.
            #[cfg(target_os = "linux")]
            OPT_NOPUSH => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_CORK;
            }
            // inet_fill_opts always returns a value for this option, so we need to ignore it
            // if not implemented, just in case.
            #[cfg(not(target_os = "linux"))]
            OPT_NOPUSH => continue,
            #[cfg(target_os = "linux")]
            OPT_KEEPCNT => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_KEEPCNT;
            }
            #[cfg(target_os = "linux")]
            OPT_KEEPIDLE => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_KEEPIDLE;
            }
            #[cfg(target_os = "linux")]
            OPT_KEEPINTVL => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_KEEPINTVL;
            }
            #[cfg(target_os = "linux")]
            OPT_USER_TIMEOUT => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_USER_TIMEOUT;
            }
            OPT_MULTICAST_TTL => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_MULTICAST_TTL;
            }
            OPT_MULTICAST_LOOP => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_MULTICAST_LOOP;
            }
            OPT_MULTICAST_IF => {
                if desc.sfamily == libc::AF_INET {
                    proto = libc::IPPROTO_IP;
                    ty = libc::IP_MULTICAST_IF;
                } else if desc.sfamily == libc::AF_INET6 {
                    proto = libc::IPPROTO_IPV6;
                    ty = libc::IPV6_MULTICAST_IF;
                } else {
                    return -1;
                }
                ival = (ival as u32).to_be() as i32;
                arg = SetoptArg::Int(ival);
            }
            OPT_ADD_MEMBERSHIP | OPT_DROP_MEMBERSHIP => {
                let add = opt == OPT_ADD_MEMBERSHIP;
                if ival == i32::from(AF_INET_CODE) {
                    proto = libc::IPPROTO_IP;
                    ty = if add {
                        libc::IP_ADD_MEMBERSHIP
                    } else {
                        libc::IP_DROP_MEMBERSHIP
                    };
                } else if ival == i32::from(AF_INET6_CODE) {
                    proto = libc::IPPROTO_IPV6;
                    ty = if add {
                        INET_ADD_MEMBERSHIP
                    } else {
                        INET_DROP_MEMBERSHIP
                    };
                } else {
                    return -1;
                }
                // L_init_mreq. C reads the request without checking `len`; prim_inet always
                // sends it whole, a short one is refused here.
                let domain = ival;
                if ptr.len() < 4 {
                    return -1;
                }
                // Interface | Ifindex
                ival = get_int32(ptr);
                ptr = &ptr[4..];
                if domain == i32::from(AF_INET_CODE) && desc.sfamily == libc::AF_INET {
                    if ptr.len() < 8 {
                        return -1;
                    }
                    let multiaddr = (get_int32(ptr) as u32).to_be();
                    let local = (get_int32(&ptr[4..]) as u32).to_be();
                    ptr = &ptr[8..];
                    #[cfg(target_os = "linux")]
                    let mreq4 = libc::ip_mreqn {
                        imr_multiaddr: libc::in_addr { s_addr: multiaddr },
                        imr_address: libc::in_addr { s_addr: local },
                        imr_ifindex: ival,
                    };
                    #[cfg(not(target_os = "linux"))]
                    let mreq4 = libc::ip_mreq {
                        imr_multiaddr: libc::in_addr { s_addr: multiaddr },
                        imr_interface: libc::in_addr { s_addr: local },
                    };
                    arg = SetoptArg::Mreq4(mreq4);
                } else if domain == i32::from(AF_INET6_CODE) && desc.sfamily == libc::AF_INET6 {
                    if ptr.len() < 16 {
                        return -1;
                    }
                    let mut multiaddr = libc::in6_addr { s6_addr: [0; 16] };
                    multiaddr.s6_addr.copy_from_slice(&ptr[..16]);
                    // `len -= len`: the rest of the buffer is consumed.
                    ptr = &[];
                    arg = SetoptArg::Mreq6(libc::ipv6_mreq {
                        ipv6mr_multiaddr: multiaddr,
                        ipv6mr_interface: ival as u32,
                    });
                } else {
                    return -1;
                }
            }
            OPT_V6ONLY => {
                proto = libc::IPPROTO_IPV6;
                ty = libc::IPV6_V6ONLY;
                propagate = true;
            }
            OPT_RAW => {
                if ptr.len() < 8 {
                    return -1;
                }
                proto = ival;
                ty = get_int32(ptr);
                let arg_sz = get_int32(&ptr[4..]);
                ptr = &ptr[8..];
                // A negative size would move C's pointer backwards; it is refused here.
                if arg_sz < 0 || ptr.len() < arg_sz as usize {
                    return -1;
                }
                arg = SetoptArg::Bytes(&ptr[..arg_sz as usize]);
                ptr = &ptr[arg_sz as usize..];
            }
            #[cfg(have_so_bindtodevice)]
            OPT_BIND_TO_DEVICE => {
                if ival < 0 || ptr.len() < ival as usize || ival as usize > INET_IFNAMSIZ {
                    return -1;
                }
                let mut ifname = [0u8; INET_IFNAMSIZ];
                ifname[..ival as usize].copy_from_slice(&ptr[..ival as usize]);
                ptr = &ptr[ival as usize..];
                let fd = (desc.s.as_raw_fd() != -1).then(|| desc.s.as_raw_fd());
                // We do want to know if this fails.
                if !inet_setopt(
                    fd,
                    libc::SOL_SOCKET,
                    SO_BINDTODEVICE,
                    ifname.as_ptr(),
                    INET_IFNAMSIZ as libc::socklen_t,
                    true,
                ) {
                    return -1;
                }
                continue;
            }
            // INET_FLG_NON_BLOCK_SEND is for SCTP only.
            OPT_NON_BLOCK_SEND => continue,
            OPT_DEBUG => {
                desc.debug = i32::from(ival != 0);
                continue;
            }
            _ => return -1,
        }
        let desc = d.inet();
        let fd = (desc.s.as_raw_fd() != -1).then(|| desc.s.as_raw_fd());
        let ok = match &arg {
            SetoptArg::Int(val) => inet_setopt_int(fd, proto, ty, *val, propagate),
            SetoptArg::Linger(li_val) => inet_setopt(
                fd,
                proto,
                ty,
                (li_val as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
                propagate,
            ),
            SetoptArg::Bytes(bytes) => inet_setopt(
                fd,
                proto,
                ty,
                bytes.as_ptr(),
                bytes.len() as libc::socklen_t,
                propagate,
            ),
            SetoptArg::Mreq4(mreq4) => inet_setopt(
                fd,
                proto,
                ty,
                (mreq4 as *const IpMreq4).cast(),
                std::mem::size_of::<IpMreq4>() as libc::socklen_t,
                propagate,
            ),
            SetoptArg::Mreq6(mreq6) => inet_setopt(
                fd,
                proto,
                ty,
                (mreq6 as *const libc::ipv6_mreq).cast(),
                std::mem::size_of::<libc::ipv6_mreq>() as libc::socklen_t,
                propagate,
            ),
        };
        // `inet_setopt` is false only for a failure that is propagated; a success keeps the
        // new `recv_cmsgflags` (unchanged for every option but INET_OPT_RECV*).
        if !ok {
            return -1;
        }
        desc.recv_cmsgflags = recv_cmsgflags;
    }

    let desc = d.inet();
    if (desc.stype == libc::SOCK_STREAM && is_connected(desc))
        || (desc.stype == libc::SOCK_DGRAM && is_open(desc))
    {
        let queued_recv = desc.async_op().is_some();
        // XXX: UDP sockets could also trigger immediate read here NIY.
        let trigger_recv = desc.stype == libc::SOCK_STREAM
            && old_active == INET_PASSIVE
            && (desc.active == INET_ONCE || desc.active == INET_MULTI)
            && desc.htype == old_htype;
        if queued_recv && desc.active != old_active {
            // Beyond erts: inet_drv.c assumes that no receive is queued on an active socket.
            if desc.active == INET_PASSIVE {
                // The receive keeps its timer and the selection.
                return if desc.stype == libc::SOCK_STREAM {
                    3
                } else {
                    0
                };
            }
            // What the receive lacks is not what the active socket waits for.
            if old_active == INET_PASSIVE
                && let Some(tdesc) = d.as_tcp()
            {
                tdesc.i_remain = 0;
            }
        }
        let desc = d.inet();
        if trigger_recv {
            return 2;
        }
        if desc.active != old_active {
            // Need to cancel the read_packet timer if we go from active to passive.
            if desc.active == INET_PASSIVE && desc.stype == libc::SOCK_DGRAM {
                crate::port::io::driver_cancel_timer(&port);
            }
            let on = desc.active > 0;
            sock_select(port, desc, FD_READ | FD_CLOSE, on);
        }
        // XXX: UDP sockets could also trigger immediate read here NIY.
        if desc.stype == libc::SOCK_STREAM && desc.active != INET_PASSIVE {
            if old_active == INET_PASSIVE {
                // passive => active change
                return 1;
            }
            if desc.htype != old_htype {
                // Header type change in active mode: invalidate the calculated packet
                // remaining length.
                if let Some(tdesc) = d.as_tcp() {
                    tdesc.i_remain = 0;
                }
                return 1;
            }
            return 0;
        }
    }
    0
}

/// `recv_cmsgflags` with `flag` set or cleared by `ival`.
fn cmsgflag(flags: i32, flag: i32, ival: i32) -> i32 {
    if ival != 0 {
        flags | flag
    } else {
        flags & !flag
    }
}

/// The reply buffer of `inet_fill_opts`: `PLACE_FOR` fails once it would pass
/// The destination pointer, allocated capacity and used length of `inet_fill_opts`.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_fill_opts), OTP-29.1.1.
struct OptReply<'a> {
    dest: &'a mut *mut c_char,
    destlen: usize,
    dest_allocated: usize,
    dest_used: usize,
}

impl OptReply<'_> {
    // Port of erts/emulator/drivers/common/inet_drv.c (inet_fill_opts PLACE_FOR), OTP-29.1.1.
    fn place_for(&mut self, size: usize) -> Option<()> {
        let need = self.dest_used + size;
        if need > MAX_OPT_BUFFER {
            return None;
        }
        if need > self.dest_allocated {
            let newsize = need + 10;
            let new_buffer = if self.dest_allocated == self.destlen {
                let new_buffer = crate::drv::binary::alloc(newsize).cast::<c_char>();
                if new_buffer.is_null() {
                    erts_alloc_enomem(ErtsAlcType::DRV, newsize);
                }
                let used = crate::drv::mem::slice(self.dest.cast::<u8>(), self.dest_used);
                write_control(new_buffer, 0, used);
                new_buffer
            } else {
                crate::drv::binary::realloc(self.dest.cast(), newsize).cast()
            };
            if new_buffer.is_null() {
                erts_alloc_enomem(ErtsAlcType::DRV, newsize);
            }
            *self.dest = new_buffer;
            self.dest_allocated = newsize;
        }
        Some(())
    }

    fn push(&mut self, byte: u8) {
        self.extend_from_slice(&[byte]);
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        write_control(*self.dest, self.dest_used, bytes);
        self.dest_used += bytes.len();
    }
}

fn put_opt_int32(dest: &mut OptReply<'_>, opt: u8, ival: i32) {
    dest.push(opt);
    dest.extend_from_slice(&ival.to_be_bytes());
}

/// Fill the reply with the requested options. Restore the caller's buffer on error.
// Port of erts/emulator/drivers/common/inet_drv.c:9071 (inet_fill_opts), OTP-29.1.1.
fn inet_fill_opts(
    port: Port,
    d: &mut InetDescPtr<'_>,
    buf: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    let orig_dest = *rbuf;
    let dest = OptReply {
        dest: rbuf,
        destlen: rsize,
        dest_allocated: rsize,
        dest_used: 0,
    };
    match fill_opts(port, d, buf, dest) {
        Some(len) => len as isize,
        None => {
            if *rbuf != orig_dest {
                crate::drv::binary::free(rbuf.cast());
                *rbuf = orig_dest;
            }
            -1
        }
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c (inet_fill_opts option loop), OTP-29.1.1.
fn fill_opts(
    port: Port,
    d: &mut InetDescPtr<'_>,
    buf: &[u8],
    mut dest: OptReply<'_>,
) -> Option<usize> {
    let s = desc_fd(d.inet());
    dest.place_for(1)?;
    dest.push(INET_REP_OK);
    let mut i = 0;
    while i < buf.len() {
        let desc = d.inet();
        let opt = buf[i];
        i += 1;
        let mut proto = libc::SOL_SOCKET;
        let ty: i32;
        dest.place_for(5)?;
        match opt {
            OPT_BUFFER => {
                put_opt_int32(&mut dest, opt, desc.bufsz);
                continue;
            }
            OPT_HEADER => {
                put_opt_int32(&mut dest, opt, desc.hsz as i32);
                continue;
            }
            OPT_MODE => {
                put_opt_int32(&mut dest, opt, desc.mode);
                continue;
            }
            OPT_DELIVER => {
                put_opt_int32(&mut dest, opt, desc.deliver);
                continue;
            }
            OPT_ACTIVE => {
                put_opt_int32(&mut dest, opt, desc.active);
                if desc.active == INET_MULTI {
                    dest.place_for(2)?;
                    dest.extend_from_slice(&desc.active_count.to_be_bytes());
                }
                continue;
            }
            OPT_PACKET => {
                put_opt_int32(&mut dest, opt, desc.htype);
                continue;
            }
            OPT_PACKET_SIZE => {
                put_opt_int32(&mut dest, opt, desc.psize as i32);
                continue;
            }
            OPT_EXIT => {
                put_opt_int32(&mut dest, opt, desc.exitf);
                continue;
            }
            OPT_HIGH => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    put_opt_int32(&mut dest, opt, tdesc.high);
                }
                continue;
            }
            OPT_LOW => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    put_opt_int32(&mut dest, opt, tdesc.low);
                }
                continue;
            }
            OPT_MSGQ_HIGH => {
                let mut high = 0;
                port.busy_msgq_limits(None, Some(&mut high));
                put_opt_int32(&mut dest, opt, high.min(i32::MAX as usize) as i32);
                continue;
            }
            OPT_MSGQ_LOW => {
                let mut low = 0;
                port.busy_msgq_limits(Some(&mut low), None);
                put_opt_int32(&mut dest, opt, low.min(i32::MAX as usize) as i32);
                continue;
            }
            OPT_SEND_TIMEOUT => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    put_opt_int32(&mut dest, opt, tdesc.send_timeout);
                }
                continue;
            }
            OPT_SEND_TIMEOUT_CLOSE => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    put_opt_int32(&mut dest, opt, tdesc.send_timeout_close);
                }
                continue;
            }
            OPT_DELAY_SEND => {
                if desc.stype == libc::SOCK_STREAM
                    && let Some(tdesc) = d.as_tcp()
                {
                    let ival = i32::from(tdesc.tcp_add_flags & TCP_ADDF_DELAY_SEND != 0);
                    put_opt_int32(&mut dest, opt, ival);
                }
                continue;
            }
            OPT_READ_PACKETS => {
                if desc.stype == libc::SOCK_DGRAM
                    && let Some(udesc) = d.as_udp()
                {
                    put_opt_int32(&mut dest, opt, udesc.read_packets);
                }
                continue;
            }
            #[cfg(target_os = "linux")]
            OPT_NETNS => {
                if let Some(netns) = crate::drv::mem::cstr(desc.netns) {
                    let netns = netns.to_bytes();
                    put_opt_int32(&mut dest, opt, netns.len() as i32);
                    dest.place_for(netns.len())?;
                    dest.extend_from_slice(netns);
                }
                continue;
            }
            OPT_SHOW_ECONNRESET => {
                if let Some(tdesc) = d.as_tcp() {
                    let ival = i32::from(tdesc.tcp_add_flags & TCP_ADDF_SHOW_ECONNRESET != 0);
                    put_opt_int32(&mut dest, opt, ival);
                }
                continue;
            }
            OPT_READ_AHEAD => {
                if let Some(tdesc) = d.as_tcp() {
                    let ival = i32::from(tdesc.tcp_add_flags & TCP_ADDF_NO_READ_AHEAD == 0);
                    put_opt_int32(&mut dest, opt, ival);
                }
                continue;
            }
            #[cfg(target_os = "linux")]
            OPT_PRIORITY => ty = libc::SO_PRIORITY,
            #[cfg(not(target_os = "linux"))]
            OPT_PRIORITY => {
                put_opt_int32(&mut dest, opt, 0);
                continue;
            }
            OPT_TOS => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_TOS;
            }
            OPT_TCLASS => {
                proto = libc::IPPROTO_IPV6;
                ty = libc::IPV6_TCLASS;
            }
            OPT_TTL => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_TTL;
            }
            OPT_RECVTOS => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_RECVTOS;
            }
            OPT_RECVTCLASS => {
                proto = libc::IPPROTO_IPV6;
                ty = libc::IPV6_RECVTCLASS;
            }
            OPT_RECVTTL => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_RECVTTL;
            }
            OPT_REUSEADDR => ty = libc::SO_REUSEADDR,
            // SO_REUSEPORT is load balancing on Linux.
            #[cfg(target_os = "linux")]
            OPT_REUSEPORT_LB => ty = libc::SO_REUSEPORT,
            #[cfg(not(target_os = "linux"))]
            OPT_REUSEPORT_LB => {
                put_opt_int32(&mut dest, opt, 0);
                continue;
            }
            OPT_REUSEPORT => ty = libc::SO_REUSEPORT,
            OPT_EXCLUSIVEADDRUSE => {
                put_opt_int32(&mut dest, opt, 0);
                continue;
            }
            OPT_KEEPALIVE => ty = libc::SO_KEEPALIVE,
            OPT_DONTROUTE => ty = libc::SO_DONTROUTE,
            OPT_BROADCAST => ty = libc::SO_BROADCAST,
            OPT_OOBINLINE => ty = libc::SO_OOBINLINE,
            OPT_SNDBUF => ty = libc::SO_SNDBUF,
            OPT_RCVBUF => ty = libc::SO_RCVBUF,
            OPT_NODELAY => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_NODELAY;
            }
            #[cfg(target_os = "linux")]
            OPT_NOPUSH => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_CORK;
            }
            #[cfg(not(target_os = "linux"))]
            OPT_NOPUSH => {
                put_opt_int32(&mut dest, opt, 0);
                continue;
            }
            #[cfg(target_os = "linux")]
            OPT_KEEPCNT => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_KEEPCNT;
            }
            #[cfg(target_os = "linux")]
            OPT_KEEPIDLE => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_KEEPIDLE;
            }
            #[cfg(target_os = "linux")]
            OPT_KEEPINTVL => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_KEEPINTVL;
            }
            #[cfg(target_os = "linux")]
            OPT_USER_TIMEOUT => {
                proto = libc::IPPROTO_TCP;
                ty = libc::TCP_USER_TIMEOUT;
            }
            OPT_MULTICAST_TTL => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_MULTICAST_TTL;
            }
            OPT_MULTICAST_LOOP => {
                proto = libc::IPPROTO_IP;
                ty = libc::IP_MULTICAST_LOOP;
            }
            OPT_MULTICAST_IF => {
                // OTP leaves these four value bytes unspecified.
                dest.push(opt);
                dest.extend_from_slice(&[0; 4]);
                dest.place_for(4)?;
                let (family, proto, ty) = if desc.sfamily == libc::AF_INET {
                    (AF_INET_CODE, libc::IPPROTO_IP, libc::IP_MULTICAST_IF)
                } else if desc.sfamily == libc::AF_INET6 {
                    (AF_INET6_CODE, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_IF)
                } else {
                    return None;
                };
                dest.extend_from_slice(&i32::from(family).to_be_bytes());
                // OTP stores mif after the result length, so only the family is returned.
                sock_getopt_int(s, proto, ty);
                continue;
            }
            OPT_LINGER => {
                let mut li_val = libc::linger {
                    l_onoff: 0,
                    l_linger: 0,
                };
                let mut arg_sz = std::mem::size_of::<libc::linger>() as libc::socklen_t;
                let rc = raw::sock_getopt(
                    s,
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&mut li_val as *mut libc::linger).cast(),
                    &mut arg_sz,
                );
                if rc == 0 {
                    dest.place_for(5 + 4)?;
                    put_opt_int32(&mut dest, opt, li_val.l_onoff);
                    dest.extend_from_slice(&li_val.l_linger.to_be_bytes());
                }
                continue;
            }
            OPT_V6ONLY => {
                proto = libc::IPPROTO_IPV6;
                ty = libc::IPV6_V6ONLY;
            }
            OPT_RAW => {
                // Raw options are icky, handle directly...
                if buf.len() - i < 13 {
                    return None;
                }
                let proto = get_int32(&buf[i..]);
                let ty = get_int32(&buf[i + 4..]);
                let data_provided = buf[i + 8];
                // `unsigned int arg_sz`: a negative size is larger than the maximum.
                let arg_sz = get_int32(&buf[i + 9..]) as u32 as usize;
                i += 13;
                if arg_sz > MAX_OPT_BUFFER {
                    return None;
                }
                dest.place_for(13 + arg_sz)?;
                let arg_at = dest.dest_used + 13;
                if data_provided != 0 {
                    if buf.len() - i < arg_sz {
                        return None;
                    }
                    write_control(*dest.dest, arg_at, &buf[i..i + arg_sz]);
                    i += arg_sz;
                }
                let mut len = arg_sz as libc::socklen_t;
                let arg = dest.dest.cast::<u8>().wrapping_add(arg_at);
                let rc = raw::sock_getopt(s, proto, ty, arg, &mut len);
                if rc == 0 {
                    // TRUNCATE_TO rejects a kernel length past the reserved payload.
                    assert!(
                        len as usize <= arg_sz,
                        "miscalculated inet option buffer size"
                    );
                    dest.push(opt);
                    dest.extend_from_slice(&proto.to_be_bytes());
                    dest.extend_from_slice(&ty.to_be_bytes());
                    dest.extend_from_slice(&len.to_be_bytes());
                    dest.dest_used += len as usize;
                }
                continue;
            }
            #[cfg(have_so_bindtodevice)]
            OPT_BIND_TO_DEVICE => {
                dest.place_for(5 + INET_IFNAMSIZ)?;
                let ifname = dest.dest.cast::<u8>().wrapping_add(dest.dest_used + 5);
                let mut arg_sz = INET_IFNAMSIZ as libc::socklen_t;
                let rc =
                    raw::sock_getopt(s, libc::SOL_SOCKET, SO_BINDTODEVICE, ifname, &mut arg_sz);
                if rc == 0 {
                    let arg_sz = arg_sz as usize;
                    // my_strnlen
                    let n = crate::drv::mem::slice(ifname, arg_sz)
                        .iter()
                        .position(|b| *b == 0)
                        .unwrap_or(arg_sz);
                    put_opt_int32(&mut dest, opt, n as i32);
                    dest.dest_used += n;
                }
                continue;
            }
            OPT_PKTOPTIONS => {
                // IP_PKTOPTIONS is Linux only; no platform here has IPV6_PKTOPTIONS.
                #[cfg(target_os = "linux")]
                if desc.sfamily == libc::AF_INET {
                    inet_fill_pktoptions(s, opt, &mut dest)?;
                    continue;
                }
                return None;
            }
            OPT_NON_BLOCK_SEND => {
                // IS_NON_BLOCK_SEND: INET_FLG_NON_BLOCK_SEND is only set for SCTP.
                put_opt_int32(&mut dest, opt, 0);
                continue;
            }
            OPT_DEBUG => {
                put_opt_int32(&mut dest, opt, desc.debug);
                continue;
            }
            _ => return None,
        }
        // We have 5 bytes allocated.
        if let Some(ival) = sock_getopt_int(s, proto, ty) {
            put_opt_int32(&mut dest, opt, ival);
        }
    }
    Some(dest.dest_used)
}

/// `INET_OPT_PKTOPTIONS` of an IPv4 socket: `Opt, Length/32, [COpt/8, Value/32]..` of the
/// `IP_PKTOPTIONS` control messages.
// Port of erts/emulator/drivers/common/inet_drv.c:9640-9720 (inet_fill_opts
// INET_OPT_PKTOPTIONS) and :9038 (put_cmsg_int32), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn inet_fill_pktoptions(s: RawFd, opt: u8, dest: &mut OptReply<'_>) -> Option<()> {
    use crate::inet_udp::{cmsg_align, cmsg_space};
    // Room for (IP_TOS | IPV6_TCLASS) + IP_TTL.
    #[repr(C, align(8))]
    struct CmsgBuf([u8; 64]);
    let mut cmsgbuf = CmsgBuf([0; 64]);
    let size = 2 * cmsg_space(std::mem::size_of::<i32>());
    let mut cmsg_sz = size as libc::socklen_t;
    // Fetch a cmsg buffer from the socket.
    if raw::sock_getopt(
        s,
        libc::IPPROTO_IP,
        libc::IP_PKTOPTIONS,
        cmsgbuf.0.as_mut_ptr(),
        &mut cmsg_sz,
    ) != 0
    {
        return Some(());
    }
    let control = &cmsgbuf.0[..cmsg_sz as usize];
    dest.place_for(5)?;
    dest.push(opt);
    let len_at = dest.dest_used;
    dest.extend_from_slice(&[0; 4]);
    let mut arg_sz: i32 = 0;
    let hdr_len = cmsg_align(std::mem::size_of::<libc::cmsghdr>());
    let mut off = 0;
    while let Some(cmsg) = raw::cmsg_hdr(control, off) {
        #[allow(clippy::unnecessary_cast)] // cmsg_len is u32 on macOS, usize on Linux
        let total = cmsg.cmsg_len as usize;
        if total < hdr_len || off + total > control.len() {
            break;
        }
        let data = &control[off + hdr_len..off + total];
        off += cmsg_space(data.len());
        let copt = match (cmsg.cmsg_level, cmsg.cmsg_type) {
            (libc::IPPROTO_IP, libc::IP_TOS) => OPT_TOS,
            (libc::IPPROTO_IPV6, libc::IPV6_TCLASS) => OPT_TCLASS,
            (libc::IPPROTO_IP, libc::IP_TTL) => OPT_TTL,
            // BSD uses the RECV* names in CMSG fields.
            (libc::IPPROTO_IP, libc::IP_RECVTOS) => OPT_TOS,
            (libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS) => OPT_TCLASS,
            (libc::IPPROTO_IP, libc::IP_RECVTTL) => OPT_TTL,
            _ => continue,
        };
        let value = match data.len() {
            1 => u32::from(data[0]),
            2 => u32::from(u16::from_ne_bytes([data[0], data[1]])),
            4 => u32::from_ne_bytes(data[..4].try_into().unwrap()),
            8 => u64::from_ne_bytes(data[..8].try_into().unwrap()) as u32,
            _ => 0,
        };
        dest.place_for(5)?;
        dest.push(copt);
        dest.extend_from_slice(&value.to_be_bytes());
        arg_sz += 5;
    }
    // Put total length.
    write_control(*dest.dest, len_at, &arg_sz.to_be_bytes());
    Some(())
}

/// `sizeof(inet_address)`: the union of the socket address types `packet_inet_input` reserves
/// in front of each datagram for its formatted source address.
// Port of erts/emulator/drivers/common/inet_drv.c:1110 (inet_address), OTP-29.1.1.
/// Kept as the bytes the kernel writes, aligned as the union; `inet_get_address` reads the
/// members' fields at their C offsets.
#[repr(C, align(4))]
#[derive(Clone, Copy)]
pub(crate) struct InetAddress(pub(crate) [u8; INET_ADDRESS_SIZE]);

/// `INET_AF_UNSPEC` / `INET_AF_UNDEFINED` of `inet_get_address`.
// Port of erts/emulator/drivers/common/inet_drv.c:770-776 (INET_AF_*), OTP-29.1.1.
pub(crate) const INET_AF_UNSPEC: u8 = 0;
pub(crate) const INET_AF_UNDEFINED: u8 = 6;

pub(crate) const INET_ADDRESS_SIZE: usize = {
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
    max.div_ceil(4) * 4
};

/// `inet_get_address`: `src` in the driver's address format, written to `dst`, with `*len`
/// (the address length the kernel reported) set to the encoded length. Returns 0, or -1 for an
/// `AF_UNIX` length out of range (`*len` untouched) and for any other family (`*len` = 1).
// Port of erts/emulator/drivers/common/inet_drv.c:4890 (inet_get_address), OTP-29.1.1.
pub(crate) fn inet_get_address(dst: &mut [u8], src: &InetAddress, len: &mut usize) -> i32 {
    use std::mem::{offset_of, size_of};
    // Compare the code with inet_address_to_erlang().
    let family = src.family();
    let src = &src.0;
    if family == libc::AF_INET && *len >= size_of::<libc::sockaddr_in>() {
        let port = offset_of!(libc::sockaddr_in, sin_port);
        let addr = offset_of!(libc::sockaddr_in, sin_addr);
        dst[0] = AF_INET_CODE;
        // sin_port and sin_addr are in network byte order already.
        dst[1..3].copy_from_slice(&src[port..port + 2]);
        dst[3..7].copy_from_slice(&src[addr..addr + 4]);
        *len = 3 + 4;
        return 0;
    }
    if family == libc::AF_INET6 && *len >= size_of::<libc::sockaddr_in6>() {
        let port = offset_of!(libc::sockaddr_in6, sin6_port);
        let addr = offset_of!(libc::sockaddr_in6, sin6_addr);
        dst[0] = AF_INET6_CODE;
        dst[1..3].copy_from_slice(&src[port..port + 2]);
        dst[3..19].copy_from_slice(&src[addr..addr + 16]);
        *len = 3 + 16;
        return 0;
    }
    if family == libc::AF_UNIX {
        let Some(m) = sun_path_len(src, *len) else {
            return -1;
        };
        let off = offset_of!(libc::sockaddr_un, sun_path);
        dst[0] = AF_LOCAL_CODE;
        dst[1] = m as u8;
        dst[2..2 + m].copy_from_slice(&src[off..off + m]);
        *len = 1 + 1 + m;
        return 0;
    }
    dst[0] = if family == libc::AF_UNSPEC {
        INET_AF_UNSPEC
    } else {
        INET_AF_UNDEFINED
    };
    *len = 1;
    -1
}

/// The `sun_path` length `inet_get_address` / `inet_address_to_erlang` encode for an
/// `AF_UNIX` address of reported size `sz`; `None` for their `-1`.
// Port of erts/emulator/drivers/common/inet_drv.c:4917 (inet_get_address AF_UNIX), OTP-29.1.1.
fn sun_path_len(src: &[u8], sz: usize) -> Option<usize> {
    use std::mem::{offset_of, size_of};
    let off = offset_of!(libc::sockaddr_un, sun_path);
    if sz < off {
        return None;
    }
    let n = sz - off;
    if 255 < n {
        return None;
    }
    // my_strnlen over sun_path, which is never longer than the union.
    let path = &src[off..off + (size_of::<libc::sockaddr_un>() - off).min(n)];
    let m = path.iter().position(|c| *c == 0).unwrap_or(path.len());
    // Assume that the address is a zero terminated string, except when the first byte is \0
    // i.e. the string length is 0, then use the reported length instead (Linux abstract
    // socket addresses).
    Some(if cfg!(target_os = "linux") && m == 0 {
        n
    } else {
        m
    })
}

/// `inet_address_to_erlang`: the address at the head of `src` (family from the address
/// itself) in the driver's format, written to `dst` when given; `src` moves past the member
/// read. Returns the encoded size, -1 for a family it does not encode.
// Port of erts/emulator/drivers/common/inet_drv.c:4955 (inet_address_to_erlang), OTP-29.1.1.
fn inet_address_to_erlang(dst: Option<(*mut c_char, usize)>, src: &mut &[u8], sz: usize) -> i32 {
    use std::mem::{offset_of, size_of};
    let a = *src;
    let family = sa_family(a);
    if family == libc::AF_INET {
        if let Some((dst, at)) = dst {
            let port = offset_of!(libc::sockaddr_in, sin_port);
            let addr = offset_of!(libc::sockaddr_in, sin_addr);
            write_control(dst, at, &[AF_INET_CODE]);
            write_control(dst, at + 1, &a[port..port + 2]);
            write_control(dst, at + 3, &a[addr..addr + 4]);
        }
        *src = &a[size_of::<libc::sockaddr_in>().min(a.len())..];
        return 1 + 2 + 4;
    }
    if family == libc::AF_INET6 {
        if let Some((dst, at)) = dst {
            let port = offset_of!(libc::sockaddr_in6, sin6_port);
            let addr = offset_of!(libc::sockaddr_in6, sin6_addr);
            write_control(dst, at, &[AF_INET6_CODE]);
            write_control(dst, at + 1, &a[port..port + 2]);
            write_control(dst, at + 3, &a[addr..addr + 16]);
        }
        *src = &a[size_of::<libc::sockaddr_in6>().min(a.len())..];
        return 1 + 2 + 16;
    }
    if family == libc::AF_UNIX {
        let Some(m) = sun_path_len(a, sz) else {
            return -1;
        };
        if let Some((dst, at)) = dst {
            let off = offset_of!(libc::sockaddr_un, sun_path);
            write_control(dst, at, &[AF_LOCAL_CODE, m as u8]);
            write_control(dst, at + 2, &a[off..off + m]);
        }
        *src = &a[size_of::<libc::sockaddr_un>().min(a.len())..];
        return (1 + 1 + m) as i32;
    }
    -1
}

/// `sa.sa_family` of the address at the head of `src`.
fn sa_family(src: &[u8]) -> i32 {
    use std::mem::{offset_of, size_of};
    let off = offset_of!(libc::sockaddr, sa_family);
    match size_of::<libc::sa_family_t>() {
        1 => i32::from(src[off]),
        _ => i32::from(u16::from_ne_bytes([src[off], src[off + 1]])),
    }
}

/// `reply_inet_addrs`: `n` addresses from `addrs` encoded after `INET_REP_OK`; a socket
/// error `n` replies its errno, `n == 0` a bare ok. `sz` is the size `sock_name` /
/// `sock_peer` reported for the single address.
// Port of erts/emulator/drivers/common/inet_drv.c:5013 (reply_inet_addrs), OTP-29.1.1.
fn reply_inet_addrs(
    n: i32,
    addrs: &[u8],
    sz: usize,
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    if n < 0 {
        return ctl_error(last_errno(), rbuf, rsize);
    }
    if n == 0 {
        return ctl_reply_ok(rbuf, rsize);
    }
    // Calculate result length.
    let mut rlen = 1usize;
    let mut ia = addrs;
    for _ in 0..n {
        let s = inet_address_to_erlang(None, &mut ia, sz);
        if s < 0 {
            break;
        }
        rlen += s as usize;
    }
    if rlen > rsize {
        *rbuf = crate::drv::binary::alloc(rlen).cast();
        if rbuf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, rlen);
        }
    }
    write_control(*rbuf, 0, &[INET_REP_OK]);
    let mut rlen = 1usize;
    let mut ia = addrs;
    for _ in 0..n {
        let s = inet_address_to_erlang(Some((*rbuf, rlen)), &mut ia, sz);
        if s < 0 {
            break;
        }
        rlen += s as usize;
    }
    rlen as isize
}

/// `INET_REQ_GETLADDRS` / `INET_REQ_GETPADDRS` without SCTP: the fallback to `sock_name` /
/// `sock_peer`, one address.
// Port of erts/emulator/drivers/common/inet_drv.c:11324 (INET_REQ_GETLADDRS) and :11236
// (INET_REQ_GETPADDRS), OTP-29.1.1.
#[inline(never)]
fn inet_getaddrs(
    desc: &InetDescriptor,
    buf: &[u8],
    sock_addr: fn(RawFd, &mut InetAddress, &mut usize) -> i32,
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    if buf.len() != 4 {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    if !is_open(desc) {
        return ctl_xerror("exbadport", rbuf, rsize);
    }
    let mut addr = InetAddress::zeroed();
    let mut sz = 0;
    let i = sock_addr(desc_fd(desc), &mut addr, &mut sz);
    reply_inet_addrs(if i >= 0 { 1 } else { i }, &addr.0, sz, rbuf, rsize)
}

/// `inet_set_address`: the `family` address at the head of `*src` (`[P1, P0, A...]`, or
/// `[Len, Path...]` for `AF_UNIX`) written into `dst` as its `sockaddr` member, `*src`
/// advanced past it; the `sockaddr` length (C's `*len` on return), or the reason C returns.
// Port of erts/emulator/drivers/common/inet_drv.c:4706 (inet_set_address), OTP-29.1.1.
fn inet_set_address(
    family: i32,
    dst: &mut InetAddress,
    src: &mut &[u8],
) -> Result<usize, &'static str> {
    use std::mem::{offset_of, size_of};
    let s: &[u8] = src;
    match family {
        libc::AF_INET => {
            if s.len() < 2 + 4 {
                return Err("einval");
            }
            dst.0[..size_of::<libc::sockaddr_in>()].fill(0);
            #[cfg(target_os = "macos")]
            dst.put(
                offset_of!(libc::sockaddr_in, sin_len),
                &[size_of::<libc::sockaddr_in>() as u8],
            );
            dst.put_family(family);
            // get_int16 + sock_htons: the port stays in network order.
            dst.put(offset_of!(libc::sockaddr_in, sin_port), &s[..2]);
            dst.put(offset_of!(libc::sockaddr_in, sin_addr), &s[2..6]);
            *src = &s[2 + 4..];
            Ok(size_of::<libc::sockaddr_in>())
        }
        libc::AF_INET6 => {
            if s.len() < 2 + 16 {
                return Err("einval");
            }
            dst.0[..size_of::<libc::sockaddr_in6>()].fill(0);
            #[cfg(target_os = "macos")]
            dst.put(
                offset_of!(libc::sockaddr_in6, sin6_len),
                &[size_of::<libc::sockaddr_in6>() as u8],
            );
            dst.put_family(family);
            dst.put(offset_of!(libc::sockaddr_in6, sin6_port), &s[..2]);
            dst.put(offset_of!(libc::sockaddr_in6, sin6_addr), &s[2..18]);
            // The flow info and scope id follow unchecked: C reads them past a buffer that
            // ends after the address; bytes missing here read as zero.
            let int32 = |off: usize| {
                let b: Vec<u8> = (off..off + 4)
                    .map(|i| s.get(i).copied().unwrap_or(0))
                    .collect();
                // get_int32 into host order.
                u32::from_be_bytes(b.try_into().unwrap()).to_ne_bytes()
            };
            dst.put(offset_of!(libc::sockaddr_in6, sin6_flowinfo), &int32(18));
            dst.put(offset_of!(libc::sockaddr_in6, sin6_scope_id), &int32(22));
            *src = &s[s.len().min(2 + 16 + 4 + 4)..];
            Ok(size_of::<libc::sockaddr_in6>())
        }
        libc::AF_UNIX => {
            let (&n, path) = s.split_first().ok_or("einval")?;
            let n = usize::from(n);
            let path = path.get(..n).ok_or("einval")?;
            let sun_path = offset_of!(libc::sockaddr_un, sun_path);
            let cap = size_of::<libc::sockaddr_un>() - sun_path;
            // The address gets zero terminated, except a Linux abstract address (first byte
            // \0, the terminator before the address).
            #[cfg(target_os = "linux")]
            let term = usize::from(!(s.len() > 1 && s[1] == 0));
            #[cfg(not(target_os = "linux"))]
            let term = 1;
            if n + term > cap {
                return Err("einval");
            }
            dst.0[..size_of::<libc::sockaddr_un>()].fill(0);
            dst.put_family(family);
            dst.put(sun_path, path);
            let len = sun_path + n;
            #[cfg(target_os = "macos")]
            dst.put(offset_of!(libc::sockaddr_un, sun_len), &[len as u8]);
            *src = &s[1 + n..];
            Ok(len)
        }
        _ => Err("eafnosupport"),
    }
}

/// `inet_set_faddress`: the address at the head of `*src` (`[TAG, P1, P0, ...]`, the family
/// from the tag, or from `family` for `INET_AF_ANY` / `INET_AF_LOOPBACK`) into `dst`, `*src`
/// advanced past it; the `sockaddr` length, or the reason C returns.
// Port of erts/emulator/drivers/common/inet_drv.c:4795 (inet_set_faddress), OTP-29.1.1.
pub(crate) fn inet_set_faddress(
    family: i32,
    dst: &mut InetAddress,
    src: &mut &[u8],
) -> Result<usize, &'static str> {
    use std::mem::{offset_of, size_of};
    let (&tag, rest) = src.split_first().ok_or("einval")?;
    *src = rest;
    let family = match tag {
        AF_INET_CODE => libc::AF_INET,
        AF_INET6_CODE => libc::AF_INET6,
        AF_LOCAL_CODE => libc::AF_UNIX,
        AF_ANY | AF_LOOPBACK => {
            let s: &[u8] = src;
            if s.len() < 2 {
                return Err("einval");
            }
            let port = &s[..2];
            let sz = match family {
                libc::AF_INET => {
                    let addr = if tag == AF_ANY {
                        libc::INADDR_ANY
                    } else {
                        libc::INADDR_LOOPBACK
                    };
                    dst.0[..size_of::<libc::sockaddr_in>()].fill(0);
                    // C stores sizeof(struct sockaddr_in6) here, not sockaddr_in.
                    #[cfg(target_os = "macos")]
                    dst.put(
                        offset_of!(libc::sockaddr_in, sin_len),
                        &[size_of::<libc::sockaddr_in6>() as u8],
                    );
                    dst.put_family(family);
                    dst.put(offset_of!(libc::sockaddr_in, sin_port), port);
                    dst.put(offset_of!(libc::sockaddr_in, sin_addr), &addr.to_be_bytes());
                    size_of::<libc::sockaddr_in>()
                }
                libc::AF_INET6 => {
                    let mut paddr = [0u8; 16];
                    if tag == AF_LOOPBACK {
                        paddr[15] = 1;
                    }
                    dst.0[..size_of::<libc::sockaddr_in6>()].fill(0);
                    #[cfg(target_os = "macos")]
                    dst.put(
                        offset_of!(libc::sockaddr_in6, sin6_len),
                        &[size_of::<libc::sockaddr_in6>() as u8],
                    );
                    dst.put_family(family);
                    dst.put(offset_of!(libc::sockaddr_in6, sin6_port), port);
                    dst.put(offset_of!(libc::sockaddr_in6, sin6_addr), &paddr);
                    size_of::<libc::sockaddr_in6>()
                }
                _ => return Err("einval"),
            };
            *src = &s[2..];
            return Ok(sz);
        }
        _ => return Err("eafnosupport"),
    };
    inet_set_address(family, dst, src)
}

impl InetAddress {
    pub(crate) const fn zeroed() -> Self {
        Self([0; INET_ADDRESS_SIZE])
    }

    /// The bytes of a member's field at its C offset.
    fn put(&mut self, off: usize, bytes: &[u8]) {
        self.0[off..off + bytes.len()].copy_from_slice(bytes);
    }

    /// `sa_family`, the members' common prefix.
    fn put_family(&mut self, family: i32) {
        let off = std::mem::offset_of!(libc::sockaddr, sa_family);
        let bytes = (family as libc::sa_family_t).to_ne_bytes();
        self.put(off, &bytes);
    }

    /// `sa.sa_family`, the members' common prefix.
    fn family(&self) -> i32 {
        sa_family(&self.0)
    }
}
