//! The send and receive NIFs and their sync I/O bodies, on `ERL_NIF_TERM`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_send, nif_sendto, nif_sendmsg,
// nif_sendv, nif_recv, nif_recvfrom, nif_recvmsg) and
// erts/emulator/nifs/unix/unix_socket_syncio.c (essio_send, essio_sendto, essio_sendmsg,
// essio_sendv, send_check_writer, send_check_result, send_check_ok, send_check_fail,
// send_check_retry, send_error_waiting_writers, essio_recv, essio_recvfrom, essio_recvmsg,
// recv_check_*, recv_init_current_reader, recv_update_current_reader,
// recv_error_current_reader, encode_msg, encode_cmsgs), OTP-29.1.1.

use super::socket_util::{esock_decode_sockaddr, esock_encode_sockaddr};
use super::*;
use arinsal_nif::{ErlNifBinary, ErlNifIOVec};

pub(super) fn badarg(env: Env) -> Term {
    arinsal_nif::enif_make_badarg(env)
}
pub(super) fn is_ref(env: Env, t: Term) -> bool {
    arinsal_nif::enif_is_ref(env, t) != 0
}
/// `IS_IDENTICAL(t, esock_atom_x)`.
pub(super) fn is(t: Term, a: A) -> bool {
    arinsal_nif::enif_is_identical(t, atom(a)) != 0
}
fn mki(env: Env, v: i64) -> Term {
    arinsal_nif::enif_make_int64(env, v)
}
fn mkt2(env: Env, a: Term, b: Term) -> Term {
    mk_tuple(env, &[a, b])
}
/// `esock_make_error_invalid`: `{error, {invalid, What}}`.
pub(super) fn esock_make_error_invalid(env: Env, what: A) -> Term {
    esock_make_error(env, esock_make_invalid(env, what))
}
/// `esock_errno_to_term`.
pub(super) fn errno_atom(env: Env, err: i32) -> Term {
    mk_atom(env, &arinsal_drv::errno_id(err))
}
pub(super) fn last_errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}
/// `GET_INT` of the flags, with the `integer_range` / `badarg` fallbacks.
pub(super) fn get_flags(env: Env, t: Term) -> Result<i32, Term> {
    match get_int_term(env, t) {
        Some(flags) => Ok(flags),
        None if is_integer_term(t) => Err(esock_make_error_integer_range(env, t)),
        None => Err(badarg(env)),
    }
}
/// `ESOCK_ASSERT( enif_self(env, &pid) != NULL )`: a socket NIF runs in a process.
pub(super) fn esock_self(env: Env) -> ErlNifPid {
    self_pid(env).expect("enif_self")
}
/// `GET_BIN` (`enif_inspect_binary`).
fn get_bin(env: Env, t: Term) -> Option<ErlNifBinary> {
    let mut bin = ErlNifBinary::default();
    (arinsal_nif::enif_inspect_binary(env, t, &mut bin) != 0).then_some(bin)
}

// ---------------------------------------------------------------- send

