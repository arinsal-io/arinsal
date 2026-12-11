//! Closing a socket, the process monitors of a socket and `nif_cancel`.
//!
//! `nif_close` only prepares the close: the requestors are told, the select state is
//! stopped and the caller becomes the closer. The descriptor itself is closed by
//! `nif_finalize_close`, by the stop callback when the close had to wait for the select
//! machinery, or by the down handler when the closing or controlling process died.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_close, nif_finalize_close,
// nif_cancel, esock_cancel, esock_stop_handle_current, esock_inform_waiting_procs) and
// erts/emulator/nifs/unix/unix_socket_syncio.c (essio_close, do_stop, essio_fin_close,
// essio_cancel_*, essio_stop, essio_down, essio_dtor), OTP-29.1.1.

use super::esock_descriptor::PATTERN_DTOR;
use super::*;

/// `nif_close(Socket)`.
pub(super) fn nif_close(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let mut st = h.lock_both();
    essio_close(env, h, &mut st)
}

/// `essio_close`.
fn essio_close(env: Env, h: &Handle, st: &mut State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let Some(me) = self_pid(env) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    st.set_closer(Some(&me));
    if st.ctrl_pid() != Some(me) {
        st.set_closer_mon(monitor_process(env, h, &me));
    }
    st.or_read_state(state_bits::CLOSING);
    st.or_write_state(state_bits::CLOSING);
    if do_stop(env, h, st) {
        let close_ref = st.alloc_close_ref();
        esock_make_ok2(env, arinsal_nif::enif_make_copy(env, close_ref))
    } else {
        atom(A::ok)
    }
}

fn is_selected(st: &State) -> bool {
    (st.read_state() | st.write_state()) & state_bits::SELECTED != 0
}

/// `esock_stop_handle_current`: the current requestor never gets a select message, so
/// it is told that the socket is gone.
fn stop_handle_current(env: Env, h: &Handle, sock_ref: Term, requestor: &mut Requestor) {
    demonitor_process(env, h, requestor.mon);
    send_abort_msg(env, sock_ref, requestor, atom(A::closed));
}

/// `esock_inform_waiting_procs`.
fn inform_waiting_procs(
    env: Env,
    h: &Handle,
    sock_ref: Term,
    st: &mut State,
    kind: Kind,
    reason: Term,
) {
    while let Some(mut requestor) = st.qpop(kind) {
        send_abort_msg(env, sock_ref, &mut requestor, reason);
        demonitor_process(env, h, requestor.mon);
    }
}

/// `do_stop`: prepare for close and return whether the stop callback is scheduled.
fn do_stop(env: Env, h: &Handle, st: &mut State) -> bool {
    let sock_ref = h.make_resource(env);
    let mut scheduled = false;
    let mut sres = 0;
    if is_selected(st)
        && let Some(fd) = st.sock()
    {
        sres = select_stop(env, h, fd).max(0);
        scheduled = sres & crate::SELECT_STOP_CALLED == 0;
    }
    let closed = atom(A::closed);
    let write_cancelled = sres & crate::SELECT_WRITE_CANCELLED != 0;
    let read_cancelled = sres & crate::SELECT_READ_CANCELLED != 0;
    if let Some(mut writer) = st.take_current(Kind::Writer) {
        if write_cancelled {
            stop_handle_current(env, h, sock_ref, &mut writer);
        }
        inform_waiting_procs(env, h, sock_ref, st, Kind::Writer, closed);
    }
    if let Some(mut connector) = st.take_connector()
        && write_cancelled
    {
        stop_handle_current(env, h, sock_ref, &mut connector);
    }
    if let Some(mut reader) = st.take_current(Kind::Reader) {
        if read_cancelled {
            stop_handle_current(env, h, sock_ref, &mut reader);
        }
        inform_waiting_procs(env, h, sock_ref, st, Kind::Reader, closed);
    }
    if let Some(mut acceptor) = st.take_current(Kind::Acceptor) {
        if read_cancelled {
            stop_handle_current(env, h, sock_ref, &mut acceptor);
        }
        inform_waiting_procs(env, h, sock_ref, st, Kind::Acceptor, closed);
    }
    scheduled
}

