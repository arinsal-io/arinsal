//! Closing a descriptor: `tcp_inet_stop`, the socket's select registration, the fd close and the
//! closed messages.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_stop, tcp_desc_close, erl_inet_close,
//! sock_select), OTP-29.1.1.

use super::async_ops::{
    async_error_am, async_error_am_all, demonitor_op, deq_multi_op, send_async_error,
};
use super::buffer::tcp_clear_input;
use super::codes::{
    INET_F_OPEN, INET_STATE_ACCEPTING, INET_STATE_CLOSED, INET_STATE_CONNECTED,
    INET_STATE_CONNECTING, INET_STATE_LISTENING, INET_STATE_MULTI_ACCEPTING, TCP_ADDF_CLOSE_SENT,
    TCP_ADDF_LINGER_ZERO, TCP_ADDF_SENDFILE,
};
use super::descriptor::{InetDescriptor, SockFd, TcpDescriptor, inet_ignored};
use super::driver::am;
use super::raw;
use super::spec::{Spec, erl_drv_output_term};
use super::subscribe::{free_subscribers, send_empty_out_q_msgs};
use super::timers::clean_multi_timers;
use crate::drv::Port;
use std::os::fd::{AsRawFd, RawFd};

/// The port terminates: waiting operations fail with `closed`, input is dropped, a sendfile's
/// dup'ed descriptor closes and the socket closes. The output queue is already empty or
/// discarded (the port waited in `ERTS_PORT_SFLG_CLOSING`, `tcp_inet_flush`).
// Port of erts/emulator/drivers/common/inet_drv.c:11895 (tcp_inet_stop) and :10847
// (inet_stop, erl_inet_close), OTP-29.1.1.
pub(super) fn tcp_inet_stop(handle: Port, inner: &mut TcpDescriptor) {
    tcp_close_check(handle, inner);
    tcp_clear_input(inner);
    // TCP_ADDF_SENDFILE: close the dup'ed file descriptor.
    if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 {
        inner.tcp_add_flags &= !TCP_ADDF_SENDFILE;
        drop(inner.sendfile.dup_file_fd.take());
    }
    inet_stop(handle, &mut inner.inet);
}

/// The port is closing with output queued: discard the queue unless it is being written
/// (FD_WRITE selected), `{linger, {true, 0}}` is set or a sendfile is in progress.
// Port of erts/emulator/drivers/common/inet_drv.c:12708 (tcp_inet_flush), OTP-29.1.1.
pub(super) fn tcp_inet_flush(handle: Port, inner: &mut TcpDescriptor) {
    // Discard send queue to avoid hanging port (OTP-7615).
    let discard_output = inner.inet.event_mask & libc::c_long::from(FD_WRITE) == 0
        || inner.tcp_add_flags & (TCP_ADDF_LINGER_ZERO | TCP_ADDF_SENDFILE) != 0;
    if discard_output {
        tcp_clear_output(handle, inner);
    }
}

