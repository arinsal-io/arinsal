//! `nif_ioctl`: interface and socket ioctl requests on `ERL_NIF_TERM`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_ioctl) and
// erts/emulator/nifs/unix/unix_socket_syncio.c (essio_ioctl2, essio_ioctl3, essio_ioctl4,
// essio_ioctl_gifconf, essio_ioctl_fionread, essio_ioctl_siocatmark, essio_ioctl_gifname,
// IOCTL_GET_REQUEST3_DECL, IOCTL_SET_REQUEST_DECL, essio_ioctl_sifflags,
// encode_ioctl_ifreq_name, encode_ioctl_flags, decode_ioctl_flags, encode_ioctl_ifraddr,
// encode_ioctl_hwaddr, encode_ioctl_ifrmap), OTP-29.1.1.

use super::socket_util::{esock_decode_sockaddr, esock_encode_sockaddr, esock_make_new_binary};
use super::supports::{ioctl_flag_code, ioctl_request_code, ioctl_request_name, mk_list};
use super::syncio::badarg;
use super::*;

const IFNAMSIZ: usize = libc::IFNAMSIZ;

// Port of the `struct ifreq` accesses in unix_socket_syncio.c:5904, OTP-29.1.1.
// libc does not expose ifreq on Linux, so keep its ABI size and alignment here.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[repr(C, align(8))]
struct IoctlIfReq {
    name: [libc::c_char; IFNAMSIZ],
    data: [u8; 24],
}

#[cfg(all(target_os = "linux", target_pointer_width = "32"))]
#[repr(C, align(4))]
struct IoctlIfReq {
    name: [libc::c_char; IFNAMSIZ],
    data: [u8; 16],
}

#[cfg(target_os = "macos")]
#[repr(C, align(4))]
struct IoctlIfReq {
    name: [libc::c_char; IFNAMSIZ],
    data: [u8; 16],
}

impl IoctlIfReq {
    fn empty() -> Self {
        Self {
            name: [0; IFNAMSIZ],
            data: [0; std::mem::size_of::<Self>() - IFNAMSIZ],
        }
    }

    fn for_name(name: [libc::c_char; IFNAMSIZ]) -> Self {
        Self {
            data: [0; std::mem::size_of::<Self>() - IFNAMSIZ],
            name,
        }
    }

    fn int(&self) -> i32 {
        i32::from_ne_bytes(self.data[..4].try_into().unwrap())
    }

    fn set_int(&mut self, value: i32) {
        self.data[..4].copy_from_slice(&value.to_ne_bytes());
    }

    fn short(&self) -> i16 {
        i16::from_ne_bytes(self.data[..2].try_into().unwrap())
    }

    fn set_short(&mut self, value: i16) {
        self.data[..2].copy_from_slice(&value.to_ne_bytes());
    }
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct IoctlIfConf {
    len: libc::c_int,
    buffer: *mut libc::c_char,
}

#[cfg(target_os = "macos")]
#[repr(C, packed(4))]
struct IoctlIfConf {
    len: libc::c_int,
    buffer: *mut libc::c_char,
}

/// The request `essio_ioctl2/3/4` switch on: the `ioctl_requests` table, plus the set
/// requests erts implements even where `supports(ioctl_requests)` omits their names.
fn request_name(req: u64) -> Option<&'static str> {
    if let Some(name) = ioctl_request_name(req) {
        return Some(name);
    }
    #[cfg(target_os = "linux")]
    {
        if req == 0x0000_891c {
            return Some("sifnetmask");
        }
        if req == 0x0000_8924 {
            return Some("sifhwaddr");
        }
    }
    #[cfg(target_os = "macos")]
    if req == 0x8020_6916 {
        return Some("sifnetmask");
    }
    None
}

fn mk_int(env: Env, value: i64) -> Term {
    arinsal_nif::enif_make_int64(env, value)
}