/// `esock_close_socket`: mark the descriptor closed, close the socket (with both mutexes
/// released around `close(2)` when `unlock`, which is the blocking close of
/// `nif_finalize_close`), and tell the registry.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_close_socket), OTP-29.1.1.
fn esock_close_socket(env: Env, h: &Handle, st: &mut State, unlock: bool) -> i32 {
    let sock = st.take_sock();
    st.or_read_state(state_bits::CLOSED);
    st.or_write_state(state_bits::CLOSED);
    esock_dec_socket(h.domain, h.type_, h.protocol);
    st.clear_meta();
    let mut err = 0;
    if h.close_on_close != 0 {
        let close = || sock.map_or(0, raw::close_socket);
        err = if unlock { st.unlocked(close) } else { close() };
    }
    if st.use_reg() {
        send_reg_del_msg(env, h.make_resource(env));
    }
    err
}

/// `nif_finalize_close(Socket)`.
pub(super) fn nif_finalize_close(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let mut st = h.lock_both();
    essio_fin_close(env, h, &mut st)
}

/// `essio_fin_close`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_fin_close), OTP-29.1.1.
fn essio_fin_close(env: Env, h: &Handle, st: &mut State) -> Term {
    let me = super::syncio::esock_self(env);
    if state_bits::is_closed(st.read_state()) {
        return esock_make_error_closed(env);
    }
    if !state_bits::is_closing(st.read_state()) {
        return esock_raise_invalid(env, A::state);
    }
    if is_selected(st) && !st.close_env().is_null() {
        return esock_raise_invalid(env, A::state);
    }
    if st.closer() != Some(me) {
        return esock_raise_invalid(env, A::state);
    }
    st.set_closer(None);
    demonitor_process(env, h, st.take_closer_mon());
    st.set_ctrl_pid(None);
    demonitor_process(env, h, st.take_ctrl_mon());
    let sendfile_handle = st.take_sendfile_handle();
    if let Some(fd) = st.sock() {
        let _ = raw::with_sock(fd, |s| s.set_nonblocking(false));
    }
    let err = esock_close_socket(env, h, st, true);
    // erts then closes `descP->sendfileHandle`, which is INVALID_HANDLE by now: the handle
    // taken above is never closed, in erl as here.
    let _ = sendfile_handle;
    match err {
        0 => atom(A::ok),
        libc::EAGAIN => esock_make_error(env, atom(A::timeout)),
        err => esock_make_error_errno(env, err),
    }
}

/// `esock_send_close_msg`: `{'$socket', Socket, close, CloseRef}` built in `closeEnv` and
/// sent with it.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_send_close_msg, mk_close_msg),
// OTP-29.1.1.
fn send_close_msg(env: Env, h: &Handle, st: &State, closer: &ErlNifPid) {
    let close_env = st.close_env();
    let sock_ref = h.make_resource(close_env);
    let message = mk_socket_msg(close_env, sock_ref, A::close, st.close_ref());
    send_msg(env, closer, message, close_env);
}

/// `essio_stop` with `is_direct_call` false, called while check-I/O holds its count.
pub(super) fn stop_callback(env: Env, h: &Handle) {
    let mut st = h.lock_both();
    if let Some(closer) = st.closer() {
        send_close_msg(env, h, &st, &closer);
        st.forget_close_env();
    } else {
        if st.sendfile_handle().is_some() {
            send_sendfile_deferred_close_msg(env, h);
        }
        esock_close_socket(env, h, &mut st, false);
    }
}

/// `essio_down_ctrl`: the controlling process is gone.
pub(super) fn down_ctrl(env: Env, h: &Handle, st: &mut State) {
    if !do_stop(env, h, st) {
        if st.sendfile_handle().is_some() {
            send_sendfile_deferred_close_msg(env, h);
        }
        esock_close_socket(env, h, st, false);
    }
}

