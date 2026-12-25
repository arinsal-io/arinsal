//! The port timer and the multi-timers of a `tcp_inet` descriptor.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_timeout, add_multi_timer,
//! fire_multi_timers), OTP-29.1.1.

use super::async_ops::{async_error_am, demonitor_op, remove_multi_op, send_async_error};
use super::close::{
    FD_ACCEPT, FD_CLOSE, FD_READ, sock_select, tcp_close_check, tcp_closed_message, tcp_desc_close,
};
use super::codes::{
    INET_F_BUSY, INET_F_MULTI_CLIENT, INET_PASSIVE, INET_STATE_ACCEPTING, INET_STATE_CONNECTED,
    INET_STATE_CONNECTING, INET_STATE_LISTENING,
};
use super::descriptor::TcpDescriptor;
use super::reply::inet_reply_error_am;
use super::send::tcp_inet_drv_output;
use crate::Pid;
use crate::drv::Port;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use arinsal_term::Term;
use std::ptr;

/// The port timer expired: by the descriptor's state, the due multi-timers
/// (`fire_multi_timers`), or the connect or single accept timer.
///
/// Port of erts/emulator/drivers/common/inet_drv.c:12547 (tcp_inet_timeout), OTP-29.1.1.
pub(super) fn tcp_inet_timeout(handle: Port, inner: &mut TcpDescriptor) {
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
    pub(super) when: i64,
    /// The waiting process, `am_undefined` for the receive, send and delay timers.
    pub(super) caller: Term,
    pub(super) timeout_function: MultiTimerFunction,
    pub(super) next: *mut MultiTimerData,
    pub(super) prev: *mut MultiTimerData,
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
pub(super) fn clean_multi_timers(port: Port, inner: &mut TcpDescriptor) {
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
pub(super) fn remove_multi_timer(
    port: Port,
    inner: &mut TcpDescriptor,
    timer: *mut MultiTimerData,
) {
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
pub(super) fn cancel_multi_timer(
    port: Port,
    inner: &mut TcpDescriptor,
    timeout_fun: MultiTimerFunction,
) {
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
pub(super) fn add_multi_timer(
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
pub(super) fn tcp_inet_multi_timeout(handle: Port, inner: &mut TcpDescriptor, caller: Term) -> i32 {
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
/// `{error, timeout}`. Beyond erts: a socket that became active meanwhile goes on reading.
// Port of erts/emulator/drivers/common/inet_drv.c:11941 (tcp_inet_recv_timeout), OTP-29.1.1.
pub(super) fn tcp_inet_recv_timeout(handle: Port, inner: &mut TcpDescriptor, _caller: Term) -> i32 {
    if inner.inet.active == INET_PASSIVE {
        sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
        inner.i_remain = 0;
    }
    async_error_am(handle, &mut inner.inet, "timeout");
    1
}

/// The busy sender's timer fired: it gets `{error, timeout}`; with `send_timeout_close` the
/// socket closes. -1 when the port exited (the descriptor is gone).
// Port of erts/emulator/drivers/common/inet_drv.c:12458 (tcp_inet_send_timeout), OTP-29.1.1.
pub(super) fn tcp_inet_send_timeout(handle: Port, inner: &mut TcpDescriptor, _caller: Term) -> i32 {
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
    // Beyond erts: a queued receive is answered, as by tcp_send_or_shutdown_error.
    tcp_close_check(handle, inner);
    tcp_desc_close(handle, inner);
    1
}

// Port of erts/emulator/drivers/common/inet_drv.c:13727 (tcp_inet_delay_send), OTP-29.1.1.
pub(super) fn tcp_inet_delay_send(handle: Port, inner: &mut TcpDescriptor, _caller: Term) -> i32 {
    tcp_inet_drv_output(handle, inner)
}
