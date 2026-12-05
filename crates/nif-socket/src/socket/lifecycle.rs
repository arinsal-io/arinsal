//! Closing a socket, the process monitors of a socket and `nif_cancel`.
//!
//! `nif_close` only prepares the close: the requestors are told, the select state is
//! stopped and the caller becomes the closer. The descriptor itself is closed by
//! `nif_finalize_close`, by the stop callback when the close had to wait for the select
//! machinery, or by the down handler when the closing or controlling process died.

use super::esock_descriptor::PATTERN_DTOR;
use super::*;

/// `essio_close`.
pub(super) fn close(env: Env, value: &O) -> Result<O, Fail> {
    let h = handle(value)?;
    let mut st = h.lock_both();
    if !state_bits::is_open(st.read_state()) {
        return Ok(error("closed"));
    }
    let Some(me) = self_pid(env) else {
        return Err(Fail::BADARG);
    };
    st.set_closer(Some(&me));
    if st.ctrl_pid().as_ref() != Some(&me) {
        st.set_closer_mon(monitor_process(env, &h, &me));
    }
    st.or_read_state(state_bits::CLOSING);
    st.or_write_state(state_bits::CLOSING);
    let fd = st.sock();
    if do_stop(env, &h, fd, &mut st) {
        let close_ref = new_close_ref();
        st.set_close_ref(Some(&close_ref));
        Ok(ok(close_ref))
    } else {
        Ok(atom("ok"))
    }
}

fn new_close_ref() -> O {
    let id = NEXT_CLOSE_REF.fetch_add(1, Ordering::Relaxed);
    O::Ref {
        node: "nonode@nohost".into(),
        creation: 0,
        ids: vec![MAGIC ^ 1, id as u32, (id >> 32) as u32],
    }
}

fn is_selected(st: &State) -> bool {
    (st.read_state() | st.write_state()) & state_bits::SELECTED != 0
}

/// `esock_stop_handle_current`: the current requestor never gets a select message, so
/// it is told that the socket is gone.
fn stop_handle_current(env: Env, h: &Sock, requestor: &Requestor) {
    demonitor_process(env, h, &requestor.pid, requestor.mon);
    send_abort_msg(env, h, requestor, &atom("closed"));
}

/// `esock_inform_waiting_procs`.
fn inform_waiting_procs(env: Env, h: &Sock, st: &mut State, kind: Kind, reason: &O) {
    for requestor in st.drain_queue(kind) {
        send_abort_msg(env, h, &requestor, reason);
        demonitor_process(env, h, &requestor.pid, requestor.mon);
    }
}

/// `do_stop`: prepare for close and return whether the stop callback is scheduled.
fn do_stop(env: Env, h: &Sock, fd: Option<i32>, st: &mut State) -> bool {
    let mut scheduled = false;
    let mut sres = 0;
    if is_selected(st)
        && let Some(fd) = fd
    {
        sres = select_stop(env, h, fd).max(0);
        scheduled = sres & crate::SELECT_STOP_CALLED == 0;
    }
    let closed = atom("closed");
    let write_cancelled = sres & crate::SELECT_WRITE_CANCELLED != 0;
    let read_cancelled = sres & crate::SELECT_READ_CANCELLED != 0;
    if let Some(writer) = st.take_current(Kind::Writer) {
        if write_cancelled {
            stop_handle_current(env, h, &writer);
        }
        inform_waiting_procs(env, h, st, Kind::Writer, &closed);
    }
    if let Some(connector) = st.take_connector()
        && write_cancelled
    {
        stop_handle_current(env, h, &connector);
    }
    if let Some(reader) = st.take_current(Kind::Reader) {
        if read_cancelled {
            stop_handle_current(env, h, &reader);
        }
        inform_waiting_procs(env, h, st, Kind::Reader, &closed);
    }
    if let Some(acceptor) = st.take_current(Kind::Acceptor) {
        if read_cancelled {
            stop_handle_current(env, h, &acceptor);
        }
        inform_waiting_procs(env, h, st, Kind::Acceptor, &closed);
    }
    scheduled
}

/// `esock_close_socket` up to the descriptor close: the states and the counters.
fn mark_closed(h: &Handle, st: &mut State) {
    st.or_read_state(state_bits::CLOSED);
    st.or_write_state(state_bits::CLOSED);
    totals().update(h.domain, h.type_, h.protocol, false);
    st.clear_meta();
}

/// The descriptor close of `esock_close_socket`, and the registry `del` message.
/// `registered` is `descP->useReg` read under the mutex the caller already holds.
fn close_socket_fd(
    env: Env,
    h: &Sock,
    fd: Option<i32>,
    sendfile: Option<i32>,
    registered: bool,
) -> i32 {
    let err = fd.map_or(0, raw::close_socket);
    if let Some(sendfile) = sendfile {
        raw::close_fd(sendfile);
    }
    if registered {
        send_reg_msg(env, "del", h);
    }
    err
}

