//! Socket address encode/decode on `ERL_NIF_TERM`.
// Port of erts/emulator/nifs/common/socket_util.c (esock_decode_sockaddr,
// esock_decode_sockaddr_in, esock_decode_sockaddr_in6, esock_decode_sockaddr_un,
// esock_decode_sockaddr_native, esock_decode_in_addr, esock_decode_in6_addr,
// esock_encode_sockaddr, esock_encode_sockaddr_in, esock_encode_sockaddr_in6,
// esock_encode_sockaddr_un, esock_encode_sockaddr_native, esock_encode_sockaddr_broken,
// esock_encode_in_addr, esock_encode_in6_addr), OTP-29.1.1.

use std::mem::{offset_of, size_of};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use arinsal_term::Term;
use socket2::SockAddr;

use super::{A, Env, atom, esock_decode_domain, get_int_term, map_value, mk_tuple, raw};

pub(crate) fn get_uint(env: Env, t: Term) -> Option<u32> {
    let mut value = 0;
    (arinsal_nif::enif_get_uint(env, t, &mut value) != 0).then_some(value)
}

pub(crate) fn get_tuple<'a>(env: Env, t: Term) -> Option<&'a [Term]> {
    let mut arity = 0;
    let mut items: *const Term = std::ptr::null();
    if arinsal_nif::enif_get_tuple(env, t, &mut arity, &mut items) == 0 {
        return None;
    }
    Some(raw::args(arity, items))
}

pub(crate) fn get_bin(env: Env, t: Term) -> Option<arinsal_nif::ErlNifBinary> {
    let mut bin = arinsal_nif::ErlNifBinary::default();
    (arinsal_nif::enif_inspect_binary(env, t, &mut bin) != 0).then_some(bin)
}

use super::syncio::is;

/// `esock_decode_sockaddr`.
pub(crate) fn esock_decode_sockaddr(env: Env, e_sock_addr: Term) -> Option<SockAddr> {
    if arinsal_nif::enif_is_map(env, e_sock_addr) == 0 {
        return None;
    }
    let efam = map_value(env, e_sock_addr, A::family)?;
    let mut fam = 0;
    let decode = esock_decode_domain(env, efam, &mut fam);
    if decode <= 0 {
        if decode < 0 {
            return esock_decode_sockaddr_native(env, e_sock_addr, fam);
        }
        return None;
    }
    match fam {
        libc::AF_INET => esock_decode_sockaddr_in(env, e_sock_addr),
        libc::AF_INET6 => esock_decode_sockaddr_in6(env, e_sock_addr),
        libc::AF_UNIX => esock_decode_sockaddr_un(env, e_sock_addr),
        libc::AF_UNSPEC => esock_decode_sockaddr_native(env, e_sock_addr, libc::AF_UNSPEC),
        _ => None,
    }
}

/// `esock_decode_sockaddr_in`: `port` is `GET_INT` then `htons` (truncates to u16).
fn esock_decode_sockaddr_in(env: Env, e_sock_addr: Term) -> Option<SockAddr> {
    let port = get_int_term(env, map_value(env, e_sock_addr, A::port)?)? as u16;
    let addr = esock_decode_in_addr(env, map_value(env, e_sock_addr, A::addr)?)?;
    Some(SockAddr::from(SocketAddrV4::new(addr, port)))
}

/// `esock_decode_sockaddr_in6`.
fn esock_decode_sockaddr_in6(env: Env, e_sock_addr: Term) -> Option<SockAddr> {
    let port = get_int_term(env, map_value(env, e_sock_addr, A::port)?)? as u16;
    let flowinfo = get_uint(env, map_value(env, e_sock_addr, A::flowinfo)?)?;
    let scope_id = get_uint(env, map_value(env, e_sock_addr, A::scope_id)?)?;
    let addr = esock_decode_in6_addr(env, map_value(env, e_sock_addr, A::addr)?)?;
    Some(SockAddr::from(SocketAddrV6::new(
        addr, port, flowinfo, scope_id,
    )))
}

/// `esock_decode_sockaddr_un`.
fn esock_decode_sockaddr_un(env: Env, e_sock_addr: Term) -> Option<SockAddr> {
    let path = get_bin(env, map_value(env, e_sock_addr, A::path)?)?;
    raw::decode_sockaddr_un(raw::binary_bytes(&path))
}

