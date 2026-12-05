//! Binding, connecting, listening, accepting, shutting down and the socket names, on
//! `ERL_NIF_TERM`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_bind, nif_connect, nif_listen,
// esock_listen, nif_accept, nif_shutdown, esock_shutdown, ehow2how, nif_sockname,
// esock_sockname, nif_peername, esock_peername) and
// erts/emulator/nifs/unix/unix_socket_syncio.c (essio_bind, essio_connect,
// verify_is_connected, essio_accept, essio_accept_listening_error,
// essio_accept_listening_accept, essio_accept_accepting_current,
// essio_accept_accepting_current_accept, essio_accept_accepting_current_error,
// essio_accept_accepting_other, essio_accept_busy_retry, essio_accept_accepted), OTP-29.1.1.

use std::os::fd::IntoRawFd;

use super::esock_descriptor;
use super::socket_util::{esock_decode_sockaddr, esock_encode_sockaddr};
use super::syncio::{badarg, errno_atom, esock_make_error_invalid, esock_self, is, is_ref};
use super::*;

/// `IS_LIST`.
fn is_list(env: Env, t: Term) -> bool {
    arinsal_nif::enif_is_list(env, t) != 0
}
/// `enif_raise_exception(env, MKA(env, "notsup"))`: no SCTP in this build.
fn raise_notsup(env: Env) -> Term {
    arinsal_nif::enif_raise_exception(env, mk_atom(env, "notsup"))
}
/// `sock_errno()` of a failed socket call.
fn sock_errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EINVAL)
}
/// `enif_raise_exception(env, MKT2(env, Tag, MKI(env, sres)))`.
fn raise_select_failed(env: Env, tag: A, sres: i32) -> Term {
    let reason = mk_tuple(env, &[atom(tag), arinsal_nif::enif_make_int(env, sres)]);
    arinsal_nif::enif_raise_exception(env, reason)
}

// ---------------------------------------------------------------- bind

/// `nif_bind(Socket, SockAddr)` and `nif_bind(Socket, SockAddrs, Action)`.
pub(super) fn nif_bind(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    if argv.len() == 3 {
        // `HAVE_SCTP` is not defined: bindx is not supported.
        return raise_notsup(env);
    }
    let Some(sock_addr) = esock_decode_sockaddr(env, argv[1]) else {
        return esock_make_invalid(env, A::sockaddr);
    };
    let mut st = h.lock_read();
    essio_bind(env, &mut st, &sock_addr)
}

/// `essio_bind`.
fn essio_bind(env: Env, st: &mut State, sock_addr: &SockAddr) -> Term {
    let Some(fd) = st.open_sock(st.read_state()) else {
        return esock_make_error_closed(env);
    };
    if let Err(e) = raw::with_sock(fd, |s| s.bind(sock_addr)) {
        return esock_make_error_errno(env, sock_errno(&e));
    }
    st.or_read_state(state_bits::BOUND);
    atom(A::ok)
}

// ---------------------------------------------------------------- connect

/// `nif_connect(Socket)` and `nif_connect(Socket, ConnectRef, SockAddr)`.
pub(super) fn nif_connect(env: Env, argv: &[Term]) -> Term {
    let sock_ref = argv[0];
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if argv.len() != 3 {
        let mut st = h.lock_write();
        return essio_connect(env, h, &mut st, sock_ref, atom(A::undefined), None);
    }
    let (conn_ref, esa) = (argv[1], argv[2]);
    if !is_ref(env, conn_ref) {
        return badarg(env);
    }
    if is_list(env, esa) {
        // `HAVE_SCTP` is not defined: connectx is not supported.
        return raise_notsup(env);
    }
    let mut st = h.lock_write();
    // erts keeps `addr` / `addrLen` uninitialized stack locals and, when the decode fails,
    // overwrites the `{invalid, sockaddr}` result with the connect of that address. The
    // locals here start as a zeroed address of length 0, so that connect fails with the
    // kernel's `einval`, which is what `erl` returns.
    let (addr, addr_len) = match esock_decode_sockaddr(env, esa) {
        Some(sa) => (raw::sockaddr_storage_of(&sa), sa.len()),
        None => (raw::zeroed_storage(), 0),
    };
    essio_connect(env, h, &mut st, sock_ref, conn_ref, Some((&addr, addr_len)))
}

