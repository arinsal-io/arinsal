//! `nif_sendfile` on `ERL_NIF_TERM`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_sendfile) and
// erts/emulator/nifs/unix/unix_socket_syncio.c (essio_sendfile_start, essio_sendfile_cont,
// essio_sendfile_deferred_close, essio_sendfile, essio_sendfile_errno,
// essio_sendfile_error, essio_sendfile_select, essio_sendfile_ok), OTP-29.1.1.

use super::syncio::{badarg, errno_atom, esock_make_error_invalid, esock_self, is_ref};
use super::syncio::{send_check_writer, send_error_waiting_writers};
use super::*;

/// `nif_sendfile(Sock)`, `nif_sendfile(Sock, SendRef, Offset, Count)` and
/// `nif_sendfile(Sock, SendRef, Offset, Count, FRef)`.
pub(super) fn nif_sendfile(env: Env, argv: &[Term]) -> Term {
    if argv.is_empty() {
        return badarg(env);
    }
    let sock_ref = argv[0];
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if argv.len() < 2 {
        let mut st = h.lock_write();
        return essio_sendfile_deferred_close(env, &mut st);
    }
    let send_ref = argv[1];
    if !is_ref(env, send_ref) {
        return badarg(env);
    }
    let mut offset64 = 0i64;
    let mut count64u = 0u64;
    let a2ok = arinsal_nif::enif_get_int64(env, argv[2], &mut offset64) != 0;
    if !a2ok || arinsal_nif::enif_get_uint64(env, argv[3], &mut count64u) == 0 {
        if !is_integer_term(argv[2]) || !is_integer_term(argv[3]) {
            return badarg(env);
        }
        return esock_make_error_integer_range(env, if a2ok { argv[3] } else { argv[2] });
    }
    // `off_t` is 64-bit and `size_t` holds every `ErlNifUInt64` on the supported targets.
    let count = count64u as usize;
    if argv.len() == 4 {
        let mut st = h.lock_write();
        return essio_sendfile_cont(env, h, &mut st, sock_ref, send_ref, offset64, count);
    }
    let f_ref = argv[4];
    if !is_ref(env, f_ref) {
        return badarg(env);
    }
    let mut st = h.lock_write();
    essio_sendfile_start(env, h, &mut st, sock_ref, send_ref, offset64, count, f_ref)
}

/// `essio_sendfile_start`.
#[allow(clippy::too_many_arguments)]
fn essio_sendfile_start(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    send_ref: Term,
    offset: i64,
    mut count: usize,
    f_ref: Term,
) -> Term {
    let Some(sock) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    if st.connector().is_some() {
        return esock_make_error_invalid(env, "state");
    }
    if let Some(writer_check) = send_check_writer(env, h, st, send_ref) {
        return writer_check;
    }
    if st.sendfile_handle().is_some() {
        return esock_make_error_invalid(env, "state");
    }
    // `enif_dynamic_resource_call(env, prim_file, efile, fRef, &dc_dup)`: the
    // prim_file_nif dup dyncall.
    let Some(file) = arinsal_nif_file::handle_fd(f_ref) else {
        let reason = mk_tuple(env, &[mk_atom(env, "invalid"), mk_atom(env, "efile")]);
        return essio_sendfile_error(env, h, st, sock_ref, reason);
    };
    let dup = raw::dup(file);
    if dup < 0 {
        let err = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL);
        return essio_sendfile_errno(env, h, st, sock_ref, err);
    }
    st.set_sendfile_handle(Some(dup));
    let counters = st.sendfile_counters();
    counters.tries += 1;
    counters.max_cnt = 0;
    match essio_sendfile(st, sock, dup, offset, &mut count) {
        Err(err) => {
            st.set_sendfile_handle(None);
            essio_sendfile_errno(env, h, st, sock_ref, err)
        }
        Ok(true) => {
            if st.current_writer().is_none() {
                let pid = esock_self(env);
                let Some(mon) = monitor_process(env, h, &pid) else {
                    // Caller died already, can happen for dirty NIFs.
                    st.set_sendfile_handle(None);
                    let reason =
                        mk_tuple(env, &[mk_atom(env, "invalid"), mk_atom(env, "not_owner")]);
                    return essio_sendfile_error(env, h, st, sock_ref, reason);
                };
                st.set_current(Kind::Writer, Some(Requestor::new(pid, Some(mon), send_ref)));
            }
            essio_sendfile_select(env, h, st, sock, sock_ref, send_ref, count)
        }
        Ok(false) => essio_sendfile_ok(env, h, st, sock, count),
    }
}

