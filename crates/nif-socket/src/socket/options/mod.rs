//! `nif_setopt`, `nif_getopt`, `nif_info` and `nif_command`, on `ERL_NIF_TERM`: the option
//! table types and `lookupOpt`, the OTP option numbers, the ip TOS codec and the helpers the
//! setopt/getopt sections share. The sections themselves are in [`setopt`], [`getopt`] and
//! [`info`].
// Port of erts/emulator/nifs/common/prim_socket_nif.c (struct ESockOpt, struct ESockOptLevel,
// lookupOpt, decode_ip_tos, encode_ip_tos, esock_decode_bufsz) and socket_util.c
// (esock_decode_bool, esock_encode_bool, esock_decode_level), OTP-29.1.1.

use super::socket_util::{get_bin, get_tuple, mk_map};
use super::syncio::{badarg, esock_make_error_invalid, is};
use super::*;
use std::ffi::c_int;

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

/// `ESockOpt.setopt`: `(env, descP, level, opt, eVal)`, called with `writeMtx` held.
pub(super) type ESockOptSet = fn(Env, &State, i32, i32, Term) -> Term;
/// `ESockOpt.getopt`: `(env, descP, level, opt, eInVal)`, called with `readMtx` held.
pub(super) type ESockOptGet = fn(Env, &State, i32, i32, Term) -> Term;

/// `struct ESockOpt`: one option of a level table.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (struct ESockOpt), OTP-29.1.1.
pub(super) struct ESockOpt {
    pub(super) opt: i32,
    pub(super) setopt: Option<ESockOptSet>,
    pub(super) getopt: Option<ESockOptGet>,
    /// `nameP`: the option name atom.
    pub(super) name_p: A,
}

impl ESockOpt {
    pub(super) const fn new(
        opt: i32,
        setopt: Option<ESockOptSet>,
        getopt: Option<ESockOptGet>,
        name_p: A,
    ) -> Self {
        Self {
            opt,
            setopt,
            getopt,
            name_p,
        }
    }
}

/// `struct ESockOptLevel`: a level and its option table.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (struct ESockOptLevel), OTP-29.1.1.
pub(super) struct ESockOptLevel {
    pub(super) level: i32,
    pub(super) opts: &'static [ESockOpt],
    /// `nameP`: the level name atom.
    pub(super) name_p: A,
}

impl ESockOptLevel {
    pub(super) const fn new(level: i32, opts: &'static [ESockOpt], name_p: A) -> Self {
        Self {
            level,
            opts,
            name_p,
        }
    }
}

/// `lookupOpt`: `bsearch` of the level in `optLevels`, then of the option in its table.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (lookupOpt), OTP-29.1.1.
fn lookup_opt(level: i32, opt: i32) -> Option<&'static ESockOpt> {
    let levels = &opt_tables::OPT_LEVELS;
    let level = &levels[levels.binary_search_by_key(&level, |l| l.level).ok()?];
    let index = level.opts.binary_search_by_key(&opt, |o| o.opt).ok()?;
    Some(&level.opts[index])
}

const DSCP_SHIFT: i32 = 2;
const DSCP_MASK: i32 = 0xfc;
const TOS_SHIFT: i32 = 1;
const TOS_MASK: i32 = 0x1e;
const TOS_PREC_SHIFT: i32 = 5;
const TOS_PREC_MASK: i32 = 0xe0;
const DSCP_NAMES: [(A, i32); 24] = [
    (A::cs0, 0),
    (A::cs1, 8),
    (A::cs2, 16),
    (A::cs3, 24),
    (A::cs4, 32),
    (A::cs5, 40),
    (A::cs6, 48),
    (A::cs7, 56),
    (A::af11, 10),
    (A::af12, 12),
    (A::af13, 14),
    (A::af21, 18),
    (A::af22, 20),
    (A::af23, 22),
    (A::af31, 26),
    (A::af32, 28),
    (A::af33, 30),
    (A::af41, 34),
    (A::af42, 36),
    (A::af43, 38),
    (A::ef, 46),
    (A::voice_admit, 44),
    (A::le, 1),
    (A::nqb, 45),
];
const TOS_NAMES: [(A, i32); 5] = [
    (A::lowdelay, 8),
    (A::throughput, 4),
    (A::reliability, 2),
    (A::mincost, 1),
    (A::default, 0),
];
const PRECEDENCE_NAMES: [(A, i32); 8] = [
    (A::netcontrol, 56),
    (A::internetcontrol, 48),
    (A::critical_ecp, 40),
    (A::flashoverride, 32),
    (A::flash, 24),
    (A::immediate, 16),
    (A::priority, 8),
    (A::routine, 0),
];

