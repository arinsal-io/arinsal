//! Listen, connect and accept on a `tcp_inet` socket, the ownership copy of an accepted socket
//! and the pending-connect poll.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_ctl listen/connect/accept,
//! tcp_inet_copy, tcp_inet_process_exit), OTP-29.1.1.

use super::async_ops::{
    async_error, async_ok, async_ok_port, deq_async, enq_async, enq_async_w_tmo, enq_multi_op,
    enq_old_multi_op, remove_multi_op,
};
use super::close::{FD_ACCEPT, FD_CLOSE, FD_CONNECT, FD_READ, sock_select};
use super::codes::{
    INET_MULTI, INET_ONCE, INET_PASSIVE, INET_STATE_ACCEPTING, INET_STATE_CLOSED,
    INET_STATE_CONNECTED, INET_STATE_CONNECTING, INET_STATE_LISTENING, INET_STATE_MULTI_ACCEPTING,
    INET_STATE_OPEN, INFINITY, REQ_ACCEPT, REQ_CONNECT, TCP_ADDF_LINGER_ZERO,
    TCP_ADDF_NO_READ_AHEAD, TCP_ADDF_SHOW_ECONNRESET,
};
use super::deliver::packet_passive_message;
use super::descriptor::{
    SockFd, TcpDescriptor, is_connected, is_connecting, is_open, prep_tcp_inet_start,
};
use super::driver::sock_of;
use super::inet_ctl::{InetAddress, inet_set_faddress};
use super::raw::{self, InetAsyncTmo, set_nonblock};
use super::reply::{INET_REP_OK, ctl_error, ctl_reply, ctl_reply_ok, ctl_xerror};
use super::socket::{INET_ERRNO_SYSTEM_LIMIT, last_errno};
use super::timers::{add_multi_timer, remove_multi_timer, tcp_inet_multi_timeout};
use crate::Pid;
use crate::drv::{DrvData, ErlDrvMonitor, Port};
use std::ffi::c_char;
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr;

pub(super) fn listen_socket(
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

pub(super) fn connect_socket(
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
pub(super) fn accept_socket(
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
                    (REQ_ACCEPT as i32, 0),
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
pub(super) fn tcp_inet_process_exit(
    handle: Port,
    inner: &mut TcpDescriptor,
    monitor: &ErlDrvMonitor,
) {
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
pub(super) fn sock_accept(inner: &TcpDescriptor) -> Result<(OwnedFd, InetAddress), i32> {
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
pub(super) fn tcp_inet_copy(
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

pub(super) fn note_active(handle: Port, inner: &mut TcpDescriptor) {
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

/// Finish a non-blocking connect once the poll set reports the socket writable.
///
/// Port of inet_drv.c:14242-14287 (`tcp_inet_output` while `INET_STATE_CONNECTING`),
/// OTP-29.1.1: drop the write selection, cancel the connect timer and read `SO_ERROR`;
/// the queued connect op gets the result.
pub(super) fn poll_connect(port: Port, inner: &mut TcpDescriptor) {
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
