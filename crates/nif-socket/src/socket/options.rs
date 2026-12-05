//! `nif_setopt`, `nif_getopt`, `nif_info` and `nif_command`.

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

fn named(table: &[(&str, i32)], value: &O) -> Option<i32> {
    let text = name(value)?;
    table
        .iter()
        .find(|(name, _)| *name == text)
        .map(|(_, v)| *v)
}

fn unsigned_char(value: &O) -> Option<i32> {
    number(value)
        .and_then(|n| u32::try_from(n).ok())
        .map(|n| i32::from(n as u8))
}

/// `decode_ip_tos`.
fn decode_ip_tos(value: &O) -> Option<i32> {
    match value {
        O::Int(n) => i32::try_from(*n).ok(),
        O::Atom(_) => named(&TOS_NAMES[..4], value)
            .map(|tos| tos << TOS_SHIFT)
            .or_else(|| named(&DSCP_NAMES, value).map(|dscp| dscp << DSCP_SHIFT)),
        O::Map(_) => {
            let precedence = field(value, "precedence")?;
            let tos = field(value, "tos")?;
            let precedence = if is_integer(precedence) {
                unsigned_char(precedence)?
            } else {
                named(&PRECEDENCE_NAMES, precedence)?
            };
            let tos = if is_integer(tos) {
                unsigned_char(tos)?
            } else {
                named(&TOS_NAMES, tos)?
            };
            Some(((precedence << TOS_PREC_SHIFT) & TOS_PREC_MASK) | ((tos << TOS_SHIFT) & TOS_MASK))
        }
        _ => None,
    }
}

/// `encode_ip_tos`: `#{native, tos, dscp}`.
pub(super) fn encode_ip_tos(value: i32) -> O {
    let by_value = |table: &[(&str, i32)], number: i32| {
        table
            .iter()
            .find(|(_, v)| *v == number)
            .map_or_else(|| O::Int(number.into()), |(name, _)| atom(name))
    };
    let precedence = by_value(&PRECEDENCE_NAMES, (value & TOS_PREC_MASK) >> TOS_PREC_SHIFT);
    let tos = by_value(&TOS_NAMES, (value & TOS_MASK) >> TOS_SHIFT);
    let dscp = by_value(&DSCP_NAMES, (value & DSCP_MASK) >> DSCP_SHIFT);
    map(&[
        ("native", O::Int(value.into())),
        ("tos", map(&[("precedence", precedence), ("tos", tos)])),
        ("dscp", dscp),
    ])
}

/// `esock_make_error_integer_range`: `{invalid, {integer_range, Value}}`.
fn integer_range(value: &O) -> O {
    pair(atom("invalid"), pair(atom("integer_range"), value.clone()))
}

fn is_integer(value: &O) -> bool {
    matches!(value, O::Int(_) | O::BigInt(_))
}

