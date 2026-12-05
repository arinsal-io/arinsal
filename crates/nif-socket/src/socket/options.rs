//! `nif_setopt`, `nif_getopt`, `nif_info` and `nif_command`, on `ERL_NIF_TERM`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_setopt, esock_setopt,
// esock_setopt_otp*, esock_setopt_native, nif_getopt, esock_getopt, esock_getopt_otp*,
// esock_getopt_native, esock_getopt_size_opt, esock_getopt_int, nif_info, esock_global_info,
// esock_socket_info, esock_socket_info_state, nif_command, esock_command), OTP-29.1.1.

use super::socket_util::{get_bin, get_tuple, mk_map};
use super::syncio::{badarg, esock_make_error_invalid, is};
use super::*;

const OTP_OPT_DEBUG: i32 = 1001;
const OTP_OPT_IOW: i32 = 1002;
const OTP_OPT_CTRL_PROC: i32 = 1003;
const OTP_OPT_RCVBUF: i32 = 1004;
const OTP_OPT_RCVCTRLBUF: i32 = 1006;
const OTP_OPT_SNDCTRLBUF: i32 = 1007;
const OTP_OPT_FD: i32 = 1008;
const OTP_OPT_META: i32 = 1009;
const OTP_OPT_USE_REGISTRY: i32 = 1010;
const OTP_OPT_SELECT_READ: i32 = 1011;
const OTP_OPT_DOMAIN: i32 = 1999;

/// How the value of a native option is encoded. The names are `esock_setopt_bool_opt`
/// and friends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OptKind {
    Bool,
    Int,
    Linger,
    /// Readable only, `SO_TYPE`.
    SocketType,
    /// Linux's readable-only `SO_DOMAIN` option.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    SocketDomain,
    /// `IP_TOS`: an integer, a TOS or DSCP name, or a precedence and TOS map.
    IpTos,
    Other,
}

fn option_kind(level: i32, opt: i32) -> OptKind {
    match (level, opt) {
        (
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR
            | libc::SO_KEEPALIVE
            | libc::SO_REUSEPORT
            | libc::SO_DONTROUTE
            | libc::SO_BROADCAST
            | libc::SO_OOBINLINE
            | libc::SO_DEBUG,
        ) => OptKind::Bool,
        (
            libc::SOL_SOCKET,
            libc::SO_RCVBUF | libc::SO_SNDBUF | libc::SO_RCVLOWAT | libc::SO_SNDLOWAT,
        ) => OptKind::Int,
        (libc::SOL_SOCKET, libc::SO_LINGER) => OptKind::Linger,
        (libc::SOL_SOCKET, libc::SO_TYPE) => OptKind::SocketType,
        #[cfg(target_os = "linux")]
        (libc::SOL_SOCKET, libc::SO_DOMAIN) => OptKind::SocketDomain,
        (libc::IPPROTO_TCP, libc::TCP_NODELAY) => OptKind::Bool,
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT | libc::TCP_KEEPINTVL) => OptKind::Int,
        (libc::IPPROTO_IP, libc::IP_RECVTOS | libc::IP_RECVTTL | libc::IP_MULTICAST_LOOP) => {
            OptKind::Bool
        }
        (libc::IPPROTO_IP, libc::IP_TTL | libc::IP_MULTICAST_TTL) => OptKind::Int,
        (libc::IPPROTO_IP, libc::IP_TOS) => OptKind::IpTos,
        (libc::IPPROTO_IPV6, libc::IPV6_V6ONLY | libc::IPV6_MULTICAST_LOOP) => OptKind::Bool,
        (
            libc::IPPROTO_IPV6,
            libc::IPV6_UNICAST_HOPS | libc::IPV6_MULTICAST_HOPS | libc::IPV6_TCLASS,
        ) => OptKind::Int,
        _ => OptKind::Other,
    }
}