/// `essio_connect`; `addr` `None` is `addrP == NULL`.
fn essio_connect(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    conn_ref: Term,
    addr: Option<(&libc::sockaddr_storage, libc::socklen_t)>,
) -> Term {
    let me = esock_self(env);
    let Some(fd) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    // Connect and write use the same select flag, so they cannot run at the same time.
    if st.current_writer().is_some() {
        return esock_make_error_invalid(env, A::state);
    }
    if let Some(connector) = st.connector() {
        if connector.pid != me {
            return if addr.is_some() {
                esock_make_error(env, atom(A::already))
            } else {
                esock_raise_invalid(env, A::state)
            };
        }
        // Finalize after the select message: `esock_requestor_release`.
        if let Some(req) = st.take_connector() {
            demonitor_process(env, h, req.mon);
        }
        st.and_write_state(!state_bits::CONNECTING);
        if let Err(save_errno) = verify_is_connected(fd) {
            return esock_make_error_errno(env, save_errno);
        }
        st.or_write_state(state_bits::CONNECTED);
        return atom(A::ok);
    }
    let Some((addr, addr_len)) = addr else {
        return esock_raise_invalid(env, A::state);
    };
    if raw::sock_connect(fd, addr, addr_len) == 0 {
        st.or_write_state(state_bits::CONNECTED);
        return atom(A::ok);
    }
    let save_errno = sock_errno(&io::Error::last_os_error());
    if save_errno != libc::EINPROGRESS {
        return esock_make_error_errno(env, save_errno);
    }
    let sres = select_write(env, h, fd, None, sock_ref, conn_ref);
    if sres < 0 {
        return raise_select_failed(env, A::select_write, sres);
    }
    let mon = monitor_process(env, h, &me);
    st.set_connector(Some(Requestor::new(me, mon, conn_ref)));
    st.or_write_state(state_bits::CONNECTING | state_bits::SELECTED);
    atom(A::select)
}

/// `verify_is_connected`: `SO_ERROR` of the socket, or the errno of the getsockopt.
fn verify_is_connected(fd: i32) -> Result<(), i32> {
    match raw::with_sock(fd, |s| s.take_error()) {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(sock_errno(&error)),
        Err(e) => Err(sock_errno(&e)),
    }
}

// ---------------------------------------------------------------- listen

/// `nif_listen(Socket, Backlog)`.
pub(super) fn nif_listen(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let Some(backlog) = get_int_term(env, argv[1]) else {
        return if is_integer_term(argv[1]) {
            esock_make_error_integer_range(env, argv[1])
        } else {
            badarg(env)
        };
    };
    let mut st = h.lock_read();
    esock_listen(env, &mut st, backlog)
}

/// `esock_listen`.
fn esock_listen(env: Env, st: &mut State, backlog: i32) -> Term {
    let Some(fd) = st.open_sock(st.read_state()) else {
        return esock_make_error_closed(env);
    };
    if let Err(e) = raw::with_sock(fd, |s| s.listen(backlog)) {
        return esock_make_error_errno(env, sock_errno(&e));
    }
    st.or_read_state(state_bits::LISTENING);
    atom(A::ok)
}

// ---------------------------------------------------------------- accept

/// `nif_accept(Socket, Ref)`.
pub(super) fn nif_accept(env: Env, argv: &[Term]) -> Term {
    let sock_ref = argv[0];
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    let acc_ref = argv[1];
    let mut st = h.lock_read();
    essio_accept(env, h, &mut st, sock_ref, acc_ref)
}

/// `sock_accept(descP->sock, NULL, NULL)`.
fn sock_accept(fd: i32) -> Result<i32, i32> {
    raw::with_sock(fd, |s| s.accept())
        .map(|(socket, _)| socket.into_raw_fd())
        .map_err(|e| sock_errno(&e))
}

/// `essio_accept`.
fn essio_accept(env: Env, h: &Handle, st: &mut State, sock_ref: Term, acc_ref: Term) -> Term {
    let caller = esock_self(env);
    let Some(fd) = st.open_sock(st.read_state()) else {
        return esock_make_error_closed(env);
    };
    // Accept and read use the same select flag, so they cannot run at the same time.
    if st.current_reader().is_some() {
        return esock_make_error_invalid(env, A::state);
    }
    match st.current_acceptor() {
        None => {
            // No active acceptor, and so no acceptors in the queue.
            st.add_acc_tries(1);
            match sock_accept(fd) {
                Err(save_errno) => essio_accept_listening_error(
                    env, h, st, fd, sock_ref, acc_ref, caller, save_errno,
                ),
                Ok(acc_sock) => essio_accept_accepted(env, h, st, acc_sock, caller),
            }
        }
        Some(current) if current.pid == caller => {
            essio_accept_accepting_current(env, h, st, fd, sock_ref, acc_ref)
        }
        Some(_) => essio_accept_accepting_other(env, h, st, acc_ref, caller),
    }
}