/// `esock_decode_sockaddr_native`.
fn esock_decode_sockaddr_native(env: Env, e_sock_addr: Term, family: i32) -> Option<SockAddr> {
    let addr = get_bin(env, map_value(env, e_sock_addr, A::addr)?)?;
    raw::decode_sockaddr_native(family, raw::binary_bytes(&addr))
}

/// `esock_decode_in_addr`.
pub(crate) fn esock_decode_in_addr(env: Env, e_addr: Term) -> Option<Ipv4Addr> {
    if arinsal_nif::enif_is_atom(env, e_addr) != 0 {
        return if is(e_addr, A::loopback) {
            Some(Ipv4Addr::LOCALHOST)
        } else if is(e_addr, A::any) {
            Some(Ipv4Addr::UNSPECIFIED)
        } else if is(e_addr, A::broadcast) {
            Some(Ipv4Addr::BROADCAST)
        } else {
            None
        };
    }
    let parts = get_tuple(env, e_addr)?;
    if parts.len() != 4 {
        return None;
    }
    let mut addr = [0u8; 4];
    for (a, part) in addr.iter_mut().zip(parts) {
        let v = get_int_term(env, *part)?;
        *a = u8::try_from(v).ok()?;
    }
    Some(Ipv4Addr::from(addr))
}

/// `esock_decode_in6_addr`.
pub(crate) fn esock_decode_in6_addr(env: Env, e_addr: Term) -> Option<Ipv6Addr> {
    if arinsal_nif::enif_is_atom(env, e_addr) != 0 {
        return if is(e_addr, A::loopback) {
            Some(Ipv6Addr::LOCALHOST)
        } else if is(e_addr, A::any) {
            Some(Ipv6Addr::UNSPECIFIED)
        } else {
            None
        };
    }
    let parts = get_tuple(env, e_addr)?;
    if parts.len() != 8 {
        return None;
    }
    let mut seg = [0u16; 8];
    for (s, part) in seg.iter_mut().zip(parts) {
        let v = get_int_term(env, *part)?;
        *s = u16::try_from(v).ok()?;
    }
    Some(Ipv6Addr::from(seg))
}