/// `essio_down`.
pub(super) fn essio_down(env: Env, h: &Handle, pid: &ErlNifPid, monitor: &ErlNifMonitor) {
    let mut st = h.lock_both();
    if st.closer() == Some(*pid) {
        st.set_closer(None);
        if monitor_eq(st.closer_mon(), monitor) {
            st.set_closer_mon(None);
        } else {
            debug_assert!(monitor_eq(st.ctrl_mon(), monitor));
            st.set_ctrl_mon(None);
            st.set_ctrl_pid(None);
        }
        let close_env = st.close_env();
        if close_env.is_null() {
            if st.sendfile_handle().is_some() {
                send_sendfile_deferred_close_msg(env, h);
            }
            esock_close_socket(env, h, &mut st, false);
        } else {
            arinsal_nif::enif_clear_env(close_env);
            raw::esock_free_env(close_env);
            st.forget_close_env();
        }
    } else if monitor_eq(st.ctrl_mon(), monitor) {
        st.set_ctrl_mon(None);
        st.set_ctrl_pid(None);
        if state_bits::is_open(st.read_state()) {
            down_ctrl(env, h, &mut st);
            st.or_read_state(state_bits::CLOSING);
            st.or_write_state(state_bits::CLOSING);
        }
    } else if monitor_eq(st.connector().and_then(|c| c.mon), monitor) {
        st.set_connector(None);
        st.and_write_state(!state_bits::CONNECTING);
    } else {
        let sock_ref = h.make_resource(env);
        if !state_bits::is_closed(st.read_state()) {
            let fd = st.sock();
            for kind in [Kind::Reader, Kind::Acceptor, Kind::Writer] {
                if st.current(kind).is_some() {
                    down_requestor(env, h, &mut st, fd, sock_ref, kind, pid, monitor);
                }
            }
        }
    }
}

