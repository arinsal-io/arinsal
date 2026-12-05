//! The control-message tables `cmsgLevelSocket`, `cmsgLevelIP` and `cmsgLevelIPv6` as
//! `initCmsgTables` leaves them (each sorted on the type atom, so `esock_lookup_cmsg_spec` can
//! binary search them), their lookups, the per-type `esock_cmsg_encode_*`/`esock_cmsg_decode_*`
//! functions, `esock_encode_cmsg` and `esock_init_cmsghdr`. The entries are those the C tables
//! compile to under each OS's `#ifdef`s; `HAVE_SCTP` is not defined, so there is no
//! `cmsgLevelSCTP`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (cmsgLevelSocket, cmsgLevelIP,
// cmsgLevelIPv6, cmpESockCmsgSpec, initCmsgTables, esock_lookup_cmsg_table,
// esock_lookup_cmsg_spec, esock_encode_cmsg, esock_init_cmsghdr, esock_cmsg_encode_timeval,
// esock_cmsg_decode_timeval, esock_cmsg_encode_timespec, esock_cmsg_decode_timespec,
// esock_cmsg_encode_ip_tos, esock_cmsg_decode_ip_tos, esock_cmsg_encode_int,
// esock_cmsg_decode_int, esock_cmsg_decode_bool, esock_cmsg_encode_uchar,
// esock_cmsg_encode_in_pktinfo, esock_cmsg_encode_sockaddr, esock_cmsg_encode_recverr,
// esock_cmsg_encode_in6_pktinfo) and socket_util.c (esock_encode_timeval,
// esock_decode_timeval, esock_encode_timespec, esock_decode_timespec), OTP-29.1.1.

use std::mem::{offset_of, size_of};
use std::net::Ipv4Addr;
#[cfg(target_os = "linux")]
use std::net::Ipv6Addr;

use super::socket_util::esock_encode_in_addr;
#[cfg(target_os = "linux")]
use super::socket_util::{esock_encode_in6_addr, esock_encode_sockaddr};
use super::*;

/// `ESockCmsgSpec.encode`: the value of `data`, `None` for `FALSE`.
pub(super) type CmsgEncode = fn(Env, &[u8]) -> Option<Term>;
/// `ESockCmsgSpec.decode`: writes one control message (header and data) at the start of the
/// buffer (`cmsgP`, `rem` = its length) and returns `*usedP`, `None` for `FALSE`.
pub(super) type CmsgDecode = fn(Env, Term, &mut [u8]) -> Option<usize>;

/// `ESockCmsgSpec`.
pub(super) struct ESockCmsgSpec {
    pub type_: i32,
    pub encode: Option<CmsgEncode>,
    pub decode: Option<CmsgDecode>,
    pub name_p: A,
}

const fn spec(
    type_: i32,
    encode: Option<CmsgEncode>,
    decode: Option<CmsgDecode>,
    name_p: A,
) -> ESockCmsgSpec {
    ESockCmsgSpec {
        type_,
        encode,
        decode,
        name_p,
    }
}

#[cfg(target_os = "linux")]
mod tables {
    use super::*;

    /// `cmsgLevelSocket` after `initCmsgTables` (`SCM_CREDENTIALS`, `SCM_RIGHTS`,
    /// `SCM_TIMESTAMP`, `SCM_TIMESTAMPNS`).
    pub(super) static CMSG_LEVEL_SOCKET: [ESockCmsgSpec; 4] = [
        spec(libc::SCM_CREDENTIALS, None, None, A::credentials),
        spec(libc::SCM_RIGHTS, None, None, A::rights),
        spec(
            libc::SCM_TIMESTAMP,
            Some(esock_cmsg_encode_timeval),
            Some(esock_cmsg_decode_timeval),
            A::timestamp,
        ),
        spec(
            libc::SCM_TIMESTAMPNS,
            Some(esock_cmsg_encode_timespec),
            Some(esock_cmsg_decode_timespec),
            A::timestampns,
        ),
    ];

