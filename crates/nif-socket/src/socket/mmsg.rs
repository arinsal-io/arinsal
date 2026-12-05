//! `nif_sendmmsg` / `nif_recvmmsg` and their syncio bodies.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_sendmmsg, nif_recvmmsg,
// ESOCK_MMSG_DIRTY_THRESHOLD) and erts/emulator/nifs/unix/unix_socket_syncio.c
// (essio_sendmmsg, essio_recvmmsg, ESOCK_MMSG_MAX), OTP-29.1.1.

use super::syncio::{badarg, get_flags, is_ref, recv_ref_ok};
use super::*;
#[cfg(target_os = "linux")]
use arinsal_nif::ErlNifBinary;
use std::ffi::c_int;

/// `ESOCK_MMSG_DIRTY_THRESHOLD`: above this many messages the call moves to a dirty I/O
/// scheduler.
const ESOCK_MMSG_DIRTY_THRESHOLD: u32 = 64;

/// `ESOCK_MMSG_MAX`: at most this many messages per `sendmmsg`/`recvmmsg` call.
#[cfg(target_os = "linux")]
const ESOCK_MMSG_MAX: u32 = 1024;

/// `nif_sendmmsg(Socket, Msgs, Flags, SendRef)`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_sendmmsg), OTP-29.1.1.
pub(super) extern "C" fn nif_sendmmsg(env: Env, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let (sock_ref, e_msgs, send_ref) = (args[0], args[1], args[3]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !is_ref(env, send_ref) || arinsal_nif::enif_is_list(env, e_msgs) == 0 {
        return badarg(env);
    }
    let flags = match get_flags(env, args[2]) {
        Ok(flags) => flags,
        Err(result) => return result,
    };
    if raw::enif_thread_type() == raw::ERL_NIF_THR_NORMAL_SCHEDULER {
        let mut msg_count = 0u32;
        if arinsal_nif::enif_get_list_length(env, e_msgs, &mut msg_count) == 0 {
            return badarg(env);
        }
        if msg_count > ESOCK_MMSG_DIRTY_THRESHOLD {
            return raw::enif_schedule_nif(
                env,
                c"sendmmsg",
                arinsal_nif::ERL_NIF_DIRTY_JOB_IO_BOUND as c_int,
                nif_sendmmsg,
                args,
            );
        }
    }
    let mut st = h.lock_write();
    essio_sendmmsg(env, h, &mut st, sock_ref, send_ref, e_msgs, flags)
}

/// `nif_recvmmsg(Socket, VLen, BufSz, CtrlSz, Flags, RecvRef)`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_recvmmsg), OTP-29.1.1.
pub(super) extern "C" fn nif_recvmmsg(env: Env, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let (sock_ref, recv_ref) = (args[0], args[5]);
    let Some(h) = raw::get_resource(env, sock_ref) else {
        return badarg(env);
    };
    if !recv_ref_ok(env, recv_ref) {
        return badarg(env);
    }
    let get_uint64 = |t: Term| {
        let mut value = 0u64;
        (arinsal_nif::enif_get_uint64(env, t, &mut value) != 0).then_some(value)
    };
    let (e_vlen, e_buf_sz, e_ctrl_sz, flags) = (
        get_uint64(args[1]),
        get_uint64(args[2]),
        get_uint64(args[3]),
        get_int_term(env, args[4]),
    );
    let (Some(e_vlen), Some(e_buf_sz), Some(e_ctrl_sz), Some(flags)) =
        (e_vlen, e_buf_sz, e_ctrl_sz, flags)
    else {
        if !args[1..5].iter().all(|&t| is_integer_term(t)) {
            return badarg(env);
        }
        let bad = [e_vlen, e_buf_sz, e_ctrl_sz]
            .iter()
            .position(Option::is_none)
            .map_or(4, |i| i + 1);
        return esock_make_error_integer_range(env, args[bad]);
    };
    let vlen = e_vlen as u32;
    if u64::from(vlen) != e_vlen || vlen == 0 {
        return esock_make_error_integer_range(env, args[1]);
    }
    // `(ssize_t) eBufSz` / `(ssize_t) eCtrlSz` must round-trip.
    if isize::try_from(e_buf_sz).is_err() {
        return esock_make_error_integer_range(env, arinsal_nif::enif_make_uint64(env, e_buf_sz));
    }
    if isize::try_from(e_ctrl_sz).is_err() {
        return esock_make_error_integer_range(env, arinsal_nif::enif_make_uint64(env, e_ctrl_sz));
    }
    if vlen > ESOCK_MMSG_DIRTY_THRESHOLD
        && raw::enif_thread_type() == raw::ERL_NIF_THR_NORMAL_SCHEDULER
    {
        return raw::enif_schedule_nif(
            env,
            c"recvmmsg",
            arinsal_nif::ERL_NIF_DIRTY_JOB_IO_BOUND as c_int,
            nif_recvmmsg,
            args,
        );
    }
    let mut st = h.lock_read();
    essio_recvmmsg(
        env,
        h,
        &mut st,
        sock_ref,
        recv_ref,
        vlen,
        e_buf_sz as usize,
        e_ctrl_sz as usize,
        flags,
    )
}

/// `essio_sendmmsg`: each message's `addr`, `iov` and `ctrl`, one `sendmmsg` call, and
/// `ok` or `{ok, [{Index, Written}]}` for the messages sent short.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_sendmmsg), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn essio_sendmmsg(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    send_ref: Term,
    e_msgs: Term,
    flags: i32,
) -> Term {
    let Some(fd) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    if st.connector().is_some() {
        return syncio::esock_make_error_invalid(env, A::state);
    }
    if let Some(writer_check) = syncio::send_check_writer(env, h, st, send_ref) {
        return writer_check;
    }
    let mut msgs = Vec::new();
    let mut tail = e_msgs;
    while arinsal_nif::enif_is_empty_list(env, tail) == 0 {
        let mut e_msg = Term::NIL;
        if arinsal_nif::enif_get_list_cell(env, tail, &mut e_msg, &mut tail) == 0
            || arinsal_nif::enif_is_map(env, e_msg) == 0
        {
            return badarg(env);
        }
        msgs.push(e_msg);
    }
    if msgs.is_empty() {
        return atom(A::ok);
    }
    msgs.truncate(ESOCK_MMSG_MAX as usize);
    let iov_max = DATA.iov_max.load(Ordering::Relaxed) as usize;
    let mut addrs = Vec::with_capacity(msgs.len());
    let mut iovecs = Vec::with_capacity(msgs.len());
    // `ctrlBufData`: one `wCtrlSz` control buffer per message.
    let w_ctrl_sz = st.w_ctrl_sz();
    let mut ctrl_buf_data = vec![0u8; msgs.len() * w_ctrl_sz];
    let mut ctrl_buf_useds = vec![None; msgs.len()];
    for (i, &e_msg) in msgs.iter().enumerate() {
        addrs.push(match map_value(env, e_msg, A::addr) {
            Some(e_addr) => match socket_util::esock_decode_sockaddr(env, e_addr) {
                Some(addr) => Some(addr),
                None => return esock_make_invalid(env, A::addr),
            },
            None => None,
        });
        let Some(e_iov) = map_value(env, e_msg, A::iov) else {
            return badarg(env);
        };
        let Some((iovec, _tail)) = syncio::inspect_iovec(e_iov, iov_max) else {
            return badarg(env);
        };
        if raw::iovec_cnt(iovec.0, None) > iov_max {
            return esock_make_invalid(env, A::iov);
        }
        iovecs.push(iovec);
        if let Some(e_ctrl) = map_value(env, e_msg, A::ctrl) {
            let ctrl_buf = &mut ctrl_buf_data[i * w_ctrl_sz..(i + 1) * w_ctrl_sz];
            match syncio::decode_cmsghdrs(env, e_ctrl, ctrl_buf) {
                Some(used) => ctrl_buf_useds[i] = Some(used),
                None => return esock_make_invalid(env, A::ctrl),
            }
        }
    }
    let send_msgs: Vec<raw::SendMMsg<'_>> = addrs
        .iter()
        .zip(&iovecs)
        .enumerate()
        .map(|(i, (addr, iovec))| raw::SendMMsg {
            addr: addr.as_ref(),
            iov: iovec.0,
            ctrl: ctrl_buf_useds[i].map_or(&[][..], |used| {
                &ctrl_buf_data[i * w_ctrl_sz..i * w_ctrl_sz + used]
            }),
        })
        .collect();
    st.add_write_tries(1);
    let (send_result, msg_lens) = raw::sock_sendmmsg(fd, &send_msgs, flags);
    if send_result < 0 {
        let sent = (send_result as isize, syncio::last_errno());
        return syncio::send_check_result(env, h, st, fd, sent, 0, false, sock_ref, send_ref);
    }
    let mut partial = Vec::new();
    for (i, iovec) in iovecs.iter().enumerate().take(send_result as usize) {
        let expected_len: usize = (0..raw::iovec_cnt(iovec.0, None))
            .map(|k| raw::iovec_len(iovec.0, k))
            .sum();
        if msg_lens[i] as usize != expected_len {
            partial.push(mk_tuple(
                env,
                &[
                    arinsal_nif::enif_make_int(env, i as i32),
                    arinsal_nif::enif_make_int(env, msg_lens[i] as i32),
                ],
            ));
        }
    }
    if partial.is_empty() {
        atom(A::ok)
    } else {
        let list =
            arinsal_nif::enif_make_list_from_array(env, partial.as_ptr(), partial.len() as u32);
        esock_make_ok2(env, list)
    }
}

