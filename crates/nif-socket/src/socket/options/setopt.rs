//! The `nif_setopt` section: `esock_setopt_otp*`, `esock_setopt`, `esock_setopt_native` and
//! the per-option `esock_setopt_*` functions of the level tables.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_setopt, esock_setopt_otp,
// esock_setopt_otp_ctrl_proc, esock_setopt_otp_rcvbuf, esock_setopt, esock_setopt_native,
// esock_setopt_level_opt, esock_setopt_bool_opt, esock_setopt_int_opt, esock_setopt_*),
// OTP-29.1.1.

use super::*;

/// `nif_setopt(Sock, Level, Opt, Value, NativeValue)`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_setopt), OTP-29.1.1.
pub(in crate::socket) fn nif_setopt(env: Env, argv: &[Term]) -> Term {
    let (esock, elevel, eopt, eval, enval) = (argv[0], argv[1], argv[2], argv[3], argv[4]);
    let (Some(h), Some(native_value)) = (raw::get_resource(env, esock), get_int_term(env, enval))
    else {
        return badarg(env);
    };
    let Some(opt) = get_int_term(env, eopt) else {
        return if is_integer_term(eopt) {
            esock_make_error_integer_range(env, eopt)
        } else {
            badarg(env)
        };
    };
    if is(elevel, A::otp) {
        if native_value == 0 {
            return esock_setopt_otp(env, h, opt, eval);
        }
        return badarg(env);
    }
    if let Some(level) = esock_decode_level(env, elevel) {
        let st = h.lock_write();
        return if native_value == 0 {
            esock_setopt(env, &st, level, opt, eval)
        } else {
            esock_setopt_native(env, &st, level, opt, eval)
        };
    }
    if is_integer_term(elevel) {
        esock_make_error_integer_range(env, elevel)
    } else {
        badarg(env)
    }
}

/// `esock_setopt_otp`: each option takes the descriptor mutexes its fields live under:
/// both for debug/iow/controlling_process, `readMtx` for the read side (select_read,
/// rcvbuf, rcvctrlbuf), `writeMtx` for sndctrlbuf/meta/use_registry.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp(env: Env, h: &Handle, opt: i32, value: Term) -> Term {
    match opt {
        OTP_OPT_DEBUG => esock_setopt_otp_debug(env, &mut h.lock_both(), value),
        OTP_OPT_IOW => esock_setopt_otp_iow(env, &mut h.lock_both(), value),
        OTP_OPT_CTRL_PROC => esock_setopt_otp_ctrl_proc(env, h, &mut h.lock_both(), value),
        OTP_OPT_SELECT_READ => esock_setopt_otp_select_read(env, &mut h.lock_read(), value),
        OTP_OPT_RCVBUF => esock_setopt_otp_rcvbuf(env, &mut h.lock_read(), value),
        OTP_OPT_RCVCTRLBUF => esock_setopt_otp_rcvctrlbuf(env, &mut h.lock_read(), value),
        OTP_OPT_SNDCTRLBUF => esock_setopt_otp_sndctrlbuf(env, &mut h.lock_write(), value),
        OTP_OPT_META => esock_setopt_otp_meta(env, &mut h.lock_write(), value),
        OTP_OPT_USE_REGISTRY => esock_setopt_otp_use_registry(env, h, &mut h.lock_write(), value),
        // erts takes `writeMtx` here only around its `SSDBG` trace.
        _ => raise_otp_option(env, opt),
    }
}

/// `esock_setopt_otp_debug`, under `readMtx` and `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_debug), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_debug(env: Env, st: &mut State, value: Term) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    let Some(flag) = decode_bool(value) else {
        return invalid_value(env);
    };
    st.set_dbg(flag);
    atom(A::ok)
}

/// `esock_setopt_otp_iow`, under `readMtx` and `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_iow), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_iow(env: Env, st: &mut State, value: Term) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    let Some(flag) = decode_bool(value) else {
        return invalid_value(env);
    };
    st.set_iow(flag);
    atom(A::ok)
}

