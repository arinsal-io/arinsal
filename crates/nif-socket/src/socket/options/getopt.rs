//! The `nif_getopt` section: `esock_getopt_otp`, `esock_getopt`, `esock_getopt_native` and
//! the per-option `esock_getopt_*` functions of the level tables.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_getopt, esock_getopt_otp,
// esock_getopt, esock_getopt_native, esock_getopt_size_opt, esock_getopt_bin_opt,
// esock_getopt_int, esock_getopt_bool_opt, esock_getopt_int_opt, esock_getopt_*),
// OTP-29.1.1.

use super::*;

/// `nif_getopt(Sock, Level, Opt)` and `nif_getopt(Sock, Level, Opt, Kind, Value)`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_getopt), OTP-29.1.1.
pub(in crate::socket) fn nif_getopt(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let (elevel, eopt) = (argv[1], argv[2]);
    let (kind, eval) = if argv.len() == 5 {
        (argv[3], argv[4])
    } else {
        (atom(A::undefined), atom(A::undefined))
    };
    let Some(opt) = get_int_term(env, eopt) else {
        return if is_integer_term(eopt) {
            esock_make_error_integer_range(env, eopt)
        } else {
            badarg(env)
        };
    };
    if is(elevel, A::otp) && argv.len() == 3 {
        return esock_getopt_otp(env, h, opt);
    }
    if let Some(level) = esock_decode_level(env, elevel) {
        let st = h.lock_read();
        return if argv.len() == 5 && is(kind, A::native) {
            esock_getopt_native(env, &st, level, opt, eval)
        } else {
            esock_getopt(env, &st, level, opt, eval)
        };
    }
    if is_integer_term(elevel) {
        esock_make_error_integer_range(env, elevel)
    } else {
        badarg(env)
    }
}

/// `esock_getopt_otp`: `readMtx` for every option except sndctrlbuf and meta, which take
/// `writeMtx` (their fields live on the write side).
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp(env: Env, h: &Handle, opt: i32) -> Term {
    match opt {
        OTP_OPT_DEBUG => esock_getopt_otp_debug(env, &h.lock_read()),
        OTP_OPT_IOW => esock_getopt_otp_iow(env, &h.lock_read()),
        OTP_OPT_CTRL_PROC => esock_getopt_otp_ctrl_proc(env, &h.lock_read()),
        OTP_OPT_SELECT_READ => esock_getopt_otp_select_read(env, &h.lock_read()),
        OTP_OPT_RCVBUF => esock_getopt_otp_rcvbuf(env, &h.lock_read()),
        OTP_OPT_RCVCTRLBUF => esock_getopt_otp_rcvctrlbuf(env, &h.lock_read()),
        OTP_OPT_SNDCTRLBUF => esock_getopt_otp_sndctrlbuf(env, &h.lock_write()),
        OTP_OPT_FD => esock_getopt_otp_fd(env, &h.lock_read()),
        OTP_OPT_META => esock_getopt_otp_meta(env, &h.lock_write()),
        OTP_OPT_USE_REGISTRY => esock_getopt_otp_use_registry(env, &h.lock_read()),
        OTP_OPT_DOMAIN => esock_getopt_otp_domain(env, h, &h.lock_read()),
        // erts takes `readMtx` here only around its `SSDBG` trace.
        _ => raise_otp_option(env, opt),
    }
}

/// `esock_getopt_otp_debug`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_debug), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_debug(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    esock_make_ok2(env, bool_atom(st.dbg()))
}

/// `esock_getopt_otp_iow`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_iow), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_iow(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    esock_make_ok2(env, bool_atom(st.iow()))
}

/// `esock_getopt_otp_select_read`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_select_read),
// OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_select_read(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    esock_make_ok2(env, bool_atom(st.select_read()))
}

/// `esock_getopt_otp_ctrl_proc`, under `readMtx`: `MKPID` of `ctrlPid` (`undefined` once
/// the controlling process is gone).
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_ctrl_proc),
// OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_ctrl_proc(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let e_val = st
        .ctrl_pid()
        .map_or_else(|| atom(A::undefined), |pid| pid.pid);
    esock_make_ok2(env, e_val)
}

