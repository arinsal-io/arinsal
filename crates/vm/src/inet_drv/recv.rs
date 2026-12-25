//! Receiving on a `tcp_inet` socket: the input callback, `tcp_recv`, the receive requests and the
//! closed and error paths.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_input, tcp_recv, tcp_recv_closed,
//! tcp_recv_error), OTP-29.1.1.

use super::async_ops::{
    async_error, async_error_am, async_error_am_all, async_ok_port, demonitor_op, deq_multi_op,
    enq_async_w_tmo, send_async_error, send_async_ok_port,
};
use super::buffer::{
    packet_header_length, tcp_clear_input, tcp_expand_buffer, tcp_push_buffer, tcp_remain,
};
use super::close::{
    FD_ACCEPT, FD_CLOSE, FD_READ, desc_close_read, sock_select, tcp_clear_output,
    tcp_closed_message, tcp_desc_close,
};
use super::codes::{
    INET_F_BUSY, INET_IGNORE_READ, INET_PASSIVE, INET_STATE_ACCEPTING, INET_STATE_CONNECTED,
    INET_STATE_LISTENING, INET_STATE_MULTI_ACCEPTING, INFINITY, TCP_ADDF_DELAYED_CLOSE_RECV,
    TCP_ADDF_DELAYED_CLOSE_SEND, TCP_ADDF_DELAYED_ECONNRESET, TCP_ADDF_SENDFILE,
    TCP_ADDF_SHOW_ECONNRESET, TCP_MAX_PACKET, TCP_REQ_RECV,
};
use super::connect::{sock_accept, tcp_inet_copy};
use super::deliver::{tcp_deliver, tcp_error_message};
use super::descriptor::{TcpDescriptor, inet_ignored, is_busy, is_connected};
use super::driver::sock_of;
use super::raw::{alloc_buffer, set_nonblock};
use super::reply::{
    INET_REP_OK, ctl_error, ctl_reply, ctl_reply_ok, ctl_xerror, inet_reply_error_am,
};
use super::send::cancel_send_timer;
use super::sendfile::tcp_sendfile_aborted;
use super::socket::errno_str;
use super::timers::{
    add_multi_timer, cancel_multi_timer, clean_multi_timers, remove_multi_timer,
    tcp_inet_recv_timeout,
};
use crate::drv::Port;
use arinsal_term::Term;
use std::ffi::c_char;
use std::os::fd::AsRawFd;

/// `TCP_REQ_RECV`: `enq_async`, then `tcp_recv` (`tcp_inet_recv`).
pub(super) fn recv_req(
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
    let req = (TCP_REQ_RECV as i32, length);
    let Some(id) = enq_async_w_tmo(handle, &mut inner.inet, req, INFINITY, None) else {
        return ctl_error(libc::EALREADY, rbuf, rsize);
    };
    tcp_inet_recv(handle, inner, length as usize, timeout);
    ctl_reply(INET_REP_OK, &id.to_be_bytes(), rbuf, rsize)
}

/// The socket is readable: accept for the waiting acceptor(s) of a listening socket, else
/// `tcp_recv(desc, 0)` on a connected one.
// Port of erts/emulator/drivers/common/inet_drv.c:13461 (tcp_inet_input), OTP-29.1.1.
pub(super) fn tcp_inet_input(handle: Port, inner: &mut TcpDescriptor) -> i32 {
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
            // The length asked for goes with the receive, as in tcp_inet_recv_timeout. In erts
            // it stays: the next receive then waits for that many bytes.
            inner.i_remain = 0;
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

/// The socket became passive with a receive still in the queue: start that receive again. It
/// keeps its timer, and waits for input unless the data is there.
///
/// Beyond erts: inet_drv.c assumes that no receive is queued on an active socket. It stops
/// reading and drops the timer, so the receive is never answered.
#[cold]
pub(super) fn tcp_restart_recv(handle: Port, inner: &mut TcpDescriptor) {
    let Some(op) = inner.inet.async_op() else {
        return;
    };
    // Only a raw receive has a length; the packet type may have changed since.
    let length = if inner.inet.htype == 0 { op.length } else { 0 };
    if inet_ignored(&inner.inet) {
        inner.inet.flags |= INET_IGNORE_READ;
    } else if tcp_recv(handle, inner, length as usize) == 0 {
        sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, true);
    }
}

/// `TCP_REQ_UNRECV`: the data goes back in front of the input, and an active socket gets the
/// packets it completes.
// Port of erts/emulator/drivers/common/inet_drv.c:12327 (TCP_REQ_UNRECV), OTP-29.1.1.
pub(super) fn unrecv_req(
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
pub(super) fn tcp_recv(handle: Port, inner: &mut TcpDescriptor, request_len: usize) -> i32 {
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
            // Beyond erts: a receive queued before the socket became active is answered too.
            cancel_multi_timer(handle, inner, tcp_inet_recv_timeout);
            async_error_am_all(handle, &mut inner.inet, "closed");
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
            // Beyond erts: a receive queued before the socket became active is answered too.
            cancel_multi_timer(handle, inner, tcp_inet_recv_timeout);
            async_error_am_all(handle, &mut inner.inet, &errno_str(err));
        }
    }
    -1
}
