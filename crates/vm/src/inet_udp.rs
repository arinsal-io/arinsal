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
use crate::drv::{ControlBytes, DrvData, ErlDrvEntry, Port};
use crate::inet_drv::{
    self, INET_ADDRESS_SIZE, INET_AF_UNSPEC, INET_MULTI, INET_PASSIVE, InetAddress, err_bytes,
    errno_name, inet_get_address, inet_set_faddress, init_caller, last_errno, ok_bytes,
    sock_select, zeroed,
};
use arinsal_term::Term;
use std::os::fd::{AsRawFd, RawFd};

const REQ_OPEN: i64 = 1;
const REQ_CLOSE: i64 = 2;
const REQ_FDOPEN: i64 = 13;
const REQ_CONNECT: i64 = 3;
const PACKET_REQ_RECV: i64 = 60;

const AF_INET_CODE: u8 = 1;
const AF_INET6_CODE: u8 = 2;
const AF_LOCAL_CODE: u8 = 5;

const PROTO_DEFAULT: u8 = 0;
const PROTO_UDP: u8 = 2;

const OPT_TOS: u8 = 9;
const OPT_TCLASS: u8 = 41;
const OPT_TTL: u8 = 46;

const INFINITY: u32 = 0xffff_ffff;

/// `driver_flags` of `udp_inet_driver_entry`: `ERL_DRV_FLAG_USE_PORT_LOCKING`.
const DRIVER_FLAGS: i32 = 1 << 0;

/// The linked-in `udp_inet` driver, added to the driver list by `inet_init`; see
/// [`crate::inet_drv::TCP_INET_DRIVER_ENTRY`].
///
/// Port of erts/emulator/drivers/common/inet_drv.c:1406 (`udp_inet_driver_entry`), OTP-29.1.1.
pub(crate) static UDP_INET_DRIVER_ENTRY: ErlDrvEntry = ErlDrvEntry {
    init: Some(entry::packet_inet_init),
    start: Some(entry::udp_inet_start),
    stop: Some(entry::packet_inet_stop),
    output: Some(entry::packet_inet_command),
    ready_input: Some(entry::packet_inet_drv_input),
    ready_output: Some(entry::packet_inet_drv_output),
    driver_name: c"udp_inet".as_ptr(),
    control: Some(entry::packet_inet_ctl),
    timeout: Some(entry::packet_inet_timeout),
    driver_flags: DRIVER_FLAGS,
    stop_select: Some(entry::inet_stop_select),
    emergency_close: Some(entry::inet_emergency_close),
    ..ErlDrvEntry::EMPTY
};

/// `(udp_descriptor *) e`: the descriptor behind `drv_data`.
fn sock_of<'a>(data: DrvData) -> &'a mut Sock {
    crate::drv::drv_data_mut(data)
}

/// The `ErlDrvEntry` callbacks of `udp_inet` over the `udp_descriptor` in `drv_data`; each
/// runs with the port lock held.
// Port of erts/emulator/drivers/common/inet_drv.c (udp_inet_start, packet_inet_*), OTP-29.1.1.
mod entry {
    use super::{DrvData, Pid, Sock, inet_drv, sock_of};
    use crate::drv::{DrvPortPtr, drvport2port};
    use std::ffi::{c_char, c_uint, c_void};

    // Port of inet_drv.c:14485 (packet_inet_init): `disassoc_sa` is a constant
    // `sockaddr` that [`super::disassociate`] builds where it is used.
    pub(super) extern "C" fn packet_inet_init() -> i32 {
        0
    }

    // Port of inet_drv.c:15341 (packet_inet_drv_output).
    pub(super) extern "C" fn packet_inet_drv_output(data: DrvData, _event: *mut c_void) {
        let sock = sock_of(data);
        let port = sock.port();
        super::packet_inet_drv_output(port, &mut sock.inner.inet);
    }

    // Port of inet_drv.c:10862 (inet_emergency_close).
    pub(super) extern "C" fn inet_emergency_close(data: DrvData) {
        inet_drv::inet_emergency_close(&sock_of(data).inner.inet);
    }