/// Fail the operations waiting on a socket that closes: the accepts of a listening socket,
/// a connect, or every queued operation of a connected one.
// Port of erts/emulator/drivers/common/inet_drv.c:11859 (tcp_close_check), OTP-29.1.1.
pub(super) fn tcp_close_check(handle: Port, inner: &mut TcpDescriptor) {
    // XXX:PaN - multiple clients to handle!
    let state = inner.inet.state;
    if state == INET_STATE_ACCEPTING {
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
        inner.inet.state = INET_STATE_LISTENING;
        if let Some(this_op) = inner.inet.async_op() {
            demonitor_op(handle, this_op);
        }
        async_error_am(handle, &mut inner.inet, "closed");
    } else if state == INET_STATE_MULTI_ACCEPTING {
        sock_select(handle, &mut inner.inet, FD_ACCEPT, false);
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

/// `inet_emergency_close`: close the socket of any (UDP or TCP) descriptor before a crash
/// dump, without deselecting it.
// Port of erts/emulator/drivers/common/inet_drv.c:10862 (inet_emergency_close), OTP-29.1.1.
pub(crate) fn inet_emergency_close(desc: &InetDescriptor) {
    if desc.s.as_raw_fd() != -1 {
        raw::sock_close(desc.s.as_raw_fd());
    }
}

/// `inet_stop_select`: check_io released the socket (or it was never selected, or it is
/// ignored by this driver): close it.
// Port of erts/emulator/drivers/common/inet_drv.c:4625 (inet_stop_select), OTP-29.1.1.
pub(crate) fn inet_stop_select(event: RawFd) {
    raw::sock_close(event);
}

/// `{tcp_closed, S}`, once (`TCP_ADDF_CLOSE_SENT`).
// Port of erts/emulator/drivers/common/inet_drv.c:4058 (tcp_closed_message), OTP-29.1.1.
pub(super) fn tcp_closed_message(handle: Port, inner: &mut TcpDescriptor) {
    if inner.tcp_add_flags & TCP_ADDF_CLOSE_SENT == 0 {
        inner.tcp_add_flags |= TCP_ADDF_CLOSE_SENT;
        let mut spec = Spec::<6>::new();
        spec.atom(am().tcp_closed).port(handle.id()).tuple(2);
        erl_drv_output_term(handle, &spec);
    }
}

/// `tcp_clear_output`: the output queue is dropped and its empty-queue subscribers told.
// Port of erts/emulator/drivers/common/inet_drv.c:11718 (tcp_clear_output), OTP-29.1.1.
pub(super) fn tcp_clear_output(handle: Port, inner: &mut TcpDescriptor) {
    handle.driver_deq(handle.driver_sizeq());
    send_empty_out_q_msgs(handle, inner);
}

/// `tcp_desc_close`: input and output dropped, the socket closed (`erl_inet_close`).
// Port of erts/emulator/drivers/common/inet_drv.c (tcp_desc_close, erl_inet_close),
// OTP-29.1.1.
pub(super) fn tcp_desc_close(handle: Port, inner: &mut TcpDescriptor) {
    tcp_clear_input(inner);
    tcp_clear_output(handle, inner);
    erl_inet_close(handle, &mut inner.inet);
}

/// `desc_close_read`: stop selecting for input; the socket stays connected for sending.
// Port of erts/emulator/drivers/common/inet_drv.c:5083 (desc_close_read), OTP-29.1.1.
pub(super) fn desc_close_read(handle: Port, inner: &mut TcpDescriptor) {
    if inner.inet.s.as_raw_fd() != -1 {
        sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:627-631 (the unix FD_* event bits),
// OTP-29.1.1.
pub(super) const FD_READ: i32 = crate::drv::SELECT_READ;
pub(super) const FD_WRITE: i32 = crate::drv::SELECT_WRITE;
pub(crate) const FD_CLOSE: i32 = 0;
pub(super) const FD_CONNECT: i32 = crate::drv::SELECT_WRITE;
pub(super) const FD_ACCEPT: i32 = crate::drv::SELECT_READ;

/// Turn `flags` on or off in `desc->event_mask` and in the poll set.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:670-680 (`sock_select` and
/// `inet_driver_select`), OTP-29.1.1: `ERL_DRV_USE` only when turning events on. A closed
/// socket (`desc->event` is gone) only updates the mask.
pub(crate) fn sock_select(port: Port, desc: &mut InetDescriptor, flags: i32, on: bool) {
    if on {
        desc.event_mask |= libc::c_long::from(flags);
    } else {
        desc.event_mask &= !libc::c_long::from(flags);
    }
    if desc.event == -1 {
        return;
    }
    // inet_driver_select: ERL_DRV_USE when turning events on.
    let mode = if on {
        flags | crate::drv::SELECT_USE
    } else {
        flags
    };
    crate::drv::driver_select(port, desc.event as RawFd, mode, on);
}

/// Close the socket: deselect it with `ERL_DRV_USE` (the stop_select callback closes it),
/// or for an ignored fd (no longer selected by this driver) `inet_stop_select` at once, and
/// mark the descriptor disconnected.
// Port of erts/emulator/drivers/common/inet_drv.c:5053 (desc_close), OTP-29.1.1.
pub(super) fn desc_close(port: Port, desc: &mut InetDescriptor) {
    if desc.s.as_raw_fd() != -1 {
        // We should close the fd here, but the other driver might still be selecting on it.
        if !inet_ignored(desc) {
            crate::drv::driver_select(port, desc.event as RawFd, crate::drv::SELECT_USE, false);
        } else {
            inet_stop_select(desc.event as RawFd);
        }
        // closed by the stop_select callback
        desc.event = -1;
        desc.s = SockFd { fd: -1 };
        desc.event_mask = 0;
        // Mark as disconnected in case the socket is left lingering due to
        // {exit_on_close, false}.
        desc.state &= !INET_STATE_CONNECTED;
    }
}

/// Close the socket of a descriptor; a prebound one is only deselected, never closed.
// Port of erts/emulator/drivers/common/inet_drv.c:5101 (erl_inet_close), OTP-29.1.1.
pub(crate) fn erl_inet_close(port: Port, desc: &mut InetDescriptor) {
    // free_subscribers
    free_subscribers(&mut desc.empty_out_q_subs);
    if desc.prebound == 0 && desc.state & INET_F_OPEN != 0 {
        desc_close(port, desc);
        desc.state = INET_STATE_CLOSED;
    } else if desc.prebound != 0 && desc.s.as_raw_fd() != -1 {
        sock_select(
            port,
            desc,
            FD_READ | FD_WRITE | FD_CLOSE | crate::drv::SELECT_USE_NO_CALLBACK,
            false,
        );
        desc.event_mask = 0;
    }
}

/// Release common descriptor resources before the protocol callback frees its allocation.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_stop), OTP-29.1.1.
pub(crate) fn inet_stop(port: Port, desc: &mut InetDescriptor) {
    erl_inet_close(port, desc);
    #[cfg(target_os = "linux")]
    if !desc.netns.is_null() {
        crate::drv::binary::free(desc.netns.cast());
    }
}