/// `essio_sendmmsg` without `HAVE_SENDMMSG`.
#[cfg(not(target_os = "linux"))]
fn essio_sendmmsg(
    env: Env,
    _h: &Handle,
    _st: &mut State,
    _sock_ref: Term,
    _send_ref: Term,
    _e_msgs: Term,
    _flags: i32,
) -> Term {
    arinsal_nif::enif_raise_exception(env, mk_atom(env, "notsup"))
}

/// `essio_recvmmsg`: one `recvmmsg` call for up to `vlen` messages, each encoded as
/// `recvmsg` does.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_recvmmsg), OTP-29.1.1.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn essio_recvmmsg(
    env: Env,
    h: &Handle,
    st: &mut State,
    sock_ref: Term,
    recv_ref: Term,
    vlen: u32,
    buf_len: usize,
    ctrl_len: usize,
    flags: i32,
) -> Term {
    let buf_sz = if buf_len != 0 { buf_len } else { st.r_buf_sz() };
    let ctrl_sz = if ctrl_len != 0 {
        ctrl_len
    } else {
        st.r_ctrl_sz()
    };
    let vlen = vlen.min(ESOCK_MMSG_MAX) as usize;
    let rx = syncio::Receiver::new(env, h, st, sock_ref, recv_ref);
    let fd = match rx.recv_check_entry(st) {
        Ok(fd) => fd,
        Err(ret) => return ret,
    };
    let mut recv_bufs = vec![0u8; vlen * buf_sz];
    let mut recv_ctrl = vec![0u8; vlen * ctrl_sz];
    let mut addrs = vec![raw::zeroed_storage(); vlen];
    st.add_read_tries(1);
    let (read_result, hdrs) = raw::sock_recvmmsg(
        fd,
        &mut recv_bufs,
        buf_sz,
        &mut recv_ctrl,
        ctrl_sz,
        &mut addrs,
        flags,
    );
    let save_errno = if read_result < 0 {
        syncio::last_errno()
    } else {
        0
    };
    if read_result == 0 {
        return esock_make_ok2(env, Term::NIL);
    }
    if let Err(ret) = rx.recv_check_result(st, fd, read_result as isize, save_errno) {
        return ret;
    }
    let mut total_bytes = 0u64;
    let mut elems = Vec::with_capacity(read_result as usize);
    for (i, hdr) in hdrs.iter().enumerate().take(read_result as usize) {
        // With MSG_TRUNC, msg_len is the untruncated length; only bufSz bytes were stored.
        let msg_len = hdr.msg_len.min(buf_sz);
        let mut buf = ErlNifBinary::default();
        assert!(arinsal_nif::enif_alloc_binary(buf_sz, &mut buf) != 0);
        raw::binary_bytes_mut(&mut buf)[..msg_len]
            .copy_from_slice(&recv_bufs[i * buf_sz..i * buf_sz + msg_len]);
        let mut ctrl = ErlNifBinary::default();
        assert!(arinsal_nif::enif_alloc_binary(ctrl_sz, &mut ctrl) != 0);
        let ctrl_used = hdr.controllen.min(ctrl_sz);
        raw::binary_bytes_mut(&mut ctrl)[..ctrl_used]
            .copy_from_slice(&recv_ctrl[i * ctrl_sz..i * ctrl_sz + ctrl_used]);
        let mut bin = raw::recv_create_bin_from(&mut buf, msg_len).expect("recv_create_bin");
        if !buf.data.is_null() {
            arinsal_nif::enif_release_binary(&mut buf);
        }
        elems.push(syncio::encode_msg(
            env,
            &addrs[i],
            hdr.namelen as usize,
            hdr.flags,
            &mut bin,
            &mut ctrl,
            hdr.controllen,
        ));
        total_bytes += msg_len as u64;
        st.bump_read_pkg_max(msg_len as u64);
    }
    let result_list =
        arinsal_nif::enif_make_list_from_array(env, elems.as_ptr(), elems.len() as u32);
    st.add_read_pkg(read_result as u64);
    st.add_read_byte(total_bytes);
    rx.recv_done(st, fd, result_list)
}

/// `essio_recvmmsg` without `HAVE_RECVMMSG`.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn essio_recvmmsg(
    env: Env,
    _h: &Handle,
    _st: &mut State,
    _sock_ref: Term,
    _recv_ref: Term,
    _vlen: u32,
    _buf_len: usize,
    _ctrl_len: usize,
    _flags: i32,
) -> Term {
    arinsal_nif::enif_raise_exception(env, mk_atom(env, "notsup"))
}