    // Port of inet_drv.c (udp_inet_start).
    pub(super) extern "C" fn udp_inet_start(
        port: DrvPortPtr,
        _args: *mut c_char,
        _opts: *mut c_void,
    ) -> DrvData {
        // packet_inet_start: inet_start ALLOCs the descriptor.
        let mut desc =
            crate::drv::drv_data_alloc(arinsal_alloc::typed::ErtsAlcType::DRV, Sock::new(port));
        if desc.is_null() {
            desc = crate::drv::ERL_DRV_ERROR_ERRNO;
        }
        inet_drv::set_default_msgq_limits(drvport2port(port));
        desc
    }

    // Port of inet_drv.c:14533 (packet_inet_stop) and :10847 (inet_stop: FREE(desc)).
    pub(super) extern "C" fn packet_inet_stop(data: DrvData) {
        let sock = sock_of(data);
        let port = sock.port();
        super::packet_inet_stop(port, &mut sock.inner);
        crate::drv::drv_data_free::<Sock>(arinsal_alloc::typed::ErtsAlcType::DRV, data);
    }

    // Port of inet_drv.c (packet_inet_command).
    pub(super) extern "C" fn packet_inet_command(data: DrvData, buf: *mut c_char, len: usize) {
        let sock = sock_of(data);
        let port = sock.port();
        super::packet_inet_command(
            port,
            &mut sock.inner,
            port.caller_data().map(Pid::from_data),
            crate::drv::output_bytes(buf, len),
        );
    }

    // Port of inet_drv.c:14574 (packet_inet_ctl subtracts the magic).
    pub(super) extern "C" fn packet_inet_ctl(
        data: DrvData,
        cmd: c_uint,
        buf: *mut c_char,
        len: usize,
        rbuf: *mut *mut c_char,
        rsize: usize,
    ) -> isize {
        let sock = sock_of(data);
        let port = sock.port();
        let cmd = i64::from(cmd).wrapping_sub(inet_drv::MAGIC);
        let caller = Pid::from_data(port.caller());
        let reply = super::packet_inet_ctl(
            port,
            &mut sock.inner,
            caller,
            cmd,
            crate::drv::control_bytes(buf, len),
        );
        crate::drv::ctl_reply(&reply, rbuf, rsize)
    }

    // Port of inet_drv.c (packet_inet_drv_input → packet_inet_input).
    pub(super) extern "C" fn packet_inet_drv_input(data: DrvData, _event: *mut c_void) {
        let sock = sock_of(data);
        let port = sock.port();
        super::packet_inet_input(port, &mut sock.inner);
    }

    // Port of inet_drv.c (packet_inet_timeout).
    pub(super) extern "C" fn packet_inet_timeout(data: DrvData) {
        let sock = sock_of(data);
        let port = sock.port();
        super::packet_inet_timeout(port, &mut sock.inner);
    }

    // Port of inet_drv.c (inet_stop_select).
    pub(super) extern "C" fn inet_stop_select(event: *mut c_void, _reserved: *mut c_void) {
        inet_drv::inet_stop_select(crate::drv::event_fd(event));
    }
}

/// The port terminates: a waiting `recv` sees `{error, closed}`, then the socket closes.
// Port of erts/emulator/drivers/common/inet_drv.c (packet_inet_stop, inet_stop), OTP-29.1.1.
fn packet_inet_stop(port: &Port, inner: &mut Inner) {
    inet_drv::async_error_am_all(port, &mut inner.inet, "closed");
    // inet_stop
    inet_drv::erl_inet_close(port, &mut inner.inet);
}

/// The socket became writable: stop waiting for it, clear busy and answer the caller.
// Port of erts/emulator/drivers/common/inet_drv.c:15341 (packet_inet_drv_output), OTP-29.1.1.
fn packet_inet_drv_output(port: &Port, desc: &mut inet_drv::InetDescriptor) {
    inet_drv::sock_select(port, desc, FD_WRITE | inet_drv::FD_CLOSE, false);
    port.set_busy(false);
    inet_drv::inet_reply_ok(port, desc);
}

/// `packet_inet_command`: `init_caller` stores the caller and its tag in `desc->caller`,
/// then the datagram is sent and `inet_reply_ok` / `inet_reply_error` answer that caller.
// Port of erts/emulator/drivers/common/inet_drv.c:15037 (packet_inet_command), OTP-29.1.1.
fn packet_inet_command(port: &Port, inner: &mut Inner, caller: Option<Pid>, buf: &[u8]) {
    let Some(buf) = init_caller(&mut inner.inet, caller, buf) else {
        port.failure_posix(libc::EINVAL);
        return;
    };
    match send_command(inner, buf) {
        None => inet_drv::inet_reply_ok(port, &mut inner.inet),
        Some(xerror) => inet_drv::inet_reply_error_am(port, &mut inner.inet, xerror),
    };
}

