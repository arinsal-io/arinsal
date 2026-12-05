//! The static `prim_net` NIF library.
// Port of erts/emulator/nifs/common/prim_net_nif.c, OTP-29.1.1.

use std::ffi::{CStr, CString, c_int, c_void};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

use arinsal_nif::{ERL_NIF_DIRTY_JOB_IO_BOUND, ErlNifEntry, ErlNifEnv, ErlNifFunc};
use arinsal_term::Term;

use crate::raw::{self, AddrInfo, IfAddr, SockAddr};

static NET_RESOURCE_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
// Port of erts/emulator/nifs/common/prim_net_nif.c:274-284 (NetData), OTP-29.1.1.
#[repr(C)]
struct NetData {
    debug: AtomicI32,
}

static DATA: NetData = NetData {
    debug: AtomicI32::new(0),
};

// Port of erts/emulator/nifs/common/prim_net_nif.c:644-795 (LOCAL_ATOMS and
// LOCAL_ERROR_REASON_ATOMS), OTP-29.1.1.
const LOAD_ATOMS: &[&str] = &[
    "address_info",
    "admin_status",
    "anycast_addrs",
    "atm",
    "automedia",
    "bcast_addr",
    "broadaddr",
    "broadcast",
    "dad_state",
    "debug",
    "deprecated",
    "description",
    "dhcp",
    "dhcp_v4_enabled",
    "ddns_enabled",
    "disconnected",
    "dns_eligible",
    "dns_server_addrs",
    "dns_suffix",
    "down",
    "dstaddr",
    "duplicate",
    "dynamic",
    "ethernet_csmacd",
    "fddi",
    "friendly_name",
    "host",
    "idn",
    "ieee1394",
    "ieee80211",
    "ieee80216_wman",
    "include_prefix",
    "include_wins_info",
    "include_gateways",
    "include_all_interfaces",
    "include_all_compartments",
    "include_tunnel_bindingorder",
    "index",
    "internal_oper_status",
    "invalid",
    "in_octets",
    "in_ucast_pkts",
    "in_nucast_pkts",
    "in_discards",
    "in_errors",
    "in_unknown_protos",
    "ipv4_enabled",
    "ipv6_enabled",
    "ipv6_index",
    "ipv6_managed_address_config_supported",
    "ipv6_other_stateful_config",
    "iso88025_tokenring",
    "last_change",
    "lease_lifetime",
    "length",
    "link_layer_address",
    "lower_layer_down",
    "manual",
    "mask",
    "master",
    "multicast",
    "multicast_addrs",
    "namereqd",
    "name_info",
    "netbios_over_tcpip_enabled",
    "netmask",
    "noarp",
    "nofqdn",
    "non_operational",
    "notrailers",
    "not_present",
    "no_multicast",
    "numerichost",
    "numericserv",
    "on_link_prefix_length",
    "operational",
    "oper_status",
    "other",
    "out_octets",
    "out_ucast_pkts",
    "out_nucast_pkts",
    "out_discards",
    "out_errors",
    "out_qlen",
    "phys_addr",
    "pointopoint",
    "portsel",
    "ppp",
    "preferred",
    "preferred_lifetime",
    "prefixes",
    "prefix_origin",
    "promisc",
    "random",
    "reasm_size",
    "receive_only",
    "register_adapter_suffix",
    "router_advertisement",
    "running",
    "service",
    "slave",
    "skip_unicast",
    "skip_anycast",
    "skip_multicast",
    "skip_dns_server",
    "skip_friendly_name",
    "software_loopback",
    "speed",
    "suffix_origin",
    "tentative",
    "testing",
    "transient",
    "tunnel",
    "unchanged",
    "unknown",
    "unicast_addrs",
    "unreachable",
    "up",
    "valid_lifetime",
    "well_known",
    "wwanpp",
    "wwanpp2",
    "zone_indices",
    "address_not_associated",
    "can_not_complete",
    "eaddrfamily",
    "ebadflags",
    "efail",
    "efamily",
    "efault",
    "emem",
    "enametoolong",
    "enodata",
    "enoname",
    "enxio",
    "eoverflow",
    "eservice",
    "esocktype",
    "esystem",
    "insufficient_buffer",
    "invalid_data",
    "invalid_flags",
    "invalid_parameter",
    "not_found",
    "not_enough_memory",
    "not_supported",
    "no_data",
    "no_function",
    "no_uniconde_traslation",
    "net",
];