/// `essio_sendfile_cont`.
#[allow(clippy::too_many_arguments)]
fn essio_sendfile_cont(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    send_ref: Term,
    offset: i64,
    mut count: usize,
) -> Term {
    let Some(sock) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    if st.connector().is_some() {
        return esock_make_error_invalid(env, "state");
    }
    let caller = esock_self(env);
    let file = st.sendfile_handle();
    let (Some(current), Some(file)) = (st.current_writer(), file) else {
        return esock_raise_invalid(env, "state");
    };
    if current.pid != caller {
        return esock_raise_invalid(env, "state");
    }
    match essio_sendfile(st, sock, file, offset, &mut count) {
        Err(err) => {
            st.set_sendfile_handle(None);
            essio_sendfile_errno(env, h, st, sock_ref, err)
        }
        Ok(true) => {
            st.set_current_ref(Kind::Writer, send_ref);
            essio_sendfile_select(env, h, st, sock, sock_ref, send_ref, count)
        }
        Ok(false) => essio_sendfile_ok(env, h, st, sock, count),
    }
}

/// `essio_sendfile_deferred_close`.
fn essio_sendfile_deferred_close(env: Env, st: &mut State) -> Term {
    if st.sendfile_handle().is_none() {
        return esock_make_error_invalid(env, "state");
    }
    st.set_sendfile_handle(None);
    mk_atom(env, "ok")
}

/// `essio_sendfile`: `Ok(false)` done, `Ok(true)` retry by select, `Err(errno)` terminal.
/// `count` is in: bytes to send (0 = the whole file); out: bytes sent in this call.
fn essio_sendfile(
    st: &mut State,
    sock: i32,
    file: i32,
    mut offset: i64,
    count: &mut usize,
) -> Result<bool, i32> {
    let mut pkg_size = 0usize;
    loop {
        let mut chunk_size = 0x2000_0000usize; // 0.5 GB
        if *count > 0 && *count < chunk_size {
            chunk_size = *count;
        }
        let (res, bytes_sent, error) = raw::sock_sendfile(sock, file, &mut offset, chunk_size);
        let c = st.sendfile_counters();
        c.cnt += 1;
        if bytes_sent != 0 {
            pkg_size += bytes_sent;
            c.pkg += 1;
            c.byte_cnt += bytes_sent as u64;
            if pkg_size as u64 > c.pkg_max {
                c.pkg_max = pkg_size as u64;
            }
            c.max_cnt += bytes_sent as u64;
            if c.max_cnt > c.max {
                c.max = c.max_cnt;
            }
        }
        if *count > 0 {
            *count -= bytes_sent;
            if *count == 0 {
                *count = pkg_size;
                return Ok(false);
            }
        }
        if res < 0 {
            if error == libc::EAGAIN {
                *count = pkg_size;
                return Ok(true);
            }
            if error == libc::EINTR {
                continue;
            }
            return Err(error);
        }
        if bytes_sent == 0 {
            *count = pkg_size;
            return Ok(false);
        }
    }
}

/// `essio_sendfile_errno`.
fn essio_sendfile_errno(env: Env, h: &Handle, st: &mut State, sock_ref: Term, err: i32) -> Term {
    let reason = errno_atom(env, err);
    essio_sendfile_error(env, h, st, sock_ref, reason)
}

/// `essio_sendfile_error`.
fn essio_sendfile_error(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    reason: Term,
) -> Term {
    st.sendfile_counters().fails += 1;
    if st.current_writer().is_some() {
        requestor_release(env, h, st, Kind::Writer);
        send_error_waiting_writers(env, h, st, sock_ref, reason);
        st.set_current(Kind::Writer, None);
    }
    esock_make_error(env, reason)
}

/// `essio_sendfile_select`.
#[allow(clippy::too_many_arguments)]
fn essio_sendfile_select(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock: i32,
    sock_ref: Term,
    send_ref: Term,
    count: usize,
) -> Term {
    let sres = select_write(env, h, sock, None, send_ref);
    if sres < 0 {
        let reason = mk_tuple(
            env,
            &[
                mk_atom(env, "select_write"),
                arinsal_nif::enif_make_int(env, sres),
            ],
        );
        requestor_release(env, h, st, Kind::Writer);
        send_error_waiting_writers(env, h, st, sock_ref, reason);
        st.set_current(Kind::Writer, None);
        st.set_sendfile_handle(None);
        return arinsal_nif::enif_raise_exception(env, reason);
    }
    st.sendfile_counters().waits += 1;
    st.or_write_state(state_bits::SELECTED);
    mk_tuple(
        env,
        &[
            mk_atom(env, "select"),
            arinsal_nif::enif_make_uint64(env, count as u64),
        ],
    )
}

/// `essio_sendfile_ok`.
fn essio_sendfile_ok(env: Env, h: &Handle, st: &mut State, sock: i32, count: usize) -> Term {
    if let Some(current) = st.current_writer() {
        demonitor_process(env, h, current.mon);
        if !activate_next(env, h, st, sock, Kind::Writer) {
            st.set_current(Kind::Writer, None);
        }
    }
    st.reset_write_pkg_max_cnt();
    st.set_sendfile_handle(None);
    esock_make_ok2(env, arinsal_nif::enif_make_uint64(env, count as u64))
}