// Port of erts/emulator/drivers/common/inet_drv.c:14564 (packet_inet_ctl), OTP-29.1.1.
fn packet_inet_ctl(
    port: &Port,
    inner: &mut Inner,
    caller: Pid,
    cmd: i64,
    data: &[u8],
) -> ControlBytes {
    match cmd {
        REQ_OPEN => open_socket(port, inner, data).into(),
        REQ_FDOPEN => fdopen_socket(port, inner, data).into(),
        REQ_CLOSE => {
            // Port of inet_drv.c:14701 (packet_inet_ctl CLOSE) and :5101 (erl_inet_close),
            // OTP-29.1.1: only the descriptor closes; a queued receive is answered by
            // `packet_inet_stop` (async_error_am_all).
            inet_drv::erl_inet_close(port, &mut inner.inet);
            ok_bytes(&[]).into()
        }
        REQ_CONNECT => connect_socket(inner, data).into(),
        PACKET_REQ_RECV => recv_req(port, inner, data).into(),
        _ => inet_drv::inet_ctl(port, inet_drv::DrvDesc::Udp(inner), caller, cmd, data),
    }
}

/// `INET_TYPE_*` of a `packet_inet` port: stream and datagram (no SCTP here).
fn packet_type(code: u8) -> Option<i32> {
    match code {
        inet_drv::INET_TYPE_STREAM => Some(libc::SOCK_STREAM),
        inet_drv::INET_TYPE_DGRAM => Some(libc::SOCK_DGRAM),
        _ => None,
    }
}