// Port of erts/emulator/nifs/common/prim_net_nif.c:4997-5023 (net_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 15] = [
    ErlNifFunc::new(c"nif_info", 0, nif_info, 0),
    ErlNifFunc::new(c"nif_command", 1, nif_command, 0),
    ErlNifFunc::new(c"nif_gethostname", 0, nif_gethostname, 0),
    ErlNifFunc::new(c"nif_getnameinfo", 2, nif_getnameinfo, 0),
    ErlNifFunc::new(c"nif_getaddrinfo", 3, nif_getaddrinfo, 0),
    ErlNifFunc::new(c"nif_getifaddrs", 1, nif_getifaddrs, IO),
    ErlNifFunc::new(
        c"nif_get_adapters_addresses",
        1,
        nif_get_adapters_addresses,
        IO,
    ),
    ErlNifFunc::new(c"nif_get_if_entry", 1, nif_get_if_entry, IO),
    ErlNifFunc::new(c"nif_get_interface_info", 1, nif_get_interface_info, IO),
    ErlNifFunc::new(c"nif_get_ip_address_table", 1, nif_get_ip_address_table, IO),
    ErlNifFunc::new(c"nif_getservbyname", 2, nif_getservbyname, IO),
    ErlNifFunc::new(c"nif_getservbyport", 2, nif_getservbyport, IO),
    ErlNifFunc::new(c"nif_if_name2index", 1, nif_if_name2index, 0),
    ErlNifFunc::new(c"nif_if_index2name", 1, nif_if_index2name, 0),
    ErlNifFunc::new(c"nif_if_names", 0, nif_if_names, 0),
];
const IO: u32 = ERL_NIF_DIRTY_JOB_IO_BOUND;

static ENTRY: ErlNifEntry = ErlNifEntry::new(c"prim_net", &NIF_FUNCS, Some(load), None, None);

/// The `ERL_NIF_INIT(prim_net, net_funcs, on_load, NULL, NULL, NULL)` entry.
// Port of erts/emulator/nifs/common/prim_net_nif.c:4997-5023 and 5148, OTP-29.1.1.
pub fn prim_net_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:5116-5145 (on_load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, _priv_data: *mut *mut c_void, load_info: Term) -> c_int {
    DATA.debug.store(
        i32::from(bool_map(env, load_info, "debug")),
        Ordering::Relaxed,
    );
    for name in LOAD_ATOMS {
        let name = CString::new(*name).expect("NIF atom names contain no NUL");
        arinsal_nif::enif_make_atom(env, name.as_ptr());
    }
    let mut tried = 0;
    let kind = arinsal_nif::enif_open_resource_type(
        env,
        std::ptr::null(),
        c"net".as_ptr(),
        None,
        1,
        &mut tried,
    );
    NET_RESOURCE_TYPE.store(kind, Ordering::Release);
    c_int::from(kind.is_null())
}

fn args<'a>(argc: c_int, argv: *const Term) -> &'a [Term] {
    raw::args(argc, argv)
}

fn atom(env: *mut ErlNifEnv, name: &str) -> Term {
    let name = CString::new(name).expect("NIF atom names contain no NUL");
    arinsal_nif::enif_make_atom(env, name.as_ptr())
}

fn same_atom(env: *mut ErlNifEnv, term: Term, name: &CStr) -> bool {
    let mut expected = Term::NIL;
    arinsal_nif::enif_make_existing_atom(env, name.as_ptr(), &mut expected, 1) != 0
        && arinsal_nif::enif_is_identical(term, expected) != 0
}

fn is_atom(env: *mut ErlNifEnv, term: Term, name: &str) -> bool {
    let name = CString::new(name).expect("NIF atom names contain no NUL");
    same_atom(env, term, &name)
}

fn tuple(env: *mut ErlNifEnv, terms: &[Term]) -> Term {
    arinsal_nif::enif_make_tuple_from_array(env, terms.as_ptr(), terms.len() as u32)
}

fn list(env: *mut ErlNifEnv, terms: &[Term]) -> Term {
    arinsal_nif::enif_make_list_from_array(env, terms.as_ptr(), terms.len() as u32)
}

fn map(env: *mut ErlNifEnv, fields: &[(&str, Term)]) -> Term {
    let keys: Vec<_> = fields.iter().map(|(key, _)| atom(env, key)).collect();
    let values: Vec<_> = fields.iter().map(|(_, value)| *value).collect();
    let mut result = Term::NON_VALUE;
    if arinsal_nif::enif_make_map_from_arrays(
        env,
        keys.as_ptr(),
        values.as_ptr(),
        keys.len(),
        &mut result,
    ) == 0
    {
        arinsal_nif::enif_make_badarg(env)
    } else {
        result
    }
}

fn ok(env: *mut ErlNifEnv, value: Term) -> Term {
    tuple(env, &[atom(env, "ok"), value])
}

fn error(env: *mut ErlNifEnv, reason: Term) -> Term {
    tuple(env, &[atom(env, "error"), reason])
}