/// `esock_getopt_otp_rcvbuf`, under `readMtx`: `MKUL(rBufSz)`, or `{MKI(rNum), MKUL(rBufSz)}`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_rcvbuf), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_rcvbuf(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let buf_sz = arinsal_nif::enif_make_ulong(env, st.r_buf_sz() as std::ffi::c_ulong);
    let e_val = if st.r_num() == 0 {
        buf_sz
    } else {
        // `MKI(env, descP->rNum)`: the unsigned count is made as a C int.
        let n = arinsal_nif::enif_make_int(env, st.r_num() as i32);
        mk_tuple(env, &[n, buf_sz])
    };
    esock_make_ok2(env, e_val)
}

/// `esock_getopt_otp_rcvctrlbuf`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_rcvctrlbuf),
// OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_rcvctrlbuf(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let e_val = arinsal_nif::enif_make_ulong(env, st.r_ctrl_sz() as std::ffi::c_ulong);
    esock_make_ok2(env, e_val)
}

/// `esock_getopt_otp_sndctrlbuf`, under `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_sndctrlbuf),
// OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_sndctrlbuf(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    let e_val = arinsal_nif::enif_make_ulong(env, st.w_ctrl_sz() as std::ffi::c_ulong);
    esock_make_ok2(env, e_val)
}

/// `esock_getopt_otp_fd`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_fd), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_fd(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    esock_make_ok2(env, arinsal_nif::enif_make_int(env, st.sock_fd()))
}

/// `esock_getopt_otp_meta`, under `writeMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_meta), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_meta(env: Env, st: &State) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    esock_make_ok2(env, st.meta(env))
}

/// `esock_getopt_otp_use_registry`, under `readMtx`; no open check.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_use_registry),
// OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_use_registry(env: Env, st: &State) -> Term {
    esock_make_ok2(env, bool_atom(st.use_reg()))
}

/// `esock_getopt_otp_domain`, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_otp_domain), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_otp_domain(env: Env, h: &Handle, st: &State) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    esock_make_ok2(env, esock_encode_domain(env, h.domain))
}

/// `esock_getopt`: the option's table function, under `readMtx`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    e_val: Term,
) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    match lookup_opt(level, opt).and_then(|o| o.getopt) {
        Some(getopt) => getopt(env, st, level, opt, e_val),
        None => esock_make_invalid(env, A::socket_option),
    }
}

/// `esock_getopt_native`: `ValueSpec` is a buffer size, `integer`, `boolean` or a binary.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_native), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_native(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    value_spec: Term,
) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    if let Some(sz) = get_int_term(env, value_spec) {
        // `(SOCKOPTLEN_T) sz` round-trips for every int.
        esock_getopt_size_opt(env, st, level, opt, sz as u32)
    } else if is(value_spec, A::integer) {
        esock_getopt_int_opt(env, st, level, opt, atom(A::undefined))
    } else if is(value_spec, A::boolean) {
        esock_getopt_bool_opt(env, st, level, opt, atom(A::undefined))
    } else if let Some(bin) = get_bin(env, value_spec) {
        esock_getopt_bin_opt(env, st, level, opt, raw::binary_bytes(&bin))
    } else {
        esock_make_invalid(env, A::value)
    }
}

/// `esock_getopt_size_opt`: size 0 calls getsockopt without a buffer.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_size_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_size_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    value_sz: u32,
) -> Term {
    if value_sz == 0 {
        return if raw::getsockopt_no_buffer(st.sock_fd(), level, opt) != 0 {
            esock_make_error_errno(env, sock_errno())
        } else {
            atom(A::ok)
        };
    }
    let mut val = arinsal_nif::ErlNifBinary::default();
    assert!(arinsal_nif::enif_alloc_binary(value_sz as usize, &mut val) != 0);
    raw::binary_bytes_mut(&mut val).fill(0);
    esock_getopt_into_bin(env, st, level, opt, val)
}

/// `esock_getopt_bin_opt`: a copy of the binary is the buffer.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_bin_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_bin_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    bin: &[u8],
) -> Term {
    if u32::try_from(bin.len()).is_err() {
        return esock_make_error_invalid(env, A::data_size);
    }
    let mut val = arinsal_nif::ErlNifBinary::default();
    assert!(arinsal_nif::enif_alloc_binary(bin.len(), &mut val) != 0);
    raw::binary_bytes_mut(&mut val).copy_from_slice(bin);
    esock_getopt_into_bin(env, st, level, opt, val)
}