    /// `cmsgLevelIP` after `initCmsgTables`; `HAVE_LINUX_ERRQUEUE_H` is defined, so
    /// `IP_RECVERR` has `esock_cmsg_encode_recverr`.
    pub(super) static CMSG_LEVEL_IP: [ESockCmsgSpec; 7] = [
        spec(
            libc::IP_ORIGDSTADDR,
            Some(esock_cmsg_encode_sockaddr),
            None,
            A::origdstaddr,
        ),
        spec(
            libc::IP_PKTINFO,
            Some(esock_cmsg_encode_in_pktinfo),
            None,
            A::pktinfo,
        ),
        spec(
            libc::IP_RECVERR,
            Some(esock_cmsg_encode_recverr),
            None,
            A::recverr,
        ),
        spec(
            libc::IP_RECVTOS,
            Some(esock_cmsg_encode_ip_tos),
            None,
            A::recvtos,
        ),
        spec(
            libc::IP_RECVTTL,
            Some(esock_cmsg_encode_uchar),
            None,
            A::recvttl,
        ),
        spec(
            libc::IP_TOS,
            Some(esock_cmsg_encode_ip_tos),
            Some(esock_cmsg_decode_ip_tos),
            A::tos,
        ),
        spec(
            libc::IP_TTL,
            Some(esock_cmsg_encode_int),
            Some(esock_cmsg_decode_int),
            A::ttl,
        ),
    ];

    /// `cmsgLevelIPv6` after `initCmsgTables`.
    pub(super) static CMSG_LEVEL_IPV6: [ESockCmsgSpec; 6] = [
        spec(
            libc::IPV6_FLOWINFO,
            Some(esock_cmsg_encode_int),
            None,
            A::flowinfo,
        ),
        spec(
            libc::IPV6_HOPLIMIT,
            Some(esock_cmsg_encode_int),
            Some(esock_cmsg_decode_int),
            A::hoplimit,
        ),
        spec(
            libc::IPV6_PKTINFO,
            Some(esock_cmsg_encode_in6_pktinfo),
            None,
            A::pktinfo,
        ),
        spec(
            libc::IPV6_RECVERR,
            Some(esock_cmsg_encode_recverr),
            None,
            A::recverr,
        ),
        spec(
            libc::IPV6_RECVTCLASS,
            Some(esock_cmsg_encode_int),
            None,
            A::recvtclass,
        ),
        spec(
            libc::IPV6_TCLASS,
            Some(esock_cmsg_encode_int),
            Some(esock_cmsg_decode_int),
            A::tclass,
        ),
    ];
}

#[cfg(target_os = "macos")]
mod tables {
    use super::*;

    /// `cmsgLevelSocket` after `initCmsgTables`: Darwin has `SCM_CREDS` (3) for
    /// `credentials`, `SCM_RIGHTS` (1) and `SCM_TIMESTAMP` (2), no `SCM_TIMESTAMPNS`.
    pub(super) static CMSG_LEVEL_SOCKET: [ESockCmsgSpec; 3] = [
        spec(3, None, None, A::credentials),
        spec(1, None, None, A::rights),
        spec(
            2,
            Some(esock_cmsg_encode_timeval),
            Some(esock_cmsg_decode_timeval),
            A::timestamp,
        ),
    ];

    /// `cmsgLevelIP` after `initCmsgTables`: `IP_PKTINFO` 26, `IP_RECVTOS` 27,
    /// `IP_RECVTTL` 24, `IP_TOS` 3, `IP_TTL` 4; no `IP_ORIGDSTADDR`, no `IP_RECVERR`.
    pub(super) static CMSG_LEVEL_IP: [ESockCmsgSpec; 5] = [
        spec(26, Some(esock_cmsg_encode_in_pktinfo), None, A::pktinfo),
        spec(27, Some(esock_cmsg_encode_ip_tos), None, A::recvtos),
        spec(24, Some(esock_cmsg_encode_uchar), None, A::recvttl),
        spec(
            3,
            Some(esock_cmsg_encode_ip_tos),
            Some(esock_cmsg_decode_ip_tos),
            A::tos,
        ),
        spec(
            4,
            Some(esock_cmsg_encode_int),
            Some(esock_cmsg_decode_int),
            A::ttl,
        ),
    ];

    /// `cmsgLevelIPv6` after `initCmsgTables`: `IPV6_RECVTCLASS` 35, `IPV6_TCLASS` 36. erts is
    /// built on Darwin without `__APPLE_USE_RFC_3542` or `__APPLE_USE_RFC_2292`, so
    /// <netinet6/in6.h> leaves `IPV6_PKTINFO` and `IPV6_HOPLIMIT` undefined and their
    /// `#if defined` entries out; no `IPV6_RECVERR`, no `IPV6_FLOWINFO`.
    pub(super) static CMSG_LEVEL_IPV6: [ESockCmsgSpec; 2] = [
        spec(35, Some(esock_cmsg_encode_int), None, A::recvtclass),
        spec(
            36,
            Some(esock_cmsg_encode_int),
            Some(esock_cmsg_decode_int),
            A::tclass,
        ),
    ];
}