fn error_name(env: *mut ErlNifEnv, reason: &str) -> Term {
    error(env, atom(env, reason))
}

fn error_errno(env: *mut ErlNifEnv, errno: i32) -> Term {
    let name = arinsal_drv::errno_id(errno);
    error(env, atom(env, &name))
}

fn get_string(env: *mut ErlNifEnv, term: Term) -> Option<CString> {
    let mut length = 0;
    if arinsal_nif::enif_get_string_length(env, term, &mut length, 1) == 0 {
        return None;
    }
    let mut bytes = vec![0; length as usize + 1];
    let read =
        arinsal_nif::enif_get_string(env, term, bytes.as_mut_ptr().cast(), bytes.len() as u32, 1);
    if read <= 0 {
        return None;
    }
    let bytes = &bytes[..read as usize - 1];
    let length = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    CString::new(&bytes[..length]).ok()
}

fn get_string_bounded(env: *mut ErlNifEnv, term: Term, capacity: usize) -> Option<CString> {
    let value = get_string(env, term)?;
    (value.as_bytes_with_nul().len() <= capacity).then_some(value)
}

fn string(env: *mut ErlNifEnv, bytes: &[u8]) -> Term {
    arinsal_nif::enif_make_string_len(env, bytes.as_ptr().cast(), bytes.len(), 1)
}

fn get_uint(env: *mut ErlNifEnv, term: Term) -> Option<u32> {
    let mut value = 0;
    (arinsal_nif::enif_get_uint(env, term, &mut value) != 0).then_some(value)
}

fn get_int(env: *mut ErlNifEnv, term: Term) -> Option<i32> {
    let mut value = 0;
    (arinsal_nif::enif_get_int(env, term, &mut value) != 0).then_some(value)
}

fn map_value(env: *mut ErlNifEnv, map: Term, key: &str) -> Option<Term> {
    let key = atom(env, key);
    let mut value = Term::NON_VALUE;
    (arinsal_nif::enif_get_map_value(env, map, key, &mut value) != 0).then_some(value)
}

fn bool_map(env: *mut ErlNifEnv, map: Term, key: &str) -> bool {
    map_value(env, map, key).is_some_and(|value| is_atom(env, value, "true"))
}

fn make_invalid(env: *mut ErlNifEnv, key: &str, value: Term) -> Term {
    arinsal_nif::enif_raise_exception(
        env,
        tuple(
            env,
            &[atom(env, "invalid"), tuple(env, &[atom(env, key), value])],
        ),
    )
}

fn number(env: *mut ErlNifEnv, value: i64) -> Term {
    arinsal_nif::enif_make_int64(env, value)
}