/// `essio_fin_close`.
pub(super) fn finalize_close(env: Env, value: &O) -> Result<O, Fail> {
    let h = handle(value)?;
    let mut st = h.lock_both();
    let Some(me) = self_pid(env) else {
        return Err(Fail::BADARG);
    };
    if state_bits::is_closed(st.read_state()) {
        return Ok(error("closed"));
    }
    if !state_bits::is_closing(st.read_state()) {
        return Err(raise_invalid("state"));
    }
    if is_selected(&st) && st.close_ref().is_some() {
        return Err(raise_invalid("state"));
    }
    if st.closer().as_ref() != Some(&me) {
        return Err(raise_invalid("state"));
    }
    st.set_closer(None);
    demonitor_process(env, &h, &me, st.take_closer_mon());
    if let Some(owner) = st.ctrl_pid() {
        st.set_ctrl_pid(None);
        demonitor_process(env, &h, &owner, st.take_ctrl_mon());
    }
    let socket = st.take_sock();
    if let Some(fd) = socket {
        let _ = raw::with_sock(fd, |s| s.set_nonblocking(false));
    }
    let sendfile = st.take_sendfile_handle();
    let registered = st.use_reg();
    mark_closed(&h, &mut st);
    drop(st);
    let err = close_socket_fd(env, &h, socket, sendfile, registered);
    Ok(match err {
        0 => atom("ok"),
        libc::EAGAIN => error("timeout"),
        err => errno(err),
    })
}

/// `esock_send_close_msg`: `{'$socket', Socket, close, CloseRef}` to the closer.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_send_close_msg), OTP-29.1.1.
fn send_close_msg(env: Env, h: &Sock, closer: &O, close_ref: O) {
    let sock_ref = h.make_resource(env);
    let info = nifs::make(env, &close_ref);
    let message = mk_socket_msg(env, sock_ref, "close", info);
    send_msg(env, closer, message);
}

/// `esock_stop` with `is_direct_call` false, called while check-I/O holds its count.
pub(super) fn stop_callback(env: Env, h: &Sock) {
    let mut st = h.lock_both();
    if let Some(closer) = st.closer() {
        let close_ref = st.take_close_ref().unwrap_or_else(|| atom("undefined"));
        send_close_msg(env, h, &closer, close_ref);
    } else {
        mark_closed(h, &mut st);
        let socket = st.take_sock();
        let sendfile = st.take_sendfile_handle();
        let registered = st.use_reg();
        close_socket_fd(env, h, socket, sendfile, registered);
    }
}

/// `essio_down_ctrl`: the controlling process is gone.
pub(super) fn down_ctrl(env: Env, h: &Sock, st: &mut State) {
    let fd = st.sock();
    if !do_stop(env, h, fd, st) {
        mark_closed(h, st);
        let sendfile = st.take_sendfile_handle();
        let registered = st.use_reg();
        close_socket_fd(env, h, st.take_sock(), sendfile, registered);
    }
}

pub(super) fn essio_down(env: Env, h: &Sock, pid: &O, monitor: u64) {
    let mut st = h.lock_both();
    if st.closer().as_ref() == Some(pid) {
        st.set_closer(None);
        if st.closer_mon() == Some(monitor) {
            st.set_closer_mon(None);
        } else {
            st.set_ctrl_mon(None);
            st.set_ctrl_pid(None);
        }
        if st.close_ref().is_none() {
            mark_closed(h, &mut st);
            let sendfile = st.take_sendfile_handle();
            let registered = st.use_reg();
            close_socket_fd(env, h, st.take_sock(), sendfile, registered);
        } else {
            st.set_close_ref(None);
        }
    } else if st.ctrl_mon() == Some(monitor) {
        st.set_ctrl_mon(None);
        st.set_ctrl_pid(None);
        if state_bits::is_open(st.read_state()) {
            down_ctrl(env, h, &mut st);
            st.or_read_state(state_bits::CLOSING);
            st.or_write_state(state_bits::CLOSING);
        }
    } else if st.connector().and_then(|c| c.mon) == Some(monitor) {
        st.set_connector(None);
        st.and_write_state(!state_bits::CONNECTING);
    } else if !state_bits::is_closed(st.read_state()) {
        let fd = st.sock();
        if st.current_reader().is_some() {
            down_requestor(env, h, &mut st, fd, Kind::Reader, pid, monitor);
        }
        if st.current_acceptor().is_some() {
            down_requestor(env, h, &mut st, fd, Kind::Acceptor, pid, monitor);
        }
        if st.current_writer().is_some() {
            down_requestor(env, h, &mut st, fd, Kind::Writer, pid, monitor);
        }
    }
}