/// `essio_down_reader`, `essio_down_acceptor` and `essio_down_writer`.
#[allow(clippy::too_many_arguments)]
fn down_requestor(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: Option<i32>,
    sock_ref: Term,
    kind: Kind,
    pid: &ErlNifPid,
    monitor: &ErlNifMonitor,
) {
    let is_current = monitor_eq(st.current(kind).and_then(|req| req.mon), monitor);
    if is_current {
        st.set_current_mon(kind, None);
        let activated = fd.is_some_and(|fd| activate_next(env, h, st, fd, kind, sock_ref));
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

/// `essio_dtor`, under both mutexes as `esock_dtor` calls it: a socket that was in the
/// select machinery must already be closed; one that was only opened is closed here.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_dtor) and
// erts/emulator/nifs/unix/unix_socket_syncio.c (essio_dtor), OTP-29.1.1.
pub(super) fn dtor(h: &mut Handle) {
    let mut st = h.lock_both();
    if is_selected(&st) {
        assert!(state_bits::is_closed(st.read_state()));
        assert!(state_bits::is_closed(st.write_state()));
        assert!(st.sock().is_none());
    } else if let Some(fd) = st.take_sock() {
        raw::close_fd(fd);
    }
    st.or_read_state(state_bits::DTOR | state_bits::CLOSED);
    st.or_write_state(state_bits::DTOR | state_bits::CLOSED);
    st.set_pattern(PATTERN_DTOR | state_bits::CLOSED);
    drop([
        st.take_connector(),
        st.take_current(Kind::Reader),
        st.take_current(Kind::Writer),
        st.take_current(Kind::Acceptor),
    ]);
    for kind in [Kind::Reader, Kind::Writer, Kind::Acceptor] {
        while st.qpop(kind).is_some() {}
    }
    assert!(st.sendfile_handle().is_none());
    drop(st);
    raw::free_descriptor_storage(h);
}

/// `nif_cancel(Socket, Op, OpRef)`.
pub(super) fn nif_cancel(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let (op, op_ref) = (argv[1], argv[2]);
    if arinsal_nif::enif_is_atom(env, op) == 0 || arinsal_nif::enif_is_ref(env, op_ref) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    esock_cancel(env, h, op, argv[0], op_ref)
}

/// `esock_cancel`: erts' hand-made binary search over the operation atoms (in term order:
/// accept | connect | recv | recvfrom | recvmmsg | recvmsg | send | sendfile | sendmmsg |
/// sendmsg | sendto | sendv), each case under the mutex of its side.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_cancel), OTP-29.1.1.
fn esock_cancel(env: Env, h: &Handle, op: Term, sock_ref: Term, op_ref: Term) -> Term {
    let compare = |a: A| arinsal_nif::enif_compare(op, atom(a));
    let is = |a: A| arinsal_nif::enif_is_identical(op, atom(a)) != 0;
    let cancel_recv =
        || essio_cancel_requestor(env, h, &mut h.lock_read(), Kind::Reader, sock_ref, op_ref);
    let cancel_send =
        || essio_cancel_requestor(env, h, &mut h.lock_write(), Kind::Writer, sock_ref, op_ref);
    let cmp = compare(A::recvmsg);
    if cmp == 0 {
        return cancel_recv();
    }
    if cmp < 0 {
        let cmp = compare(A::recv);
        if cmp == 0 {
            return cancel_recv();
        }
        if cmp < 0 {
            if is(A::connect) {
                return essio_cancel_connect(env, h, &mut h.lock_write(), op_ref);
            }
            if is(A::accept) {
                let mut st = h.lock_read();
                return essio_cancel_requestor(env, h, &mut st, Kind::Acceptor, sock_ref, op_ref);
            }
        } else if is(A::recvfrom) || is(A::recvmmsg) {
            return cancel_recv();
        }
    } else {
        let cmp = compare(A::sendmsg);
        if cmp == 0 {
            return cancel_send();
        }
        if cmp < 0 {
            if is(A::send) || is(A::sendfile) || is(A::sendmmsg) {
                return cancel_send();
            }
        } else if is(A::sendto) || is(A::sendv) {
            return cancel_send();
        }
    }
    let st = h.lock_both();
    if state_bits::is_open(st.read_state()) {
        arinsal_nif::enif_make_badarg(env)
    } else {
        esock_make_error_closed(env)
    }
}

/// `essio_cancel_connect`.
fn essio_cancel_connect(env: Env, h: &Handle, st: &mut State, op_ref: Term) -> Term {
    let Some(me) = self_pid(env) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    match st.connector() {
        Some(connector)
            if connector.pid == me && arinsal_nif::enif_compare(op_ref, connector.r#ref) == 0 =>
        {
            let fd = raw_sock(st);
            let result = esock_cancel_mode_select(env, h, fd, false);
            if let Some(req) = st.take_connector() {
                demonitor_process(env, h, req.mon);
            }
            st.and_write_state(!state_bits::CONNECTING);
            result
        }
        _ => esock_make_error(env, atom(A::not_found)),
    }
}

/// `descP->sock` as erts passes it to `esock_select_cancel`, `INVALID_SOCKET` included.
fn raw_sock(st: &State) -> i32 {
    st.sock().unwrap_or(super::esock_descriptor::INVALID_SOCKET)
}

/// `essio_cancel_accept`, `essio_cancel_recv` and `essio_cancel_send`, with their
/// `_current` and `_waiting` halves.
fn essio_cancel_requestor(
    env: Env,
    h: &Handle,
    st: &mut State,
    kind: Kind,
    sock_ref: Term,
    op_ref: Term,
) -> Term {
    let state = if kind == Kind::Writer {
        st.write_state()
    } else {
        st.read_state()
    };
    if !state_bits::is_open(state) {
        return esock_make_error_closed(env);
    }
    let Some(current) = st.current(kind) else {
        return atom(A::not_found);
    };
    let Some(me) = self_pid(env) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if me != current.pid {
        return if st.unqueue(env, h, kind, Some(op_ref), &me) {
            atom(A::ok)
        } else {
            atom(A::not_found)
        };
    }
    if arinsal_nif::enif_compare(op_ref, current.r#ref) != 0 {
        return atom(A::not_found);
    }
    demonitor_process(env, h, current.mon);
    st.set_current_mon(kind, None);
    let fd = raw_sock(st);
    let result = esock_cancel_mode_select(env, h, fd, kind != Kind::Writer);
    if !activate_next(env, h, st, fd, kind, sock_ref) {
        if kind == Kind::Acceptor {
            st.and_read_state(!state_bits::ACCEPTING);
        }
        st.set_current(kind, None);
    }
    result
}