const DSCP_SHIFT: i32 = 2;
const DSCP_MASK: i32 = 0xfc;
const TOS_SHIFT: i32 = 1;
const TOS_MASK: i32 = 0x1e;
const TOS_PREC_SHIFT: i32 = 5;
const TOS_PREC_MASK: i32 = 0xe0;
const DSCP_NAMES: [(&str, i32); 24] = [
    ("cs0", 0),
    ("cs1", 8),
    ("cs2", 16),
    ("cs3", 24),
    ("cs4", 32),
    ("cs5", 40),
    ("cs6", 48),
    ("cs7", 56),
    ("af11", 10),
    ("af12", 12),
    ("af13", 14),
    ("af21", 18),
    ("af22", 20),
    ("af23", 22),
    ("af31", 26),
    ("af32", 28),
    ("af33", 30),
    ("af41", 34),
    ("af42", 36),
    ("af43", 38),
    ("ef", 46),
    ("voice_admit", 44),
    ("le", 1),
    ("nqb", 45),
];
const TOS_NAMES: [(&str, i32); 5] = [
    ("lowdelay", 8),
    ("throughput", 4),
    ("reliability", 2),
    ("mincost", 1),
    ("default", 0),
];
const PRECEDENCE_NAMES: [(&str, i32); 8] = [
    ("netcontrol", 56),
    ("internetcontrol", 48),
    ("critical_ecp", 40),
    ("flashoverride", 32),
    ("flash", 24),
    ("immediate", 16),
    ("priority", 8),
    ("routine", 0),
];

fn named(env: Env, table: &[(&str, i32)], value: Term) -> Option<i32> {
    table
        .iter()
        .find(|(name, _)| is(env, value, name))
        .map(|(_, v)| *v)
}

fn is_atom(env: Env, t: Term) -> bool {
    arinsal_nif::enif_is_atom(env, t) != 0
}

fn is_map(env: Env, t: Term) -> bool {
    arinsal_nif::enif_is_map(env, t) != 0
}

/// `GET_UINT` cut to `unsigned char`.
fn unsigned_char(env: Env, value: Term) -> Option<i32> {
    super::socket_util::get_uint(env, value).map(|n| i32::from(n as u8))
}

/// `decode_ip_tos`.
fn decode_ip_tos(env: Env, value: Term) -> Option<i32> {
    if is_integer_term(value) {
        return get_int_term(env, value);
    }
    if is_atom(env, value) {
        return named(env, &TOS_NAMES[..4], value)
            .map(|tos| tos << TOS_SHIFT)
            .or_else(|| named(env, &DSCP_NAMES, value).map(|dscp| dscp << DSCP_SHIFT));
    }
    if !is_map(env, value) {
        return None;
    }
    let precedence = map_value(env, value, "precedence")?;
    let tos = map_value(env, value, "tos")?;
    let precedence = if is_integer_term(precedence) {
        unsigned_char(env, precedence)?
    } else {
        named(env, &PRECEDENCE_NAMES, precedence)?
    };
    let tos = if is_integer_term(tos) {
        unsigned_char(env, tos)?
    } else {
        named(env, &TOS_NAMES, tos)?
    };
    Some(((precedence << TOS_PREC_SHIFT) & TOS_PREC_MASK) | ((tos << TOS_SHIFT) & TOS_MASK))
}

/// `encode_ip_tos`: `#{native, tos, dscp}`.
pub(super) fn encode_ip_tos(env: Env, value: i32) -> Term {
    let by_value = |table: &[(&str, i32)], number: i32| {
        table.iter().find(|(_, v)| *v == number).map_or_else(
            || arinsal_nif::enif_make_int(env, number),
            |(name, _)| mk_atom(env, name),
        )
    };
    let precedence = by_value(&PRECEDENCE_NAMES, (value & TOS_PREC_MASK) >> TOS_PREC_SHIFT);
    let tos = by_value(&TOS_NAMES, (value & TOS_MASK) >> TOS_SHIFT);
    let dscp = by_value(&DSCP_NAMES, (value & DSCP_MASK) >> DSCP_SHIFT);
    let tos = mk_map(env, &["precedence", "tos"], &[precedence, tos]);
    mk_map(
        env,
        &["native", "tos", "dscp"],
        &[arinsal_nif::enif_make_int(env, value), tos, dscp],
    )
}