/// `essio_down_reader`, `essio_down_acceptor` and `essio_down_writer`.
fn down_requestor(
    env: Env,
    h: &Sock,
    st: &mut State,
    fd: Option<i32>,
    kind: Kind,
    pid: &O,
    monitor: u64,
) {
    let is_current = st.current(kind).and_then(|req| req.mon) == Some(monitor);
    if is_current {
        if let Some(mut current) = st.current(kind) {
            current.mon = None;
            st.set_current(kind, Some(current));
        }
        let activated = fd.is_some_and(|fd| activate_next(env, h, st, fd, kind));
        if !activated {
            if kind == Kind::Acceptor {
                st.and_read_state(!state_bits::ACCEPTING);
            }
            st.set_current(kind, None);
        }
    } else {
        st.unqueue(env, h, kind, None, pid);
    }
}

/// `essio_dtor`: the resource is gone. A descriptor that is still open is closed
/// without blocking, and the monitors of the resource are dropped.
pub(super) fn dtor(h: &mut Handle) {
    let mut st = h.lock_both();
    st.or_read_state(state_bits::DTOR | state_bits::CLOSED);
    st.or_write_state(state_bits::DTOR | state_bits::CLOSED);
    st.set_pattern(PATTERN_DTOR | state_bits::CLOSED);
    drop([
        st.take_connector(),
        st.take_current(Kind::Reader),
        st.take_current(Kind::Writer),
        st.take_current(Kind::Acceptor),
    ]);
    drop([
        st.drain_queue(Kind::Reader),
        st.drain_queue(Kind::Writer),
        st.drain_queue(Kind::Acceptor),
    ]);
    let fd = st.take_sock();
    let sendfile = st.take_sendfile_handle();
    drop(st);
    if let Some(fd) = fd {
        raw::close_fd(fd);
    }
    if let Some(sendfile) = sendfile {
        raw::close_fd(sendfile);
    }
    raw::free_descriptor_storage(h);
}

/// `esock_cancel`: only the requestor that selected can cancel its operation.
pub(super) fn cancel(env: Env, args: &[O]) -> Result<O, Fail> {
    let h = handle(&args[0])?;
    let Some(op) = name(&args[1]) else {
        return Err(Fail::BADARG);
    };
    if !matches!(args[2], O::Ref { .. }) {
        return Err(Fail::BADARG);
    }
    match op {
        "connect" => cancel_connect(env, &h, &args[2]),
        "accept" => cancel_requestor(env, &h, Kind::Acceptor, &args[2]),
        "recv" | "recvfrom" | "recvmmsg" | "recvmsg" => {
            cancel_requestor(env, &h, Kind::Reader, &args[2])
        }
        "send" | "sendfile" | "sendmmsg" | "sendmsg" | "sendto" | "sendv" => {
            cancel_requestor(env, &h, Kind::Writer, &args[2])
        }
        _ => {
            let st = h.lock_read();
            if state_bits::is_open(st.read_state()) {
                Err(Fail::BADARG)
            } else {
                Ok(error("closed"))
            }
        }
    }
}

/// `essio_cancel_connect`.
fn cancel_connect(env: Env, h: &Sock, op_ref: &O) -> Result<O, Fail> {
    let mut st = h.lock_write();
    let Some(me) = self_pid(env) else {
        return Err(Fail::BADARG);
    };
    if !state_bits::is_open(st.write_state()) {
        return Ok(error("closed"));
    }
    match st.connector() {
        Some(connector) if connector.pid == me && &connector.reference == op_ref => {
            let result = st
                .sock()
                .map_or_else(|| atom("not_found"), |fd| cancel_write_select(env, h, fd));
            if let Some(req) = st.take_connector() {
                demonitor_process(env, h, &req.pid, req.mon);
            }
            st.and_write_state(!state_bits::CONNECTING);
            Ok(result)
        }
        _ => Ok(error("not_found")),
    }
}

/// `essio_cancel_accept`, `essio_cancel_recv` and `essio_cancel_send`.
fn cancel_requestor(env: Env, h: &Sock, kind: Kind, op_ref: &O) -> Result<O, Fail> {
    let mut st = if kind == Kind::Writer {
        h.lock_write()
    } else {
        h.lock_read()
    };
    let state = if kind == Kind::Writer {
        st.write_state()
    } else {
        st.read_state()
    };
    if !state_bits::is_open(state) {
        return Ok(error("closed"));
    }
    let Some(current) = st.current(kind) else {
        return Ok(atom("not_found"));
    };
    let Some(me) = self_pid(env) else {
        return Err(Fail::BADARG);
    };
    if me != current.pid {
        return Ok(if st.unqueue(env, h, kind, Some(op_ref), &me) {
            atom("ok")
        } else {
            atom("not_found")
        });
    }
    if op_ref != &current.reference {
        return Ok(atom("not_found"));
    }
    let Some(fd) = st.sock() else {
        return Ok(atom("not_found"));
    };
    demonitor_process(env, h, &current.pid, current.mon);
    let result = if kind == Kind::Writer {
        cancel_write_select(env, h, fd)
    } else {
        cancel_read_select(env, h, fd)
    };
    if !activate_next(env, h, &mut st, fd, kind) {
        if kind == Kind::Acceptor {
            st.and_read_state(!state_bits::ACCEPTING);
        }
        st.set_current(kind, None);
    }
    Ok(result)
}