/// `esock_setopt_otp_select_read`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_select_read),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_select_read(
    env: Env,
    st: &mut State,
    value: Term,
) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let Some(flag) = decode_bool(value) else {
        return invalid_value(env);
    };
    st.set_select_read(flag);
    atom(A::ok)
}

/// `esock_setopt_otp_ctrl_proc`, under `readMtx` and `writeMtx`: the owner hands the
/// socket to a new controlling process and the controlling process monitor moves with it.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_ctrl_proc),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_ctrl_proc(
    env: Env,
    h: &Handle,
    st: &mut State,
    value: Term,
) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    let caller = super::syncio::esock_self(env);
    if st.ctrl_pid().as_ref() != Some(&caller) {
        return esock_make_error_invalid(env, A::not_owner);
    }
    let mut new_pid = Term::NIL;
    if arinsal_nif::enif_get_local_pid(env, value, &mut new_pid) == 0 {
        return invalid_value(env);
    }
    let new_pid = ErlNifPid { pid: new_pid };
    demonitor_process(env, h, st.take_ctrl_mon());
    st.set_ctrl_pid(Some(&new_pid));
    match monitor_process(env, h, &new_pid) {
        Some(monitor) => st.set_ctrl_mon(Some(monitor)),
        None => {
            st.set_ctrl_pid(None);
            lifecycle::down_ctrl(env, h, st);
            st.or_read_state(state_bits::CLOSING);
            st.or_write_state(state_bits::CLOSING);
        }
    }
    atom(A::ok)
}

/// `esock_setopt_otp_rcvbuf`, under `readMtx`:
/// `default | pos_integer() | {N :: pos_integer(), default | pos_integer()}`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_rcvbuf), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_rcvbuf(env: Env, st: &mut State, value: Term) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let (n, buf_sz) = match decode_bufsz(env, value, RECV_BUFFER_SIZE_DEFAULT) {
        Some(buf_sz) => (0, buf_sz),
        None => {
            let Some([t0, t1]) = get_tuple(env, value).and_then(|t| <&[Term; 2]>::try_from(t).ok())
            else {
                return invalid_value(env);
            };
            let mut n: std::ffi::c_uint = 0;
            if arinsal_nif::enif_get_uint(env, *t0, &mut n) == 0 || n == 0 {
                return invalid_value(env);
            }
            let Some(buf_sz) = decode_bufsz(env, *t1, RECV_BUFFER_SIZE_DEFAULT) else {
                return invalid_value(env);
            };
            (n, buf_sz)
        }
    };
    // erts' `bufSz != (size_t) (ssize_t) bufSz` check is an identity on two's complement
    // targets: a size above SSIZE_MAX is accepted (erl stores 1 bsl 63).
    st.set_r_num(n);
    st.set_r_buf_sz(buf_sz.max(RECV_BUFFER_SIZE_MIN));
    atom(A::ok)
}

/// `esock_setopt_otp_rcvctrlbuf`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_rcvctrlbuf),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_rcvctrlbuf(
    env: Env,
    st: &mut State,
    value: Term,
) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let Some(val) = decode_bufsz(env, value, RECV_CTRL_BUFFER_SIZE_DEFAULT) else {
        return invalid_value(env);
    };
    st.set_r_ctrl_sz(val);
    atom(A::ok)
}

/// `esock_setopt_otp_sndctrlbuf`, under `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_sndctrlbuf),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_sndctrlbuf(
    env: Env,
    st: &mut State,
    value: Term,
) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    let Some(val) = decode_bufsz(env, value, SEND_CTRL_BUFFER_SIZE_DEFAULT) else {
        return invalid_value(env);
    };
    st.set_w_ctrl_sz(val);
    atom(A::ok)
}