fn packet_family(code: u8) -> Option<i32> {
    match code {
        AF_INET_CODE => Some(libc::AF_INET),
        AF_INET6_CODE => Some(libc::AF_INET6),
        AF_LOCAL_CODE => Some(libc::AF_UNIX),
        _ => None,
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:14577 (packet_inet_ctl INET_REQ_OPEN),
// OTP-29.1.1.
fn open_socket(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    if data.len() != 3 {
        return err_bytes("einval");
    }
    let Some(af) = packet_family(data[0]) else {
        return err_bytes("eafnosupport");
    };
    let Some(ty) = packet_type(data[1]) else {
        return err_bytes("einval");
    };
    let protocol = match data[2] {
        PROTO_DEFAULT => 0,
        PROTO_UDP => libc::IPPROTO_UDP,
        _ => return err_bytes("eprotonosupport"),
    };
    let replen = inet_drv::inet_ctl_open(&mut inner.inet, af, ty, protocol);
    if replen[0] != inet_drv::INET_REP_ERROR && inner.inet.active != INET_PASSIVE {
        sock_select(port, &mut inner.inet, FD_READ, true);
    }
    replen
}

// Port of erts/emulator/drivers/common/inet_drv.c:14639 (packet_inet_ctl INET_REQ_FDOPEN),
// OTP-29.1.1.
fn fdopen_socket(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    if data.len() != 6 && data.len() != 10 {
        return err_bytes("einval");
    }
    let Some(af) = packet_family(data[0]) else {
        return err_bytes("eafnosupport");
    };
    let Some(ty) = packet_type(data[1]) else {
        return err_bytes("einval");
    };
    let s = i32::from_be_bytes([data[2], data[3], data[4], data[5]]);
    let bound = data.len() == 6 || i32::from_be_bytes([data[6], data[7], data[8], data[9]]) != 0;
    let replen = inet_drv::inet_ctl_fdopen(&mut inner.inet, af, ty, s, bound);
    if replen[0] != inet_drv::INET_REP_ERROR && inner.inet.active != INET_PASSIVE {
        sock_select(port, &mut inner.inet, FD_READ, true);
    }
    replen
}

/// `connect(desc->s, &disassoc_sa, disassoc_sa_size)`: dissolve the association of a
/// datagram socket. `disassoc_sa` is a zeroed `sockaddr` with family `AF_UNSPEC`, its size
/// `offsetof(struct sockaddr, sa_data)`.
// Port of erts/emulator/drivers/common/inet_drv.c:14484 (packet_inet_init, disassoc_sa),
// OTP-29.1.1.
fn disassociate(fd: RawFd) {
    // sys_memzero(&disassoc_sa); disassoc_sa.sa_family = AF_UNSPEC (0).
    let disassoc_sa = InetAddress::zeroed();
    let disassoc_sa_size = std::mem::offset_of!(libc::sockaddr, sa_data);
    crate::inet_drv_raw::sock_connect(fd, &disassoc_sa, disassoc_sa_size);
}

fn connect_socket(inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:14800-14841 (packet_inet_ctl INET_REQ_CONNECT, UDP), OTP-29.1.1:
    // UDP connect only sets the default peer locally, so it is synchronous.
    if !inet_drv::is_open(&inner.inet) || inner.inet.s.is_none() {
        return err_bytes("exbadport");
    }
    let fd = inner.inet.s.as_ref().unwrap().as_raw_fd();
    if data.is_empty() {
        disassociate(fd);
        inner.inet.state &= !inet_drv::INET_F_ACTIVE;
        return ok_bytes(&[]);
    }
    if data.len() < 6 {
        return err_bytes("einval");
    }
    // Ignore timeout.
    let mut buf = &data[4..];
    let len = match inet_set_faddress(inner.inet.sfamily, &mut inner.inet.remote, &mut buf) {
        Ok(len) => len,
        Err(xerror) => return err_bytes(xerror),
    };
    // Workaround for Linux's misbehaviour to not change the source address when connecting
    // a datagram socket to a new destination: dissolve the association first.
    #[cfg(target_os = "linux")]
    if inet_drv::is_connected(&inner.inet) {
        disassociate(fd);
    }
    if crate::inet_drv_raw::sock_connect(fd, &inner.inet.remote, len) < 0 {
        let err = last_errno();
        disassociate(fd);
        inner.inet.state &= !inet_drv::INET_F_ACTIVE;
        return err_bytes(errno_name(err));
    }
    inner.inet.state |= inet_drv::INET_F_ACTIVE;
    ok_bytes(&[])
}

fn recv_req(port: &Port, inner: &mut Inner, data: &[u8]) -> Vec<u8> {
    // Port of inet_drv.c:14968 (PACKET_REQ_RECV), OTP-29.1.1: enqueue the receive, then
    // `packet_inet_input` answers it with a datagram already there; otherwise the timer
    // (`driver_set_timer`, also for a zero timeout) bounds the wait.
    if !inet_drv::is_open(&inner.inet) {
        return err_bytes("exbadport");
    }
    if inner.inet.active != INET_PASSIVE || data.len() != 8 {
        return err_bytes("einval");
    }
    let timeout = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let Some(id) = inet_drv::enq_async(port, &mut inner.inet) else {
        return err_bytes("ealready");
    };
    if packet_inet_input(port, inner) == 0 && timeout != INFINITY {
        crate::port::io::driver_set_timer(port, u64::from(timeout));
    }
    ok_bytes(&id.to_be_bytes())
}

/// The UDP part of `packet_inet_command` after `init_caller`: the reply's error reason, `None`
/// for ok. The address prefix is ignored for connected sockets.
// Port of erts/emulator/drivers/common/inet_drv.c:15037 (packet_inet_command), OTP-29.1.1.
fn send_command(inner: &mut Inner, buf: &[u8]) -> Option<&'static str> {
    let desc = &mut inner.inet;
    if !inet_drv::is_open(desc) {
        return Some("einval");
    }
    // UDP socket. Even if it is connected, there is an address prefix here -- ignored for
    // connected sockets.
    let mut other = InetAddress::zeroed();
    let mut ptr = buf;
    let sz = match inet_set_faddress(desc.sfamily, &mut other, &mut ptr) {
        Ok(sz) => sz,
        Err(xerror) => return Some(xerror),
    };
    // Here comes ancillary data.
    if ptr.len() < 4 {
        return Some("einval");
    }
    let anc_len = u32::from_be_bytes(ptr[..4].try_into().unwrap()) as usize;
    let ptr = &ptr[4..];
    if ptr.len() < anc_len {
        return Some("einval");
    }
    let s = desc.s.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    // connected (ignore address)
    let other = (desc.state & inet_drv::INET_F_ACTIVE == 0).then_some((&other, sz));
    let code = if anc_len == 0 {
        // Empty ancillary data: "ptr" is the user data.
        inet_drv::inet_output_count(desc, ptr.len());
        match other {
            None => crate::inet_drv_raw::sock_send(s, ptr),
            Some((other, sz)) => crate::inet_drv_raw::sock_sendto(s, ptr, other, sz),
        }
    } else {
        let mut ancd = AncillaryData([0; SIZEOF_ANCILLARY_DATA]);
        let Some(controllen) = compile_ancillary_data(&mut ancd.0, &ptr[..anc_len]) else {
            return Some("einval");
        };
        let ptr = &ptr[anc_len..];
        inet_drv::inet_output_count(desc, ptr.len());
        let control = &ancd.0[..controllen];
        match other {
            None => crate::inet_drv_raw::sock_sendmsg(s, None, control, ptr),
            Some(name) => crate::inet_drv_raw::sock_sendmsg(s, Some(name), control, ptr),
        }
    };
    if code < 0 {
        return Some(errno_name(last_errno()));
    }
    None
}

/// `SIZEOF_ANCILLARY_DATA`: room for `(IP_TOS | IPV6_TCLASS) + IP_TTL`.
// Port of erts/emulator/drivers/common/inet_drv.c:3813 (SIZEOF_ANCILLARY_DATA), OTP-29.1.1.
const SIZEOF_ANCILLARY_DATA: usize = 2 * cmsg_space(std::mem::size_of::<i32>());

/// The `cmsg.ancd` union of `packet_inet_command`, aligned as its `cmsghdr`.
#[repr(C, align(8))]
struct AncillaryData([u8; SIZEOF_ANCILLARY_DATA]);

/// `compile_ancillary_data`: the `{tos | ttl | tclass, Value}` options of `ptr` as `cmsg`
/// headers in `control`; the control length, `None` for C's 1 (unknown or short option, or
/// more options than `control` has room for).
// Port of erts/emulator/drivers/common/inet_drv.c:3784 (compile_ancillary_data), OTP-29.1.1.
fn compile_ancillary_data(control: &mut [u8], mut ptr: &[u8]) -> Option<usize> {
    let space = cmsg_space(std::mem::size_of::<i32>());
    let mut controllen = 0;
    loop {
        if ptr.is_empty() {
            // End of options to compile.
            return Some(controllen);
        }
        if controllen + space > control.len() {
            // End of destination before end of options (CMSG_NXTHDR gave NULL).
            return None;
        }
        let code = ptr[0];
        ptr = &ptr[1..];
        let (level, opt) = match code {
            OPT_TOS => (libc::IPPROTO_IP, libc::IP_TOS),
            OPT_TTL => (libc::IPPROTO_IP, libc::IP_TTL),
            OPT_TCLASS => (libc::IPPROTO_IPV6, libc::IPV6_TCLASS),
            // Unknown socket option.
            _ => return None,
        };
        if ptr.len() < 4 {
            return None;
        }
        let val = i32::from_be_bytes(ptr[..4].try_into().unwrap());
        write_cmsg(
            &mut control[controllen..controllen + space],
            level,
            opt,
            val,
        );
        controllen += space;
        ptr = &ptr[4..];
    }
}

/// `BIN_REALLOC_MARGIN(x)`: 25%.
// Port of erts/emulator/drivers/common/inet_drv.c:1107 (BIN_REALLOC_MARGIN), OTP-29.1.1.
const fn bin_realloc_margin(x: usize) -> usize {
    x / 4
}

/// `INET_DELIVER_PORT`: `{deliver, port}`.
// Port of erts/emulator/drivers/common/inet_drv.c (INET_DELIVER_PORT), OTP-29.1.1.
const INET_DELIVER_PORT: i32 = 0;

/// Read up to `read_packets` datagrams, each into a buffer of the thread's buffer stack with
/// its formatted source address in front, and deliver them; a passive socket takes one.
/// Returns the number of packets delivered.
// Port of erts/emulator/drivers/common/inet_drv.c:15361 (packet_inet_input), OTP-29.1.1.
fn packet_inet_input(handle: &Port, inner: &mut Inner) -> i32 {
    let mut packet_count = inner.read_packets;
    let mut count = 0;
    let Some(fd) = inner.inet.s.as_ref().map(AsRawFd::as_raw_fd) else {
        return 0;
    };
    let bufsz = inner.inet.bufsz.max(0) as usize;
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
        let want_cmsg = inner.inet.recv_cmsgflags != 0;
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
                other = inner.inet.remote;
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
                if inner.inet.active == INET_PASSIVE {
                    inet_drv::async_error(handle, &mut inner.inet, err);
                    crate::port::io::driver_cancel_timer(handle);
                    sock_select(handle, &mut inner.inet, FD_READ, false);
                } else {
                    // This is for an active desc only.
                    packet_error_message(handle, err);
                }
                return count;
            }
            // Would block: a passive socket waits for the next datagram.
            if inner.inet.active == INET_PASSIVE {
                sock_select(handle, &mut inner.inet, FD_READ, true);
            }
            return count;
        }
        let n = n as usize;
        // Message received.
        inet_drv::inet_input_count(&mut inner.inet, n);
        i_ptr += n;
        let mut abuf = [0u8; 2 + 255];
        // erts ignores inet_get_address's result here: `len` is whatever it left.
        inet_get_address(&mut abuf, &other, &mut len);
        // The formatted address goes right before the data, so the two are contiguous from
        // `ptr`.
        let ptr = INET_ADDRESS_SIZE - len;
        i_buf
            .bytes_mut_unique()
            .expect("alloc_buffer hands out an unshared buffer")[ptr..INET_ADDRESS_SIZE]
            .copy_from_slice(&abuf[..len]);
        let nsz = i_ptr - ptr;
        // Shrink the binary when the datagram fills it poorly; a failed realloc keeps it.
        if (inner.inet.mode == inet_drv::INET_MODE_BINARY)
            && (inner.inet.hsz as usize) < nsz - len
            && nsz + bin_realloc_margin(bufsz) < i_bufsz
        {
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
        if inner.inet.active == INET_PASSIVE {
            // Passive mode reads one packet only.
            crate::port::io::driver_cancel_timer(handle);
            sock_select(handle, &mut inner.inet, FD_READ, false);
            return count;
        }
    }
    count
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
    if inner.inet.active == INET_PASSIVE {
        return inet_async_binary_data(handle, inner, hsz, (bin, offs, len), anc);
    }
    // INET_ACTIVE or INET_ONCE.
    if inner.inet.deliver == INET_DELIVER_PORT {
        let mode = (
            inner.inet.mode == inet_drv::INET_MODE_BINARY,
            inner.inet.hsz as usize,
        );
        inet_drv::inet_port_binary_data(handle, mode, bin, offs, len);
    } else {
        packet_binary_message(handle, inner, (bin, offs, len), anc);
    }
    // INET_CHECK_ACTIVE_TO_PASSIVE
    let desc = &mut inner.inet;
    if desc.active == inet_drv::INET_ONCE {
        desc.active = INET_PASSIVE;
    } else if desc.active == INET_MULTI && {
        desc.active_count -= 1;
        desc.active_count == 0
    } {
        desc.active = INET_PASSIVE;
        inet_drv::packet_passive_message(handle, &inner.inet);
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
    let hsz = (inner.inet.hsz as usize) + phsz;
    let Some(op) = inet_drv::deq_async(&mut inner.inet) else {
        return -1;
    };
    let buf = &bin.bytes()[offs..offs + len];
    let mut spec = inet_drv::Spec::new();
    spec.atom(inet_drv::am().inet_async)
        .port(handle.id())
        .int(i64::from(op.id))
        .atom(Term::atom(arinsal_term::atoms::OK));
    inet_drv::load_packet_data(
        &mut spec,
        buf,
        Some((bin, offs)),
        inner.inet.mode == inet_drv::INET_MODE_BINARY,
        hsz,
    );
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
        inner.inet.mode == inet_drv::INET_MODE_BINARY,
        inner.inet.hsz as usize,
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
    if inner.inet.active == INET_PASSIVE {
        inet_drv::async_error(handle, &mut inner.inet, err);
    }
    handle.failure_posix(err);
    -1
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

#[repr(C, align(8))]
struct Aligned([u8; 256]);

/// `CMSG_ALIGN`: Darwin aligns to 4 bytes, Linux to `sizeof(size_t)`.
pub(crate) const fn cmsg_align(len: usize) -> usize {
    const ALIGN: usize = if cfg!(target_os = "macos") {
        4
    } else {
        std::mem::size_of::<usize>()
    };
    len.div_ceil(ALIGN) * ALIGN
}

pub(crate) const fn cmsg_space(len: usize) -> usize {
    cmsg_align(std::mem::size_of::<libc::cmsghdr>()) + cmsg_align(len)
}

/// One `COMPILE_ANCILLARY_DATA_ITEM` of type `int` into `cmsg` (`CMSG_SPACE(sizeof(int))`
/// bytes, zeroed first): the header fields at their C offsets, then `CMSG_DATA`.
// Port of erts/emulator/drivers/common/inet_drv.c:3800 (COMPILE_ANCILLARY_DATA_ITEM),
// OTP-29.1.1.
fn write_cmsg(cmsg: &mut [u8], level: i32, opt: i32, val: i32) {
    use std::mem::{offset_of, size_of};
    fn put(dst: &mut [u8], off: usize, bytes: &[u8]) {
        dst[off..off + bytes.len()].copy_from_slice(bytes);
    }
    cmsg.fill(0);
    let hdr = cmsg_align(size_of::<libc::cmsghdr>());
    let cmsg_len = libc::cmsghdr {
        cmsg_len: (hdr + size_of::<i32>()) as _,
        cmsg_level: level,
        cmsg_type: opt,
    }
    .cmsg_len;
    put(
        cmsg,
        offset_of!(libc::cmsghdr, cmsg_len),
        &cmsg_len.to_ne_bytes(),
    );
    put(
        cmsg,
        offset_of!(libc::cmsghdr, cmsg_level),
        &level.to_ne_bytes(),
    );
    put(
        cmsg,
        offset_of!(libc::cmsghdr, cmsg_type),
        &opt.to_ne_bytes(),
    );
    put(cmsg, hdr, &val.to_ne_bytes());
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

/// The `udp_descriptor` that `udp_inet_start` allocates as the port's `drv_data`.
pub(crate) struct Sock {
    /// `desc->inet.port`.
    port: crate::drv::DrvPortPtr,
    inner: Inner,
}

impl Sock {
    fn new(port: crate::drv::DrvPortPtr) -> Self {
        Self {
            port,
            inner: Inner::default(),
        }
    }

    /// `desc->inet.port`, from a callback of this descriptor's port.
    fn port<'a>(&self) -> &'a Port {
        crate::drv::drvport2port(self.port)
    }
}

/// `INET_PACKET_POLL`: the default `read_packets`.
// Port of erts/emulator/drivers/common/inet_drv.c:1072, OTP-29.1.1.
const INET_PACKET_POLL: i32 = 5;
/// `udp_descriptor`: `inet` plus the UDP fields.
// Port of erts/emulator/drivers/common/inet_drv.c:1534 (udp_descriptor), OTP-29.1.1.
pub(crate) struct Inner {
    /// `inet`: the common data structure.
    pub(crate) inet: inet_drv::InetDescriptor,
    /// `read_packets`: the number of packets to read per invocation.
    pub(crate) read_packets: i32,
}

impl Default for Inner {
    // Port of erts/emulator/drivers/common/inet_drv.c:14496 (packet_inet_start), OTP-29.1.1.
    fn default() -> Self {
        Self {
            inet: inet_drv::InetDescriptor::inet_start(libc::IPPROTO_UDP),
            read_packets: INET_PACKET_POLL,
        }
    }
}

/// `FD_READ`: the read event of `sock_select` (`ERL_DRV_READ`).
// Port of erts/emulator/drivers/common/inet_drv.c:627 (FD_READ), OTP-29.1.1.
const FD_READ: i32 = crate::drv::SELECT_READ;
/// `FD_WRITE` (`ERL_DRV_WRITE`).
// Port of erts/emulator/drivers/common/inet_drv.c:628 (FD_WRITE), OTP-29.1.1.
const FD_WRITE: i32 = crate::drv::SELECT_WRITE;

/// The receive timer ran out: the queued receive gets `{error, timeout}`.
// Port of erts/emulator/drivers/common/inet_drv.c:15013 (packet_inet_timeout), OTP-29.1.1.
fn packet_inet_timeout(port: &Port, inner: &mut Inner) {
    sock_select(port, &mut inner.inet, FD_READ, false);
    inet_drv::async_error_am(port, &mut inner.inet, "timeout");
}
