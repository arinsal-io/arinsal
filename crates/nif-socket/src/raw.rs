//! Platform network calls used by the `prim_net` NIF.
// Port of erts/emulator/nifs/common/prim_net_nif.c and socket_util.c, OTP-29.1.1.

use arinsal_term::Term;
use std::ffi::{CStr, c_char};
use std::io;
use std::ptr;

use arinsal_nif::ErlNifEnv;

pub(crate) fn args<'a>(argc: libc::c_int, argv: *const Term) -> &'a [Term] {
    let Ok(len) = usize::try_from(argc) else {
        return &[];
    };
    if argv.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the emulator passes `argc` live argument registers at `argv` for the NIF call.
    unsafe { std::slice::from_raw_parts(argv, len) }
}

pub(crate) fn make_binary(env: *mut ErlNifEnv, bytes: &[u8]) -> Term {
    let mut term = Term::NIL;
    let data = arinsal_nif::enif_make_new_binary(env, bytes.len(), &mut term);
    if data.is_null() {
        return arinsal_nif::enif_make_badarg(env);
    }
    // SAFETY: enif_make_new_binary returned writable storage for `bytes.len()` bytes.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    term
}

pub(crate) fn tuple_terms(env: *mut ErlNifEnv, term: Term) -> Option<Vec<Term>> {
    let mut arity = 0;
    let mut values = ptr::null();
    if arinsal_nif::enif_get_tuple(env, term, &mut arity, &mut values) == 0 {
        return None;
    }
    // SAFETY: enif_get_tuple returns a pointer to `arity` live tuple terms.
    Some(unsafe { std::slice::from_raw_parts(values, arity as usize) }.to_vec())
}

pub(crate) fn binary_bytes(env: *mut ErlNifEnv, term: Term) -> Option<Vec<u8>> {
    let mut binary = arinsal_nif::ErlNifBinary::default();
    if arinsal_nif::enif_inspect_binary(env, term, &mut binary) == 0
        || (binary.size > 0 && binary.data.is_null())
    {
        return None;
    }
    if binary.size == 0 {
        return Some(Vec::new());
    }
    // SAFETY: enif_inspect_binary returns a live, byte-aligned view of the term binary.
    Some(unsafe { std::slice::from_raw_parts(binary.data, binary.size) }.to_vec())
}

#[derive(Clone, Debug)]
pub(crate) enum SockAddr {
    Inet4 {
        address: [u8; 4],
        port: u16,
    },
    Inet6 {
        address: [u8; 16],
        port: u16,
        flowinfo: u32,
        scope_id: u32,
    },
    #[cfg(target_os = "linux")]
    Packet {
        protocol: u16,
        ifindex: i32,
        hatype: u16,
        pkttype: u8,
        address: Vec<u8>,
    },
    #[cfg(target_os = "macos")]
    Link {
        index: u16,
        kind: u8,
        name_len: u8,
        address_len: u8,
        selector_len: u8,
        data: Vec<u8>,
    },
    Local {
        path: Vec<u8>,
    },
    Native {
        family: i32,
        address: Vec<u8>,
    },
}

