//! Sending on a `tcp_inet` socket: `tcp_inet_command`, `tcp_send`, the busy and delayed-send
//! handling, the output callback and the shutdown requests.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_command, tcp_send, tcp_sendv,
//! tcp_inet_output, tcp_shutdown_error), OTP-29.1.1.

use super::async_ops::{CallerRef, init_caller, init_caller_iov};
use super::close::{
    FD_CLOSE, FD_CONNECT, FD_WRITE, sock_select, tcp_close_check, tcp_closed_message,
    tcp_desc_close,
};
use super::codes::{
    INET_F_BUSY, INET_IGNORE_WRITE, INET_PASSIVE, INET_STATE_CONNECTING, INFINITY,
    TCP_ADDF_DELAY_SEND, TCP_ADDF_DELAYED_CLOSE_RECV, TCP_ADDF_DELAYED_CLOSE_SEND,
    TCP_ADDF_DELAYED_ECONNRESET, TCP_ADDF_PENDING_SHUT_RDWR, TCP_ADDF_PENDING_SHUT_WR,
    TCP_ADDF_PENDING_SHUTDOWN, TCP_ADDF_SENDFILE, TCP_ADDF_SHOW_ECONNRESET,
    TCP_ADDF_SHUTDOWN_WR_DONE,
};
use super::connect::poll_connect;
use super::deliver::tcp_error_message;
use super::descriptor::{TcpDescriptor, inet_ignored, inet_output_count, is_busy, is_connected};
use super::driver::sock_of;
use super::raw::{self, sock_sendv};
use super::reply::{ctl_error, ctl_reply_ok, inet_reply_error, inet_reply_error_am, inet_reply_ok};
use super::sendfile::tcp_inet_sendfile;
use super::socket::last_errno;
use super::subscribe::send_empty_out_q_msgs;
use super::timers::{
    add_multi_timer, cancel_multi_timer, tcp_inet_delay_send, tcp_inet_send_timeout,
};
use crate::Pid;
use crate::drv::{ErlIOVec, Port};
use arinsal_term::Term;
use arinsal_thr_progress::InitOnceStatic;
use std::ffi::c_char;
use std::os::fd::{AsFd, AsRawFd};

/// The `output` entry: the caller tag prefix, then one packet sent with `tcp_send`.
/// Normal sockets use `tcp_inet_commandv`; distribution still uses this one.
// Port of erts/emulator/drivers/common/inet_drv.c:12629 (tcp_inet_command), OTP-29.1.1.
pub(super) fn tcp_inet_command(
    handle: Port,
    inner: &mut TcpDescriptor,
    caller: Option<Pid>,
    buf: &[u8],
) {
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
pub(super) fn tcp_inet_commandv(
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
pub(super) fn cancel_send_timer(port: Port, inner: &mut TcpDescriptor) {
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
pub(super) fn tcp_send_error(handle: Port, inner: &mut TcpDescriptor, err: i32) -> i32 {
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
            // Beyond erts: a receive queued before the socket became active is answered too.
            tcp_close_check(handle, inner);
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

pub(super) fn shutdown_sock(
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
pub(super) fn tcp_shutdown_async(handle: Port, inner: &mut TcpDescriptor) {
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

/// `MAX_VSIZE`: the most entries one `sock_sendv` passes.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:1319-1321 and :4532-4537
/// (`iov_max = sysconf(_SC_IOV_MAX)`, POSIX minimum 16), OTP-29.1.1.
fn max_vsize() -> usize {
    *IOV_MAX.get()
}

// Port of erts/emulator/drivers/common/inet_drv.c (static int iov_max), OTP-29.1.1.
pub(super) static IOV_MAX: InitOnceStatic<usize> = InitOnceStatic::new();

/// The queue dropped to the low watermark: a busy sender is released and gets `ok`.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14350-14360 (tcp_inet_output) and
/// :14006-14021 (tcp_sendfile_completed), OTP-29.1.1.
pub(super) fn release_unbusy(handle: Port, inner: &mut TcpDescriptor, queued: usize) {
    if is_busy(&inner.inet) && queued <= inner.low.max(0) as usize {
        inner.inet.state &= !INET_F_BUSY;
        handle.set_busy_port(false);
        // If we have a timer then cancel it, and send ok to the client.
        cancel_send_timer(handle, inner);
        inet_reply_ok(handle, &mut inner.inet);
    }
}

/// The socket is writable: a pending connect completes, else queued output is sent.
// Port of erts/emulator/drivers/common/inet_drv.c:14242 (tcp_inet_output), OTP-29.1.1.
pub(super) fn tcp_inet_drv_output(handle: Port, inner: &mut TcpDescriptor) -> i32 {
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
            // A delayed send runs the output from its timer without a select, so select to get
            // into the right state. Unlike erts, which asks for the `delay_send` option here: it
            // may have been turned off since the send, and nothing would write the queue then.
            Err(_) => {
                if inner.inet.event_mask & libc::c_long::from(FD_WRITE) == 0 {
                    sock_select(handle, &mut inner.inet, FD_WRITE, true);
                }
                return 0;
            }
        };
        let queued = handle.driver_deq(n);
        release_unbusy(handle, inner, queued);
    }
}