/// `essio_accept_listening_error`: retry later on `EAGAIN`, else `{error, Errno}`.
#[allow(clippy::too_many_arguments)]
fn essio_accept_listening_error(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    sock_ref: Term,
    acc_ref: Term,
    caller: ErlNifPid,
    save_errno: i32,
) -> Term {
    if save_errno == libc::EWOULDBLOCK || save_errno == libc::EAGAIN {
        let mon = monitor_process(env, h, &caller);
        st.set_current(Kind::Acceptor, Some(Requestor::new(caller, mon, acc_ref)));
        essio_accept_busy_retry(env, h, st, fd, sock_ref, acc_ref, None)
    } else {
        st.add_acc_fails(1);
        esock_make_error_errno(env, save_errno)
    }
}

/// `essio_accept_accepting_current`: the current acceptor tries again.
fn essio_accept_accepting_current(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    sock_ref: Term,
    acc_ref: Term,
) -> Term {
    st.add_acc_tries(1);
    match sock_accept(fd) {
        Err(save_errno) => {
            essio_accept_accepting_current_error(env, h, st, fd, sock_ref, acc_ref, save_errno)
        }
        Ok(acc_sock) => essio_accept_accepting_current_accept(env, h, st, fd, sock_ref, acc_sock),
    }
}

/// `essio_accept_accepting_current_accept`.
fn essio_accept_accepting_current_accept(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    sock_ref: Term,
    acc_sock: i32,
) -> Term {
    let current = st
        .current_acceptor()
        .expect("the current acceptor is set while accepting");
    let res = essio_accept_accepted(env, h, st, acc_sock, current.pid);
    demonitor_process(env, h, current.mon);
    st.set_current_mon(Kind::Acceptor, None);
    if !activate_next(env, h, st, fd, Kind::Acceptor, sock_ref) {
        st.and_read_state(!state_bits::ACCEPTING);
        st.set_current(Kind::Acceptor, None);
    }
    res
}

/// `essio_accept_accepting_current_error`: on `EAGAIN` (a ghost wakeup from poll) the
/// select is renewed, else every waiting acceptor is aborted with the error.
fn essio_accept_accepting_current_error(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    sock_ref: Term,
    acc_ref: Term,
    save_errno: i32,
) -> Term {
    if save_errno == libc::EWOULDBLOCK || save_errno == libc::EAGAIN {
        st.add_acc_waits(1);
        let res = esock_cancel_mode_select(env, h, fd, true);
        if !is(res, A::ok) {
            return res;
        }
        let mut current = st
            .take_current(Kind::Acceptor)
            .expect("the current acceptor is set while accepting");
        send_abort_msg(env, sock_ref, &mut current, atom(A::cancelled));
        // Sending the abort message used up the old env: a new one holds the new ref.
        let pid = current.pid;
        st.set_current(
            Kind::Acceptor,
            Some(Requestor::new(pid, current.mon, acc_ref)),
        );
        essio_accept_busy_retry(env, h, st, fd, sock_ref, acc_ref, Some(&pid))
    } else {
        st.add_acc_fails(1);
        requestor_release(env, h, st, Kind::Acceptor);
        let reason = errno_atom(env, save_errno);
        let res = esock_make_error(env, reason);
        while let Some(mut req) = st.qpop(Kind::Acceptor) {
            send_abort_msg(env, sock_ref, &mut req, reason);
            demonitor_process(env, h, req.mon);
        }
        st.set_current(Kind::Acceptor, None);
        res
    }
}

/// `essio_accept_accepting_other`: queue the caller unless it already waits.
fn essio_accept_accepting_other(
    env: Env,
    h: &Handle,
    st: &mut State,
    acc_ref: Term,
    caller: ErlNifPid,
) -> Term {
    if st.search4pid(Kind::Acceptor, &caller) {
        return esock_raise_invalid(env, A::state);
    }
    st.push(env, h, Kind::Acceptor, &caller, acc_ref);
    atom(A::select)
}

/// `essio_accept_busy_retry`: select for the current acceptor.
fn essio_accept_busy_retry(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    sock_ref: Term,
    acc_ref: Term,
    pid: Option<&ErlNifPid>,
) -> Term {
    let sres = select_read(env, h, fd, pid, sock_ref, acc_ref);
    if sres < 0 {
        if let Some(current) = st.current_acceptor() {
            demonitor_process(env, h, current.mon);
        }
        st.set_current_mon(Kind::Acceptor, None);
        // A next acceptor is unlikely to succeed, but the queue is cleaned.
        if !activate_next(env, h, st, fd, Kind::Acceptor, sock_ref) {
            st.and_read_state(!state_bits::ACCEPTING);
            st.set_current(Kind::Acceptor, None);
        }
        return raise_select_failed(env, A::select_read, sres);
    }
    st.or_read_state(state_bits::ACCEPTING | state_bits::SELECTED);
    atom(A::select)
}