/// `esock_lookup_cmsg_table`: the table of `level` (`SOL_SOCKET`, `SOL_IP`, `SOL_IPV6`).
pub(super) fn esock_lookup_cmsg_table(level: i32) -> Option<&'static [ESockCmsgSpec]> {
    match level {
        libc::SOL_SOCKET => Some(&tables::CMSG_LEVEL_SOCKET),
        libc::IPPROTO_IP => Some(&tables::CMSG_LEVEL_IP),
        libc::IPPROTO_IPV6 => Some(&tables::CMSG_LEVEL_IPV6),
        _ => None,
    }
}

/// `esock_lookup_cmsg_spec`: `bsearch` with `cmpESockCmsgSpec` (`COMPARE` of the names).
pub(super) fn esock_lookup_cmsg_spec(
    table: &'static [ESockCmsgSpec],
    e_type: Term,
) -> Option<&'static ESockCmsgSpec> {
    table
        .binary_search_by(|spec| arinsal_nif::enif_compare(atom(spec.name_p), e_type).cmp(&0))
        .ok()
        .map(|index| &table[index])
}

/// `esock_encode_cmsg`: the symbolic type (or the number) and, when the type has an encoder
/// that accepts `data`, the value.
pub(super) fn esock_encode_cmsg(
    env: Env,
    level: i32,
    type_: i32,
    data: &[u8],
) -> (Term, Option<Term>) {
    if let Some(table) = esock_lookup_cmsg_table(level)
        && let Some(spec) = table.iter().find(|spec| spec.type_ == type_)
    {
        return (
            atom(spec.name_p),
            spec.encode.and_then(|encode| encode(env, data)),
        );
    }
    (arinsal_nif::enif_make_int(env, type_), None)
}

// ------------------------------------------------------------ <sys/socket.h> CMSG macros

/// `CMSG_ALIGN`: Darwin aligns to 4 bytes, elsewhere to `sizeof(size_t)`.
const CMSG_ALIGNMENT: usize = if cfg!(target_os = "macos") {
    4
} else {
    size_of::<usize>()
};
/// `sizeof(struct cmsghdr)`.
pub(super) const CMSG_HDR: usize = size_of::<libc::cmsghdr>();
const CMSG_LEN_OFF: usize = offset_of!(libc::cmsghdr, cmsg_len);
const CMSG_LEN_SZ: usize = offset_of!(libc::cmsghdr, cmsg_level) - CMSG_LEN_OFF;
const CMSG_LEVEL_OFF: usize = offset_of!(libc::cmsghdr, cmsg_level);
const CMSG_TYPE_OFF: usize = offset_of!(libc::cmsghdr, cmsg_type);

/// `CMSG_ALIGN`.
pub(super) const fn cmsg_align(len: usize) -> usize {
    len.div_ceil(CMSG_ALIGNMENT) * CMSG_ALIGNMENT
}
/// `CMSG_DATA(cmsg) - cmsg`.
pub(super) const CMSG_DATA_OFF: usize = cmsg_align(CMSG_HDR);
/// `CMSG_SPACE`.
pub(super) const fn cmsg_space(len: usize) -> usize {
    CMSG_DATA_OFF + cmsg_align(len)
}
/// `CMSG_LEN`.
pub(super) const fn cmsg_len(len: usize) -> usize {
    CMSG_DATA_OFF + len
}