pub(crate) enum NameAddress {
    Inet4 {
        address: [u8; 4],
        port: u16,
    },
    Inet6 {
        address: [u8; 16],
        port: u16,
        flowinfo: u32,
        scope_id: u32,
    },
    Local {
        path: Vec<u8>,
    },
    Native {
        family: i32,
        address: Vec<u8>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct IfAddr {
    pub(crate) name: Vec<u8>,
    pub(crate) flags: u32,
    pub(crate) address: Option<SockAddr>,
    pub(crate) netmask: Option<SockAddr>,
    pub(crate) broadcast_or_destination: Option<SockAddr>,
}

fn decode_sockaddr(address: *const libc::sockaddr, length: Option<usize>) -> Option<SockAddr> {
    if address.is_null() {
        return None;
    }
    // SAFETY: the caller supplies a live OS sockaddr returned by a networking API.
    let family = unsafe { (*address).sa_family as i32 };
    decode_sockaddr_as(address, family, length)
}

/// `decode_sockaddr` with the family given rather than read from `sa_family`.
fn decode_sockaddr_as(
    address: *const libc::sockaddr,
    family: i32,
    length: Option<usize>,
) -> Option<SockAddr> {
    let length = length.unwrap_or_else(|| infer_sockaddr_length(address, family));
    let data_offset = std::mem::offset_of!(libc::sockaddr, sa_data);
    match family {
        libc::AF_INET => {
            // SAFETY: AF_INET identifies a sockaddr_in, or an AF_UNSPEC getifaddrs netmask or
            // destination that prim_net_nif.c (encode_ifaddrs) reads as one.
            let value = unsafe { &*address.cast::<libc::sockaddr_in>() };
            let minimum =
                std::mem::size_of::<libc::sockaddr_in>() - std::mem::size_of_val(&value.sin_zero);
            if length > 0 && length < minimum {
                return native_sockaddr(address, family, length, data_offset);
            }
            Some(SockAddr::Inet4 {
                address: value.sin_addr.s_addr.to_ne_bytes(),
                port: u16::from_be(value.sin_port),
            })
        }
        libc::AF_INET6 => {
            let minimum = std::mem::size_of::<libc::sockaddr_in6>();
            if length > 0 && length < minimum {
                return native_sockaddr(address, family, length, data_offset);
            }
            // SAFETY: AF_INET6 identifies a sockaddr_in6.
            let value = unsafe { &*address.cast::<libc::sockaddr_in6>() };
            Some(SockAddr::Inet6 {
                address: value.sin6_addr.s6_addr,
                port: u16::from_be(value.sin6_port),
                flowinfo: value.sin6_flowinfo,
                scope_id: value.sin6_scope_id,
            })
        }
        #[cfg(target_os = "linux")]
        libc::AF_PACKET => {
            if length > 0 && length < std::mem::size_of::<libc::sockaddr_ll>() {
                return native_sockaddr(address, family, length, data_offset);
            }
            // SAFETY: AF_PACKET identifies a sockaddr_ll returned by getifaddrs.
            let value = unsafe { &*address.cast::<libc::sockaddr_ll>() };
            let len = usize::from(value.sll_halen).min(value.sll_addr.len());
            Some(SockAddr::Packet {
                protocol: u16::from_be(value.sll_protocol),
                ifindex: value.sll_ifindex,
                hatype: value.sll_hatype,
                pkttype: value.sll_pkttype,
                address: value.sll_addr[..len].to_vec(),
            })
        }
        #[cfg(unix)]
        libc::AF_UNIX => {
            let offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
            if length > 0 && length < offset {
                return native_sockaddr(address, family, length, data_offset);
            }
            // SAFETY: AF_UNIX identifies a sockaddr_un.
            let value = unsafe { &*address.cast::<libc::sockaddr_un>() };
            let available = length.saturating_sub(offset).min(value.sun_path.len());
            // SAFETY: `available` is bounded by the live sockaddr_un sun_path array.
            let bytes = unsafe {
                std::slice::from_raw_parts(value.sun_path.as_ptr().cast::<u8>(), available)
            };
            let path_len = if bytes.first() == Some(&0) {
                bytes.len()
            } else {
                bytes
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(bytes.len())
            };
            Some(SockAddr::Local {
                path: bytes[..path_len].to_vec(),
            })
        }
        #[cfg(target_os = "macos")]
        libc::AF_LINK => {
            let offset = std::mem::offset_of!(libc::sockaddr_dl, sdl_data);
            // SAFETY: sockaddr_dl starts with its allocation length.
            let len = unsafe { *address.cast::<u8>() } as usize;
            if len < offset {
                return None;
            }
            // SAFETY: the OS length bounds this live sockaddr_dl.
            let bytes = unsafe { std::slice::from_raw_parts(address.cast::<u8>(), len) };
            Some(SockAddr::Link {
                index: u16::from_ne_bytes([bytes[2], bytes[3]]),
                kind: bytes[4],
                name_len: bytes[5],
                address_len: bytes[6],
                selector_len: bytes[7],
                data: bytes[offset..].to_vec(),
            })
        }
        _ => native_sockaddr(address, family, length, data_offset),
    }
}

fn native_sockaddr(
    address: *const libc::sockaddr,
    family: i32,
    length: usize,
    data_offset: usize,
) -> Option<SockAddr> {
    let size = std::mem::size_of::<libc::sockaddr_storage>();
    if length > size || length > 0 && length < data_offset {
        return None;
    }
    let address_len = length.saturating_sub(data_offset);
    // SAFETY: callers pass a live OS sockaddr with at least `length` bytes.
    let bytes =
        unsafe { std::slice::from_raw_parts(address.cast::<u8>().add(data_offset), address_len) };
    Some(SockAddr::Native {
        family,
        address: bytes.to_vec(),
    })
}

fn infer_sockaddr_length(address: *const libc::sockaddr, family: i32) -> usize {
    match family {
        libc::AF_INET => std::mem::size_of::<libc::sockaddr_in>(),
        libc::AF_INET6 => std::mem::size_of::<libc::sockaddr_in6>(),
        #[cfg(target_os = "linux")]
        libc::AF_PACKET => std::mem::size_of::<libc::sockaddr_ll>(),
        #[cfg(target_os = "macos")]
        libc::AF_LINK => {
            // SAFETY: AF_LINK sockaddr_dl starts with its byte length on Darwin.
            unsafe { *address.cast::<u8>() as usize }
        }
        #[cfg(unix)]
        libc::AF_UNIX => {
            // SAFETY: AF_UNIX identifies a sockaddr_un returned by the OS.
            let value = unsafe { &*address.cast::<libc::sockaddr_un>() };
            std::mem::offset_of!(libc::sockaddr_un, sun_path)
                + value
                    .sun_path
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(value.sun_path.len())
                + 1
        }
        _ => 0,
    }
}

pub(crate) struct AddrInfo {
    pub(crate) family: i32,
    pub(crate) socktype: i32,
    pub(crate) protocol: i32,
    pub(crate) address: Option<SockAddr>,
}

pub(crate) fn resolve(host: Option<&CStr>, service: Option<&CStr>) -> Result<Vec<AddrInfo>, i32> {
    let mut result = ptr::null_mut::<libc::addrinfo>();
    // Port of prim_net_nif.c (enet_getaddrinfo): getaddrinfo, traverse ai_next, freeaddrinfo.
    // SAFETY: strings are live for the call and result is a writable out pointer.
    let status = unsafe {
        libc::getaddrinfo(
            host.map_or(ptr::null(), CStr::as_ptr),
            service.map_or(ptr::null(), CStr::as_ptr),
            ptr::null(),
            &mut result,
        )
    };
    if status != 0 {
        return Err(status);
    }
    let mut entries = Vec::new();
    let mut current = result;
    while !current.is_null() {
        // SAFETY: current belongs to the live getaddrinfo list.
        let value = unsafe { &*current };
        entries.push(AddrInfo {
            family: value.ai_family,
            socktype: value.ai_socktype,
            protocol: value.ai_protocol,
            address: decode_sockaddr(value.ai_addr, usize::try_from(value.ai_addrlen).ok()),
        });
        current = value.ai_next;
    }
    // SAFETY: result was returned by getaddrinfo and has not been freed.
    unsafe { libc::freeaddrinfo(result) };
    Ok(entries)
}

pub(crate) fn name_info(
    address: NameAddress,
    flags: libc::c_int,
) -> Result<(Vec<u8>, Vec<u8>), i32> {
    match address {
        NameAddress::Inet4 { address, port } => {
            // SAFETY: zero is a valid initial state for sockaddr_in before its fields are set.
            let mut value: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                value.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            value.sin_family = libc::AF_INET as _;
            value.sin_port = port.to_be();
            value.sin_addr.s_addr = u32::from_ne_bytes(address);
            call_name_info(
                (&value as *const libc::sockaddr_in).cast(),
                std::mem::size_of_val(&value) as libc::socklen_t,
                flags,
            )
        }
        NameAddress::Inet6 {
            address,
            port,
            flowinfo,
            scope_id,
        } => {
            // SAFETY: zero is a valid initial state for sockaddr_in6 before its fields are set.
            let mut value: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                // Port of esock_decode_sockaddr_in6 in socket_util.c, including sin6_len.
                value.sin6_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            value.sin6_family = libc::AF_INET6 as _;
            value.sin6_port = port.to_be();
            value.sin6_flowinfo = flowinfo;
            value.sin6_addr.s6_addr = address;
            value.sin6_scope_id = scope_id;
            call_name_info(
                (&value as *const libc::sockaddr_in6).cast(),
                std::mem::size_of_val(&value) as libc::socklen_t,
                flags,
            )
        }
        NameAddress::Local { path } => {
            // SAFETY: zero is a valid initial state for sockaddr_un before its fields are set.
            let mut value: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            let offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
            let length = offset + path.len();
            #[cfg(target_os = "macos")]
            {
                value.sun_len = length as u8;
            }
            value.sun_family = libc::AF_UNIX as _;
            // SAFETY: the NIF decoder checked `path` against sun_path capacity.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    path.as_ptr(),
                    value.sun_path.as_mut_ptr().cast(),
                    path.len(),
                );
            }
            call_name_info(
                (&value as *const libc::sockaddr_un).cast(),
                length as libc::socklen_t,
                flags,
            )
        }
        NameAddress::Native { family, address } => {
            // SAFETY: zero is a valid initial state for sockaddr_storage.
            let mut value: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let offset = std::mem::offset_of!(libc::sockaddr, sa_data);
            let length = offset + address.len();
            let sockaddr = (&mut value as *mut libc::sockaddr_storage).cast::<libc::sockaddr>();
            // SAFETY: `sockaddr` points into the zeroed storage and `address` fits its tail.
            unsafe {
                (*sockaddr).sa_family = family as _;
                std::ptr::copy_nonoverlapping(
                    address.as_ptr(),
                    (*sockaddr).sa_data.as_mut_ptr().cast(),
                    address.len(),
                );
                #[cfg(target_os = "macos")]
                {
                    (*sockaddr).sa_len = length as u8;
                }
            }
            call_name_info(sockaddr.cast_const(), length as libc::socklen_t, flags)
        }
    }
}