/// `nif_send(Socket, Data, Flags, SendRef)`.
pub(super) fn nif_send(env: Env, argv: &[Term]) -> Term {
    let (sock_ref, send_ref) = (argv[0], argv[3]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !is_ref(env, send_ref) {
        return badarg(env);
    }
    let Some(snd_data) = get_bin(env, argv[1]) else {
        return badarg(env);
    };
    let flags = match get_flags(env, argv[2]) {
        Ok(flags) => flags,
        Err(result) => return result,
    };
    let mut st = h.lock_write();
    essio_send(env, h, &mut st, sock_ref, send_ref, &snd_data, flags, None)
}

/// `nif_sendto(Socket, Data, Dest, Flags, SendRef)`.
pub(super) fn nif_sendto(env: Env, argv: &[Term]) -> Term {
    let (sock_ref, send_ref) = (argv[0], argv[4]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !is_ref(env, send_ref) {
        return badarg(env);
    }
    let Some(snd_data) = get_bin(env, argv[1]) else {
        return badarg(env);
    };
    let flags = match get_flags(env, argv[3]) {
        Ok(flags) => flags,
        Err(result) => return result,
    };
    let Some(remote_addr) = esock_decode_sockaddr(env, argv[2]) else {
        return esock_make_invalid(env, A::sockaddr);
    };
    let mut st = h.lock_write();
    essio_send(
        env,
        h,
        &mut st,
        sock_ref,
        send_ref,
        &snd_data,
        flags,
        Some(&remote_addr),
    )
}

/// `essio_send` and `essio_sendto`.
#[allow(clippy::too_many_arguments)]
fn essio_send(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    send_ref: Term,
    snd_data: &ErlNifBinary,
    flags: i32,
    to: Option<&SockAddr>,
) -> Term {
    let Some(fd) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    if st.connector().is_some() {
        return esock_make_error_invalid(env, A::state);
    }
    if isize::try_from(snd_data.size).is_err() {
        return esock_make_error_invalid(env, A::data_size);
    }
    if let Some(writer_check) = send_check_writer(env, h, st, send_ref) {
        return writer_check;
    }
    st.add_write_tries(1);
    let data = raw::binary_bytes(snd_data);
    let result = raw::with_sock(fd, |s| match to {
        Some(address) => s.send_to_with_flags(data, address, flags),
        None => s.send_with_flags(data, flags),
    });
    let (send_result, save_errno) = match result {
        Ok(n) => (n as isize, 0),
        Err(e) => (-1, e.raw_os_error().unwrap_or(libc::EINVAL)),
    };
    let sent = (send_result, save_errno);
    send_check_result(env, h, st, fd, sent, data.len(), false, sock_ref, send_ref)
}

/// `nif_sendv(Socket, IOV, SendRef)`.
pub(super) fn nif_sendv(env: Env, argv: &[Term]) -> Term {
    let (sock_ref, e_iov, send_ref) = (argv[0], argv[1], argv[2]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !is_ref(env, send_ref) {
        return badarg(env);
    }
    let mut st = h.lock_write();
    essio_sendv(env, h, &mut st, sock_ref, send_ref, e_iov)
}

/// The `enif_inspect_iovec` result, freed (`FREE_IOVEC`) on drop.
pub(super) struct IoVec(pub(super) *mut ErlNifIOVec);
impl Drop for IoVec {
    fn drop(&mut self) {
        arinsal_nif::enif_free_iovec(self.0);
    }
}
/// `enif_inspect_iovec(NULL, iov_max, eIOV, &tail, &iovec)`.
pub(super) fn inspect_iovec(e_iov: Term, iov_max: usize) -> Option<(IoVec, Term)> {
    let mut tail = Term::NIL;
    let mut iovec: *mut ErlNifIOVec = std::ptr::null_mut();
    if arinsal_nif::enif_inspect_iovec(std::ptr::null_mut(), iov_max, e_iov, &mut tail, &mut iovec)
        == 0
        || iovec.is_null()
    {
        return None;
    }
    Some((IoVec(iovec), tail))
}
/// `data.iov_max`.
fn iov_max() -> usize {
    DATA.iov_max.load(Ordering::Relaxed) as usize
}
/// The loop skipping empty binaries at the head of the tail.
fn skip_empty_binaries(env: Env, mut tail: Term) -> Term {
    let (mut head, mut rest) = (Term::NIL, Term::NIL);
    while arinsal_nif::enif_get_list_cell(env, tail, &mut head, &mut rest) != 0
        && get_bin(env, head).is_some_and(|bin| bin.size == 0)
    {
        tail = rest;
    }
    tail
}
/// The iovec count limit and the data size of `essio_sendv` / `essio_sendmsg`.
fn iovec_data_size(h: &Handle, iovec: &IoVec, data_in_tail: bool) -> Option<usize> {
    let iov_max = iov_max();
    if raw::iovec_cnt(iovec.0, None) > iov_max {
        if is_stream(h) {
            raw::iovec_cnt(iovec.0, Some(iov_max));
        } else {
            return None;
        }
    }
    if data_in_tail && !is_stream(h) {
        return None;
    }
    let mut size = 0usize;
    for i in 0..raw::iovec_cnt(iovec.0, None) {
        size = size
            .checked_add(raw::iovec_len(iovec.0, i))
            .filter(|size| isize::try_from(*size).is_ok())?;
    }
    Some(size)
}

/// `essio_sendv`.
fn essio_sendv(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    send_ref: Term,
    e_iov: Term,
) -> Term {
    let Some(fd) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    if st.connector().is_some() {
        return esock_make_error_invalid(env, A::state);
    }
    if let Some(writer_check) = send_check_writer(env, h, st, send_ref) {
        return writer_check;
    }
    let Some((iovec, tail)) = inspect_iovec(e_iov, iov_max()) else {
        return esock_make_invalid(env, A::iov);
    };
    let data_in_tail = arinsal_nif::enif_is_empty_list(env, tail) == 0;
    skip_empty_binaries(env, tail);
    let Some(data_size) = iovec_data_size(h, &iovec, data_in_tail) else {
        return esock_make_invalid(env, A::iov);
    };
    st.add_write_tries(1);
    let sendv_result = raw::sock_sendv(fd, iovec.0);
    let sent = (
        sendv_result,
        if sendv_result < 0 { last_errno() } else { 0 },
    );
    send_check_result(
        env,
        h,
        st,
        fd,
        sent,
        data_size,
        data_in_tail,
        sock_ref,
        send_ref,
    )
}

/// `nif_sendmsg(Socket, Msg, Flags, SendRef, IOV)`.
pub(super) fn nif_sendmsg(env: Env, argv: &[Term]) -> Term {
    let (sock_ref, e_msg, send_ref, e_iov) = (argv[0], argv[1], argv[3], argv[4]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !is_ref(env, send_ref) || arinsal_nif::enif_is_map(env, e_msg) == 0 {
        return badarg(env);
    }
    let flags = match get_flags(env, argv[2]) {
        Ok(flags) => flags,
        Err(result) => return result,
    };
    let mut st = h.lock_write();
    essio_sendmsg(env, h, &mut st, sock_ref, send_ref, e_msg, flags, e_iov)
}

/// `essio_sendmsg`.
#[allow(clippy::too_many_arguments)]
fn essio_sendmsg(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    send_ref: Term,
    e_msg: Term,
    flags: i32,
    e_iov: Term,
) -> Term {
    let Some(fd) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    if st.connector().is_some() {
        return esock_make_error_invalid(env, A::state);
    }
    if let Some(writer_check) = send_check_writer(env, h, st, send_ref) {
        return writer_check;
    }
    let addr = match map_value(env, e_msg, A::addr) {
        None => None,
        Some(e_addr) => match esock_decode_sockaddr(env, e_addr) {
            Some(addr) => Some(addr),
            None => return esock_make_invalid(env, A::addr),
        },
    };
    let Some((iovec, tail)) = inspect_iovec(e_iov, iov_max()) else {
        return esock_make_invalid(env, A::iov);
    };
    let tail = skip_empty_binaries(env, tail);
    let data_in_tail = arinsal_nif::enif_is_empty_list(env, tail) == 0;
    let Some(data_size) = iovec_data_size(h, &iovec, data_in_tail) else {
        return esock_make_invalid(env, A::iov);
    };
    // The optional `ctrl`, decoded into a `wCtrlSz` buffer.
    let mut ctrl_buf = None;
    let mut ctrl_buf_used = 0;
    if let Some(e_ctrl) = map_value(env, e_msg, A::ctrl) {
        let mut buf = vec![0u8; st.w_ctrl_sz()];
        match decode_cmsghdrs(env, e_ctrl, &mut buf) {
            Some(used) => ctrl_buf_used = used,
            None => return esock_make_invalid(env, A::ctrl),
        }
        ctrl_buf = Some(buf);
    }
    st.add_write_tries(1);
    let sendmsg_result = raw::sock_sendmsg(
        fd,
        addr.as_ref(),
        iovec.0,
        ctrl_buf.as_deref().map(|buf| &buf[..ctrl_buf_used]),
        flags,
    );
    let sent = (
        sendmsg_result,
        if sendmsg_result < 0 { last_errno() } else { 0 },
    );
    send_check_result(
        env,
        h,
        st,
        fd,
        sent,
        data_size,
        data_in_tail,
        sock_ref,
        send_ref,
    )
}

/// `send_check_writer`: `Some` is the result to return, `None` means this process is
/// the current writer or there is none.
pub(super) fn send_check_writer(
    env: Env,
    h: &Handle,
    st: &mut State,
    send_ref: Term,
) -> Option<Term> {
    let current = st.current_writer()?;
    let caller = esock_self(env);
    if current.pid == caller {
        return None;
    }
    if st.search4pid(Kind::Writer, &caller) {
        return Some(esock_raise_invalid(env, A::state));
    }
    st.push(env, h, Kind::Writer, &caller, send_ref);
    Some(atom(A::select))
}

/// `send_check_result`: `sent` is the send result and the saved `sock_errno()`.
#[allow(clippy::too_many_arguments)]
pub(super) fn send_check_result(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    (send_result, save_errno): (isize, i32),
    data_size: usize,
    data_in_tail: bool,
    sock_ref: Term,
    send_ref: Term,
) -> Term {
    if send_result < 0 {
        if save_errno != libc::EAGAIN && save_errno != libc::EINTR {
            send_check_fail(env, h, st, save_errno, sock_ref)
        } else {
            send_check_retry(env, h, st, fd, -1, sock_ref, send_ref)
        }
    } else {
        let written = send_result as usize;
        debug_assert!(data_size >= written);
        if written < data_size {
            send_check_retry(env, h, st, fd, send_result, sock_ref, send_ref)
        } else if data_in_tail {
            send_check_retry(env, h, st, fd, send_result, sock_ref, atom(A::iov))
        } else {
            send_check_ok(env, h, st, fd, written, sock_ref)
        }
    }
}

/// `send_check_ok`.
fn send_check_ok(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    written: usize,
    sock_ref: Term,
) -> Term {
    st.add_write_pkg(1);
    st.add_write_byte(written as u64);
    st.add_write_pkg_max_cnt(written as u64);
    st.finish_write_pkg_max();
    if let Some(current) = st.current_writer() {
        demonitor_process(env, h, current.mon);
    }
    if !activate_next(env, h, st, fd, Kind::Writer, sock_ref) {
        st.set_current(Kind::Writer, None);
    }
    atom(A::ok)
}

/// `send_check_fail`.
fn send_check_fail(env: Env, h: &Handle, st: &mut State, save_errno: i32, sock_ref: Term) -> Term {
    st.add_write_fails(1);
    let reason = errno_atom(env, save_errno);
    if save_errno != libc::EINVAL && st.current_writer().is_some() {
        requestor_release(env, h, st, Kind::Writer);
        send_error_waiting_writers(env, h, st, sock_ref, reason);
        st.set_current(Kind::Writer, None);
    }
    esock_make_error(env, reason)
}

/// `send_error_waiting_writers`: abort every queued writer.
pub(super) fn send_error_waiting_writers(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    reason: Term,
) {
    while let Some(mut req) = st.qpop(Kind::Writer) {
        send_abort_msg(env, sock_ref, &mut req, reason);
        demonitor_process(env, h, req.mon);
    }
}

/// `send_check_retry`: `written` is -1 when the send would have blocked.
#[allow(clippy::too_many_arguments)]
fn send_check_retry(
    env: Env,
    h: &Handle,
    st: &mut State,
    fd: i32,
    written: isize,
    sock_ref: Term,
    send_ref: Term,
) -> Term {
    if written >= 0 {
        st.add_write_pkg_max_cnt(written as u64);
        if !is_stream(h) {
            st.finish_write_pkg_max();
            st.add_write_pkg(1);
            st.add_write_byte(written as u64);
            if let Some(current) = st.current_writer() {
                demonitor_process(env, h, current.mon);
            }
            if !activate_next(env, h, st, fd, Kind::Writer, sock_ref) {
                st.set_current(Kind::Writer, None);
            }
            return esock_make_ok2(env, mki(env, written as i64));
        }
    }
    match st.current_writer() {
        None => {
            let pid = esock_self(env);
            let mon = monitor_process(env, h, &pid);
            st.set_current(Kind::Writer, Some(Requestor::new(pid, mon, send_ref)));
        }
        Some(_) => st.set_current_ref(Kind::Writer, send_ref),
    }
    if is(send_ref, A::iov) {
        return mkt2(env, atom(A::iov), mki(env, written.max(0) as i64));
    }
    let sres = select_write(env, h, fd, None, sock_ref, send_ref);
    if sres < 0 {
        if let Some(current) = st.current_writer() {
            demonitor_process(env, h, current.mon);
        }
        let reason = mkt2(env, atom(A::select_write), mki(env, sres.into()));
        requestor_release(env, h, st, Kind::Writer);
        send_error_waiting_writers(env, h, st, sock_ref, reason);
        st.set_current(Kind::Writer, None);
        return arinsal_nif::enif_raise_exception(env, reason);
    }
    st.add_write_waits(1);
    st.or_write_state(state_bits::SELECTED);
    if written >= 0 {
        mkt2(env, atom(A::select), mki(env, written as i64))
    } else {
        atom(A::select)
    }
}

// ---------------------------------------------------------------- recv

/// `recvRef` must be a reference or the atom `zero`.
pub(super) fn recv_ref_ok(env: Env, recv_ref: Term) -> bool {
    is_ref(env, recv_ref) || is(recv_ref, A::zero)
}
/// `GET_UINT64` fitting `ssize_t`.
fn get_len(env: Env, t: Term) -> Option<Result<usize, Term>> {
    let mut elen = 0u64;
    if arinsal_nif::enif_get_uint64(env, t, &mut elen) == 0 {
        return None;
    }
    Some(match isize::try_from(elen) {
        Ok(len) => Ok(len as usize),
        Err(_) => Err(esock_make_error_integer_range(
            env,
            arinsal_nif::enif_make_uint64(env, elen),
        )),
    })
}
/// The `len` / `flags` arguments of `nif_recv` and `nif_recvfrom`.
fn recv_len_flags(env: Env, e_len: Term, e_flags: Term) -> Result<(usize, i32), Term> {
    let len = get_len(env, e_len);
    let flags = get_int_term(env, e_flags);
    match (len, flags) {
        (Some(len), Some(flags)) => Ok((len?, flags)),
        (len, _) => {
            if !is_integer_term(e_len) || !is_integer_term(e_flags) {
                Err(badarg(env))
            } else if len.is_none() {
                Err(esock_make_error_integer_range(env, e_len))
            } else {
                Err(esock_make_error_integer_range(env, e_flags))
            }
        }
    }
}

/// `nif_recv(Socket, Length, Flags, RecvRef)`.
pub(super) fn nif_recv(env: Env, argv: &[Term]) -> Term {
    nif_recv_or_from(env, argv, false)
}
/// `nif_recvfrom(Socket, BufSz, Flags, RecvRef)`.
pub(super) fn nif_recvfrom(env: Env, argv: &[Term]) -> Term {
    nif_recv_or_from(env, argv, true)
}
fn nif_recv_or_from(env: Env, argv: &[Term], from: bool) -> Term {
    let (sock_ref, recv_ref) = (argv[0], argv[3]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !recv_ref_ok(env, recv_ref) {
        return badarg(env);
    }
    let (len, flags) = match recv_len_flags(env, argv[1], argv[2]) {
        Ok(decoded) => decoded,
        Err(result) => return result,
    };
    let mut st = h.lock_read();
    let rx = Receiver::new(env, h, &st, sock_ref, recv_ref);
    if from {
        rx.essio_recvfrom(&mut st, len, flags)
    } else {
        rx.essio_recv(&mut st, len, flags)
    }
}

/// `nif_recvmsg(Socket, BufSz, CtrlSz, Flags, RecvRef)`.
pub(super) fn nif_recvmsg(env: Env, argv: &[Term]) -> Term {
    let (sock_ref, e_buf_sz, e_ctrl_sz, recv_ref) = (argv[0], argv[1], argv[2], argv[4]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !recv_ref_ok(env, recv_ref) {
        return badarg(env);
    }
    let buf_sz = match get_len(env, e_buf_sz) {
        Some(Ok(size)) => size,
        Some(Err(result)) => return result,
        None if is_integer_term(e_buf_sz) => return esock_make_error_integer_range(env, e_buf_sz),
        None => return badarg(env),
    };
    let ctrl_sz = match get_len(env, e_ctrl_sz) {
        Some(Ok(size)) => size,
        Some(Err(result)) => return result,
        None if is_integer_term(e_ctrl_sz) => {
            return esock_make_error_integer_range(env, e_ctrl_sz);
        }
        None => return badarg(env),
    };
    let flags = match get_flags(env, argv[3]) {
        Ok(flags) => flags,
        Err(result) => return result,
    };
    let mut st = h.lock_read();
    let rx = Receiver::new(env, h, &st, sock_ref, recv_ref);
    rx.essio_recvmsg(&mut st, buf_sz, ctrl_sz, flags)
}

/// What `essio_recv`, `essio_recvfrom` and `essio_recvmsg` share for one call.
pub(super) struct Receiver<'a> {
    env: Env,
    h: &'a Handle,
    sock_ref: Term,
    recv_ref: Term,
    zero: bool,
    stream: bool,
    select_read: bool,
}

impl<'a> Receiver<'a> {
    pub(super) fn new(env: Env, h: &'a Handle, st: &State, sock_ref: Term, recv_ref: Term) -> Self {
        Receiver {
            env,
            h,
            sock_ref,
            recv_ref,
            zero: is(recv_ref, A::zero),
            stream: is_stream(h),
            select_read: st.select_read(),
        }
    }

    /// `essio_recv`.
    fn essio_recv(&self, st: &mut State, len: usize, flags: i32) -> Term {
        let buf_sz = if len != 0 { len } else { st.r_buf_sz() };
        let fd = match self.recv_check_entry(st) {
            Ok(fd) => fd,
            Err(ret) => return ret,
        };
        let ok = st.recv_alloc_buf(buf_sz);
        assert!(ok, "recv_alloc_buf");
        st.add_read_tries(1);
        let buf = st.recv_buf_ptr();
        let read_result = raw::sock_recv(fd, buf, flags);
        let save_errno = if read_result < 0 { last_errno() } else { 0 };
        if let Err(ret) = self.recv_check_result(st, fd, read_result, save_errno) {
            return ret;
        }
        let bin = st
            .recv_create_bin(read_result as usize)
            .expect("recv_create_bin");
        if bin.size < buf.1 {
            self.recv_check_partial(st, fd, len, bin)
        } else {
            self.recv_check_full(st, fd, len, bin)
        }
    }

    /// `essio_recvfrom`.
    fn essio_recvfrom(&self, st: &mut State, len: usize, flags: i32) -> Term {
        let env = self.env;
        let buf_sz = if len != 0 { len } else { st.r_buf_sz() };
        let fd = match self.recv_check_entry(st) {
            Ok(fd) => fd,
            Err(ret) => return ret,
        };
        let ok = st.recv_alloc_buf(buf_sz);
        assert!(ok, "recv_alloc_buf");
        st.add_read_tries(1);
        let mut from_addr = raw::zeroed_storage();
        let mut from_addr_len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        let read_result = raw::sock_recvfrom(
            fd,
            st.recv_buf_ptr(),
            flags,
            &mut from_addr,
            &mut from_addr_len,
        );
        let save_errno = if read_result < 0 { last_errno() } else { 0 };
        if let Err(ret) = self.recv_check_result(st, fd, read_result, save_errno) {
            return ret;
        }
        let mut bin = st
            .recv_create_bin(read_result as usize)
            .expect("recv_create_bin");
        st.set_r_num_cnt(0);
        st.add_read_pkg(1);
        st.add_read_byte(bin.size as u64);
        st.bump_read_pkg_max(bin.size as u64);
        let e_addr =
            esock_encode_sockaddr(env, raw::storage_bytes(&from_addr), from_addr_len as usize);
        let ret = mkt2(env, e_addr, arinsal_nif::enif_make_binary(env, &mut bin));
        self.recv_done(st, fd, ret)
    }

    /// `essio_recvmsg`.
    fn essio_recvmsg(&self, st: &mut State, buf_len: usize, ctrl_len: usize, flags: i32) -> Term {
        let env = self.env;
        let buf_sz = if buf_len != 0 { buf_len } else { st.r_buf_sz() };
        let ctrl_sz = if ctrl_len != 0 {
            ctrl_len
        } else {
            st.r_ctrl_sz()
        };
        let fd = match self.recv_check_entry(st) {
            Ok(fd) => fd,
            Err(ret) => return ret,
        };
        let ok = st.recv_alloc_buf(buf_sz);
        assert!(ok, "recv_alloc_buf");
        let mut ctrl = ErlNifBinary::default();
        assert!(arinsal_nif::enif_alloc_binary(ctrl_sz, &mut ctrl) != 0);
        st.add_read_tries(1);
        let mut addr = raw::zeroed_storage();
        let (read_result, addr_len, msg_flags, ctrl_used) =
            raw::sock_recvmsg(fd, st.recv_buf_ptr(), &ctrl, flags, &mut addr);
        let save_errno = if read_result < 0 { last_errno() } else { 0 };
        if let Err(ret) = self.recv_check_result(st, fd, read_result, save_errno) {
            arinsal_nif::enif_release_binary(&mut ctrl);
            return ret;
        }
        let mut bin = st
            .recv_create_bin(read_result as usize)
            .expect("recv_create_bin");
        st.set_r_num_cnt(0);
        st.add_read_pkg(1);
        st.add_read_byte(read_result as u64);
        st.bump_read_pkg_max(read_result as u64);
        let ret = encode_msg(
            env,
            &addr,
            addr_len as usize,
            msg_flags,
            &mut bin,
            &mut ctrl,
            ctrl_used,
        );
        self.recv_done(st, fd, ret)
    }

    /// The tail of `essio_recvfrom` / `essio_recvmsg`: `{select_read, Ret}` or `{ok, Ret}`.
    pub(super) fn recv_done(&self, st: &mut State, fd: i32, ret: Term) -> Term {
        if self.select_read && !self.zero {
            let ret = mkt2(self.env, atom(A::select_read), ret);
            self.recv_check_select(st, fd, ret)
        } else {
            self.recv_update_current_reader(st, fd);
            esock_make_ok2(self.env, ret)
        }
    }

    /// `recv_check_entry`: `Err(result)` when the call is done without reading.
    pub(super) fn recv_check_entry(&self, st: &mut State) -> Result<i32, Term> {
        let env = self.env;
        let Some(fd) = st.open_sock(st.read_state()) else {
            return Err(esock_make_error_closed(env));
        };
        if st.current_acceptor().is_some() {
            return Err(esock_make_error_invalid(env, A::state));
        }
        if let Some(current) = st.current_reader() {
            let caller = esock_self(env);
            if current.pid != caller {
                if st.search4pid(Kind::Reader, &caller) {
                    return Err(esock_raise_invalid(env, A::state));
                }
                if self.zero {
                    return Err(atom(A::timeout));
                }
                st.push(env, self.h, Kind::Reader, &caller, self.recv_ref);
                return Err(atom(A::select));
            }
        }
        Ok(fd)
    }

    /// `recv_check_result`: end of stream and receive errors.
    pub(super) fn recv_check_result(
        &self,
        st: &mut State,
        fd: i32,
        read_result: isize,
        save_errno: i32,
    ) -> Result<(), Term> {
        if read_result == 0 && self.stream {
            let reason = atom(A::closed);
            st.add_read_fails(1);
            self.recv_error_current_reader(st, reason);
            Err(esock_make_error(self.env, reason))
        } else if read_result < 0 {
            Err(self.recv_check_fail(st, fd, save_errno))
        } else {
            Ok(())
        }
    }

    /// `recv_check_full`: the buffer was filled.
    fn recv_check_full(&self, st: &mut State, fd: i32, len: usize, bin: ErlNifBinary) -> Term {
        if len == 0 && self.stream {
            self.recv_check_full_maybe_done(st, fd, bin)
        } else {
            self.recv_check_full_done(st, fd, bin)
        }
    }

    /// `recv_check_full_maybe_done`: `{more, Bin}` until `rNum` buffers were read.
    fn recv_check_full_maybe_done(&self, st: &mut State, fd: i32, mut bin: ErlNifBinary) -> Term {
        st.add_read_byte(bin.size as u64);
        st.add_read_pkg_max_cnt(bin.size as u64);
        st.set_r_num_cnt(st.r_num_cnt() + 1);
        if st.r_num_cnt() >= st.r_num() {
            self.recv_check_full_done(st, fd, bin)
        } else {
            self.recv_init_current_reader(st);
            let bin = arinsal_nif::enif_make_binary(self.env, &mut bin);
            mkt2(self.env, atom(A::more), bin)
        }
    }

    /// `recv_check_full_done`: `{ok | select_read, Bin}`.
    fn recv_check_full_done(&self, st: &mut State, fd: i32, mut bin: ErlNifBinary) -> Term {
        st.set_r_num_cnt(0);
        st.add_read_pkg(1);
        st.add_read_byte(bin.size as u64);
        st.add_read_pkg_max_cnt(bin.size as u64);
        st.finish_read_pkg_max();
        let data = arinsal_nif::enif_make_binary(self.env, &mut bin);
        self.recv_done(st, fd, data)
    }

    /// `recv_check_fail`: a receive error, or would block.
    fn recv_check_fail(&self, st: &mut State, fd: i32, save_errno: i32) -> Term {
        st.set_r_num_cnt(0);
        if save_errno == libc::EAGAIN || save_errno == libc::EWOULDBLOCK {
            if self.zero {
                self.recv_update_current_reader(st, fd);
                atom(A::timeout)
            } else {
                self.recv_check_select(st, fd, atom(A::select))
            }
        } else {
            st.add_read_fails(1);
            let reason = errno_atom(self.env, save_errno);
            self.recv_error_current_reader(st, reason);
            esock_make_error(self.env, reason)
        }
    }

    /// `recv_check_select`: select for more data and return `msg`, or raise.
    fn recv_check_select(&self, st: &mut State, fd: i32, msg: Term) -> Term {
        let sres = select_read(self.env, self.h, fd, None, self.sock_ref, self.recv_ref);
        if sres < 0 {
            self.recv_update_current_reader(st, fd);
            let reason = mkt2(self.env, atom(A::select_read), mki(self.env, sres.into()));
            return arinsal_nif::enif_raise_exception(self.env, reason);
        }
        self.recv_init_current_reader(st);
        st.or_read_state(state_bits::SELECTED);
        msg
    }

    /// `recv_check_partial`: the buffer was not filled.
    fn recv_check_partial(
        &self,
        st: &mut State,
        fd: i32,
        len: usize,
        mut bin: ErlNifBinary,
    ) -> Term {
        let env = self.env;
        st.set_r_num_cnt(0);
        st.add_read_byte(bin.size as u64);
        st.add_read_pkg_max_cnt(bin.size as u64);
        st.finish_read_pkg_max();
        let data = arinsal_nif::enif_make_binary(env, &mut bin);
        if self.stream && len > 0 {
            if self.zero {
                st.add_read_pkg(1);
                self.recv_update_current_reader(st, fd);
                mkt2(env, atom(A::timeout), data)
            } else {
                self.recv_check_select(st, fd, mkt2(env, atom(A::select), data))
            }
        } else {
            st.add_read_pkg(1);
            self.recv_done(st, fd, data)
        }
    }

    /// `recv_init_current_reader`.
    fn recv_init_current_reader(&self, st: &mut State) {
        match st.current_reader() {
            None => {
                let caller = esock_self(self.env);
                let mon = monitor_process(self.env, self.h, &caller);
                st.set_current(
                    Kind::Reader,
                    Some(Requestor::new(caller, mon, self.recv_ref)),
                );
            }
            Some(_) => st.set_current_ref(Kind::Reader, self.recv_ref),
        }
    }

    /// `recv_update_current_reader`.
    fn recv_update_current_reader(&self, st: &mut State, fd: i32) {
        if let Some(current) = st.current_reader() {
            demonitor_process(self.env, self.h, current.mon);
            if !activate_next(self.env, self.h, st, fd, Kind::Reader, self.sock_ref) {
                st.set_current(Kind::Reader, None);
            }
        }
    }

    /// `recv_error_current_reader`: abort every waiting reader with `reason`.
    fn recv_error_current_reader(&self, st: &mut State, reason: Term) {
        if st.current_reader().is_some() {
            requestor_release(self.env, self.h, st, Kind::Reader);
            while let Some(mut req) = st.qpop(Kind::Reader) {
                send_abort_msg(self.env, self.sock_ref, &mut req, reason);
                demonitor_process(self.env, self.h, req.mon);
            }
            st.set_current(Kind::Reader, None);
        }
    }
}

/// `encode_msg`: `#{iov => [Bin], ctrl => Ctrl, flags => Flags[, addr => Addr]}`.
pub(super) fn encode_msg(
    env: Env,
    addr: &libc::sockaddr_storage,
    addr_len: usize,
    msg_flags: i32,
    data: &mut ErlNifBinary,
    ctrl: &mut ErlNifBinary,
    ctrl_used: usize,
) -> Term {
    let e_iov = {
        let bin = arinsal_nif::enif_make_binary(env, data);
        arinsal_nif::enif_make_list_from_array(env, &bin, 1)
    };
    let e_ctrl = encode_cmsgs(env, ctrl, ctrl_used);
    let e_flags = encode_msg_flags(env, msg_flags);
    let mut keys = vec![atom(A::iov), atom(A::ctrl), atom(A::flags)];
    let mut vals = vec![e_iov, e_ctrl, e_flags];
    if addr_len > 0 {
        keys.push(atom(A::addr));
        vals.push(esock_encode_sockaddr(
            env,
            raw::storage_bytes(addr),
            addr_len,
        ));
    }
    let mut out = Term::NIL;
    let made = arinsal_nif::enif_make_map_from_arrays(
        env,
        keys.as_ptr(),
        vals.as_ptr(),
        keys.len(),
        &mut out,
    );
    debug_assert!(made != 0);
    out
}

/// `esock_encode_msg_flags`: the names of the `esock_msg_flags` bits set in `msg_flags`, then
/// the remaining bits as an integer.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_encode_msg_flags), OTP-29.1.1.
fn encode_msg_flags(env: Env, mut msg_flags: i32) -> Term {
    if msg_flags == 0 {
        return Term::NIL;
    }
    let mut flags = Vec::new();
    for &(flag_name, f) in supports::ESOCK_MSG_FLAGS {
        if f != 0 && msg_flags & f == f {
            msg_flags &= !f;
            flags.push(atom(flag_name));
        }
        if msg_flags == 0 {
            break;
        }
    }
    if msg_flags != 0 {
        flags.push(mki(env, msg_flags.into()));
    }
    arinsal_nif::enif_make_list_from_array(env, flags.as_ptr(), flags.len() as u32)
}

/// One `cmsg()` map of `encode_cmsgs` / `esock_getopt_pktoptions`: `esock_encode_level`, the
/// type and value of `esock_encode_cmsg`, and `data` as a sub-binary of the whole control
/// buffer `e_ctrl_buf`.
pub(super) fn encode_cmsghdr(
    env: Env,
    e_ctrl_buf: Term,
    level: i32,
    type_: i32,
    data: &[u8],
    data_pos: usize,
) -> Term {
    let e_level = socket_util::esock_encode_level(env, level);
    let e_data = arinsal_nif::enif_make_sub_binary(env, e_ctrl_buf, data_pos, data.len());
    let (e_type, e_value) = cmsg::esock_encode_cmsg(env, level, type_, data);
    let keys = [A::level, A::r#type, A::data, A::value];
    match e_value {
        Some(e_value) => socket_util::mk_map(env, &keys, &[e_level, e_type, e_data, e_value]),
        None => socket_util::mk_map(env, &keys[..3], &[e_level, e_type, e_data]),
    }
}

/// `encode_cmsgs`: the control messages of the first `controllen` bytes of `ctrl` as a list of
/// `cmsg()` maps, walked with `CMSG_FIRSTHDR`/`CMSG_NXTHDR`; a header reaching past
/// `controllen` ends the list with `bad_data`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (encode_cmsgs), OTP-29.1.1.
fn encode_cmsgs(env: Env, ctrl: &mut ErlNifBinary, controllen: usize) -> Term {
    let e_ctrl_buf = arinsal_nif::enif_make_binary(env, ctrl);
    let ctrl_bin = get_bin(env, e_ctrl_buf).expect("MKBIN makes a binary");
    let bytes = raw::binary_bytes(&ctrl_bin);
    let mut cmsghdrs = Vec::new();
    let mut current = cmsg::cmsg_firsthdr(controllen);
    while let Some(off) = current {
        let (len, level, type_) = cmsg::cmsg_header(bytes, off);
        if off + len > controllen {
            cmsghdrs.push(atom(A::bad_data));
            break;
        }
        let data_pos = off + cmsg::CMSG_DATA_OFF;
        let data = &bytes[data_pos..off + len];
        cmsghdrs.push(encode_cmsghdr(
            env, e_ctrl_buf, level, type_, data, data_pos,
        ));
        current = cmsg::cmsg_nxthdr(bytes, controllen, off);
    }
    arinsal_nif::enif_make_list_from_array(env, cmsghdrs.as_ptr(), cmsghdrs.len() as u32)
}

/// `decode_cmsghdrs`: each `cmsg()` of the list `e_cmsg` encoded into `buf` (`wCtrlSz`
/// bytes) one after the other; the bytes used, or `None` (`FALSE`) on any bad element.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (decode_cmsghdrs), OTP-29.1.1.
pub(super) fn decode_cmsghdrs(env: Env, e_cmsg: Term, buf: &mut [u8]) -> Option<usize> {
    let mut len = 0;
    if arinsal_nif::enif_get_list_length(env, e_cmsg, &mut len) == 0 {
        return None;
    }
    let (mut list, mut tot_used) = (e_cmsg, 0);
    for _ in 0..len {
        let (mut elem, mut tail) = (Term::NIL, Term::NIL);
        if arinsal_nif::enif_get_list_cell(env, list, &mut elem, &mut tail) == 0 {
            return None;
        }
        let used = decode_cmsghdr(env, elem, &mut buf[tot_used..])?;
        list = tail;
        tot_used += used;
    }
    Some(tot_used)
}

/// `decode_cmsghdr`: one `#{level, type, data | value}` map at the start of `buf`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (decode_cmsghdr), OTP-29.1.1.
fn decode_cmsghdr(env: Env, e_cmsg: Term, buf: &mut [u8]) -> Option<usize> {
    let e_level = map_value(env, e_cmsg, A::level)?;
    let e_type = map_value(env, e_cmsg, A::r#type)?;
    let level = options::esock_decode_level(env, e_level)?;
    match map_value(env, e_cmsg, A::data) {
        None => {
            let e_value = map_value(env, e_cmsg, A::value)?;
            decode_cmsghdr_value(env, level, e_type, e_value, buf)
        }
        Some(e_data) => {
            if map_value(env, e_cmsg, A::value).is_some() {
                return None;
            }
            decode_cmsghdr_data(env, level, e_type, e_data, buf)
        }
    }
}

/// `decode_cmsghdr_value`: an atom type with a decode function in the level's table.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (decode_cmsghdr_value), OTP-29.1.1.
fn decode_cmsghdr_value(
    env: Env,
    level: i32,
    e_type: Term,
    e_value: Term,
    buf: &mut [u8],
) -> Option<usize> {
    if arinsal_nif::enif_is_atom(env, e_type) == 0 {
        return None;
    }
    let table = cmsg::esock_lookup_cmsg_table(level)?;
    let spec = cmsg::esock_lookup_cmsg_spec(table, e_type)?;
    let used = (spec.decode?)(env, e_value, buf)?;
    cmsg::set_cmsg_level_type(buf, level, spec.type_);
    Some(used)
}

/// `decode_cmsghdr_data`: an integer type or a known atom type, with a binary, integer or
/// boolean as the data.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (decode_cmsghdr_data), OTP-29.1.1.
fn decode_cmsghdr_data(
    env: Env,
    level: i32,
    e_type: Term,
    e_data: Term,
    buf: &mut [u8],
) -> Option<usize> {
    let type_ = match get_int_term(env, e_type) {
        Some(type_) => type_,
        None => {
            if arinsal_nif::enif_is_atom(env, e_type) == 0 {
                return None;
            }
            let table = cmsg::esock_lookup_cmsg_table(level)?;
            cmsg::esock_lookup_cmsg_spec(table, e_type)?.type_
        }
    };
    let used = if let Some(bin) = get_bin(env, e_data) {
        let (used, data) = cmsg::esock_init_cmsghdr(buf, bin.size)?;
        data.copy_from_slice(raw::binary_bytes(&bin));
        used
    } else {
        cmsg::esock_cmsg_decode_int(env, e_data, buf)
            .or_else(|| cmsg::esock_cmsg_decode_bool(env, e_data, buf))?
    };
    cmsg::set_cmsg_level_type(buf, level, type_);
    Some(used)
}