/// `esock_decode_bool`.
fn decode_bool(value: &O) -> Option<bool> {
    match name(value) {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

/// `esock_decode_bufsz`: a positive size or `default`.
pub(super) fn decode_bufsz(value: &O, default: i64) -> Option<i64> {
    match value {
        O::Int(size) if *size > 0 => Some(*size),
        O::Atom(text) if text == "default" => Some(default),
        _ => None,
    }
}

/// `esock_make_invalid(env, value)`.
fn invalid_value() -> O {
    invalid("value")
}

/// `esock_raise_invalid(env, {otp_socket_option, Opt})`.
fn raise_otp_option(opt: i32) -> Fail {
    crate::raise(pair(
        atom("invalid"),
        pair(atom("otp_socket_option"), O::Int(opt.into())),
    ))
}

pub(super) fn option(env: Env, args: &[O], set: bool) -> Result<O, Fail> {
    let h = handle(&args[0])?;
    let native = if set {
        i32::try_from(number(&args[4]).ok_or(Fail::BADARG)?).map_err(|_| Fail::BADARG)?
    } else {
        0
    };
    let opt = match &args[2] {
        O::Int(n) => match i32::try_from(*n) {
            Ok(opt) => opt,
            Err(_) => return Ok(integer_range(&args[2])),
        },
        other if is_integer(other) => return Ok(integer_range(other)),
        _ => return Err(Fail::BADARG),
    };
    if name(&args[1]) == Some("otp") && (set || args.len() == 3) {
        if native != 0 {
            return Err(Fail::BADARG);
        }
        return if set {
            setopt_otp(env, &h, opt, &args[3])
        } else {
            getopt_otp(&h, opt)
        };
    }
    let level = match &args[1] {
        O::Atom(text) if text == "socket" => libc::SOL_SOCKET,
        O::Int(n) => match i32::try_from(*n) {
            Ok(level) => level,
            Err(_) => return Ok(integer_range(&args[1])),
        },
        other if is_integer(other) => return Ok(integer_range(other)),
        _ => return Err(Fail::BADARG),
    };
    if set {
        setopt(&h, level, opt, &args[3], native != 0)
    } else {
        getopt(&h, level, opt, &args[3..])
    }
}

fn setopt_otp(env: Env, h: &Sock, opt: i32, value: &O) -> Result<O, Fail> {
    let mut st = h.lock_both();
    match opt {
        OTP_OPT_DEBUG | OTP_OPT_IOW => {
            if !state_bits::is_open(st.write_state()) {
                return Ok(error("closed"));
            }
            Ok(match decode_bool(value) {
                Some(flag) => {
                    if opt == OTP_OPT_DEBUG {
                        st.set_dbg(flag);
                    } else {
                        st.set_iow(flag);
                    }
                    atom("ok")
                }
                None => invalid_value(),
            })
        }
        OTP_OPT_SELECT_READ => {
            if !state_bits::is_open(st.read_state()) {
                return Ok(error("closed"));
            }
            Ok(match decode_bool(value) {
                Some(flag) => {
                    st.set_select_read(flag);
                    atom("ok")
                }
                None => invalid_value(),
            })
        }
        OTP_OPT_CTRL_PROC => Ok(setopt_otp_ctrl_proc(env, h, &mut st, value)),
        OTP_OPT_RCVBUF => Ok(setopt_otp_rcvbuf(&mut st, value)),
        OTP_OPT_RCVCTRLBUF | OTP_OPT_SNDCTRLBUF => {
            let (state, default) = if opt == OTP_OPT_RCVCTRLBUF {
                (st.read_state(), RECV_CTRL_BUFFER_SIZE_DEFAULT as i64)
            } else {
                (st.write_state(), SEND_CTRL_BUFFER_SIZE_DEFAULT as i64)
            };
            if !state_bits::is_open(state) {
                return Ok(error("closed"));
            }
            Ok(match decode_bufsz(value, default) {
                Some(size) => {
                    if opt == OTP_OPT_RCVCTRLBUF {
                        st.set_r_ctrl_sz(size as usize);
                    } else {
                        st.set_w_ctrl_sz(size as usize);
                    }
                    atom("ok")
                }
                None => invalid_value(),
            })
        }
        OTP_OPT_META => {
            if !state_bits::is_open(st.write_state()) {
                return Ok(error("closed"));
            }
            let Some(me) = self_pid(env) else {
                return Err(Fail::BADARG);
            };
            if st.ctrl_pid().as_ref() != Some(&me) {
                return Ok(error_invalid("not_owner"));
            }
            st.set_meta(Some(value));
            Ok(atom("ok"))
        }
        OTP_OPT_USE_REGISTRY => {
            if !state_bits::is_open(st.write_state()) {
                return Ok(error("closed"));
            }
            if decode_bool(value) != Some(true) {
                return Ok(invalid_value());
            }
            if !st.use_reg() {
                st.set_use_reg(true);
                drop(st);
                send_reg_msg(env, "add", h);
            }
            Ok(atom("ok"))
        }
        _ => Err(raise_otp_option(opt)),
    }
}

/// `esock_setopt_otp_ctrl_proc`: the owner hands the socket to a new controlling
/// process and the controlling process monitor moves with it.
fn setopt_otp_ctrl_proc(env: Env, h: &Sock, st: &mut State, value: &O) -> O {
    if !state_bits::is_open(st.write_state()) {
        return error("closed");
    }
    let Some(me) = self_pid(env) else {
        return error("closed");
    };
    if st.ctrl_pid().as_ref() != Some(&me) {
        return error_invalid("not_owner");
    }
    let O::Pid { node, .. } = value else {
        return invalid_value();
    };
    if node != "nonode@nohost" {
        return invalid_value();
    }
    demonitor_process(env, h, &me, st.take_ctrl_mon());
    st.set_ctrl_pid(Some(value));
    match monitor_process(env, h, value) {
        Some(monitor) => st.set_ctrl_mon(Some(monitor)),
        None => {
            st.set_ctrl_pid(None);
            lifecycle::down_ctrl(env, h, st);
            st.or_read_state(state_bits::CLOSING);
            st.or_write_state(state_bits::CLOSING);
        }
    }
    atom("ok")
}

/// `esock_setopt_otp_rcvbuf`: `default | pos_integer() | {N, default | pos_integer()}`.
fn setopt_otp_rcvbuf(st: &mut State, value: &O) -> O {
    if !state_bits::is_open(st.read_state()) {
        return error("closed");
    }
    let (num, size) = match decode_bufsz(value, RECV_BUFFER_SIZE_DEFAULT as i64) {
        Some(size) => (0, size),
        None => {
            let O::Tuple(parts) = value else {
                return invalid_value();
            };
            let [O::Int(num), size] = parts.as_slice() else {
                return invalid_value();
            };
            let (Some(num), Some(size)) = (
                u32::try_from(*num).ok().filter(|num| *num > 0),
                decode_bufsz(size, RECV_BUFFER_SIZE_DEFAULT as i64),
            ) else {
                return invalid_value();
            };
            (num, size)
        }
    };
    st.set_r_num(num);
    st.set_r_buf_sz(size as usize);
    atom("ok")
}

fn getopt_otp(h: &Handle, opt: i32) -> Result<O, Fail> {
    let st = h.lock_both();
    let open_read = state_bits::is_open(st.read_state());
    let open_write = state_bits::is_open(st.write_state());
    let rcvbuf = if st.r_num() == 0 {
        O::Int(st.r_buf_sz() as i64)
    } else {
        pair(O::Int(st.r_num().into()), O::Int(st.r_buf_sz() as i64))
    };
    let value = match opt {
        OTP_OPT_DEBUG if open_read => bool_atom(st.dbg()),
        OTP_OPT_IOW if open_read => bool_atom(st.iow()),
        OTP_OPT_SELECT_READ if open_read => bool_atom(st.select_read()),
        OTP_OPT_CTRL_PROC if open_read => st.ctrl_pid().unwrap_or_else(|| atom("undefined")),
        OTP_OPT_RCVBUF if open_read => rcvbuf,
        OTP_OPT_RCVCTRLBUF if open_read => O::Int(st.r_ctrl_sz() as i64),
        OTP_OPT_SNDCTRLBUF if open_write => O::Int(st.w_ctrl_sz() as i64),
        OTP_OPT_FD if open_read => return Ok(ok(O::Int(st.sock().unwrap_or(-1).into()))),
        OTP_OPT_META if open_write => st.meta().unwrap_or_else(|| atom("undefined")),
        OTP_OPT_USE_REGISTRY => bool_atom(st.use_reg()),
        OTP_OPT_DOMAIN if open_read => atom(h.domain_name()),
        OTP_OPT_DEBUG | OTP_OPT_IOW | OTP_OPT_SELECT_READ | OTP_OPT_CTRL_PROC | OTP_OPT_RCVBUF
        | OTP_OPT_RCVCTRLBUF | OTP_OPT_SNDCTRLBUF | OTP_OPT_FD | OTP_OPT_META | OTP_OPT_DOMAIN => {
            return Ok(error("closed"));
        }
        _ => return Err(raise_otp_option(opt)),
    };
    Ok(ok(value))
}

/// `esock_setopt_level_opt`: `ok | {error, Errno}`.
fn setsockopt_bytes(fd: i32, level: i32, opt: i32, bytes: &[u8]) -> O {
    // SAFETY: bytes is live for the call and its length is the option length.
    let status = unsafe {
        libc::setsockopt(
            fd,
            level,
            opt,
            bytes.as_ptr().cast(),
            bytes.len() as libc::socklen_t,
        )
    };
    if status < 0 { last_error() } else { atom("ok") }
}

/// `getsockopt(2)` into a buffer of `size` bytes: the bytes the system wrote.
fn getsockopt_bytes(fd: i32, level: i32, opt: i32, size: usize) -> Result<Vec<u8>, O> {
    getsockopt_buffer(fd, level, opt, vec![0u8; size])
}

/// `sock_getopt(sock, level, opt, val.data, &vsz)` on a buffer with its input contents;
/// the result is cut to the length the kernel returned.
fn getsockopt_buffer(fd: i32, level: i32, opt: i32, mut bytes: Vec<u8>) -> Result<Vec<u8>, O> {
    let mut len = bytes.len() as libc::socklen_t;
    // SAFETY: bytes is writable for len bytes and len starts at its capacity.
    let status = unsafe { libc::getsockopt(fd, level, opt, bytes.as_mut_ptr().cast(), &mut len) };
    if status < 0 {
        return Err(last_error());
    }
    bytes.truncate(len as usize);
    Ok(bytes)
}

fn setopt(h: &Sock, level: i32, opt: i32, value: &O, native: bool) -> Result<O, Fail> {
    let st = h.lock_write();
    let Some(fd) = st.open_sock(st.write_state()) else {
        return Ok(error("closed"));
    };
    if native {
        let bytes = match value {
            O::Binary(bytes) => bytes.clone(),
            O::Int(n) => match i32::try_from(*n) {
                Ok(n) => n.to_ne_bytes().to_vec(),
                Err(_) => return Ok(error_invalid("value")),
            },
            other => match decode_bool(other) {
                Some(flag) => i32::from(flag).to_ne_bytes().to_vec(),
                None => return Ok(error_invalid("value")),
            },
        };
        return Ok(setsockopt_bytes(fd, level, opt, &bytes));
    }
    let bytes = match (option_kind(level, opt), value) {
        (OptKind::SocketType, _) => return Ok(invalid("socket_option")),
        (OptKind::SocketDomain, _) => return Ok(invalid("socket_option")),
        (OptKind::IpTos, other) => match decode_ip_tos(other) {
            Some(tos) => tos.to_ne_bytes().to_vec(),
            None => return Ok(invalid_value()),
        },
        (OptKind::Linger, O::Atom(text)) if text == "abort" => encode_linger(1, 0),
        (OptKind::Linger, O::Map(_)) => {
            let onoff = field(value, "onoff").and_then(decode_bool);
            let linger = field(value, "linger")
                .and_then(number)
                .and_then(|n| i32::try_from(n).ok())
                .filter(|n| *n >= 0);
            match (onoff, linger) {
                (Some(onoff), Some(linger)) => encode_linger(i32::from(onoff), linger),
                _ => return Ok(invalid_value()),
            }
        }
        (OptKind::Linger, _) => return Ok(invalid_value()),
        (OptKind::Bool, other) => match decode_bool(other) {
            Some(flag) => i32::from(flag).to_ne_bytes().to_vec(),
            None => return Ok(invalid_value()),
        },
        (OptKind::Int, O::Int(n)) => match i32::try_from(*n) {
            Ok(n) => n.to_ne_bytes().to_vec(),
            Err(_) => return Ok(invalid_value()),
        },
        (OptKind::Int, _) => return Ok(invalid_value()),
        (OptKind::Other, O::Atom(text)) if text == "true" || text == "false" => {
            i32::from(text == "true").to_ne_bytes().to_vec()
        }
        (OptKind::Other, O::Int(n)) => match i32::try_from(*n) {
            Ok(n) => n.to_ne_bytes().to_vec(),
            Err(_) => return Err(Fail::BADARG),
        },
        (OptKind::Other, _) => return Ok(invalid_value()),
    };
    Ok(setsockopt_bytes(fd, level, opt, &bytes))
}

fn encode_linger(onoff: i32, linger: i32) -> Vec<u8> {
    let mut bytes = onoff.to_ne_bytes().to_vec();
    bytes.extend(linger.to_ne_bytes());
    bytes
}

/// `esock_getopt_native`: `ValueSpec` says how to decode the value. An integer is the
/// buffer size (`esock_getopt_size_opt`), `integer` and `boolean` read an int
/// (`esock_getopt_int_opt`, `esock_getopt_bool_opt`), a binary is the input buffer
/// (`esock_getopt_bin_opt`).
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_native), OTP-29.1.1.
fn getopt_native(fd: i32, level: i32, opt: i32, value_spec: &O) -> O {
    match value_spec {
        // GET_INT, then `(SOCKOPTLEN_T) sz`: the cast round-trips for every int.
        O::Int(sz) if i32::try_from(*sz).is_ok() => getopt_size_opt(fd, level, opt, *sz as u32),
        O::Atom(spec) if spec == "integer" => match getsockopt_int(fd, level, opt) {
            Ok(value) => ok(O::Int(value.into())),
            Err(error) => error,
        },
        O::Atom(spec) if spec == "boolean" => match getsockopt_int(fd, level, opt) {
            Ok(value) => ok(bool_atom(value != 0)),
            Err(error) => error,
        },
        O::Binary(bin) => match getsockopt_buffer(fd, level, opt, bin.clone()) {
            Ok(bytes) => ok(O::Binary(bytes)),
            Err(error) => error,
        },
        _ => invalid_value(),
    }
}

/// `esock_getopt_size_opt`: size 0 calls getsockopt without a buffer.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_size_opt), OTP-29.1.1.
fn getopt_size_opt(fd: i32, level: i32, opt: i32, size: u32) -> O {
    if size == 0 {
        return if raw::getsockopt_no_buffer(fd, level, opt) != 0 {
            last_error()
        } else {
            atom("ok")
        };
    }
    match getsockopt_buffer(fd, level, opt, vec![0u8; size as usize]) {
        Ok(bytes) => ok(O::Binary(bytes)),
        Err(error) => error,
    }
}

/// `esock_getopt_int`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_getopt_int), OTP-29.1.1.
fn getsockopt_int(fd: i32, level: i32, opt: i32) -> Result<i32, O> {
    let bytes = getsockopt_buffer(fd, level, opt, vec![0u8; 4])?;
    let mut value = [0u8; 4];
    value[..bytes.len().min(4)].copy_from_slice(&bytes[..bytes.len().min(4)]);
    Ok(i32::from_ne_bytes(value))
}

/// `args` is the rest of the getopt arguments: nothing, or the kind and its value.
fn getopt(h: &Handle, level: i32, opt: i32, args: &[O]) -> Result<O, Fail> {
    let st = h.lock_read();
    let Some(fd) = st.open_sock(st.read_state()) else {
        return Ok(error("closed"));
    };
    if args.len() == 2 && name(&args[0]) == Some("native") {
        return Ok(getopt_native(fd, level, opt, &args[1]));
    }
    if args.len() == 2 && name(&args[0]) != Some("value") {
        return Ok(invalid_value());
    }
    let kind = option_kind(level, opt);
    let size = if kind == OptKind::Linger { 8 } else { 4 };
    let bytes = match getsockopt_bytes(fd, level, opt, size) {
        Ok(bytes) => bytes,
        Err(error) => return Ok(error),
    };
    let int = |at: usize| {
        bytes
            .get(at..at + 4)
            .and_then(|part| <[u8; 4]>::try_from(part).ok())
            .map(i32::from_ne_bytes)
            .unwrap_or_default()
    };
    Ok(match kind {
        OptKind::Linger => ok(map(&[
            ("onoff", bool_atom(int(0) != 0)),
            ("linger", O::Int(int(4).into())),
        ])),
        OptKind::Bool => ok(bool_atom(int(0) != 0)),
        OptKind::IpTos => ok(encode_ip_tos(int(0))),
        OptKind::SocketType => ok(match int(0) {
            libc::SOCK_STREAM => atom("stream"),
            libc::SOCK_DGRAM => atom("dgram"),
            libc::SOCK_RAW => atom("raw"),
            libc::SOCK_SEQPACKET => atom("seqpacket"),
            other => O::Int(other.into()),
        }),
        OptKind::SocketDomain => ok(match int(0) {
            libc::AF_INET => atom("inet"),
            libc::AF_INET6 => atom("inet6"),
            libc::AF_UNIX => atom("local"),
            other => O::Int(other.into()),
        }),
        _ => ok(O::Int(int(0).into())),
    })
}

/// `esock_socket_info_state`: the state atoms in the order erts lists them.
fn state_atoms(state: u32) -> O {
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
    O::list(
        names
            .into_iter()
            .filter(|(bit, _)| state & bit != 0)
            .map(|(_, text)| atom(text))
            .collect(),
    )
}

pub(super) fn info(value: &O) -> Result<O, Fail> {
    let h = handle(value)?;
    let st = h.lock_both();
    let owner = st.ctrl_pid().unwrap_or_else(|| atom("undefined"));
    let requests =
        |kind: Kind| O::Int((st.queue_len(kind) + usize::from(st.current(kind).is_some())) as i64);
    Ok(map(&[
        ("domain", atom(h.domain_name())),
        ("type", atom(h.type_name())),
        ("protocol", O::Int(h.protocol.into())),
        ("owner", owner),
        ("counters", st.counters_term()),
        ("ctype", h.ctype()),
        ("rstates", state_atoms(st.read_state())),
        ("wstates", state_atoms(st.write_state())),
        ("num_readers", requests(Kind::Reader)),
        ("num_writers", requests(Kind::Writer)),
        ("num_acceptors", requests(Kind::Acceptor)),
    ]))
}

pub(super) fn global_info() -> O {
    let totals = totals();
    let counters = map(&[
        ("num_cnt_bits", O::Int(64)),
        ("num_sockets", O::Int(totals.sockets as i64)),
        ("num_dinet", O::Int(totals.dom_inet as i64)),
        ("num_dinet6", O::Int(totals.dom_inet6 as i64)),
        ("num_dlocal", O::Int(totals.dom_local as i64)),
        ("num_tstreams", O::Int(totals.streams as i64)),
        ("num_tdgrams", O::Int(totals.dgrams as i64)),
        ("num_tseqpkgs", O::Int(totals.seqpkgs as i64)),
        ("num_ptcp", O::Int(totals.proto_tcp as i64)),
        ("num_pudp", O::Int(totals.proto_udp as i64)),
        ("num_pip", O::Int(totals.proto_ip as i64)),
        ("num_psctp", O::Int(totals.proto_sctp as i64)),
    ]);
    map(&[
        ("counters", counters),
        ("debug", bool_atom(DEBUG.load(Ordering::Relaxed))),
        (
            "socket_debug",
            bool_atom(SOCKET_DEBUG.load(Ordering::Relaxed)),
        ),
        (
            "use_registry",
            bool_atom(USE_REGISTRY.load(Ordering::Relaxed)),
        ),
        ("iow", atom("false")),
        ("eei", atom("true")),
        ("iov_max", O::Int(1024)),
        (
            "io_backend",
            map(&[("name", atom("unix_essio")), ("sctp", atom("undefined"))]),
        ),
    ])
}

pub(super) fn bool_atom(value: bool) -> O {
    atom(if value { "true" } else { "false" })
}

/// `esock_command`: `debug`, `socket_debug` and `use_registry` take a boolean.
pub(super) fn command(value: &O) -> Result<O, Fail> {
    let command = field(value, "command").ok_or(Fail::BADARG)?;
    let data = field(value, "data").ok_or(Fail::BADARG)?;
    let target = match name(command) {
        Some("debug") => &DEBUG,
        Some("socket_debug") => &SOCKET_DEBUG,
        Some("use_registry") => &USE_REGISTRY,
        _ => {
            return Err(crate::raise(pair(
                atom("invalid"),
                pair(atom("command"), command.clone()),
            )));
        }
    };
    let Some(flag) = decode_bool(data) else {
        return Err(crate::raise(pair(
            atom("invalid"),
            pair(atom("data"), data.clone()),
        )));
    };
    target.store(flag, Ordering::Relaxed);
    Ok(atom("ok"))
}