fn call_name_info(
    address: *const libc::sockaddr,
    address_len: libc::socklen_t,
    flags: libc::c_int,
) -> Result<(Vec<u8>, Vec<u8>), i32> {
    let mut host = [0 as c_char; 256];
    let mut service = [0 as c_char; 256];
    // SAFETY: address and output buffers remain live for the call and lengths are exact.
    let status = unsafe {
        libc::getnameinfo(
            address,
            address_len,
            host.as_mut_ptr(),
            host.len() as libc::socklen_t,
            service.as_mut_ptr(),
            service.len() as libc::socklen_t,
            flags,
        )
    };
    if status != 0 {
        return Err(status);
    }
    // SAFETY: successful getnameinfo writes NUL-terminated output strings.
    let host = unsafe { CStr::from_ptr(host.as_ptr()) }.to_bytes().to_vec();
    // SAFETY: successful getnameinfo writes NUL-terminated output strings.
    let service = unsafe { CStr::from_ptr(service.as_ptr()) }
        .to_bytes()
        .to_vec();
    Ok((host, service))
}

pub(crate) fn interfaces(netns: Option<&CStr>) -> io::Result<Vec<IfAddr>> {
    #[cfg(target_os = "linux")]
    let previous_namespace = change_network_namespace(netns)?;
    #[cfg(not(target_os = "linux"))]
    let _ = netns;
    let mut first = ptr::null_mut::<libc::ifaddrs>();
    // Port of prim_net_nif.c (enet_getifaddrs): getifaddrs, encode records, freeifaddrs.
    // SAFETY: first is a writable out pointer returned to freeifaddrs.
    let result = if unsafe { libc::getifaddrs(&mut first) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        let mut rows = Vec::new();
        let mut current = first;
        while !current.is_null() {
            // SAFETY: current points into the live getifaddrs list.
            let value = unsafe { &*current };
            // SAFETY: the API provides a NUL-terminated interface name.
            let name = unsafe { CStr::from_ptr(value.ifa_name) }
                .to_bytes()
                .to_vec();
            #[cfg(target_os = "linux")]
            let broadcast = value.ifa_ifu;
            #[cfg(not(target_os = "linux"))]
            let broadcast = value.ifa_dstaddr;
            let address = decode_sockaddr(value.ifa_addr, None);
            let mut netmask = decode_sockaddr(value.ifa_netmask, None);
            let mut broadcast_or_destination = decode_sockaddr(broadcast, None);
            // prim_net_nif.c (encode_ifaddrs), unconditional in erts: an AF_UNSPEC netmask of
            // an AF_INET address, and an AF_UNSPEC point-to-point destination, are encoded as
            // AF_INET. Darwin reports utun destinations so.
            let unspec = |value: &Option<SockAddr>| {
                matches!(
                    value,
                    Some(SockAddr::Native {
                        family: libc::AF_UNSPEC,
                        ..
                    })
                )
            };
            if matches!(address, Some(SockAddr::Inet4 { .. })) && unspec(&netmask) {
                netmask = decode_sockaddr_as(value.ifa_netmask, libc::AF_INET, None);
            }
            if value.ifa_flags & libc::IFF_POINTOPOINT as u32 != 0
                && unspec(&broadcast_or_destination)
            {
                broadcast_or_destination = decode_sockaddr_as(broadcast, libc::AF_INET, None);
            }
            rows.push(IfAddr {
                name,
                flags: value.ifa_flags,
                address,
                netmask,
                broadcast_or_destination,
            });
            current = value.ifa_next;
        }
        // SAFETY: first remains the allocation returned by getifaddrs.
        unsafe { libc::freeifaddrs(first) };
        Ok(rows)
    };
    #[cfg(target_os = "linux")]
    if let Some(previous_namespace) = previous_namespace {
        restore_network_namespace(previous_namespace)?;
    }
    result
}