fn charlist(env: *mut ErlNifEnv, value: &[u8]) -> Term {
    string(env, value)
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:848-884 (nif_info), OTP-29.1.1.
extern "C" fn nif_info(env: *mut ErlNifEnv, argc: c_int, _argv: *const Term) -> Term {
    if argc != 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    map(
        env,
        &[
            (
                "debug",
                atom(
                    env,
                    if DATA.debug.load(Ordering::Relaxed) != 0 {
                        "true"
                    } else {
                        "false"
                    },
                ),
            ),
            ("netns", atom(env, "false")),
        ],
    )
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:887-964 (nif_command, enet_command), OTP-29.1.1.
extern "C" fn nif_command(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    if args.len() != 1 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let (Some(command), Some(data)) = (
        map_value(env, args[0], "command"),
        map_value(env, args[0], "data"),
    ) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if !is_atom(env, command, "debug") {
        return make_invalid(env, "command", command);
    }
    let value = if is_atom(env, data, "true") {
        true
    } else if is_atom(env, data, "false") {
        false
    } else {
        return make_invalid(env, "data", data);
    };
    DATA.debug.store(i32::from(value), Ordering::Relaxed);
    atom(env, "ok")
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:968-1030 (nif_gethostname, enet_gethostname),
// OTP-29.1.1.
extern "C" fn nif_gethostname(env: *mut ErlNifEnv, argc: c_int, _argv: *const Term) -> Term {
    if argc != 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    match raw::hostname() {
        Ok(hostname) => ok(env, charlist(env, &hostname)),
        Err(io_error) => {
            let code = io_error.raw_os_error().unwrap_or(libc::EINVAL);
            match code {
                libc::EFAULT => error_name(env, "efault"),
                libc::EINVAL => error_name(env, "einval"),
                libc::ENAMETOOLONG => error_name(env, "enametoolong"),
                code => error(env, number(env, i64::from(code))),
            }
        }
    }
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:1037-1190 (nif_getnameinfo), OTP-29.1.1.
extern "C" fn nif_getnameinfo(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    if args.len() != 2 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let Some(address) = decode_socket_addr(env, args[0]) else {
        return error_name(env, "einval");
    };
    let Some(flags) = decode_nameinfo_flags(env, args[1]) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    match raw::name_info(address, flags) {
        Ok((host, service)) => ok(
            env,
            map(
                env,
                &[
                    ("host", charlist(env, &host)),
                    ("service", charlist(env, &service)),
                ],
            ),
        ),
        Err(code) => nameinfo_error(env, code),
    }
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:1195-1375 (nif_getaddrinfo), OTP-29.1.1.
extern "C" fn nif_getaddrinfo(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    if args.len() != 3 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let host = decode_addrinfo_string(env, args[0]);
    let service = decode_addrinfo_string(env, args[1]);
    let (Some(host), Some(service)) = (host, service) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if host.is_none() && service.is_none() {
        return arinsal_nif::enif_make_badarg(env);
    }
    match raw::resolve(host.as_deref(), service.as_deref()) {
        Ok(entries) => ok(env, encode_addrinfos(env, &entries)),
        Err(code) => gai_error(env, code),
    }
}

fn decode_addrinfo_string(env: *mut ErlNifEnv, value: Term) -> Option<Option<CString>> {
    if is_atom(env, value, "undefined") {
        Some(None)
    } else {
        get_string(env, value).map(Some)
    }
}

fn gai_error(env: *mut ErlNifEnv, code: i32) -> Term {
    #[cfg(target_os = "linux")]
    const EAI_ADDRFAMILY: i32 = -9;
    #[cfg(target_os = "macos")]
    const EAI_ADDRFAMILY: i32 = 1;
    error_name(
        env,
        match code {
            EAI_ADDRFAMILY => "eaddrfamily",
            libc::EAI_AGAIN => "eagain",
            libc::EAI_BADFLAGS => "ebadflags",
            libc::EAI_FAIL => "efail",
            libc::EAI_FAMILY => "efamily",
            libc::EAI_MEMORY => "emem",
            libc::EAI_NODATA => "enodata",
            libc::EAI_NONAME => "enoname",
            libc::EAI_SERVICE => "eservice",
            libc::EAI_SOCKTYPE => "esocktype",
            libc::EAI_SYSTEM => "esystem",
            _ => "einval",
        },
    )
}

fn nameinfo_error(env: *mut ErlNifEnv, code: i32) -> Term {
    error_name(
        env,
        match code {
            libc::EAI_AGAIN => "eagain",
            libc::EAI_BADFLAGS => "ebadflags",
            libc::EAI_FAIL => "efail",
            libc::EAI_FAMILY => "efamily",
            libc::EAI_MEMORY => "emem",
            libc::EAI_NONAME => "enoname",
            libc::EAI_OVERFLOW => "eoverflow",
            libc::EAI_SYSTEM => return error_errno(env, raw::last_errno()),
            _ => "einval",
        },
    )
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:4700-4737 (encode_address_infos), OTP-29.1.1.
fn encode_addrinfos(env: *mut ErlNifEnv, infos: &[AddrInfo]) -> Term {
    let rows: Vec<_> = infos
        .iter()
        .map(|info| {
            map(
                env,
                &[
                    ("family", address_info_family(env, info.family)),
                    ("socktype", socket_type(env, info.socktype)),
                    ("protocol", number(env, i64::from(info.protocol))),
                    (
                        "addr",
                        info.address
                            .clone()
                            .map(|address| encode_sockaddr(env, address))
                            .unwrap_or_else(|| atom(env, "undefined")),
                    ),
                ],
            )
        })
        .collect();
    list(env, &rows)
}

fn address_info_family(env: *mut ErlNifEnv, family: i32) -> Term {
    match family {
        libc::AF_INET => atom(env, "inet"),
        libc::AF_INET6 => atom(env, "inet6"),
        #[cfg(unix)]
        libc::AF_UNIX => atom(env, "local"),
        libc::AF_UNSPEC => atom(env, "unspec"),
        value => number(env, i64::from(value)),
    }
}

fn sockaddr_family(env: *mut ErlNifEnv, family: i32) -> Term {
    match family {
        libc::AF_INET => atom(env, "inet"),
        libc::AF_INET6 => atom(env, "inet6"),
        #[cfg(unix)]
        libc::AF_UNIX => atom(env, "local"),
        libc::AF_UNSPEC => atom(env, "unspec"),
        #[cfg(target_os = "linux")]
        libc::AF_PACKET => atom(env, "packet"),
        #[cfg(target_os = "macos")]
        libc::AF_IMPLINK => atom(env, "implink"),
        #[cfg(target_os = "macos")]
        libc::AF_PUP => atom(env, "pup"),
        #[cfg(target_os = "macos")]
        libc::AF_CHAOS => atom(env, "chaos"),
        value => number(env, i64::from(value)),
    }
}

fn socket_type(env: *mut ErlNifEnv, kind: i32) -> Term {
    match kind {
        0 => atom(env, "any"),
        libc::SOCK_STREAM => atom(env, "stream"),
        libc::SOCK_DGRAM => atom(env, "dgram"),
        libc::SOCK_RAW => atom(env, "raw"),
        libc::SOCK_SEQPACKET => atom(env, "seqpacket"),
        #[cfg(unix)]
        libc::SOCK_RDM => atom(env, "rdm"),
        value => number(env, i64::from(value)),
    }
}

// Port of erts/emulator/nifs/common/socket_util.c (esock_encode_sockaddr), OTP-29.1.1.
fn encode_sockaddr(env: *mut ErlNifEnv, address: SockAddr) -> Term {
    match address {
        SockAddr::Inet4 { address, port } => map(
            env,
            &[
                ("family", atom(env, "inet")),
                (
                    "addr",
                    tuple(env, &address.map(|value| number(env, i64::from(value)))),
                ),
                ("port", number(env, i64::from(port))),
            ],
        ),
        SockAddr::Inet6 {
            address,
            port,
            flowinfo,
            scope_id,
        } => map(
            env,
            &[
                ("family", atom(env, "inet6")),
                (
                    "addr",
                    tuple(
                        env,
                        &Ipv6Addr::from(address)
                            .segments()
                            .map(|value| number(env, i64::from(value))),
                    ),
                ),
                ("port", number(env, i64::from(port))),
                ("flowinfo", number(env, i64::from(flowinfo))),
                ("scope_id", number(env, i64::from(scope_id))),
            ],
        ),
        SockAddr::Local { path } => map(
            env,
            &[
                ("family", atom(env, "local")),
                ("path", raw::make_binary(env, &path)),
            ],
        ),
        SockAddr::Native { family, address } => map(
            env,
            &[
                ("family", sockaddr_family(env, family)),
                ("addr", raw::make_binary(env, &address)),
            ],
        ),
        #[cfg(target_os = "linux")]
        SockAddr::Packet {
            protocol,
            ifindex,
            hatype,
            pkttype,
            address,
        } => map(
            env,
            &[
                ("family", atom(env, "packet")),
                ("protocol", number(env, i64::from(protocol))),
                ("ifindex", number(env, i64::from(ifindex))),
                ("hatype", packet_type(env, i64::from(hatype))),
                ("pkttype", packet_packet_type(env, pkttype)),
                ("addr", raw::make_binary(env, &address)),
            ],
        ),
        #[cfg(target_os = "macos")]
        SockAddr::Link {
            index,
            kind,
            name_len,
            address_len,
            selector_len,
            data,
        } => map(
            env,
            &[
                ("family", atom(env, "link")),
                ("index", number(env, i64::from(index))),
                ("type", link_type(env, kind)),
                ("nlen", number(env, i64::from(name_len))),
                ("alen", number(env, i64::from(address_len))),
                ("slen", number(env, i64::from(selector_len))),
                ("data", raw::make_binary(env, &data)),
            ],
        ),
    }
}

#[cfg(target_os = "linux")]
fn packet_type(env: *mut ErlNifEnv, value: i64) -> Term {
    use libc::*;
    match value as u16 {
        ARPHRD_NETROM => atom(env, "netrom"),
        ARPHRD_ETHER => atom(env, "ether"),
        ARPHRD_EETHER => atom(env, "eether"),
        ARPHRD_AX25 => atom(env, "ax25"),
        ARPHRD_PRONET => atom(env, "pronet"),
        ARPHRD_CHAOS => atom(env, "chaos"),
        ARPHRD_IEEE802 => atom(env, "ieee802"),
        ARPHRD_ARCNET => atom(env, "arcnet"),
        ARPHRD_APPLETLK => atom(env, "appletlk"),
        ARPHRD_DLCI => atom(env, "dlci"),
        ARPHRD_ATM => atom(env, "atm"),
        ARPHRD_METRICOM => atom(env, "metricom"),
        ARPHRD_IEEE1394 => atom(env, "ieee1394"),
        ARPHRD_EUI64 => atom(env, "eui64"),
        ARPHRD_INFINIBAND => atom(env, "infiniband"),
        ARPHRD_TUNNEL => atom(env, "tunnel"),
        ARPHRD_TUNNEL6 => atom(env, "tunnel6"),
        ARPHRD_LOOPBACK => atom(env, "loopback"),
        ARPHRD_LOCALTLK => atom(env, "localtlk"),
        ARPHRD_NONE => atom(env, "none"),
        ARPHRD_VOID => atom(env, "void"),
        other => number(env, i64::from(other)),
    }
}

#[cfg(target_os = "linux")]
fn packet_packet_type(env: *mut ErlNifEnv, value: u8) -> Term {
    match value {
        0 => atom(env, "host"),
        1 => atom(env, "broadcast"),
        2 => atom(env, "multicast"),
        3 => atom(env, "otherhost"),
        4 => atom(env, "outgoing"),
        5 => atom(env, "loopback"),
        6 => atom(env, "user"),
        7 => atom(env, "kernel"),
        other => number(env, i64::from(other)),
    }
}

#[cfg(target_os = "macos")]
fn link_type(env: *mut ErlNifEnv, value: u8) -> Term {
    match value {
        1 => atom(env, "other"),
        6 => atom(env, "ether"),
        0x17 => atom(env, "ppp"),
        0x18 => atom(env, "loop"),
        0x37 => atom(env, "gif"),
        0x38 => atom(env, "faith"),
        0x39 => atom(env, "stf"),
        0xd1 => atom(env, "bridge"),
        other => number(env, i64::from(other)),
    }
}

// Port of erts/emulator/nifs/common/socket_util.c:484-547 (esock_decode_sockaddr), OTP-29.1.1.
fn decode_socket_addr(env: *mut ErlNifEnv, map: Term) -> Option<raw::NameAddress> {
    if arinsal_nif::enif_is_map(env, map) == 0 {
        return None;
    }
    let family = map_value(env, map, "family")?;
    if same_atom(env, family, c"inet") {
        let port = get_int(env, map_value(env, map, "port")?)? as u16;
        let address = decode_ipv4(env, map_value(env, map, "addr")?)?;
        Some(raw::NameAddress::Inet4 { address, port })
    } else if same_atom(env, family, c"inet6") {
        let port = get_int(env, map_value(env, map, "port")?)? as u16;
        let flowinfo = get_uint(env, map_value(env, map, "flowinfo")?)?;
        let scope_id = get_uint(env, map_value(env, map, "scope_id")?)?;
        let address = decode_ipv6(env, map_value(env, map, "addr")?)?;
        Some(raw::NameAddress::Inet6 {
            address,
            port,
            flowinfo,
            scope_id,
        })
    } else if same_atom(env, family, c"local") {
        let path = raw::binary_bytes(env, map_value(env, map, "path")?)?;
        let path_capacity = std::mem::size_of::<libc::sockaddr_un>()
            - std::mem::offset_of!(libc::sockaddr_un, sun_path);
        #[cfg(target_os = "linux")]
        let termination = usize::from(path.first().is_some_and(|byte| *byte != 0));
        #[cfg(not(target_os = "linux"))]
        let termination = 1;
        (path.len() + termination <= path_capacity).then_some(raw::NameAddress::Local { path })
    } else {
        let family = if same_atom(env, family, c"unspec") {
            libc::AF_UNSPEC
        } else {
            get_int(env, family)?
        };
        let address = raw::binary_bytes(env, map_value(env, map, "addr")?)?;
        let capacity = std::mem::size_of::<libc::sockaddr_storage>()
            - std::mem::offset_of!(libc::sockaddr, sa_data);
        (address.len() <= capacity).then_some(raw::NameAddress::Native { family, address })
    }
}

fn decode_ipv4(env: *mut ErlNifEnv, value: Term) -> Option<[u8; 4]> {
    if is_atom(env, value, "any") {
        return Some(Ipv4Addr::UNSPECIFIED.octets());
    }
    if is_atom(env, value, "loopback") {
        return Some(Ipv4Addr::LOCALHOST.octets());
    }
    if is_atom(env, value, "broadcast") {
        return Some(Ipv4Addr::BROADCAST.octets());
    }
    let values = raw::tuple_terms(env, value)?;
    if values.len() == 4 {
        let mut octets = [0; 4];
        for (target, source) in octets.iter_mut().zip(values) {
            *target = u8::try_from(get_int(env, source)?).ok()?;
        }
        Some(octets)
    } else {
        None
    }
}

fn decode_ipv6(env: *mut ErlNifEnv, value: Term) -> Option<[u8; 16]> {
    if is_atom(env, value, "any") {
        return Some(Ipv6Addr::UNSPECIFIED.octets());
    }
    if is_atom(env, value, "loopback") {
        return Some(Ipv6Addr::LOCALHOST.octets());
    }
    let values = raw::tuple_terms(env, value)?;
    if values.len() != 8 {
        return None;
    }
    let mut segments = [0; 8];
    for (target, source) in segments.iter_mut().zip(values) {
        *target = u16::try_from(get_int(env, source)?).ok()?;
    }
    Some(
        Ipv6Addr::new(
            segments[0],
            segments[1],
            segments[2],
            segments[3],
            segments[4],
            segments[5],
            segments[6],
            segments[7],
        )
        .octets(),
    )
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:4551-4663 (decode_nameinfo_flags), OTP-29.1.1.
fn decode_nameinfo_flags(env: *mut ErlNifEnv, term: Term) -> Option<c_int> {
    if is_atom(env, term, "undefined") {
        return Some(0);
    }
    let mut flags = 0;
    let mut tail = term;
    loop {
        let mut head = Term::NON_VALUE;
        let mut next = Term::NON_VALUE;
        if arinsal_nif::enif_get_list_cell(env, tail, &mut head, &mut next) == 0 {
            return (tail == Term::NIL).then_some(flags);
        }
        flags |= if is_atom(env, head, "namereqd") {
            libc::NI_NAMEREQD
        } else if is_atom(env, head, "dgram") {
            libc::NI_DGRAM
        } else if is_atom(env, head, "nofqdn") {
            libc::NI_NOFQDN
        } else if is_atom(env, head, "numerichost") {
            libc::NI_NUMERICHOST
        } else if is_atom(env, head, "numericserv") {
            libc::NI_NUMERICSERV
        } else {
            // `#if defined(NI_IDN)`: glibc defines it, Darwin does not.
            #[cfg(target_os = "linux")]
            if is_atom(env, head, "idn") {
                libc::NI_IDN
            } else {
                return None;
            }
            #[cfg(not(target_os = "linux"))]
            return None;
        };
        tail = next;
    }
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:1381-1422 (nif_getifaddrs), OTP-29.1.1.
extern "C" fn nif_getifaddrs(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    if args.len() != 1 || arinsal_nif::enif_is_map(env, args[0]) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let _debug = bool_map(env, args[0], "debug");
    #[cfg(target_os = "linux")]
    let netns = match map_value(env, args[0], "netns") {
        Some(value) => match get_string(env, value) {
            Some(path) => Some(path),
            None => return arinsal_nif::enif_make_badarg(env),
        },
        None => None,
    };
    #[cfg(target_os = "linux")]
    let netns = netns.as_deref();
    #[cfg(not(target_os = "linux"))]
    let netns = None;
    match raw::interfaces(netns) {
        Ok(entries) => ok(env, encode_ifaddrs(env, &entries)),
        Err(error) => error_errno(env, error.raw_os_error().unwrap_or(libc::EINVAL)),
    }
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:1512-1568 (enet_getifaddrs_process),
// OTP-29.1.1.
fn encode_ifaddrs(env: *mut ErlNifEnv, entries: &[IfAddr]) -> Term {
    let rows: Vec<_> = entries
        .iter()
        .map(|entry| {
            let mut fields = vec![
                ("name", charlist(env, &entry.name)),
                ("flags", list(env, &interface_flags(env, entry.flags))),
            ];
            if let Some(address) = entry.address.clone() {
                fields.push(("addr", encode_sockaddr(env, address)));
            }
            if let Some(address) = entry.netmask.clone() {
                fields.push(("netmask", encode_sockaddr(env, address)));
            }
            if entry.flags as i32 & libc::IFF_BROADCAST != 0 {
                if let Some(address) = entry.broadcast_or_destination.clone() {
                    fields.push(("broadaddr", encode_sockaddr(env, address)));
                }
            } else if entry.flags as i32 & libc::IFF_POINTOPOINT != 0
                && let Some(address) = entry.broadcast_or_destination.clone()
            {
                fields.push(("dstaddr", encode_sockaddr(env, address)));
            }
            map(env, &fields)
        })
        .collect();
    list(env, &rows)
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:1701-1787 (encode_ifaddrs_flags), OTP-29.1.1.
fn interface_flags(env: *mut ErlNifEnv, bits: u32) -> Vec<Term> {
    let mut options = vec![
        (libc::IFF_UP, "up"),
        (libc::IFF_BROADCAST, "broadcast"),
        (libc::IFF_DEBUG, "debug"),
        (libc::IFF_LOOPBACK, "loopback"),
        (libc::IFF_POINTOPOINT, "pointopoint"),
    ];
    #[cfg(target_os = "macos")]
    options.push((libc::IFF_NOTRAILERS, "notrailers"));
    options.extend([
        (libc::IFF_RUNNING, "running"),
        (libc::IFF_NOARP, "noarp"),
        (libc::IFF_PROMISC, "promisc"),
    ]);
    #[cfg(target_os = "linux")]
    options.extend([(libc::IFF_MASTER, "master"), (libc::IFF_SLAVE, "slave")]);
    options.push((libc::IFF_MULTICAST, "multicast"));
    #[cfg(target_os = "linux")]
    options.extend([
        (libc::IFF_PORTSEL, "portsel"),
        (libc::IFF_AUTOMEDIA, "automedia"),
        (libc::IFF_DYNAMIC, "dynamic"),
    ]);
    options
        .into_iter()
        .filter(|(mask, _)| bits & *mask as u32 != 0)
        .map(|(_, label)| atom(env, label))
        .collect()
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:1914-2080 (nif_get_adapters_addresses),
// Unix unsupported path, OTP-29.1.1.
extern "C" fn nif_get_adapters_addresses(
    env: *mut ErlNifEnv,
    _argc: c_int,
    _argv: *const Term,
) -> Term {
    arinsal_nif::enif_raise_exception(env, atom(env, "notsup"))
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:3124-3198 (nif_get_if_entry), Unix unsupported path.
extern "C" fn nif_get_if_entry(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    arinsal_nif::enif_raise_exception(env, atom(env, "notsup"))
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:3549-3592 (nif_get_interface_info),
// Unix unsupported path, OTP-29.1.1.
extern "C" fn nif_get_interface_info(
    env: *mut ErlNifEnv,
    _argc: c_int,
    _argv: *const Term,
) -> Term {
    arinsal_nif::enif_raise_exception(env, atom(env, "notsup"))
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:3782-3844 (nif_get_ip_address_table),
// Unix unsupported path, OTP-29.1.1.
extern "C" fn nif_get_ip_address_table(
    env: *mut ErlNifEnv,
    _argc: c_int,
    _argv: *const Term,
) -> Term {
    arinsal_nif::enif_raise_exception(env, atom(env, "notsup"))
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:4089-4167 (nif_getservbyname), OTP-29.1.1.
extern "C" fn nif_getservbyname(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    if args.len() != 2 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let (Some(name), Some(protocol)) = (
        get_string_bounded(env, args[0], 256),
        get_string_bounded(env, args[1], 256),
    ) else {
        return error_name(env, "einval");
    };
    let protocol = (protocol.as_bytes() != b"any").then_some(protocol.as_c_str());
    raw::service_by_name(name.as_c_str(), protocol).map_or_else(
        || error_name(env, "einval"),
        |port| ok(env, arinsal_nif::enif_make_uint(env, u32::from(port))),
    )
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:4170-4264 (nif_getservbyport), OTP-29.1.1.
extern "C" fn nif_getservbyport(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    if args.len() != 2 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let Some(port) = get_uint(env, args[0]) else {
        return error_name(env, "einval");
    };
    let Some(protocol) = get_string_bounded(env, args[1], 256) else {
        return error_name(env, "einval");
    };
    let protocol = (protocol.as_bytes() != b"any").then_some(protocol.as_c_str());
    raw::service_by_port(port as u16, protocol).map_or_else(
        || error_name(env, "einval"),
        |name| ok(env, charlist(env, &name)),
    )
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:4272-4342 (nif_if_name2index), OTP-29.1.1.
extern "C" fn nif_if_name2index(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    if args.len() != 1 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let Some(name) = get_string_bounded(env, args[0], libc::IF_NAMESIZE + 1) else {
        return error_name(env, "einval");
    };
    let index = raw::interface_name_to_index(name.as_c_str());
    if index == 0 {
        error_errno(env, raw::last_errno())
    } else {
        ok(env, arinsal_nif::enif_make_uint(env, index))
    }
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:4346-4410 (nif_if_index2name), OTP-29.1.1.
extern "C" fn nif_if_index2name(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = args(argc, argv);
    let Some(index) = args
        .first()
        .and_then(|value| get_uint(env, *value))
        .filter(|_| args.len() == 1)
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    match raw::interface_index_to_name(index) {
        Ok(name) => ok(env, charlist(env, &name)),
        Err(_) => error_name(env, "enxio"),
    }
}

// Port of erts/emulator/nifs/common/prim_net_nif.c:4413-4497 (nif_if_names), OTP-29.1.1.
extern "C" fn nif_if_names(env: *mut ErlNifEnv, argc: c_int, _argv: *const Term) -> Term {
    if argc != 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    match raw::interface_names() {
        Ok(names) => {
            let rows: Vec<_> = names
                .into_iter()
                .map(|(index, name)| {
                    tuple(
                        env,
                        &[
                            arinsal_nif::enif_make_uint(env, index),
                            charlist(env, &name),
                        ],
                    )
                })
                .collect();
            ok(env, list(env, &rows))
        }
        Err(error) => error_errno(env, error.raw_os_error().unwrap_or(libc::EINVAL)),
    }
}