fn i32_at(bytes: &[u8], at: usize) -> i32 {
    i32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// `cmsg_len`, `cmsg_level` and `cmsg_type` of the `struct cmsghdr` at `off`.
pub(super) fn cmsg_header(bytes: &[u8], off: usize) -> (usize, i32, i32) {
    let len_at = off + CMSG_LEN_OFF;
    let len = if CMSG_LEN_SZ == 8 {
        u64::from_ne_bytes(bytes[len_at..len_at + 8].try_into().unwrap()) as usize
    } else {
        i32_at(bytes, len_at) as u32 as usize
    };
    (
        len,
        i32_at(bytes, off + CMSG_LEVEL_OFF),
        i32_at(bytes, off + CMSG_TYPE_OFF),
    )
}

/// `cmsgP->cmsg_level = level; cmsgP->cmsg_type = type`.
pub(super) fn set_cmsg_level_type(cmsg: &mut [u8], level: i32, type_: i32) {
    cmsg[CMSG_LEVEL_OFF..CMSG_LEVEL_OFF + 4].copy_from_slice(&level.to_ne_bytes());
    cmsg[CMSG_TYPE_OFF..CMSG_TYPE_OFF + 4].copy_from_slice(&type_.to_ne_bytes());
}

/// `CMSG_FIRSTHDR` of a `msghdr` whose control buffer is `controllen` bytes long.
pub(super) fn cmsg_firsthdr(controllen: usize) -> Option<usize> {
    (controllen >= CMSG_HDR).then_some(0)
}

/// `CMSG_NXTHDR`: glibc `__cmsg_nxthdr`.
#[cfg(target_os = "linux")]
pub(super) fn cmsg_nxthdr(ctrl: &[u8], controllen: usize, current: usize) -> Option<usize> {
    let (len, _, _) = cmsg_header(ctrl, current);
    if len < CMSG_HDR {
        return None;
    }
    let next = current + cmsg_align(len);
    if next + CMSG_HDR > controllen {
        return None;
    }
    let (next_len, _, _) = cmsg_header(ctrl, next);
    (next + cmsg_align(next_len) <= controllen).then_some(next)
}

/// `CMSG_NXTHDR`: Darwin's `<sys/socket.h>` macro.
#[cfg(target_os = "macos")]
pub(super) fn cmsg_nxthdr(ctrl: &[u8], controllen: usize, current: usize) -> Option<usize> {
    let (len, _, _) = cmsg_header(ctrl, current);
    (current + cmsg_align(len) + cmsg_align(CMSG_HDR) <= controllen)
        .then_some(current + cmsg_align(len))
}

/// `esock_init_cmsghdr`: zero `CMSG_SPACE(size)` bytes at the start of `cmsg`, set
/// `cmsg_len`, and return `*usedP` and the data part; `None` when `rem` is too small.
pub(super) fn esock_init_cmsghdr(cmsg: &mut [u8], size: usize) -> Option<(usize, &mut [u8])> {
    let space = cmsg_space(size);
    if cmsg.len() < space {
        return None;
    }
    cmsg[..space].fill(0);
    let len = cmsg_len(size) as u64;
    cmsg[CMSG_LEN_OFF..CMSG_LEN_OFF + CMSG_LEN_SZ]
        .copy_from_slice(&len.to_ne_bytes()[..CMSG_LEN_SZ]);
    Some((space, &mut cmsg[CMSG_DATA_OFF..CMSG_DATA_OFF + size]))
}

// ------------------------------------------------------------ encode / decode functions

/// A native integer field of `size` bytes at `at`, sign-extended.
fn native_int(data: &[u8], at: usize, size: usize) -> i64 {
    match size {
        8 => i64::from_ne_bytes(data[at..at + 8].try_into().unwrap()),
        _ => i32_at(data, at).into(),
    }
}

fn get_int64(env: Env, t: Term) -> Option<i64> {
    let mut value = 0;
    (arinsal_nif::enif_get_int64(env, t, &mut value) != 0).then_some(value)
}

/// `GET_LONG`: `long` is 64-bit on every supported target (LP64).
#[cfg(target_os = "linux")]
fn get_long(env: Env, t: Term) -> Option<i64> {
    get_int64(env, t)
}

/// `MKL`: `long` is 64-bit on every supported target (LP64).
fn mkl(env: Env, v: i64) -> Term {
    arinsal_nif::enif_make_int64(env, v)
}

/// `GET_INT64` / `GET_INT` / `GET_LONG` by the C type's size.
fn get_native(env: Env, t: Term, size: usize) -> Option<i64> {
    if size == 8 {
        get_int64(env, t)
    } else {
        get_int_term(env, t).map(i64::from)
    }
}

fn put_native(out: &mut [u8], at: usize, size: usize, value: i64) {
    out[at..at + size].copy_from_slice(&value.to_ne_bytes()[..size]);
}

const TV_SEC: usize = offset_of!(libc::timeval, tv_sec);
const TV_USEC: usize = offset_of!(libc::timeval, tv_usec);
#[cfg(target_os = "linux")]
const TS_SEC: usize = offset_of!(libc::timespec, tv_sec);
#[cfg(target_os = "linux")]
const TS_NSEC: usize = offset_of!(libc::timespec, tv_nsec);

/// `esock_cmsg_encode_timeval` / `esock_encode_timeval`: `#{sec, usec}`.
fn esock_cmsg_encode_timeval(env: Env, data: &[u8]) -> Option<Term> {
    if data.len() < size_of::<libc::timeval>() {
        return None;
    }
    let sec = native_int(data, TV_SEC, size_of::<libc::time_t>());
    let usec = native_int(data, TV_USEC, size_of::<libc::suseconds_t>());
    Some(socket_util::mk_map(
        env,
        &[A::sec, A::usec],
        &[mkl(env, sec), mkl(env, usec)],
    ))
}

/// `esock_cmsg_decode_timeval` / `esock_decode_timeval`. erts reads `tv_usec` from the `sec`
/// value (`GET_INT64(env, eSec, &usec)`); `usec` must only be present.
fn esock_cmsg_decode_timeval(env: Env, e_value: Term, cmsg: &mut [u8]) -> Option<usize> {
    let e_sec = map_value(env, e_value, A::sec)?;
    map_value(env, e_value, A::usec)?;
    let sec = get_native(env, e_sec, size_of::<libc::time_t>())?;
    let usec = get_native(env, e_sec, size_of::<libc::suseconds_t>())?;
    let (used, out) = esock_init_cmsghdr(cmsg, size_of::<libc::timeval>())?;
    put_native(out, TV_SEC, size_of::<libc::time_t>(), sec);
    put_native(out, TV_USEC, size_of::<libc::suseconds_t>(), usec);
    Some(used)
}

/// `esock_cmsg_encode_timespec` / `esock_encode_timespec`: `#{sec, nsec}`.
#[cfg(target_os = "linux")]
fn esock_cmsg_encode_timespec(env: Env, data: &[u8]) -> Option<Term> {
    if data.len() < size_of::<libc::timespec>() {
        return None;
    }
    let sec = native_int(data, TS_SEC, size_of::<libc::time_t>());
    let nsec = native_int(data, TS_NSEC, size_of::<std::ffi::c_long>());
    Some(socket_util::mk_map(
        env,
        &[A::sec, A::nsec],
        &[mkl(env, sec), mkl(env, nsec)],
    ))
}

/// `esock_cmsg_decode_timespec` / `esock_decode_timespec`.
#[cfg(target_os = "linux")]
fn esock_cmsg_decode_timespec(env: Env, e_value: Term, cmsg: &mut [u8]) -> Option<usize> {
    let e_sec = map_value(env, e_value, A::sec)?;
    let e_nsec = map_value(env, e_value, A::nsec)?;
    let sec = get_native(env, e_sec, size_of::<libc::time_t>())?;
    let nsec = get_long(env, e_nsec)?;
    let (used, out) = esock_init_cmsghdr(cmsg, size_of::<libc::timespec>())?;
    put_native(out, TS_SEC, size_of::<libc::time_t>(), sec);
    put_native(out, TS_NSEC, size_of::<std::ffi::c_long>(), nsec);
    Some(used)
}

/// `esock_cmsg_encode_ip_tos`: the first byte through `encode_ip_tos`.
fn esock_cmsg_encode_ip_tos(env: Env, data: &[u8]) -> Option<Term> {
    data.first()
        .map(|&tos| options::encode_ip_tos(env, i32::from(tos)))
}

/// `esock_cmsg_decode_ip_tos`: `decode_ip_tos` into an `int`.
fn esock_cmsg_decode_ip_tos(env: Env, e_value: Term, cmsg: &mut [u8]) -> Option<usize> {
    let tos = options::decode_ip_tos(env, e_value)?;
    let (used, out) = esock_init_cmsghdr(cmsg, size_of::<i32>())?;
    out.copy_from_slice(&tos.to_ne_bytes());
    Some(used)
}

/// `esock_cmsg_encode_int`.
fn esock_cmsg_encode_int(env: Env, data: &[u8]) -> Option<Term> {
    (data.len() >= size_of::<i32>()).then(|| arinsal_nif::enif_make_int(env, i32_at(data, 0)))
}

/// `esock_cmsg_decode_int`.
pub(super) fn esock_cmsg_decode_int(env: Env, e_value: Term, cmsg: &mut [u8]) -> Option<usize> {
    let value = get_int_term(env, e_value)?;
    let (used, out) = esock_init_cmsghdr(cmsg, size_of::<i32>())?;
    out.copy_from_slice(&value.to_ne_bytes());
    Some(used)
}

/// `esock_cmsg_decode_bool`.
pub(super) fn esock_cmsg_decode_bool(env: Env, e_value: Term, cmsg: &mut [u8]) -> Option<usize> {
    let _ = env;
    let value = options::decode_bool(e_value)?;
    let (used, out) = esock_init_cmsghdr(cmsg, size_of::<i32>())?;
    out.copy_from_slice(&i32::from(value).to_ne_bytes());
    Some(used)
}

/// `esock_cmsg_encode_uchar`.
fn esock_cmsg_encode_uchar(env: Env, data: &[u8]) -> Option<Term> {
    data.first()
        .map(|&value| arinsal_nif::enif_make_uint(env, value.into()))
}

/// `esock_cmsg_encode_in_pktinfo`: `#{ifindex, spec_dst, addr}` of a `struct in_pktinfo`
/// (`int ipi_ifindex; struct in_addr ipi_spec_dst, ipi_addr`).
fn esock_cmsg_encode_in_pktinfo(env: Env, data: &[u8]) -> Option<Term> {
    if data.len() < 12 {
        return None;
    }
    let in_addr = |at: usize| Ipv4Addr::from(<[u8; 4]>::try_from(&data[at..at + 4]).unwrap());
    let if_index = arinsal_nif::enif_make_uint(env, i32_at(data, 0) as u32);
    let spec_dst = esock_encode_in_addr(env, in_addr(4));
    let addr = esock_encode_in_addr(env, in_addr(8));
    Some(socket_util::mk_map(
        env,
        &[A::ifindex, A::spec_dst, A::addr],
        &[if_index, spec_dst, addr],
    ))
}

/// `esock_cmsg_encode_sockaddr`.
#[cfg(target_os = "linux")]
fn esock_cmsg_encode_sockaddr(env: Env, data: &[u8]) -> Option<Term> {
    Some(esock_encode_sockaddr(env, data, data.len()))
}

/// `esock_cmsg_encode_recverr`: the `struct sock_extended_err` (`u32 ee_errno; u8 ee_origin,
/// ee_type, ee_code, ee_pad; u32 ee_info, ee_data`) and its `SO_EE_OFFENDER` address.
#[cfg(target_os = "linux")]
fn esock_cmsg_encode_recverr(env: Env, data: &[u8]) -> Option<Term> {
    const SOCK_EXTENDED_ERR: usize = 16;
    if data.len() < SOCK_EXTENDED_ERR {
        return None;
    }
    let mki = |v: i32| arinsal_nif::enif_make_int(env, v);
    let (ee_origin_n, ee_type_n, ee_code_n) = (data[4], data[5], data[6]);
    let ee_errno = mk_atom(env, &arinsal_drv::errno_id(i32_at(data, 0)));
    let ee_info = mki(i32_at(data, 8));
    let ee_data = mki(i32_at(data, 12));
    let num = |v: u8| mki(v.into());
    let (ee_origin, ee_type, ee_code) = match ee_origin_n {
        // SO_EE_ORIGIN_NONE, SO_EE_ORIGIN_LOCAL
        0 => (atom(A::none), num(ee_type_n), num(ee_code_n)),
        1 => (atom(A::local), num(ee_type_n), num(ee_code_n)),
        // SO_EE_ORIGIN_ICMP
        2 => {
            let (ee_type, ee_code) = match ee_type_n {
                // ICMP_DEST_UNREACH
                3 => (
                    atom(A::dest_unreach),
                    match ee_code_n {
                        0 => atom(A::net_unreach),
                        1 => atom(A::host_unreach),
                        3 => atom(A::port_unreach),
                        4 => atom(A::frag_needed),
                        6 => atom(A::net_unknown),
                        7 => atom(A::host_unknown),
                        n => num(n),
                    },
                ),
                // ICMP_TIME_EXCEEDED
                11 => (atom(A::time_exceeded), num(ee_code_n)),
                n => (num(n), num(ee_code_n)),
            };
            (atom(A::icmp), ee_type, ee_code)
        }
        // SO_EE_ORIGIN_ICMP6
        3 => {
            let (ee_type, ee_code) = match ee_type_n {
                // ICMPV6_DEST_UNREACH
                1 => (
                    atom(A::dest_unreach),
                    match ee_code_n {
                        0 => atom(A::noroute),
                        1 => atom(A::adm_prohibited),
                        2 => atom(A::not_neighbour),
                        3 => atom(A::addr_unreach),
                        4 => atom(A::port_unreach),
                        5 => atom(A::policy_fail),
                        6 => atom(A::reject_route),
                        n => num(n),
                    },
                ),
                // ICMPV6_PKT_TOOBIG, ICMPV6_TIME_EXCEED
                2 => (atom(A::pkt_toobig), num(ee_code_n)),
                3 => (atom(A::time_exceeded), num(ee_code_n)),
                n => (num(n), num(ee_code_n)),
            };
            (atom(A::icmp6), ee_type, ee_code)
        }
        // SO_EE_ORIGIN_TXSTATUS, SO_EE_ORIGIN_ZEROCOPY, SO_EE_ORIGIN_TXTIME
        4 => (atom(A::txstatus), num(ee_type_n), num(ee_code_n)),
        5 => (atom(A::zerocopy), num(ee_type_n), num(ee_code_n)),
        6 => (atom(A::txtime), num(ee_type_n), num(ee_code_n)),
        n => (num(n), num(ee_type_n), num(ee_code_n)),
    };
    let have_offender = data.len() > SOCK_EXTENDED_ERR;
    let keys = [
        A::error,
        A::origin,
        A::r#type,
        A::code,
        A::info,
        A::data,
        A::offender,
    ];
    let mut vals = vec![ee_errno, ee_origin, ee_type, ee_code, ee_info, ee_data];
    if have_offender {
        let offender = &data[SOCK_EXTENDED_ERR..];
        vals.push(esock_encode_sockaddr(env, offender, offender.len()));
    }
    Some(socket_util::mk_map(env, &keys[..vals.len()], &vals))
}

/// `esock_cmsg_encode_in6_pktinfo`: `#{addr, ifindex}` of a `struct in6_pktinfo`
/// (`struct in6_addr ipi6_addr; unsigned int ipi6_ifindex`). Under `#if defined(IPV6_PKTINFO)`,
/// which Darwin's erts build leaves undefined.
#[cfg(target_os = "linux")]
fn esock_cmsg_encode_in6_pktinfo(env: Env, data: &[u8]) -> Option<Term> {
    if data.len() < 20 {
        return None;
    }
    let addr = Ipv6Addr::from(<[u8; 16]>::try_from(&data[..16]).unwrap());
    let if_index = arinsal_nif::enif_make_int(env, i32_at(data, 16));
    Some(socket_util::mk_map(
        env,
        &[A::addr, A::ifindex],
        &[esock_encode_in6_addr(env, addr), if_index],
    ))
}

/// `cmpESockCmsgSpec`: the tables above are in this order.
#[cfg(test)]
fn cmp_esock_cmsg_spec(a: &ESockCmsgSpec, b: &ESockCmsgSpec) -> std::cmp::Ordering {
    atoms::name(a.name_p).cmp(atoms::name(b.name_p))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `initCmsgTables` sorts each table with `cmpESockCmsgSpec` (atom order = text order);
    /// the static tables must already be in that order for `esock_lookup_cmsg_spec`.
    #[test]
    fn cmsg_tables_are_sorted_as_init_cmsg_tables_leaves_them() {
        for table in [
            &tables::CMSG_LEVEL_SOCKET[..],
            &tables::CMSG_LEVEL_IP[..],
            &tables::CMSG_LEVEL_IPV6[..],
        ] {
            assert!(
                table
                    .windows(2)
                    .all(|w| cmp_esock_cmsg_spec(&w[0], &w[1]).is_lt())
            );
        }
    }

    /// `CMSG_SPACE(4)` = 24, `CMSG_LEN(4)` = 20 and `CMSG_DATA` at 16 on 64-bit Linux.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn init_cmsghdr_layout_matches_linux_cmsg_macros() {
        let mut buf = [0xffu8; 64];
        let (used, data) = esock_init_cmsghdr(&mut buf, 4).unwrap();
        data.copy_from_slice(&7i32.to_ne_bytes());
        assert_eq!((used, CMSG_DATA_OFF), (24, 16));
        assert_eq!(cmsg_header(&buf, 0).0, 20);
        assert_eq!(i32_at(&buf, 16), 7);
        assert!(buf[20..24].iter().all(|&b| b == 0));
        assert_eq!(esock_init_cmsghdr(&mut buf[..23], 4).map(|r| r.0), None);
    }
}