/// `esock_decode_bool`.
fn decode_bool(env: Env, value: Term) -> Option<bool> {
    if is(env, value, "true") {
        Some(true)
    } else if is(env, value, "false") {
        Some(false)
    } else {
        None
    }
}

/// `esock_encode_bool`.
pub(super) fn bool_atom(env: Env, value: bool) -> Term {
    mk_atom(env, if value { "true" } else { "false" })
}

/// `esock_decode_bufsz`: a positive size or `default`.
fn decode_bufsz(env: Env, value: Term, default: i64) -> Option<i64> {
    let mut size = 0i64;
    if arinsal_nif::enif_get_int64(env, value, &mut size) != 0 {
        return (size > 0).then_some(size);
    }
    is(env, value, "default").then_some(default)
}

/// `esock_make_invalid(env, value)`.
fn invalid_value(env: Env) -> Term {
    esock_make_invalid(env, "value")
}

/// `esock_raise_invalid(env, {otp_socket_option, Opt})`.
fn raise_otp_option(env: Env, opt: i32) -> Term {
    let what = mk_tuple(
        env,
        &[
            mk_atom(env, "otp_socket_option"),
            arinsal_nif::enif_make_int(env, opt),
        ],
    );
    let reason = mk_tuple(env, &[mk_atom(env, "invalid"), what]);
    arinsal_nif::enif_raise_exception(env, reason)
}

/// `GET_INT` of a level or option number: `Ok(n)`, `{invalid, {integer_range, I}}` for
/// an integer out of range, `badarg` otherwise.
fn get_level_or_opt(env: Env, t: Term) -> Result<i32, Term> {
    match get_int_term(env, t) {
        Some(n) => Ok(n),
        None if is_integer_term(t) => Err(esock_make_error_integer_range(env, t)),
        None => Err(badarg(env)),
    }
}

/// `nif_setopt(Sock, Level, Opt, Value, NativeValue)`.
pub(super) fn nif_setopt(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let Some(native) = get_int_term(env, argv[4]) else {
        return badarg(env);
    };
    let opt = match get_level_or_opt(env, argv[2]) {
        Ok(opt) => opt,
        Err(result) => return result,
    };
    if is(env, argv[1], "otp") {
        if native != 0 {
            return badarg(env);
        }
        return esock_setopt_otp(env, h, opt, argv[3]);
    }
    let level = if is(env, argv[1], "socket") {
        libc::SOL_SOCKET
    } else {
        match get_level_or_opt(env, argv[1]) {
            Ok(level) => level,
            Err(result) => return result,
        }
    };
    let st = h.lock_write();
    esock_setopt(env, &st, level, opt, argv[3], native != 0)
}

/// `nif_getopt(Sock, Level, Opt)` and `nif_getopt(Sock, Level, Opt, ValueKind, Spec)`.
pub(super) fn nif_getopt(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let opt = match get_level_or_opt(env, argv[2]) {
        Ok(opt) => opt,
        Err(result) => return result,
    };
    if is(env, argv[1], "otp") && argv.len() == 3 {
        return esock_getopt_otp(env, h, opt);
    }
    let level = if is(env, argv[1], "socket") {
        libc::SOL_SOCKET
    } else {
        match get_level_or_opt(env, argv[1]) {
            Ok(level) => level,
            Err(result) => return result,
        }
    };
    let st = h.lock_read();
    esock_getopt(env, &st, level, opt, &argv[3..])
}