/// `esock_setopt_otp_meta`, under `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_meta), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_meta(env: Env, st: &mut State, value: Term) -> Term {
    let caller = super::syncio::esock_self(env);
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    if st.ctrl_pid().as_ref() != Some(&caller) {
        return esock_make_error_invalid(env, A::not_owner);
    }
    st.set_meta(value);
    atom(A::ok)
}

/// `esock_setopt_otp_use_registry`, under `writeMtx`: only turning it on is allowed; the
/// registry `add` message is sent with `writeMtx` still held.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_otp_use_registry),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_otp_use_registry(
    env: Env,
    h: &Handle,
    st: &mut State,
    value: Term,
) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    let Some(use_reg) = decode_bool(value) else {
        return invalid_value(env);
    };
    if !use_reg {
        return invalid_value(env);
    }
    if !st.use_reg() {
        let sock_ref = h.make_resource(env);
        st.set_use_reg(use_reg);
        send_reg_add_msg(env, sock_ref);
    }
    atom(A::ok)
}

/// `esock_setopt`: the option's table function, under `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    match lookup_opt(level, opt).and_then(|o| o.setopt) {
        Some(setopt) => setopt(env, st, level, opt, e_val),
        None => esock_make_invalid(env, A::socket_option),
    }
}

/// `esock_setopt_native`: a binary, an int or a boolean, as the raw option value.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_native), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_native(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    if let Some(bin) = get_bin(env, e_val) {
        esock_setopt_level_opt(env, st, level, opt, raw::binary_bytes(&bin))
    } else if let Some(integer) = get_int_term(env, e_val) {
        esock_setopt_level_opt(env, st, level, opt, &integer.to_ne_bytes())
    } else if let Some(boolean) = decode_bool(e_val) {
        esock_setopt_level_opt(env, st, level, opt, &i32::from(boolean).to_ne_bytes())
    } else {
        esock_make_error_invalid(env, A::value)
    }
}

/// `esock_setopt_level_opt`: `ok | {error, Errno}`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_level_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_level_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    val: &[u8],
) -> Term {
    if raw::sock_setopt(st.sock_fd(), level, opt, val) != 0 {
        esock_make_error_errno(env, sock_errno())
    } else {
        atom(A::ok)
    }
}

/// `esock_setopt_level_opt(env, descP, level, opt, &val, sizeof(val))` for a C value.
pub(in crate::socket) fn esock_setopt_level_val<T: Copy>(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    val: &T,
) -> Term {
    if raw::sock_setopt_val(st.sock_fd(), level, opt, val) != 0 {
        esock_make_error_errno(env, sock_errno())
    } else {
        atom(A::ok)
    }
}

/// `sock_errno()`.
pub(in crate::socket) fn sock_errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

/// `esock_setopt_bool_opt`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_bool_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_bool_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    let Some(val) = decode_bool(e_val) else {
        return esock_make_invalid(env, A::value);
    };
    esock_setopt_level_val(env, st, level, opt, &c_int::from(val))
}

/// `esock_setopt_int_opt`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_int_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_int_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    match get_int_term(env, e_val) {
        Some(val) => esock_setopt_level_val(env, st, level, opt, &val),
        None => esock_make_invalid(env, A::value),
    }
}

/// `esock_setopt_uint_opt`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_uint_opt), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_setopt_uint_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    match super::socket_util::get_uint(env, e_val) {
        Some(val) => esock_setopt_level_val(env, st, level, opt, &val),
        None => esock_make_invalid(env, A::value),
    }
}