#[cfg(target_os = "linux")]
fn change_network_namespace(netns: Option<&CStr>) -> io::Result<Option<libc::c_int>> {
    let Some(netns) = netns else {
        return Ok(None);
    };
    // Port of prim_net_nif.c (change_network_namespace): open current namespace, open target,
    // setns to target, close target, and return the current namespace descriptor.
    // SAFETY: both paths are NUL-terminated and open returns owned descriptors.
    let current = unsafe { libc::open(c"/proc/self/ns/net".as_ptr(), libc::O_RDONLY) };
    if current < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: netns is a live NUL-terminated path.
    let target = unsafe { libc::open(netns.as_ptr(), libc::O_RDONLY) };
    if target < 0 {
        let error = io::Error::last_os_error();
        close_retry(current);
        return Err(error);
    }
    // SAFETY: target is an open namespace descriptor and the flag selects network namespaces.
    if unsafe { libc::setns(target, libc::CLONE_NEWNET) } != 0 {
        let error = io::Error::last_os_error();
        close_retry(target);
        close_retry(current);
        return Err(error);
    }
    close_retry(target);
    Ok(Some(current))
}

#[cfg(target_os = "linux")]
fn restore_network_namespace(previous: libc::c_int) -> io::Result<()> {
    // Port of prim_net_nif.c (restore_network_namespace): restore the previous net namespace.
    // SAFETY: previous is the live namespace descriptor returned by change_network_namespace.
    let result = unsafe { libc::setns(previous, libc::CLONE_NEWNET) };
    let error = (result != 0).then(io::Error::last_os_error);
    close_retry(previous);
    error.map_or(Ok(()), Err)
}