fn mk_bool(value: bool) -> Term {
    atom(if value { A::r#true } else { A::r#false })
}

/// `{error, erl_errno_id(errno)}` of the last failed `ioctl`.
fn last_error(env: Env) -> Term {
    let err = io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL);
    esock_make_error_errno(env, err)
}

fn enotsup(env: Env) -> Term {
    esock_make_error(env, atom(A::enotsup))
}

/// `ioctl(descP->sock, req, arg)` into `arg`.
fn sock_ioctl<T>(fd: i32, request: u64, arg: &mut T) -> bool {
    raw::sock_ioctl(fd, request, (arg as *mut T).cast()) >= 0
}

/// `nif_ioctl(Socket, Request)`, `(Socket, Request, Arg)`, `(Socket, Request, Name, Value)`.
pub(super) fn nif_ioctl(env: Env, argv: &[Term]) -> Term {
    let Some(h) = raw::get_resource(env, argv[0]) else {
        return badarg(env);
    };
    let mut req = 0u64;
    if arinsal_nif::enif_get_uint64(env, argv[1], &mut req) == 0 {
        return badarg(env);
    }
    let st = h.lock_read();
    let Some(fd) = st.open_sock(st.read_state()) else {
        return esock_make_error_closed(env);
    };
    match argv.len() {
        2 => essio_ioctl2(env, fd, req),
        3 => essio_ioctl3(env, fd, req, argv[2]),
        4 => essio_ioctl4(env, fd, req, argv[2], argv[3]),
        _ => esock_make_error(env, atom(A::einval)),
    }
}

/// `essio_ioctl2`: `gifconf`, `nread`, `nwrite`, `nspace`, `atmark`.
fn essio_ioctl2(env: Env, fd: i32, req: u64) -> Term {
    match request_name(req) {
        Some("nread") => match raw::with_fd(fd, |s| rustix::io::ioctl_fionread(s)) {
            Ok(value) => esock_make_ok2(env, mk_int(env, i64::from(value as i32))),
            Err(err) => esock_make_error_errno(env, err.raw_os_error()),
        },
        Some(name @ ("atmark" | "nwrite" | "nspace")) => {
            let mut value = 0i32;
            if !sock_ioctl(fd, req, &mut value) {
                return last_error(env);
            }
            let value = if name == "atmark" {
                mk_bool(value != 0)
            } else {
                mk_int(env, value.into())
            };
            esock_make_ok2(env, value)
        }
        Some("gifconf") => essio_ioctl_gifconf(env, fd, req),
        _ => enotsup(env),
    }
}

/// `essio_ioctl3`: the get requests on an interface name (or index for `gifname`).
fn essio_ioctl3(env: Env, fd: i32, req: u64, arg: Term) -> Term {
    let Some(request) = request_name(req) else {
        return enotsup(env);
    };
    if request == "gifname" {
        let mut index = 0;
        if arinsal_nif::enif_get_int(env, arg, &mut index) == 0 {
            return badarg(env);
        }
        let mut ifreq = IoctlIfReq::empty();
        ifreq.set_int(index);
        if !sock_ioctl(fd, req, &mut ifreq) {
            return last_error(env);
        }
        return esock_make_ok2(env, encode_ioctl_ifreq_name(env, &ifreq.name));
    }
    if !matches!(
        request,
        "gifindex"
            | "gifflags"
            | "gifaddr"
            | "gifdstaddr"
            | "gifbrdaddr"
            | "gifnetmask"
            | "gifmtu"
            | "gifhwaddr"
            | "genaddr"
            | "gifmap"
            | "giftxqlen"
    ) {
        return enotsup(env);
    }
    let Some(name) = esock_decode_ifname(env, arg) else {
        return badarg(env);
    };
    let mut ifreq = IoctlIfReq::for_name(name);
    if !sock_ioctl(fd, req, &mut ifreq) {
        return last_error(env);
    }
    let value = match request {
        "gifindex" | "gifmtu" | "giftxqlen" => mk_int(env, ifreq.int().into()),
        "gifflags" => encode_ioctl_flags(env, ifreq.short()),
        "gifaddr" | "gifdstaddr" | "gifbrdaddr" | "gifnetmask" => {
            encode_ioctl_ifraddr(env, &ifreq.data[..16])
        }
        "gifhwaddr" => encode_ioctl_hwaddr(env, &ifreq.data),
        "gifmap" => encode_ioctl_ifrmap(env, &ifreq.data),
        _ => return enotsup(env),
    };
    esock_make_ok2(env, value)
}

/// `essio_ioctl4`: the set requests on an interface name.
fn essio_ioctl4(env: Env, fd: i32, req: u64, ename: Term, evalue: Term) -> Term {
    let Some(request) = request_name(req) else {
        return enotsup(env);
    };
    if !matches!(
        request,
        "sifflags"
            | "sifaddr"
            | "sifdstaddr"
            | "sifbrdaddr"
            | "sifnetmask"
            | "sifmtu"
            | "siftxqlen"
            | "sifhwaddr"
    ) {
        return enotsup(env);
    }
    let Some(name) = esock_decode_ifname(env, ename) else {
        return badarg(env);
    };
    let mut ifreq = IoctlIfReq::for_name(name);
    if request == "sifflags" {
        // essio_ioctl_sifflags: read the current flags, update them, write them back.
        let Some(get_flags) = ioctl_request_code("gifflags") else {
            return enotsup(env);
        };
        if !sock_ioctl(fd, get_flags, &mut ifreq) {
            return last_error(env);
        }
        let Some(flags) = decode_ioctl_flags(env, evalue, ifreq.short()) else {
            return badarg(env);
        };
        ifreq.set_short(flags);
    } else if matches!(request, "sifmtu" | "siftxqlen") {
        let mut value = 0;
        if arinsal_nif::enif_get_int(env, evalue, &mut value) == 0 {
            return esock_make_invalid(
                env,
                if request == "sifmtu" {
                    A::mtu
                } else {
                    A::txqlen
                },
            );
        }
        ifreq.set_int(value);
    } else {
        let encoded = if request == "sifhwaddr" {
            decode_ioctl_hwaddr(env, evalue)
        } else {
            esock_decode_sockaddr(env, evalue).map(|addr| {
                let storage = raw::sockaddr_storage_of(&addr);
                raw::storage_bytes(&storage)[..addr.len() as usize].to_vec()
            })
        };
        let Some(encoded) = encoded else {
            return esock_make_invalid(
                env,
                if request == "sifhwaddr" {
                    A::hwaddr
                } else {
                    A::sockaddr
                },
            );
        };
        let copy_len = encoded.len().min(ifreq.data.len());
        ifreq.data[..copy_len].copy_from_slice(&encoded[..copy_len]);
    }
    if !sock_ioctl(fd, req, &mut ifreq) {
        return last_error(env);
    }
    atom(A::ok)
}

/// `esock_decode_string` of an interface name into `ifr_name`: at most `IFNAMSIZ - 1`
/// characters, cut at the first NUL.
// Port of erts/emulator/nifs/common/socket_util.c (esock_decode_string), OTP-29.1.1.
fn esock_decode_ifname(env: Env, mut list: Term) -> Option<[libc::c_char; IFNAMSIZ]> {
    let mut result = [0; IFNAMSIZ];
    let mut length = 0;
    let mut done = false;
    loop {
        if arinsal_nif::enif_is_empty_list(env, list) != 0 {
            return Some(result);
        }
        let (mut head, mut tail) = (Term::NIL, Term::NIL);
        if arinsal_nif::enif_get_list_cell(env, list, &mut head, &mut tail) == 0 {
            return None;
        }
        let mut ch = 0u32;
        if arinsal_nif::enif_get_uint(env, head, &mut ch) == 0 {
            return None;
        }
        let ch = u8::try_from(ch).ok()?;
        if ch == 0 || length == IFNAMSIZ - 1 {
            done = true;
        }
        if !done {
            result[length] = ch as libc::c_char;
            length += 1;
        }
        list = tail;
    }
}

/// `encode_ioctl_ifreq_name`: the name as a character list.
fn encode_ioctl_ifreq_name(env: Env, name: &[libc::c_char; IFNAMSIZ]) -> Term {
    let chars: Vec<Term> = name
        .iter()
        .take_while(|ch| **ch != 0)
        .map(|ch| mk_int(env, i64::from(u8::from_ne_bytes((*ch).to_ne_bytes()))))
        .collect();
    mk_list(env, &chars)
}

/// `encode_ioctl_ifraddr`: `esock_encode_sockaddr(env, &ifr_addr, -1)`. The address is
/// copied into a zeroed `sockaddr_storage`-sized buffer, the `ESockAddress` erts reads.
fn encode_ioctl_ifraddr(env: Env, bytes: &[u8]) -> Term {
    let mut storage = [0u8; std::mem::size_of::<libc::sockaddr_storage>()];
    let len = bytes.len().min(storage.len());
    storage[..len].copy_from_slice(&bytes[..len]);
    esock_encode_sockaddr(env, &storage, 0)
}

const IOCTL_FLAG_ORDER: &[&str] = &[
    "up",
    "broadcast",
    "debug",
    "loopback",
    "pointopoint",
    "notrailers",
    "knowsepoch",
    "running",
    "noarp",
    "promisc",
    "allmulti",
    "master",
    "oactive",
    "slave",
    "simplex",
    "multicast",
    "link0",
    "link1",
    "link2",
    "portsel",
    "automedia",
    "dynamic",
    "cantconfig",
    "lower_up",
    "ppromisc",
    "dormant",
    "monitor",
    "echo",
    "staticarp",
    "dying",
    "renaming",
    "nogroup",
    "dhcprunning",
    "private",
];

/// `encode_ioctl_flags`: the names of the set flags in erts' order, then the bits left.
fn encode_ioctl_flags(env: Env, flags: i16) -> Term {
    let mut remaining = flags as u16;
    let mut encoded = Vec::new();
    for flag_name in IOCTL_FLAG_ORDER {
        let flag = ioctl_flag_code(flag_name) as u16;
        if flag != 0 && remaining & flag == flag {
            encoded.push(mk_atom(env, flag_name));
            remaining &= !flag;
        }
    }
    if remaining != 0 {
        encoded.push(mk_int(env, i64::from(remaining as i16)));
    }
    mk_list(env, &encoded)
}

/// `decode_ioctl_flags`: each `Flag => true` sets the flag, any other value clears it.
fn decode_ioctl_flags(env: Env, eflags: Term, current: i16) -> Option<i16> {
    let mut iter = arinsal_nif::ErlNifMapIterator::default();
    if arinsal_nif::enif_map_iterator_create(
        env,
        eflags,
        &mut iter,
        arinsal_nif::ERL_NIF_MAP_ITERATOR_FIRST,
    ) == 0
    {
        return None;
    }
    let mut flags = i32::from(current);
    let mut ok = true;
    let (mut key, mut value) = (Term::NIL, Term::NIL);
    while arinsal_nif::enif_map_iterator_get_pair(env, &mut iter, &mut key, &mut value) != 0 {
        let mut flag = 0;
        if arinsal_nif::enif_get_int(env, key, &mut flag) == 0 {
            ok = false;
            break;
        }
        if arinsal_nif::enif_is_identical(value, atom(A::r#true)) != 0 {
            flags |= flag;
        } else {
            flags &= !flag;
        }
        arinsal_nif::enif_map_iterator_next(env, &mut iter);
    }
    arinsal_nif::enif_map_iterator_destroy(env, &mut iter);
    ok.then_some(flags as i16)
}

/// `esock_encode_hwsockaddr` family names (`ARPHRD_*`).
// Port of erts/emulator/nifs/common/socket_util.c (esock_encode_hwsockaddr), OTP-29.1.1.
const HW_FAMILIES: [(&str, u16); 9] = [
    ("netrom", 0),
    ("ether", 1),
    ("ieee802", 6),
    ("dlci", 15),
    ("ieee1394", 24),
    ("rawip", 519),
    ("frelay", 770),
    ("loopback", 772),
    ("none", 65534),
];

/// `encode_ioctl_hwaddr`: `esock_encode_hwsockaddr(&ifr_hwaddr)`.
fn encode_ioctl_hwaddr(env: Env, data: &[u8]) -> Term {
    let family = u16::from_ne_bytes([data[0], data[1]]);
    let e_family = HW_FAMILIES.iter().find(|(_, f)| *f == family).map_or_else(
        || mk_int(env, family.into()),
        |(name, _)| mk_atom(env, name),
    );
    let addr = esock_make_new_binary(env, &data[2..16]);
    socket_util::mk_map(env, &[A::family, A::addr], &[e_family, addr])
}

/// `decode_ioctl_hwaddr`: `esock_decode_hwsockaddr` into `ifr_hwaddr`.
// Port of erts/emulator/nifs/common/socket_util.c (esock_decode_hwsockaddr), OTP-29.1.1.
fn decode_ioctl_hwaddr(env: Env, value: Term) -> Option<Vec<u8>> {
    let e_family = map_value(env, value, A::family)?;
    let family = HW_FAMILIES
        .iter()
        .find(|(name, _)| arinsal_nif::enif_is_identical(e_family, mk_atom(env, name)) != 0)
        .map(|(_, f)| *f)?;
    let mut bin = arinsal_nif::ErlNifBinary::default();
    if arinsal_nif::enif_inspect_binary(env, map_value(env, value, A::addr)?, &mut bin) == 0 {
        return None;
    }
    let address = raw::binary_bytes(&bin);
    if address.len() > std::mem::size_of::<libc::sockaddr_storage>() - 2 {
        return None;
    }
    let mut bytes = vec![0; 2 + address.len()];
    bytes[..2].copy_from_slice(&family.to_ne_bytes());
    bytes[2..].copy_from_slice(address);
    Some(bytes)
}

/// `encode_ioctl_ifrmap`: `#{mem_start, mem_end, base_addr, irq, dma, port}`.
fn encode_ioctl_ifrmap(env: Env, data: &[u8]) -> Term {
    let word = std::mem::size_of::<libc::c_ulong>();
    let mem_start = libc::c_ulong::from_ne_bytes(data[..word].try_into().unwrap());
    let mem_end = libc::c_ulong::from_ne_bytes(data[word..2 * word].try_into().unwrap());
    let base_addr = u16::from_ne_bytes(data[2 * word..2 * word + 2].try_into().unwrap());
    socket_util::mk_map(
        env,
        &[
            A::mem_start,
            A::mem_end,
            A::base_addr,
            A::irq,
            A::dma,
            A::port,
        ],
        &[
            mk_int(env, mem_start as i64),
            mk_int(env, mem_end as i64),
            mk_int(env, base_addr.into()),
            mk_int(env, data[2 * word + 2].into()),
            mk_int(env, data[2 * word + 3].into()),
            mk_int(env, data[2 * word + 4].into()),
        ],
    )
}

/// `SIZEA(ifr_addr)` of a `gifconf` record.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c:6287 (SIZEA), OTP-29.1.1.
fn ioctl_ifconf_record_size(_address: &[u8]) -> usize {
    #[cfg(target_os = "linux")]
    let address_size = std::mem::size_of::<libc::sockaddr>();
    #[cfg(target_os = "macos")]
    let address_size = usize::from(_address.first().copied().unwrap_or(0))
        .max(std::mem::size_of::<libc::sockaddr>());
    (IFNAMSIZ + address_size).max(std::mem::size_of::<IoctlIfReq>())
}

/// `essio_ioctl_gifconf`: grow the buffer until two calls return the same length, then
/// `[#{name, addr}]`.
fn essio_ioctl_gifconf(env: Env, fd: i32, req: u64) -> Term {
    let mut previous_len = 0;
    let mut buffer = vec![0u8; 100 * std::mem::size_of::<IoctlIfReq>()];
    let mut conf = IoctlIfConf {
        len: 0,
        buffer: std::ptr::null_mut(),
    };
    loop {
        conf.len = buffer.len() as libc::c_int;
        conf.buffer = buffer.as_mut_ptr().cast();
        if !sock_ioctl(fd, req, &mut conf) {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINVAL) || previous_len != 0 {
                return esock_make_error_errno(env, err.raw_os_error().unwrap_or(libc::EINVAL));
            }
        } else if conf.len == previous_len {
            let result_len = usize::try_from(conf.len).unwrap_or(0).min(buffer.len());
            let mut entries = Vec::new();
            let mut offset = 0;
            while offset + IFNAMSIZ + std::mem::size_of::<libc::sockaddr>() <= result_len {
                let address_start = offset + IFNAMSIZ;
                let stride = ioctl_ifconf_record_size(&buffer[address_start..result_len]);
                if offset + stride > result_len {
                    break;
                }
                let entry = &buffer[offset..offset + stride];
                let mut name: [libc::c_char; IFNAMSIZ] = [0; IFNAMSIZ];
                for (dst, src) in name.iter_mut().zip(&entry[..IFNAMSIZ]) {
                    *dst = *src as libc::c_char;
                }
                let e_name = encode_ioctl_ifreq_name(env, &name);
                let e_addr = encode_ioctl_ifraddr(env, &entry[IFNAMSIZ..]);
                entries.push(socket_util::mk_map(
                    env,
                    &[A::name, A::addr],
                    &[e_name, e_addr],
                ));
                offset += stride;
            }
            return esock_make_ok2(env, mk_list(env, &entries));
        } else {
            previous_len = conf.len;
        }
        buffer.resize(buffer.len() + 10 * std::mem::size_of::<IoctlIfReq>(), 0);
    }
}