/// `esock_setopt_linger`: `abort` or `#{onoff := boolean(), linger := non_neg_integer()}`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_linger), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_linger(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    let (Some(e_on_off), Some(e_linger)) = (
        map_value(env, e_val, A::onoff),
        map_value(env, e_val, A::linger),
    ) else {
        if is(e_val, A::abort) {
            let val = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            return esock_setopt_level_val(env, st, level, opt, &val);
        }
        return esock_make_invalid(env, A::value);
    };
    let (Some(on_off), Some(linger)) = (decode_bool(e_on_off), get_int_term(env, e_linger)) else {
        return esock_make_invalid(env, A::value);
    };
    if linger < 0 {
        return esock_make_invalid(env, A::value);
    }
    let val = libc::linger {
        l_onoff: c_int::from(on_off),
        l_linger: linger,
    };
    esock_setopt_level_val(env, st, level, opt, &val)
}

/// `IFNAMSIZ`.
pub(in crate::socket) const IFNAMSIZ: usize = 16;

/// `esock_setopt_so_bindtodevice`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_so_bindtodevice),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_so_bindtodevice(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    esock_setopt_str_opt(env, st, level, opt, IFNAMSIZ, e_val)
}

/// `esock_setopt_str_opt`: a Latin-1 string or a binary, cut to `max - 1` bytes.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_str_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_str_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    max: usize,
    e_val: Term,
) -> Term {
    let mut val = vec![0u8; max];
    let opt_len = arinsal_nif::enif_get_string(
        env,
        e_val,
        val.as_mut_ptr().cast(),
        max as u32,
        arinsal_nif::ERL_NIF_LATIN1,
    );
    if opt_len > 0 {
        esock_setopt_level_opt(env, st, level, opt, &val[..opt_len as usize - 1])
    } else if let Some(bin) = get_bin(env, e_val) {
        let bytes = raw::binary_bytes(&bin);
        // esock_strnlen(bin.data, max - 1)
        let limit = bytes.len().min(max - 1);
        let opt_len = bytes[..limit].iter().position(|&b| b == 0).unwrap_or(limit);
        esock_setopt_level_opt(env, st, level, opt, &bytes[..opt_len])
    } else {
        esock_make_invalid(env, A::value)
    }
}

/// `esock_setopt_addrform`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_addrform), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_setopt_addrform(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    let mut domain = 0;
    if esock_decode_domain(env, e_val, &mut domain) == 0 {
        return esock_make_invalid(env, A::value);
    }
    esock_setopt_level_val(env, st, level, opt, &domain)
}

/// `decode_hops`: `default` (-1) or 0..255.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (decode_hops), OTP-29.1.1.
pub(in crate::socket) fn decode_hops(env: Env, e_val: Term) -> Option<i32> {
    let Some(hops) = get_int_term(env, e_val) else {
        return is(e_val, A::default).then_some(-1);
    };
    (0..=255).contains(&hops).then_some(hops)
}

/// `esock_setopt_hops`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_hops), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_hops(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    match decode_hops(env, e_val) {
        Some(hops) => esock_setopt_level_val(env, st, level, opt, &hops),
        None => esock_make_invalid(env, A::value),
    }
}

/// `struct in_addr` of a decoded address (`esock_decode_in_addr`).
pub(in crate::socket) fn in_addr(env: Env, e_addr: Term) -> Option<libc::in_addr> {
    let addr = super::socket_util::esock_decode_in_addr(env, e_addr)?;
    Some(libc::in_addr {
        s_addr: u32::from_ne_bytes(addr.octets()),
    })
}

/// `esock_setopt_in6_update_membership`: `struct ipv6_mreq`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_in6_update_membership),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_setopt_in6_update_membership(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    let mreq = (|| {
        let e_multi_addr = map_value(env, e_val, A::multiaddr)?;
        let e_interface = map_value(env, e_val, A::interface)?;
        let multi_addr = super::socket_util::esock_decode_in6_addr(env, e_multi_addr)?;
        let interface = super::socket_util::get_uint(env, e_interface)?;
        Some(libc::ipv6_mreq {
            ipv6mr_multiaddr: libc::in6_addr {
                s6_addr: multi_addr.octets(),
            },
            ipv6mr_interface: interface,
        })
    })();
    match mreq {
        Some(mreq) => esock_setopt_level_val(env, st, level, opt, &mreq),
        None => esock_make_invalid(env, A::value),
    }
}