#[cfg(target_os = "linux")]
fn close_retry(fd: libc::c_int) {
    loop {
        // SAFETY: fd is an owned descriptor and each retry follows EINTR.
        if unsafe { libc::close(fd) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
        {
            return;
        }
    }
}

pub(crate) fn interface_names() -> io::Result<Vec<(u32, Vec<u8>)>> {
    // Port of prim_net_nif.c (enet_if_names): if_nameindex, iterate to the zero terminator,
    // if_freenameindex.
    // SAFETY: if_nameindex returns an allocated, zero-terminated array.
    let first = unsafe { libc::if_nameindex() };
    if first.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut rows = Vec::new();
    let mut current = first;
    loop {
        // SAFETY: current points to a live element up to and including the terminator.
        let value = unsafe { &*current };
        if value.if_index == 0 || value.if_name.is_null() {
            break;
        }
        // SAFETY: non-terminator names are NUL-terminated by if_nameindex.
        let name = unsafe { CStr::from_ptr(value.if_name) }.to_bytes().to_vec();
        rows.push((value.if_index, name));
        // SAFETY: current advances within the allocated array.
        current = unsafe { current.add(1) };
    }
    // SAFETY: first was returned by if_nameindex.
    unsafe { libc::if_freenameindex(first) };
    Ok(rows)
}

pub(crate) fn hostname() -> io::Result<Vec<u8>> {
    let mut buffer = [0 as c_char; 256];
    // Port of prim_net_nif.c (enet_gethostname), NET_MAXHOSTNAMELEN + 1 bytes.
    // SAFETY: buffer is writable and its capacity is passed to gethostname.
    if unsafe { libc::gethostname(buffer.as_mut_ptr(), buffer.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful gethostname writes a NUL-terminated string on supported Unix targets.
    Ok(unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_bytes()
        .to_vec())
}

pub(crate) fn interface_name_to_index(name: &CStr) -> u32 {
    // SAFETY: name remains a NUL-terminated string through the call.
    unsafe { libc::if_nametoindex(name.as_ptr()) }
}

pub(crate) fn interface_index_to_name(index: u32) -> io::Result<Vec<u8>> {
    let mut buffer = [0 as c_char; libc::IF_NAMESIZE];
    // SAFETY: buffer has the capacity required by if_indextoname.
    if unsafe { libc::if_indextoname(index, buffer.as_mut_ptr()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful if_indextoname writes a NUL-terminated interface name.
    Ok(unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_bytes()
        .to_vec())
}

pub(crate) fn service_by_name(name: &CStr, protocol: Option<&CStr>) -> Option<u16> {
    // Port of prim_net_nif.c (enet_getservbyname): use the system service database directly.
    // SAFETY: strings remain live through the libc call and result access.
    let entry =
        unsafe { libc::getservbyname(name.as_ptr(), protocol.map_or(ptr::null(), CStr::as_ptr)) };
    if entry.is_null() {
        return None;
    }
    // SAFETY: libc's returned service entry remains valid through this expression.
    Some(unsafe { u16::from_be((*entry).s_port as u16) })
}

pub(crate) fn service_by_port(port: u16, protocol: Option<&CStr>) -> Option<Vec<u8>> {
    // Port of prim_net_nif.c (enet_getservbyport): use the system service database directly.
    // SAFETY: protocol remains live through the libc call and result access.
    let entry = unsafe {
        libc::getservbyport(
            port.to_be() as i32,
            protocol.map_or(ptr::null(), CStr::as_ptr),
        )
    };
    if entry.is_null() {
        return None;
    }
    // SAFETY: libc's returned service entry and s_name remain valid through this expression.
    Some(
        unsafe { CStr::from_ptr((*entry).s_name) }
            .to_bytes()
            .to_vec(),
    )
}

pub(crate) fn last_errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}