/// `ESOCK_DEBUG_DEFAULT`.
const ESOCK_DEBUG_DEFAULT: bool = false;
/// `ESOCK_USE_SOCKET_REGISTRY`: configure.ac defines it as 1 unless
/// `--disable-esock-socket-registry`.
const ESOCK_USE_SOCKET_REGISTRY: bool = true;

/// `essio_accept_accepted`: the new descriptor inherits the buffer settings of the
/// listening one under its `writeMtx`, is owned and monitored by `pid`, and is
/// `{ok, Socket}`.
fn essio_accept_accepted(
    env: Env,
    h: &Handle,
    st: &mut State,
    acc_sock: i32,
    pid: ErlNifPid,
) -> Term {
    st.add_acc_success(1);
    // `esock_alloc_descriptor(accSock)` with its defaults; the caller overwrites them.
    let acc = Sock(raw::alloc_descriptor(
        nifs::SOCKET_RESOURCE_TYPE.load(Ordering::Acquire),
        || {
            esock_descriptor::alloc(
                acc_sock,
                h.domain,
                h.type_,
                h.protocol,
                INVALID_SOCKET,
                true,
                ESOCK_DEBUG_DEFAULT,
                ESOCK_USE_SOCKET_REGISTRY,
            )
        },
    ));
    let wst = h.lock_write();
    acc.accept_inherit(
        st.r_buf_sz(),
        st.r_num(),
        st.r_ctrl_sz(),
        wst.w_ctrl_sz(),
        wst.iow(),
        st.dbg(),
        st.use_reg(),
    );
    esock_inc_socket(acc.domain, acc.type_, acc.protocol);
    let acc_ref = acc.make_resource(env);
    acc.open_set_ctrl_pid(&pid);
    // `pid` was compared equal to self() just before.
    let mon = monitor_process(env, &acc, &pid);
    assert!(mon.is_some(), "MONP essio_accept_accepted -> ctrl");
    acc.open_set_ctrl_mon(mon);
    set_nonblocking(acc_sock);
    acc.open_set_connected();
    drop(wst);
    // `enif_release_resource(accDescP)`: the term now holds the descriptor.
    drop(acc);
    if st.use_reg() {
        send_reg_add_msg(env, acc_ref);
    }
    esock_make_ok2(env, acc_ref)
}

// ---------------------------------------------------------------- shutdown

/// `ehow2how`.
fn ehow2how(ehow: Term) -> Option<std::net::Shutdown> {
    if is(ehow, A::read_write) {
        Some(std::net::Shutdown::Both)
    } else if is(ehow, A::read) {
        Some(std::net::Shutdown::Read)
    } else if is(ehow, A::write) {
        Some(std::net::Shutdown::Write)
    } else {
        None
    }
}

/// `nif_shutdown(Socket, How)`.
pub(super) fn nif_shutdown(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let ehow = argv[1];
    let Some(how) = ehow2how(ehow) else {
        let reason = mk_tuple(env, &[atom(A::how), ehow]);
        let reason = mk_tuple(env, &[atom(A::invalid), reason]);
        return arinsal_nif::enif_raise_exception(env, reason);
    };
    let st = h.lock_both();
    esock_shutdown(env, &st, how)
}

/// `esock_shutdown`.
fn esock_shutdown(env: Env, st: &State, how: std::net::Shutdown) -> Term {
    let Some(fd) = st.open_sock(st.read_state()) else {
        return esock_make_error_closed(env);
    };
    match raw::with_sock(fd, |s| s.shutdown(how)) {
        Ok(()) => atom(A::ok),
        Err(e) => esock_make_error_errno(env, sock_errno(&e)),
    }
}

// ---------------------------------------------------------------- names

/// `nif_sockname(Socket)`.
pub(super) fn nif_sockname(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let st = h.lock_read();
    esock_name(env, &st, false)
}

/// `nif_peername(Socket)`.
pub(super) fn nif_peername(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let st = h.lock_read();
    esock_name(env, &st, true)
}

/// `esock_sockname` (`sock_name`) and `esock_peername` (`sock_peer`).
fn esock_name(env: Env, st: &State, peer: bool) -> Term {
    let Some(fd) = st.open_sock(st.read_state()) else {
        return esock_make_error_closed(env);
    };
    let name = raw::with_sock(fd, |s| if peer { s.peer_addr() } else { s.local_addr() });
    match name {
        Ok(sa) => {
            let esa = esock_encode_sockaddr(
                env,
                raw::storage_bytes(&raw::sockaddr_storage_of(&sa)),
                sa.len() as usize,
            );
            esock_make_ok2(env, esa)
        }
        Err(e) => esock_make_error_errno(env, sock_errno(&e)),
    }
}