/// The shared tail of the two above: `sock_getopt` into `val`, then `{ok, MKBIN(val)}`, cut
/// with `MKSBIN` when not all of the buffer was used. The kernel gets the address of an
/// allocated binary also when its size is 0.
fn esock_getopt_into_bin(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    mut val: arinsal_nif::ErlNifBinary,
) -> Term {
    let res = raw::sock_getopt(st.sock_fd(), level, opt, raw::binary_bytes_mut(&mut val));
    if res < 0 {
        let err = sock_errno();
        arinsal_nif::enif_release_binary(&mut val);
        return esock_make_error_errno(env, err);
    }
    let (vsz, size) = (res as usize, val.size);
    let mut result = arinsal_nif::enif_make_binary(env, &mut val);
    if vsz != size {
        result = arinsal_nif::enif_make_sub_binary(env, result, 0, vsz);
    }
    esock_make_ok2(env, result)
}

/// `esock_getopt_int`: `getsockopt` of an int.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_int), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_int(sock: i32, level: i32, opt: i32) -> Result<i32, i32> {
    let mut val: c_int = 0;
    if raw::sock_getopt_val(sock, level, opt, &mut val) != 0 {
        return Err(sock_errno());
    }
    Ok(val)
}

/// `esock_getopt_bool_opt`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_bool_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_bool_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(val) => esock_make_ok2(env, bool_atom(val != 0)),
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_int_opt`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_int_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_int_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(val) => esock_make_ok2(env, arinsal_nif::enif_make_int(env, val)),
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_uint_opt`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_uint_opt), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_getopt_uint_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    let mut val: libc::c_uint = 0;
    if raw::sock_getopt_val(st.sock_fd(), level, opt, &mut val) != 0 {
        return esock_make_error_errno(env, sock_errno());
    }
    esock_make_ok2(env, arinsal_nif::enif_make_uint(env, val))
}

/// `esock_getopt_ip_mtu_discover`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_ip_mtu_discover),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_getopt_ip_mtu_discover(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(val) => {
            let e_mtu_disc = encode_pmtudisc(
                env,
                val,
                libc::IP_PMTUDISC_WANT,
                libc::IP_PMTUDISC_DONT,
                libc::IP_PMTUDISC_DO,
                libc::IP_PMTUDISC_PROBE,
            );
            esock_make_ok2(env, e_mtu_disc)
        }
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_ipv6_mtu_discover`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_ipv6_mtu_discover),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_getopt_ipv6_mtu_discover(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(val) => {
            let e_mtu_disc = encode_pmtudisc(
                env,
                val,
                libc::IPV6_PMTUDISC_WANT,
                libc::IPV6_PMTUDISC_DONT,
                libc::IPV6_PMTUDISC_DO,
                libc::IPV6_PMTUDISC_PROBE,
            );
            esock_make_ok2(env, e_mtu_disc)
        }
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_linger`: `#{onoff, linger}`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_linger), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_linger(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    let mut val = libc::linger {
        l_onoff: 0,
        l_linger: 0,
    };
    if raw::sock_getopt_val(st.sock_fd(), level, opt, &mut val) != 0 {
        return esock_make_error_errno(env, sock_errno());
    }
    let linger = mk_map(
        env,
        &[A::onoff, A::linger],
        &[
            bool_atom(val.l_onoff != 0),
            arinsal_nif::enif_make_int(env, val.l_linger),
        ],
    );
    esock_make_ok2(env, linger)
}

/// `esock_getopt_multicast_if`: `struct in_addr`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_multicast_if), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_multicast_if(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    let mut if_addr = libc::in_addr { s_addr: 0 };
    if raw::sock_getopt_val(st.sock_fd(), level, opt, &mut if_addr) != 0 {
        return esock_make_error_errno(env, sock_errno());
    }
    let e_addr = socket_util::esock_encode_in_addr(
        env,
        std::net::Ipv4Addr::from(if_addr.s_addr.to_ne_bytes()),
    );
    esock_make_ok2(env, e_addr)
}