/// `esock_setopt_otp`.
fn esock_setopt_otp(env: Env, h: &Handle, opt: i32, value: Term) -> Term {
    let mut st = h.lock_both();
    match opt {
        OTP_OPT_DEBUG | OTP_OPT_IOW => {
            if !state_bits::is_open(st.write_state()) {
                return esock_make_error_closed(env);
            }
            match decode_bool(env, value) {
                Some(flag) => {
                    if opt == OTP_OPT_DEBUG {
                        st.set_dbg(flag);
                    } else {
                        st.set_iow(flag);
                    }
                    mk_atom(env, "ok")
                }
                None => invalid_value(env),
            }
        }
        OTP_OPT_SELECT_READ => {
            if !state_bits::is_open(st.read_state()) {
                return esock_make_error_closed(env);
            }
            match decode_bool(env, value) {
                Some(flag) => {
                    st.set_select_read(flag);
                    mk_atom(env, "ok")
                }
                None => invalid_value(env),
            }
        }
        OTP_OPT_CTRL_PROC => esock_setopt_otp_ctrl_proc(env, h, &mut st, value),
        OTP_OPT_RCVBUF => esock_setopt_otp_rcvbuf(env, &mut st, value),
        OTP_OPT_RCVCTRLBUF | OTP_OPT_SNDCTRLBUF => {
            let (state, default) = if opt == OTP_OPT_RCVCTRLBUF {
                (st.read_state(), RECV_CTRL_BUFFER_SIZE_DEFAULT as i64)
            } else {
                (st.write_state(), SEND_CTRL_BUFFER_SIZE_DEFAULT as i64)
            };
            if !state_bits::is_open(state) {
                return esock_make_error_closed(env);
            }
            match decode_bufsz(env, value, default) {
                Some(size) => {
                    if opt == OTP_OPT_RCVCTRLBUF {
                        st.set_r_ctrl_sz(size as usize);
                    } else {
                        st.set_w_ctrl_sz(size as usize);
                    }
                    mk_atom(env, "ok")
                }
                None => invalid_value(env),
            }
        }
        OTP_OPT_META => {
            if !state_bits::is_open(st.write_state()) {
                return esock_make_error_closed(env);
            }
            let Some(me) = self_pid(env) else {
                return badarg(env);
            };
            if st.ctrl_pid().as_ref() != Some(&me) {
                return esock_make_error_invalid(env, "not_owner");
            }
            st.set_meta(value);
            mk_atom(env, "ok")
        }
        OTP_OPT_USE_REGISTRY => {
            if !state_bits::is_open(st.write_state()) {
                return esock_make_error_closed(env);
            }
            if decode_bool(env, value) != Some(true) {
                return invalid_value(env);
            }
            if !st.use_reg() {
                st.set_use_reg(true);
                drop(st);
                send_reg_add_msg(env, h.make_resource(env));
            }
            mk_atom(env, "ok")
        }
        _ => raise_otp_option(env, opt),
    }
}