/// `esock_setopt_in_update_membership`: `struct ip_mreq`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_in_update_membership),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_in_update_membership(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    let mreq = (|| {
        let e_multi_addr = map_value(env, e_val, A::multiaddr)?;
        let e_interface = map_value(env, e_val, A::interface)?;
        Some(libc::ip_mreq {
            imr_multiaddr: in_addr(env, e_multi_addr)?,
            imr_interface: in_addr(env, e_interface)?,
        })
    })();
    match mreq {
        Some(mreq) => esock_setopt_level_val(env, st, level, opt, &mreq),
        None => esock_make_invalid(env, A::value),
    }
}

/// `esock_setopt_in_update_source`: `struct ip_mreq_source`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_in_update_source),
// OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_in_update_source(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    let mreq = (|| {
        let e_multi_addr = map_value(env, e_val, A::multiaddr)?;
        let e_interface = map_value(env, e_val, A::interface)?;
        let e_source_addr = map_value(env, e_val, A::sourceaddr)?;
        Some(libc::ip_mreq_source {
            imr_multiaddr: in_addr(env, e_multi_addr)?,
            imr_interface: in_addr(env, e_interface)?,
            imr_sourceaddr: in_addr(env, e_source_addr)?,
        })
    })();
    match mreq {
        Some(mreq) => esock_setopt_level_val(env, st, level, opt, &mreq),
        None => esock_make_invalid(env, A::value),
    }
}

/// `decode_ip_pmtudisc`: `dont | do | want | probe` or an int.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (decode_ip_pmtudisc), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn decode_ip_pmtudisc(env: Env, e_val: Term) -> Option<i32> {
    if !is_atom(env, e_val) {
        return get_int_term(env, e_val);
    }
    [
        (A::dont, libc::IP_PMTUDISC_DONT),
        (A::r#do, libc::IP_PMTUDISC_DO),
        (A::want, libc::IP_PMTUDISC_WANT),
        (A::probe, libc::IP_PMTUDISC_PROBE),
    ]
    .into_iter()
    .find(|(a, _)| is(e_val, *a))
    .map(|(_, val)| val)
}

/// `decode_ipv6_pmtudisc`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (decode_ipv6_pmtudisc), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn decode_ipv6_pmtudisc(env: Env, e_val: Term) -> Option<i32> {
    if !is_atom(env, e_val) {
        return get_int_term(env, e_val);
    }
    [
        (A::dont, libc::IPV6_PMTUDISC_DONT),
        (A::r#do, libc::IPV6_PMTUDISC_DO),
        (A::want, libc::IPV6_PMTUDISC_WANT),
        (A::probe, libc::IPV6_PMTUDISC_PROBE),
    ]
    .into_iter()
    .find(|(a, _)| is(e_val, *a))
    .map(|(_, val)| val)
}

/// `encode_ip_pmtudisc` / `encode_ipv6_pmtudisc` (same values on Linux).
// Port of erts/emulator/nifs/common/prim_socket_nif.c (encode_ip_pmtudisc,
// encode_ipv6_pmtudisc), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn encode_pmtudisc(
    env: Env,
    val: i32,
    want: i32,
    dont: i32,
    r#do: i32,
    probe: i32,
) -> Term {
    match val {
        v if v == want => atom(A::want),
        v if v == dont => atom(A::dont),
        v if v == r#do => atom(A::r#do),
        v if v == probe => atom(A::probe),
        v => arinsal_nif::enif_make_int(env, v),
    }
}

/// `esock_setopt_ip_mtu_discover`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_ip_mtu_discover),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_setopt_ip_mtu_discover(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    match decode_ip_pmtudisc(env, e_val) {
        Some(val) => esock_setopt_level_val(env, st, level, opt, &val),
        None => esock_make_invalid(env, A::value),
    }
}