fn named(table: &[(A, i32)], value: Term) -> Option<i32> {
    table.iter().find(|(a, _)| is(value, *a)).map(|(_, v)| *v)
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
pub(super) fn decode_ip_tos(env: Env, value: Term) -> Option<i32> {
    if is_integer_term(value) {
        return get_int_term(env, value);
    }
    if is_atom(env, value) {
        return named(&TOS_NAMES[..4], value)
            .map(|tos| tos << TOS_SHIFT)
            .or_else(|| named(&DSCP_NAMES, value).map(|dscp| dscp << DSCP_SHIFT));
    }
    if !is_map(env, value) {
        return None;
    }
    let precedence = map_value(env, value, A::precedence)?;
    let tos = map_value(env, value, A::tos)?;
    let precedence = if is_integer_term(precedence) {
        unsigned_char(env, precedence)?
    } else {
        named(&PRECEDENCE_NAMES, precedence)?
    };
    let tos = if is_integer_term(tos) {
        unsigned_char(env, tos)?
    } else {
        named(&TOS_NAMES, tos)?
    };
    Some(((precedence << TOS_PREC_SHIFT) & TOS_PREC_MASK) | ((tos << TOS_SHIFT) & TOS_MASK))
}

/// `encode_ip_tos`: `#{native, tos, dscp}`.
pub(super) fn encode_ip_tos(env: Env, value: i32) -> Term {
    let by_value = |table: &[(A, i32)], number: i32| {
        table.iter().find(|(_, v)| *v == number).map_or_else(
            || arinsal_nif::enif_make_int(env, number),
            |(a, _)| atom(*a),
        )
    };
    let precedence = by_value(&PRECEDENCE_NAMES, (value & TOS_PREC_MASK) >> TOS_PREC_SHIFT);
    let tos = by_value(&TOS_NAMES, (value & TOS_MASK) >> TOS_SHIFT);
    let dscp = by_value(&DSCP_NAMES, (value & DSCP_MASK) >> DSCP_SHIFT);
    let tos = mk_map(env, &[A::precedence, A::tos], &[precedence, tos]);
    mk_map(
        env,
        &[A::native, A::tos, A::dscp],
        &[arinsal_nif::enif_make_int(env, value), tos, dscp],
    )
}

/// `esock_decode_bool`.
pub(super) fn decode_bool(value: Term) -> Option<bool> {
    if is(value, A::r#true) {
        Some(true)
    } else if is(value, A::r#false) {
        Some(false)
    } else {
        None
    }
}

/// `esock_encode_bool`.
pub(super) fn bool_atom(value: bool) -> Term {
    atom(if value { A::r#true } else { A::r#false })
}

/// `esock_decode_bufsz`: a positive `unsigned long` or `default`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_decode_bufsz), OTP-29.1.1.
fn decode_bufsz(env: Env, value: Term, def_sz: usize) -> Option<usize> {
    // `GET_ULONG`: `unsigned long`, `uint64_t` and `size_t` are one width on the LP64
    // targets we support, so `enif_get_uint64` is `enif_get_ulong` and the `size_t`
    // round-trip check of erts always holds.
    let mut val: u64 = 0;
    if arinsal_nif::enif_get_uint64(env, value, &mut val) != 0 {
        return (val != 0).then_some(val as usize);
    }
    is(value, A::default).then_some(def_sz)
}

/// `esock_make_invalid(env, value)`.
fn invalid_value(env: Env) -> Term {
    esock_make_invalid(env, A::value)
}

/// `esock_raise_invalid(env, {otp_socket_option, Opt})`.
fn raise_otp_option(env: Env, opt: i32) -> Term {
    let what = mk_tuple(
        env,
        &[
            atom(A::otp_socket_option),
            arinsal_nif::enif_make_int(env, opt),
        ],
    );
    let reason = mk_tuple(env, &[atom(A::invalid), what]);
    arinsal_nif::enif_raise_exception(env, reason)
}

/// `esock_decode_level`: `socket` or an int.
// Port of erts/emulator/nifs/common/socket_util.c (esock_decode_level), OTP-29.1.1.
pub(super) fn esock_decode_level(env: Env, elevel: Term) -> Option<i32> {
    if is(elevel, A::socket) {
        Some(libc::SOL_SOCKET)
    } else {
        get_int_term(env, elevel)
    }
}

mod getopt;
mod info;
mod setopt;

pub(super) use getopt::*;
pub(super) use info::*;
pub(super) use setopt::*;