/// `esock_setopt_otp_ctrl_proc`: the owner hands the socket to a new controlling
/// process and the controlling process monitor moves with it.
fn esock_setopt_otp_ctrl_proc(env: Env, h: &Handle, st: &mut State, value: Term) -> Term {
    if !state_bits::is_open(st.write_state()) {
        return esock_make_error_closed(env);
    }
    let Some(me) = self_pid(env) else {
        return esock_make_error_closed(env);
    };
    if st.ctrl_pid().as_ref() != Some(&me) {
        return esock_make_error_invalid(env, "not_owner");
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
    mk_atom(env, "ok")
}

/// `esock_setopt_otp_rcvbuf`: `default | pos_integer() | {N, default | pos_integer()}`.
fn esock_setopt_otp_rcvbuf(env: Env, st: &mut State, value: Term) -> Term {
    if !state_bits::is_open(st.read_state()) {
        return esock_make_error_closed(env);
    }
    let default = RECV_BUFFER_SIZE_DEFAULT as i64;
    let (num, size) = match decode_bufsz(env, value, default) {
        Some(size) => (0, size),
        None => {
            let Some([num, size]) =
                get_tuple(env, value).and_then(|t| <&[Term; 2]>::try_from(t).ok())
            else {
                return invalid_value(env);
            };
            let (Some(num), Some(size)) = (
                get_int_term(env, *num)
                    .and_then(|num| u32::try_from(num).ok())
                    .filter(|num| *num > 0),
                decode_bufsz(env, *size, default),
            ) else {
                return invalid_value(env);
            };
            (num, size)
        }
    };
    st.set_r_num(num);
    st.set_r_buf_sz(size as usize);
    mk_atom(env, "ok")
}

/// `esock_getopt_otp`.
fn esock_getopt_otp(env: Env, h: &Handle, opt: i32) -> Term {
    let st = h.lock_both();
    let open_read = state_bits::is_open(st.read_state());
    let open_write = state_bits::is_open(st.write_state());
    let mki = |n: i64| arinsal_nif::enif_make_int64(env, n);
    let value = match opt {
        OTP_OPT_DEBUG if open_read => bool_atom(env, st.dbg()),
        OTP_OPT_IOW if open_read => bool_atom(env, st.iow()),
        OTP_OPT_SELECT_READ if open_read => bool_atom(env, st.select_read()),
        OTP_OPT_CTRL_PROC if open_read => st
            .ctrl_pid()
            .map_or_else(|| mk_atom(env, "undefined"), |pid| pid.pid),
        OTP_OPT_RCVBUF if open_read => {
            if st.r_num() == 0 {
                mki(st.r_buf_sz() as i64)
            } else {
                mk_tuple(env, &[mki(st.r_num().into()), mki(st.r_buf_sz() as i64)])
            }
        }
        OTP_OPT_RCVCTRLBUF if open_read => mki(st.r_ctrl_sz() as i64),
        OTP_OPT_SNDCTRLBUF if open_write => mki(st.w_ctrl_sz() as i64),
        OTP_OPT_FD if open_read => mki(st.sock().unwrap_or(-1).into()),
        OTP_OPT_META if open_write => st.meta(env),
        OTP_OPT_USE_REGISTRY => bool_atom(env, st.use_reg()),
        OTP_OPT_DOMAIN if open_read => mk_atom(env, h.domain_name()),
        OTP_OPT_DEBUG | OTP_OPT_IOW | OTP_OPT_SELECT_READ | OTP_OPT_CTRL_PROC | OTP_OPT_RCVBUF
        | OTP_OPT_RCVCTRLBUF | OTP_OPT_SNDCTRLBUF | OTP_OPT_FD | OTP_OPT_META | OTP_OPT_DOMAIN => {
            return esock_make_error_closed(env);
        }
        _ => return raise_otp_option(env, opt),
    };
    esock_make_ok2(env, value)
}

/// `esock_setopt_level_opt`: `ok | {error, Errno}`.
fn setsockopt_bytes(env: Env, fd: i32, level: i32, opt: i32, bytes: &[u8]) -> Term {
    if raw::sock_setopt(fd, level, opt, bytes) < 0 {
        esock_make_error_errno(env, sock_errno())
    } else {
        mk_atom(env, "ok")
    }
}

/// `sock_errno()`.
fn sock_errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

/// `sock_getopt(sock, level, opt, val.data, &vsz)` on a buffer with its input contents;
/// the result is cut to the length the kernel returned.
fn getsockopt_buffer(fd: i32, level: i32, opt: i32, mut bytes: Vec<u8>) -> Result<Vec<u8>, i32> {
    let len = raw::sock_getopt(fd, level, opt, &mut bytes);
    if len < 0 {
        return Err(sock_errno());
    }
    bytes.truncate(len as usize);
    Ok(bytes)
}

fn encode_linger(onoff: i32, linger: i32) -> Vec<u8> {
    let mut bytes = onoff.to_ne_bytes().to_vec();
    bytes.extend(linger.to_ne_bytes());
    bytes
}

/// `esock_setopt` / `esock_setopt_native`.
fn esock_setopt(env: Env, st: &State, level: i32, opt: i32, value: Term, native: bool) -> Term {
    let Some(fd) = st.open_sock(st.write_state()) else {
        return esock_make_error_closed(env);
    };
    if native {
        let bytes = if let Some(bin) = get_bin(env, value) {
            raw::binary_bytes(&bin).to_vec()
        } else if is_integer_term(value) {
            match get_int_term(env, value) {
                Some(n) => n.to_ne_bytes().to_vec(),
                None => return esock_make_error_invalid(env, "value"),
            }
        } else {
            match decode_bool(env, value) {
                Some(flag) => i32::from(flag).to_ne_bytes().to_vec(),
                None => return esock_make_error_invalid(env, "value"),
            }
        };
        return setsockopt_bytes(env, fd, level, opt, &bytes);
    }
    let bytes = match option_kind(level, opt) {
        OptKind::SocketType | OptKind::SocketDomain => {
            return esock_make_invalid(env, "socket_option");
        }
        OptKind::IpTos => match decode_ip_tos(env, value) {
            Some(tos) => tos.to_ne_bytes().to_vec(),
            None => return invalid_value(env),
        },
        OptKind::Linger if is(env, value, "abort") => encode_linger(1, 0),
        OptKind::Linger if is_map(env, value) => {
            let onoff = map_value(env, value, "onoff").and_then(|v| decode_bool(env, v));
            let linger = map_value(env, value, "linger")
                .and_then(|v| get_int_term(env, v))
                .filter(|n| *n >= 0);
            match (onoff, linger) {
                (Some(onoff), Some(linger)) => encode_linger(i32::from(onoff), linger),
                _ => return invalid_value(env),
            }
        }
        OptKind::Linger => return invalid_value(env),
        OptKind::Bool => match decode_bool(env, value) {
            Some(flag) => i32::from(flag).to_ne_bytes().to_vec(),
            None => return invalid_value(env),
        },
        OptKind::Int => match get_int_term(env, value) {
            Some(n) => n.to_ne_bytes().to_vec(),
            None => return invalid_value(env),
        },
        OptKind::Other => {
            if let Some(flag) = decode_bool(env, value) {
                i32::from(flag).to_ne_bytes().to_vec()
            } else if is_integer_term(value) {
                match get_int_term(env, value) {
                    Some(n) => n.to_ne_bytes().to_vec(),
                    None => return badarg(env),
                }
            } else {
                return invalid_value(env);
            }
        }
    };
    setsockopt_bytes(env, fd, level, opt, &bytes)
}

/// `esock_getopt_native`: `ValueSpec` says how to decode the value. An integer is the
/// buffer size (`esock_getopt_size_opt`), `integer` and `boolean` read an int
/// (`esock_getopt_int_opt`, `esock_getopt_bool_opt`), a binary is the input buffer
/// (`esock_getopt_bin_opt`).
fn esock_getopt_native(env: Env, fd: i32, level: i32, opt: i32, value_spec: Term) -> Term {
    // GET_INT, then `(SOCKOPTLEN_T) sz`: the cast round-trips for every int.
    if let Some(sz) = get_int_term(env, value_spec) {
        return esock_getopt_size_opt(env, fd, level, opt, sz as u32);
    }
    if is(env, value_spec, "integer") {
        return match esock_getopt_int(fd, level, opt) {
            Ok(value) => esock_make_ok2(env, arinsal_nif::enif_make_int(env, value)),
            Err(err) => esock_make_error_errno(env, err),
        };
    }
    if is(env, value_spec, "boolean") {
        return match esock_getopt_int(fd, level, opt) {
            Ok(value) => esock_make_ok2(env, bool_atom(env, value != 0)),
            Err(err) => esock_make_error_errno(env, err),
        };
    }
    if let Some(bin) = get_bin(env, value_spec) {
        return match getsockopt_buffer(fd, level, opt, raw::binary_bytes(&bin).to_vec()) {
            Ok(bytes) => esock_make_ok2(env, socket_util::esock_make_new_binary(env, &bytes)),
            Err(err) => esock_make_error_errno(env, err),
        };
    }
    invalid_value(env)
}

/// `esock_getopt_size_opt`: size 0 calls getsockopt without a buffer.
fn esock_getopt_size_opt(env: Env, fd: i32, level: i32, opt: i32, size: u32) -> Term {
    if size == 0 {
        return if raw::getsockopt_no_buffer(fd, level, opt) != 0 {
            esock_make_error_errno(env, sock_errno())
        } else {
            mk_atom(env, "ok")
        };
    }
    match getsockopt_buffer(fd, level, opt, vec![0u8; size as usize]) {
        Ok(bytes) => esock_make_ok2(env, socket_util::esock_make_new_binary(env, &bytes)),
        Err(err) => esock_make_error_errno(env, err),
    }
}

/// `esock_getopt_int`.
pub(super) fn esock_getopt_int(fd: i32, level: i32, opt: i32) -> Result<i32, i32> {
    let bytes = getsockopt_buffer(fd, level, opt, vec![0u8; 4])?;
    let mut value = [0u8; 4];
    value[..bytes.len().min(4)].copy_from_slice(&bytes[..bytes.len().min(4)]);
    Ok(i32::from_ne_bytes(value))
}

/// `esock_getopt`. `args` is the rest of the getopt arguments: nothing, or the kind and
/// its value.
fn esock_getopt(env: Env, st: &State, level: i32, opt: i32, args: &[Term]) -> Term {
    let Some(fd) = st.open_sock(st.read_state()) else {
        return esock_make_error_closed(env);
    };
    if args.len() == 2 && is(env, args[0], "native") {
        return esock_getopt_native(env, fd, level, opt, args[1]);
    }
    if args.len() == 2 && !is(env, args[0], "value") {
        return invalid_value(env);
    }
    let kind = option_kind(level, opt);
    let size = if kind == OptKind::Linger { 8 } else { 4 };
    let bytes = match getsockopt_buffer(fd, level, opt, vec![0u8; size]) {
        Ok(bytes) => bytes,
        Err(err) => return esock_make_error_errno(env, err),
    };
    let int = |at: usize| {
        bytes
            .get(at..at + 4)
            .and_then(|part| <[u8; 4]>::try_from(part).ok())
            .map(i32::from_ne_bytes)
            .unwrap_or_default()
    };
    let mki = |n: i32| arinsal_nif::enif_make_int(env, n);
    let value = match kind {
        OptKind::Linger => mk_map(
            env,
            &["onoff", "linger"],
            &[bool_atom(env, int(0) != 0), mki(int(4))],
        ),
        OptKind::Bool => bool_atom(env, int(0) != 0),
        OptKind::IpTos => encode_ip_tos(env, int(0)),
        OptKind::SocketType => match int(0) {
            libc::SOCK_STREAM => mk_atom(env, "stream"),
            libc::SOCK_DGRAM => mk_atom(env, "dgram"),
            libc::SOCK_RAW => mk_atom(env, "raw"),
            libc::SOCK_SEQPACKET => mk_atom(env, "seqpacket"),
            other => mki(other),
        },
        OptKind::SocketDomain => match int(0) {
            libc::AF_INET => mk_atom(env, "inet"),
            libc::AF_INET6 => mk_atom(env, "inet6"),
            libc::AF_UNIX => mk_atom(env, "local"),
            other => mki(other),
        },
        _ => mki(int(0)),
    };
    esock_make_ok2(env, value)
}

/// `esock_socket_info_state`: the state atoms in the order erts lists them.
fn esock_socket_info_state(env: Env, state: u32) -> Term {
    let names = [
        (state_bits::BOUND, "bound"),
        (state_bits::LISTENING, "listening"),
        (state_bits::ACCEPTING, "accepting"),
        (state_bits::CONNECTING, "connecting"),
        (state_bits::CONNECTED, "connected"),
        (state_bits::SELECTED, "selected"),
        (state_bits::CLOSING, "closing"),
        (state_bits::CLOSED, "closed"),
        (state_bits::DTOR, "dtor"),
    ];
    let atoms: Vec<Term> = names
        .into_iter()
        .filter(|(bit, _)| state & bit != 0)
        .map(|(_, text)| mk_atom(env, text))
        .collect();
    arinsal_nif::enif_make_list_from_array(env, atoms.as_ptr(), atoms.len() as u32)
}

/// `nif_info()` and `nif_info(Sock)`.
pub(super) fn nif_info(env: Env, argv: &[Term]) -> Term {
    if argv.is_empty() {
        return esock_global_info(env);
    }
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let st = h.lock_both();
    esock_socket_info(env, h, &st)
}

/// `esock_socket_info`.
fn esock_socket_info(env: Env, h: &Handle, st: &State) -> Term {
    let owner = st
        .ctrl_pid()
        .map_or_else(|| mk_atom(env, "undefined"), |pid| pid.pid);
    let requests = |kind: Kind| {
        let n = st.queue_len(kind) + usize::from(st.current(kind).is_some());
        arinsal_nif::enif_make_int64(env, n as i64)
    };
    mk_map(
        env,
        &[
            "domain",
            "type",
            "protocol",
            "owner",
            "rstates",
            "wstates",
            "ctype",
            "counters",
            "num_readers",
            "num_writers",
            "num_acceptors",
        ],
        &[
            mk_atom(env, h.domain_name()),
            mk_atom(env, h.type_name()),
            arinsal_nif::enif_make_int(env, h.protocol),
            owner,
            esock_socket_info_state(env, st.read_state()),
            esock_socket_info_state(env, st.write_state()),
            h.ctype(env),
            st.counters_term(env),
            requests(Kind::Reader),
            requests(Kind::Writer),
            requests(Kind::Acceptor),
        ],
    )
}

/// `esock_global_info`.
fn esock_global_info(env: Env) -> Term {
    let totals = totals();
    let mku = |n: u64| arinsal_nif::enif_make_uint64(env, n);
    let counters = mk_map(
        env,
        &[
            "num_cnt_bits",
            "num_sockets",
            "num_dinet",
            "num_dinet6",
            "num_dlocal",
            "num_tstreams",
            "num_tdgrams",
            "num_tseqpkgs",
            "num_ptcp",
            "num_pudp",
            "num_pip",
            "num_psctp",
        ],
        &[
            mku(64),
            mku(totals.sockets),
            mku(totals.dom_inet),
            mku(totals.dom_inet6),
            mku(totals.dom_local),
            mku(totals.streams),
            mku(totals.dgrams),
            mku(totals.seqpkgs),
            mku(totals.proto_tcp),
            mku(totals.proto_udp),
            mku(totals.proto_ip),
            mku(totals.proto_sctp),
        ],
    );
    drop(totals);
    let io_backend = mk_map(
        env,
        &["name", "sctp"],
        &[mk_atom(env, "unix_essio"), mk_atom(env, "undefined")],
    );
    mk_map(
        env,
        &[
            "counters",
            "debug",
            "socket_debug",
            "use_registry",
            "iow",
            "eei",
            "iov_max",
            "io_backend",
        ],
        &[
            counters,
            bool_atom(env, DATA.dbg.load(Ordering::Relaxed)),
            bool_atom(env, DATA.sock_dbg.load(Ordering::Relaxed)),
            bool_atom(env, DATA.use_reg.load(Ordering::Relaxed)),
            mk_atom(env, "false"),
            mk_atom(env, "true"),
            arinsal_nif::enif_make_int(env, 1024),
            io_backend,
        ],
    )
}

/// `nif_command(#{command := Cmd, data := Data})` / `esock_command`: `debug`,
/// `socket_debug` and `use_registry` take a boolean.
pub(super) fn nif_command(env: Env, argv: &[Term]) -> Term {
    let ecmd = argv[0];
    if !is_map(env, ecmd) {
        return badarg(env);
    }
    let (Some(command), Some(data)) = (
        map_value(env, ecmd, "command"),
        map_value(env, ecmd, "data"),
    ) else {
        return badarg(env);
    };
    let target = if is(env, command, "debug") {
        &DATA.dbg
    } else if is(env, command, "socket_debug") {
        &DATA.sock_dbg
    } else if is(env, command, "use_registry") {
        &DATA.use_reg
    } else {
        let what = mk_tuple(env, &[mk_atom(env, "command"), command]);
        let reason = mk_tuple(env, &[mk_atom(env, "invalid"), what]);
        return arinsal_nif::enif_raise_exception(env, reason);
    };
    let Some(flag) = decode_bool(env, data) else {
        let what = mk_tuple(env, &[mk_atom(env, "data"), data]);
        let reason = mk_tuple(env, &[mk_atom(env, "invalid"), what]);
        return arinsal_nif::enif_raise_exception(env, reason);
    };
    target.store(flag, Ordering::Relaxed);
    mk_atom(env, "ok")
}