/// `esock_setopt_ipv6_mtu_discover`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_ipv6_mtu_discover),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_setopt_ipv6_mtu_discover(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    match decode_ipv6_pmtudisc(env, e_val) {
        Some(val) => esock_setopt_level_val(env, st, level, opt, &val),
        None => esock_make_invalid(env, A::value),
    }
}

/// `decode_msfilter_mode`: `include | exclude`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (decode_msfilter_mode), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn decode_msfilter_mode(e_val: Term) -> Option<u32> {
    if is(e_val, A::include) {
        Some(libc::MCAST_INCLUDE as u32)
    } else if is(e_val, A::exclude) {
        Some(libc::MCAST_EXCLUDE as u32)
    } else {
        None
    }
}

/// `esock_setopt_msfilter`: `null`, or a `struct ip_msfilter` of
/// `IP_MSFILTER_SIZE(length(slist))` bytes.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_msfilter), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_setopt_msfilter(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    if is(e_val, A::null) {
        return esock_setopt_level_opt(env, st, level, opt, &[]);
    }
    let msf = (|| {
        let e_multi_addr = map_value(env, e_val, A::multiaddr)?;
        let e_interface = map_value(env, e_val, A::interface)?;
        let e_f_mode = map_value(env, e_val, A::mode)?;
        let mut e_s_list = map_value(env, e_val, A::slist)?;
        let mut slist_len = 0u32;
        if arinsal_nif::enif_get_list_length(env, e_s_list, &mut slist_len) == 0 {
            return None;
        }
        // struct ip_msfilter: imsf_multiaddr, imsf_interface, imsf_fmode, imsf_numsrc,
        // imsf_slist[numsrc]; IP_MSFILTER_SIZE(n) = 16 + 4 * n.
        let mut msf = Vec::with_capacity(16 + 4 * slist_len as usize);
        msf.extend(in_addr(env, e_multi_addr)?.s_addr.to_ne_bytes());
        msf.extend(in_addr(env, e_interface)?.s_addr.to_ne_bytes());
        msf.extend(decode_msfilter_mode(e_f_mode)?.to_ne_bytes());
        msf.extend(slist_len.to_ne_bytes());
        for _ in 0..slist_len {
            let (mut elem, mut tail) = (Term::NIL, Term::NIL);
            arinsal_nif::enif_get_list_cell(env, e_s_list, &mut elem, &mut tail);
            msf.extend(in_addr(env, elem)?.s_addr.to_ne_bytes());
            e_s_list = tail;
        }
        Some(msf)
    })();
    match msf {
        Some(msf) => esock_setopt_level_opt(env, st, level, opt, &msf),
        None => esock_make_invalid(env, A::value),
    }
}

/// `esock_setopt_multicast_if`: `struct in_addr`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_multicast_if), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_multicast_if(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    match in_addr(env, e_val) {
        Some(if_addr) => esock_setopt_level_val(env, st, level, opt, &if_addr),
        None => esock_make_invalid(env, A::value),
    }
}

/// `ESOCK_OPT_TCP_CONGESTION_NAME_MAX` = `TCP_CA_NAME_MAX`.
#[cfg(target_os = "linux")]
pub(in crate::socket) const ESOCK_OPT_TCP_CONGESTION_NAME_MAX: usize = 16;

/// `esock_setopt_tcp_congestion`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_tcp_congestion),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_setopt_tcp_congestion(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    esock_setopt_str_opt(
        env,
        st,
        level,
        opt,
        ESOCK_OPT_TCP_CONGESTION_NAME_MAX + 1,
        e_val,
    )
}

/// `esock_setopt_tos`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_setopt_tos), OTP-29.1.1.
pub(in crate::socket) fn esock_setopt_tos(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    match decode_ip_tos(env, e_val) {
        Some(val) => esock_setopt_level_val(env, st, level, opt, &val),
        None => esock_make_invalid(env, A::value),
    }
}