/// `esock_getopt_pktoptions`: the control messages of `IPV6_PKTOPTIONS`/`IP_PKTOPTIONS` in
/// an `rCtrlSz` buffer.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_pktoptions), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_getopt_pktoptions(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    let mut cmsgs = arinsal_nif::ErlNifBinary::default();
    assert!(arinsal_nif::enif_alloc_binary(st.r_ctrl_sz(), &mut cmsgs) != 0);
    raw::binary_bytes_mut(&mut cmsgs).fill(0);
    if raw::sock_getopt(st.sock_fd(), level, opt, raw::binary_bytes_mut(&mut cmsgs)) < 0 {
        arinsal_nif::enif_release_binary(&mut cmsgs);
        return esock_make_error_errno(env, sock_errno());
    }
    let ctrl_buf = arinsal_nif::enif_make_binary(env, &mut cmsgs);
    let cmsgs = get_bin(env, ctrl_buf).expect("MKBIN makes a binary");
    let cmsgs = raw::binary_bytes(&cmsgs);
    // The walk covers the whole buffer (`endOfBuf = cmsgs.data + cmsgs.size`); the zeroed
    // tail ends it at the first header whose data length goes negative.
    let mut cmsghdrs = Vec::new();
    let mut current = 0;
    while current + cmsg::CMSG_HDR <= cmsgs.len() {
        let (cmsg_len, cmsg_level, cmsg_type) = cmsg::cmsg_header(cmsgs, current);
        let data_pos = current + cmsg::CMSG_DATA_OFF;
        let data_len = (current + cmsg_len).wrapping_sub(data_pos);
        if data_pos > cmsgs.len() || data_len > cmsgs.len() || data_pos + data_len > cmsgs.len() {
            break;
        }
        let data = &cmsgs[data_pos..data_pos + data_len];
        cmsghdrs.push(syncio::encode_cmsghdr(
            env, ctrl_buf, cmsg_level, cmsg_type, data, data_pos,
        ));
        // ESOCK_NEXT_CMSG_HDR: CMSG_SPACE(ESOCK_LEN_CMSG_DATA(cmsg)).
        let len_data = if cmsg_len < cmsg::CMSG_HDR {
            0
        } else {
            cmsg_len - cmsg::CMSG_DATA_OFF
        };
        current += cmsg::cmsg_space(len_data);
    }
    let e_pkt_opts =
        arinsal_nif::enif_make_list_from_array(env, cmsghdrs.as_ptr(), cmsghdrs.len() as u32);
    esock_make_ok2(env, e_pkt_opts)
}

/// `esock_getopt_so_bindtodevice`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_so_bindtodevice),
// OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_so_bindtodevice(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    esock_getopt_str_opt(env, st, level, opt, IFNAMSIZ + 1, false)
}

/// `esock_getopt_str_opt`: a Latin-1 string, without a trailing NUL when `strip_nul`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_str_opt), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_str_opt(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    max: usize,
    strip_nul: bool,
) -> Term {
    let mut val = vec![0u8; max];
    let res = raw::sock_getopt(st.sock_fd(), level, opt, &mut val);
    if res < 0 {
        return esock_make_error_errno(env, sock_errno());
    }
    let mut val_sz = res as usize;
    if strip_nul && val_sz > 0 && val[val_sz - 1] == 0 {
        val_sz -= 1;
    }
    let string = arinsal_nif::enif_make_string_len(
        env,
        val.as_ptr().cast(),
        val_sz,
        arinsal_nif::ERL_NIF_LATIN1,
    );
    esock_make_ok2(env, string)
}

/// `esock_getopt_sock_domain`: `esock_encode_domain` of `SO_DOMAIN`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_sock_domain), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_getopt_sock_domain(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(val) => esock_make_ok2(env, esock_encode_domain(env, val)),
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_sock_type`: `esock_encode_type` of `SO_TYPE`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_sock_type), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_sock_type(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(val) => esock_make_ok2(env, esock_encode_type(env, val)),
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_sock_protocol`: `default` for protocol 0 of a local socket.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_sock_protocol),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_getopt_sock_protocol(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(0) if st.domain() == libc::AF_UNIX => esock_make_ok2(env, atom(A::default)),
        Ok(val) => esock_make_ok2(env, arinsal_nif::enif_make_int(env, val)),
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_tcp_congestion`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_tcp_congestion),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(in crate::socket) fn esock_getopt_tcp_congestion(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    esock_getopt_str_opt(
        env,
        st,
        level,
        opt,
        ESOCK_OPT_TCP_CONGESTION_NAME_MAX + 1,
        true,
    )
}

/// `esock_getopt_tos`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_tos), OTP-29.1.1.
pub(in crate::socket) fn esock_getopt_tos(
    env: Env,
    st: &State,
    level: i32,
    opt: i32,
    _: Term,
) -> Term {
    match esock_getopt_int(st.sock_fd(), level, opt) {
        Ok(val) => esock_make_ok2(env, encode_ip_tos(env, val)),
        Err(err) => esock_make_error_errno(env, err),
    }
}