pub(crate) fn mk_map(env: Env, keys: &[A], vals: &[Term]) -> Term {
    let keys: Vec<Term> = keys.iter().map(|&k| atom(k)).collect();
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

fn mki(env: Env, v: i64) -> Term {
    arinsal_nif::enif_make_int64(env, v)
}

/// `esock_make_new_binary`.
pub(crate) fn esock_make_new_binary(env: Env, bytes: &[u8]) -> Term {
    raw::make_binary(env, bytes).unwrap_or_else(|| arinsal_nif::enif_make_badarg(env))
}

/// `SALEN`: the address length, or `size` when the kernel did not report one.
fn salen(addr_len: usize, size: usize) -> usize {
    if addr_len > 0 { addr_len } else { size }
}

/// `esock_encode_sockaddr` of `addr_len` bytes of `storage`.
pub(crate) fn esock_encode_sockaddr(env: Env, storage: &[u8], addr_len: usize) -> Term {
    let sa_data = offset_of!(libc::sockaddr, sa_data);
    let addr_len = addr_len.min(storage.len());
    if addr_len > 0 && addr_len < sa_data {
        return esock_encode_sockaddr_broken(env, &storage[..addr_len]);
    }
    let family = sockaddr_family(storage);
    match family {
        libc::AF_INET => {
            let len = salen(addr_len, size_of::<libc::sockaddr_in>());
            esock_encode_sockaddr_in(env, storage, len)
        }
        libc::AF_INET6 => {
            let len = salen(addr_len, size_of::<libc::sockaddr_in6>());
            esock_encode_sockaddr_in6(env, storage, len)
        }
        libc::AF_UNIX => {
            let len = sa_local_length(addr_len, storage);
            esock_encode_sockaddr_un(env, storage, len)
        }
        libc::AF_UNSPEC => {
            let len = salen(addr_len, 0);
            esock_encode_sockaddr_native(env, storage, len, atom(A::unspec))
        }
        #[cfg(target_os = "macos")]
        libc::AF_LINK => {
            // ESOCK_SDL_LEN: the address says its own length.
            let len = salen(addr_len, usize::from(storage[0]));
            esock_encode_sockaddr_dl(env, storage, len)
        }
        _ => {
            let len = salen(addr_len, size_of::<libc::sockaddr_storage>());
            esock_encode_sockaddr_native(env, storage, len, mki(env, family.into()))
        }
    }
}

/// `sa_family` of a raw address.
fn sockaddr_family(storage: &[u8]) -> i32 {
    let off = offset_of!(libc::sockaddr, sa_family);
    if size_of::<libc::sa_family_t>() == 1 {
        i32::from(storage[off])
    } else {
        i32::from(u16::from_ne_bytes([storage[off], storage[off + 1]]))
    }
}

/// `sa_local_length`: the reported length, else `SUN_LEN(sa)`.
fn sa_local_length(addr_len: usize, storage: &[u8]) -> usize {
    if addr_len > 0 {
        return addr_len;
    }
    let off = offset_of!(libc::sockaddr_un, sun_path);
    let path = &storage[off..off + size_of::<libc::sockaddr_un>() - off];
    off + path.iter().position(|c| *c == 0).unwrap_or(path.len())
}

/// `esock_encode_sockaddr_in`.
fn esock_encode_sockaddr_in(env: Env, storage: &[u8], addr_len: usize) -> Term {
    let min_sz = size_of::<libc::sockaddr_in>() - 8;
    if addr_len < min_sz {
        return esock_encode_sockaddr_native(env, storage, addr_len, atom(A::inet));
    }
    let port_off = offset_of!(libc::sockaddr_in, sin_port);
    let addr_off = offset_of!(libc::sockaddr_in, sin_addr);
    let port = u16::from_be_bytes([storage[port_off], storage[port_off + 1]]);
    let addr = Ipv4Addr::new(
        storage[addr_off],
        storage[addr_off + 1],
        storage[addr_off + 2],
        storage[addr_off + 3],
    );
    make_sockaddr_in(env, SocketAddrV4::new(addr, port))
}

/// `esock_encode_sockaddr_in6`.
fn esock_encode_sockaddr_in6(env: Env, storage: &[u8], addr_len: usize) -> Term {
    if addr_len < size_of::<libc::sockaddr_in6>() {
        return esock_encode_sockaddr_native(env, storage, addr_len, atom(A::inet6));
    }
    let port_off = offset_of!(libc::sockaddr_in6, sin6_port);
    let flow_off = offset_of!(libc::sockaddr_in6, sin6_flowinfo);
    let addr_off = offset_of!(libc::sockaddr_in6, sin6_addr);
    let scope_off = offset_of!(libc::sockaddr_in6, sin6_scope_id);
    let u32_at = |off: usize| u32::from_ne_bytes(storage[off..off + 4].try_into().unwrap());
    let port = u16::from_be_bytes([storage[port_off], storage[port_off + 1]]);
    let addr: [u8; 16] = storage[addr_off..addr_off + 16].try_into().unwrap();
    make_sockaddr_in6(
        env,
        SocketAddrV6::new(
            Ipv6Addr::from(addr),
            port,
            u32_at(flow_off),
            u32_at(scope_off),
        ),
    )
}

/// `esock_encode_sockaddr_un`.
fn esock_encode_sockaddr_un(env: Env, storage: &[u8], addr_len: usize) -> Term {
    let n = offset_of!(libc::sockaddr_un, sun_path);
    if addr_len < n {
        return esock_encode_sockaddr_native(env, storage, addr_len, atom(A::local));
    }
    let n = addr_len - n;
    if n > 255 {
        return atom(A::bad_data);
    }
    let path = &storage[offset_of!(libc::sockaddr_un, sun_path)..][..n];
    let m = path.iter().position(|c| *c == 0).unwrap_or(n);
    // Linux abstract names start with a NUL byte: the reported length is used then.
    let m = if cfg!(target_os = "linux") && m == 0 {
        n
    } else {
        m
    };
    let e_path = esock_make_new_binary(env, &path[..m]);
    mk_map(env, &[A::family, A::path], &[atom(A::local), e_path])
}

/// `esock_encode_sockaddr_dl`: `#{family => link, index, type, nlen, alen, slen, data}`, or
/// the native form when the address is shorter than `struct sockaddr_dl`'s header.
// Port of erts/emulator/nifs/common/socket_util.c (esock_encode_sockaddr_dl), OTP-29.1.1.
#[cfg(target_os = "macos")]
fn esock_encode_sockaddr_dl(env: Env, storage: &[u8], addr_len: usize) -> Term {
    let data_offset = offset_of!(libc::sockaddr_dl, sdl_data);
    let length = addr_len.min(storage.len());
    if length < data_offset {
        return esock_encode_sockaddr_native(env, storage, length, atom(A::link));
    }
    let e_type = match storage[4] {
        1 => atom(A::other),
        3 => atom(A::hdh1822),
        4 => atom(A::x25ddn),
        5 => atom(A::x25),
        6 => atom(A::ether),
        23 => atom(A::ppp),
        24 => atom(A::r#loop),
        55 => atom(A::gif),
        56 => atom(A::faith),
        57 => atom(A::stf),
        209 => atom(A::bridge),
        255 => atom(A::cellular),
        value => mki(env, value.into()),
    };
    let data = esock_make_new_binary(env, &storage[data_offset..length]);
    mk_map(
        env,
        &[
            A::family,
            A::index,
            A::r#type,
            A::nlen,
            A::alen,
            A::slen,
            A::data,
        ],
        &[
            atom(A::link),
            mki(env, u16::from_ne_bytes([storage[2], storage[3]]).into()),
            e_type,
            mki(env, storage[5].into()),
            mki(env, storage[6].into()),
            mki(env, storage[7].into()),
            data,
        ],
    )
}

/// `esock_encode_sockaddr_native`.
fn esock_encode_sockaddr_native(env: Env, storage: &[u8], len: usize, e_family: Term) -> Term {
    let sa_data = offset_of!(libc::sockaddr, sa_data);
    let data = if len > 0 {
        &storage[sa_data..len.max(sa_data)]
    } else {
        &[][..]
    };
    let e_data = esock_make_new_binary(env, data);
    mk_map(env, &[A::family, A::addr], &[e_family, e_data])
}

/// `esock_encode_sockaddr_broken`: the whole address as a binary.
fn esock_encode_sockaddr_broken(env: Env, bytes: &[u8]) -> Term {
    esock_make_new_binary(env, bytes)
}

/// `make_sockaddr_in`.
fn make_sockaddr_in(env: Env, a: SocketAddrV4) -> Term {
    let e_addr = esock_encode_in_addr(env, *a.ip());
    mk_map(
        env,
        &[A::family, A::port, A::addr],
        &[atom(A::inet), mki(env, a.port().into()), e_addr],
    )
}

/// `make_sockaddr_in6`.
fn make_sockaddr_in6(env: Env, a: SocketAddrV6) -> Term {
    let e_addr = esock_encode_in6_addr(env, *a.ip());
    mk_map(
        env,
        &[A::family, A::port, A::addr, A::flowinfo, A::scope_id],
        &[
            atom(A::inet6),
            mki(env, a.port().into()),
            e_addr,
            mki(env, a.flowinfo().into()),
            mki(env, a.scope_id().into()),
        ],
    )
}

/// `esock_encode_in_addr`.
pub(crate) fn esock_encode_in_addr(env: Env, addr: Ipv4Addr) -> Term {
    let at: Vec<Term> = addr
        .octets()
        .iter()
        .map(|a| mki(env, (*a).into()))
        .collect();
    mk_tuple(env, &at)
}

/// `esock_encode_in6_addr`.
pub(crate) fn esock_encode_in6_addr(env: Env, addr: Ipv6Addr) -> Term {
    let at: Vec<Term> = addr
        .segments()
        .iter()
        .map(|a| mki(env, (*a).into()))
        .collect();
    mk_tuple(env, &at)
}

/// `esock_encode_level`: `socket` for `SOL_SOCKET`, else the protocol number.
// Port of erts/emulator/nifs/common/socket_util.c (esock_encode_level), OTP-29.1.1.
pub(crate) fn esock_encode_level(env: Env, level: i32) -> Term {
    if level == libc::SOL_SOCKET {
        atom(A::socket)
    } else {
        mki(env, level.into())
    }
}
