//! `nif_supports`: the platform's compiled-in feature, option, flag and ioctl tables.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_supports, esock_supports_0,
// esock_supports_1, esock_supports_protocols, esock_supports_options,
// esock_supports_msg_flags, esock_supports_ioctl_requests, esock_supports_ioctl_flags),
// OTP-29.1.1.
//
// erts builds these lists from `#ifdef`'d C tables (`optLevels`, `msg_flags`,
// `ioctl_requests`, `ioctl_flags`). The `os` modules below are those tables for each
// supported OS, generated from the OTP 29.1.1 runtime's own answers on that OS.

use super::*;

/// The level number of a compiled-in option: `socket` for `SOL_SOCKET`, else the
/// protocol number.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OptLevel {
    Socket,
    Num(i64),
}

/// `(Level, Opt, Some((LevelNum, OptNum)))`, `None` when the option is not compiled in.
pub(super) type OptRow = (&'static str, &'static str, Option<(OptLevel, i64)>);

fn mk_int(env: Env, value: i64) -> Term {
    arinsal_nif::enif_make_int64(env, value)
}

pub(super) fn mk_list(env: Env, items: &[Term]) -> Term {
    arinsal_nif::enif_make_list_from_array(env, items.as_ptr(), items.len() as u32)
}

/// `nif_supports()` and `nif_supports(Key)`.
pub(super) fn nif_supports(env: Env, argv: &[Term]) -> Term {
    match argv {
        [] => esock_supports_0(env),
        [key] => esock_supports_1(env, *key),
        _ => esock_make_error(env, mk_atom(env, "einval")),
    }
}

/// `esock_supports_0`: `[{sctp, B}, {ipv6, B}, {local, B}, {netns, B}, {sendfile, B}]`.
fn esock_supports_0(env: Env) -> Term {
    let items: Vec<Term> = os::SUPPORTS_0
        .iter()
        .map(|(name, on)| {
            mk_tuple(
                env,
                &[
                    mk_atom(env, name),
                    mk_atom(env, if *on { "true" } else { "false" }),
                ],
            )
        })
        .collect();
    mk_list(env, &items)
}

/// `esock_supports_1`: the table `Key` names, `[]` for any other key.
fn esock_supports_1(env: Env, key: Term) -> Term {
    let is = |name: &str| arinsal_nif::enif_is_identical(key, mk_atom(env, name)) != 0;
    if is("msg_flags") {
        esock_supports_table(env, os::MSG_FLAGS)
    } else if is("protocols") {
        esock_supports_protocols(env)
    } else if is("ioctl_requests") {
        esock_supports_table(env, os::IOCTL_REQUESTS)
    } else if is("ioctl_flags") {
        esock_supports_table(env, os::IOCTL_FLAGS)
    } else if is("options") {
        esock_supports_options(env)
    } else {
        Term::NIL
    }
}

/// `esock_supports_msg_flags`, `esock_supports_ioctl_requests`,
/// `esock_supports_ioctl_flags`: `[{Name, Value}]`.
fn esock_supports_table(env: Env, table: &[(&str, i64)]) -> Term {
    let items: Vec<Term> = table
        .iter()
        .map(|(name, value)| mk_tuple(env, &[mk_atom(env, name), mk_int(env, *value)]))
        .collect();
    mk_list(env, &items)
}

/// `ioctl_requests` code of `name`.
pub(super) fn ioctl_request_code(name: &str) -> Option<u64> {
    os::IOCTL_REQUESTS
        .iter()
        .find(|(n, _)| *n == name)
        .and_then(|(_, code)| u64::try_from(*code).ok())
}

/// `ioctl_requests` name of `code`.
pub(super) fn ioctl_request_name(code: u64) -> Option<&'static str> {
    os::IOCTL_REQUESTS
        .iter()
        .find(|(_, c)| u64::try_from(*c).ok() == Some(code))
        .map(|(name, _)| *name)
}

/// `ioctl_flags` value of `name`, 0 when the flag is not compiled in.
pub(super) fn ioctl_flag_code(name: &str) -> i32 {
    os::IOCTL_FLAGS
        .iter()
        .find(|(n, _)| *n == name)
        .and_then(|(_, code)| i32::try_from(*code).ok())
        .unwrap_or(0)
}

/// `esock_supports_options`: `[{Level, LevelNum, [{Opt, OptNum} | Opt]}]`, one group per
/// level in table order.
fn esock_supports_options(env: Env) -> Term {
    let mut groups: Vec<(&str, Term, Vec<Term>)> = Vec::new();
    for (level, opt, code) in os::OPTIONS {
        let (level_number, item) = match code {
            Some((level_num, opt_num)) => (
                match level_num {
                    OptLevel::Socket => mk_atom(env, "socket"),
                    OptLevel::Num(n) => mk_int(env, *n),
                },
                mk_tuple(env, &[mk_atom(env, opt), mk_int(env, *opt_num)]),
            ),
            None => (
                match *level {
                    "socket" => mk_atom(env, "socket"),
                    "ip" => mk_int(env, libc::IPPROTO_IP.into()),
                    "ipv6" => mk_int(env, libc::IPPROTO_IPV6.into()),
                    "tcp" => mk_int(env, libc::IPPROTO_TCP.into()),
                    "udp" => mk_int(env, libc::IPPROTO_UDP.into()),
                    _ => continue,
                },
                mk_atom(env, opt),
            ),
        };
        if let Some((_, _, items)) = groups.iter_mut().find(|(l, _, _)| l == level) {
            items.push(item);
        } else {
            groups.push((level, level_number, vec![item]));
        }
    }
    let groups: Vec<Term> = groups
        .into_iter()
        .map(|(level, number, items)| {
            let items = mk_list(env, &items);
            mk_tuple(env, &[mk_atom(env, level), number, items])
        })
        .collect();
    mk_list(env, &groups)
}

/// The protocol database rows as `getprotoent(3)` yields them: name, number, aliases.
fn protocol_entries() -> Vec<(String, i64, Vec<String>)> {
    let Ok(text) = std::fs::read_to_string("/etc/protocols") else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next().unwrap_or("");
            let mut fields = line.split_whitespace();
            let name = fields.next()?;
            let number = fields.next()?.parse().ok()?;
            Some((name.to_owned(), number, fields.map(str::to_owned).collect()))
        })
        .collect()
}

/// `esock_supports_protocols`: `[{[Name | Aliases], Number}]`, newest entry first.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:5396 (esock_supports_protocols),
// OTP-29.1.1. Atoms are created in the C order (each entry's aliases, then its
// name) because their table indices are observable through map key order.
fn esock_supports_protocols(env: Env) -> Term {
    let mut protocols = Vec::new();
    for (name, number, aliases) in protocol_entries() {
        let mut names = Vec::new();
        for alias in &aliases {
            names.insert(0, mk_atom(env, alias));
        }
        names.insert(0, mk_atom(env, &name));
        let names = mk_list(env, &names);
        protocols.insert(0, mk_tuple(env, &[names, mk_int(env, number)]));
    }
    // Defaults prepended so that maps:from_list/2 keeps getprotoent's entries.
    let mut defaults = vec![
        ("ip", i64::from(libc::IPPROTO_IP)),
        ("ipv6", i64::from(libc::IPPROTO_IPV6)),
        ("tcp", i64::from(libc::IPPROTO_TCP)),
        ("udp", i64::from(libc::IPPROTO_UDP)),
        ("igmp", i64::from(libc::IPPROTO_IGMP)),
    ];
    if cfg!(target_os = "linux") {
        defaults.push(("mptcp", 262));
    }
    for (name, number) in defaults {
        let names = mk_list(env, &[mk_atom(env, name)]);
        protocols.insert(0, mk_tuple(env, &[names, mk_int(env, number)]));
    }
    mk_list(env, &protocols)
}

#[cfg(target_os = "linux")]
mod os {
    use super::{OptLevel, OptRow};

    /// `esock_supports_0`: the compiled-in features.
    pub(super) static SUPPORTS_0: &[(&str, bool)] = &[
        ("sctp", false),
        ("ipv6", true),
        ("local", true),
        ("netns", true),
        ("sendfile", true),
    ];
    /// `esock_supports_options`: `(Level, Opt, Some((LevelNum, OptNum)))`, `None` when the
    /// option is not compiled in.
    pub(super) static OPTIONS: &[OptRow] = &[
        ("tcp", "nopush", None),
        ("ip", "multicast_all", Some((OptLevel::Num(0), 49))),
        ("ip", "multicast_ttl", Some((OptLevel::Num(0), 33))),
        ("ipv6", "hopopts", Some((OptLevel::Num(41), 54))),
        ("ipv6", "add_membership", Some((OptLevel::Num(41), 20))),
        ("socket", "rcvbufforce", None),
        ("tcp", "maxseg", Some((OptLevel::Num(6), 2))),
        ("ipv6", "flowinfo", Some((OptLevel::Num(41), 11))),
        ("tcp", "keepcnt", Some((OptLevel::Num(6), 6))),
        ("socket", "bindtodevice", Some((OptLevel::Socket, 25))),
        ("ip", "dontfrag", None),
        ("ipv6", "v6only", Some((OptLevel::Num(41), 26))),
        ("ipv6", "rthdr", Some((OptLevel::Num(41), 57))),
        ("ipv6", "mtu", Some((OptLevel::Num(41), 24))),
        ("socket", "debug", Some((OptLevel::Socket, 1))),
        ("ipv6", "addrform", Some((OptLevel::Num(41), 1))),
        ("tcp", "congestion", Some((OptLevel::Num(6), 13))),
        ("socket", "sndbufforce", None),
        ("ip", "msfilter", Some((OptLevel::Num(0), 41))),
        ("ip", "transparent", Some((OptLevel::Num(0), 19))),
        ("ipv6", "recvtclass", Some((OptLevel::Num(41), 66))),
        ("ip", "hdrincl", Some((OptLevel::Num(0), 3))),
        ("ip", "retopts", Some((OptLevel::Num(0), 7))),
        ("socket", "bsp_state", None),
        ("ip", "recvorigdstaddr", Some((OptLevel::Num(0), 20))),
        ("socket", "type", Some((OptLevel::Socket, 3))),
        ("socket", "linger", Some((OptLevel::Socket, 13))),
        ("socket", "rxq_ovfl", None),
        ("ipv6", "tclass", Some((OptLevel::Num(41), 67))),
        ("ipv6", "unicast_hops", Some((OptLevel::Num(41), 16))),
        ("ip", "tos", Some((OptLevel::Num(0), 1))),
        ("ip", "options", None),
        ("tcp", "info", None),
        ("ipv6", "router_alert", Some((OptLevel::Num(41), 22))),
        ("ipv6", "leave_group", None),
        ("socket", "timestampns", Some((OptLevel::Socket, 35))),
        ("ipv6", "pktoptions", None),
        ("ip", "multicast_if", Some((OptLevel::Num(0), 32))),
        ("ip", "multicast_loop", Some((OptLevel::Num(0), 34))),
        ("socket", "maxdg", None),
        ("ip", "recvopts", Some((OptLevel::Num(0), 6))),
        ("socket", "sndbuf", Some((OptLevel::Socket, 7))),
        ("ip", "unblock_source", Some((OptLevel::Num(0), 37))),
        ("socket", "reuseaddr", Some((OptLevel::Socket, 2))),
        ("ipv6", "auth_level", None),
        ("ip", "block_source", Some((OptLevel::Num(0), 38))),
        ("socket", "error", None),
        ("socket", "peek_off", Some((OptLevel::Socket, 42))),
        ("ip", "mtu", Some((OptLevel::Num(0), 14))),
        ("ip", "ttl", Some((OptLevel::Num(0), 2))),
        ("tcp", "nodelay", Some((OptLevel::Num(6), 1))),
        ("ipv6", "use_min_mtu", None),
        ("ip", "add_source_membership", Some((OptLevel::Num(0), 39))),
        ("tcp", "keepidle", Some((OptLevel::Num(6), 4))),
        ("ip", "minttl", Some((OptLevel::Num(0), 21))),
        ("socket", "mark", None),
        ("ipv6", "multicast_loop", Some((OptLevel::Num(41), 19))),
        ("socket", "oobinline", Some((OptLevel::Socket, 10))),
        ("socket", "rcvbuf", Some((OptLevel::Socket, 8))),
        ("ipv6", "join_group", None),
        ("socket", "timestamp", Some((OptLevel::Socket, 29))),
        ("ipv6", "dstopts", Some((OptLevel::Num(41), 59))),
        ("socket", "sndtimeo", None),
        ("ipv6", "recverr", Some((OptLevel::Num(41), 25))),
        ("socket", "max_msg_size", None),
        ("socket", "exclusiveaddruse", None),
        ("socket", "rcvtimeo", None),
        ("ip", "pktinfo", Some((OptLevel::Num(0), 8))),
        ("udp", "cork", Some((OptLevel::Num(17), 1))),
        ("ip", "sendsrcaddr", None),
        ("socket", "setfib", None),
        ("socket", "domain", Some((OptLevel::Socket, 39))),
        ("ipv6", "drop_membership", Some((OptLevel::Num(41), 21))),
        ("ipv6", "authhdr", Some((OptLevel::Num(41), 10))),
        ("ipv6", "recvhoplimit", Some((OptLevel::Num(41), 51))),
        ("socket", "peercred", None),
        ("ip", "recvif", None),
        ("socket", "sndlowat", Some((OptLevel::Socket, 19))),
        ("ip", "recverr", Some((OptLevel::Num(0), 11))),
        ("ipv6", "multicast_if", Some((OptLevel::Num(41), 17))),
        ("ipv6", "portrange", None),
        ("ip", "mtu_discover", Some((OptLevel::Num(0), 10))),
        ("tcp", "keepintvl", Some((OptLevel::Num(6), 5))),
        ("ip", "recvdstaddr", None),
        ("socket", "busy_poll", None),
        ("ipv6", "multicast_hops", Some((OptLevel::Num(41), 18))),
        ("ipv6", "checksum", None),
        ("socket", "dontroute", Some((OptLevel::Socket, 5))),
        ("socket", "protocol", Some((OptLevel::Socket, 38))),
        ("tcp", "noopt", None),
        ("socket", "acceptfilter", None),
        ("ipv6", "hoplimit", Some((OptLevel::Num(41), 52))),
        ("ipv6", "recvpktinfo", Some((OptLevel::Num(41), 49))),
        ("tcp", "cork", Some((OptLevel::Num(6), 3))),
        ("tcp", "user_timeout", Some((OptLevel::Num(6), 18))),
        ("ipv6", "ipcomp_level", None),
        ("ipv6", "mtu_discover", Some((OptLevel::Num(41), 23))),
        ("socket", "passcred", Some((OptLevel::Socket, 16))),
        ("socket", "rcvlowat", Some((OptLevel::Socket, 18))),
        ("socket", "keepalive", Some((OptLevel::Socket, 9))),
        ("socket", "reuseport", Some((OptLevel::Socket, 15))),
        ("tcp", "syncnt", None),
        ("ip", "router_alert", Some((OptLevel::Num(0), 5))),
        ("ip", "drop_source_membership", Some((OptLevel::Num(0), 40))),
        ("ip", "recvttl", Some((OptLevel::Num(0), 12))),
        ("ipv6", "esp_network_level", None),
        ("ip", "add_membership", Some((OptLevel::Num(0), 35))),
        ("ip", "nodefrag", Some((OptLevel::Num(0), 22))),
        ("tcp", "md5sig", None),
        ("ip", "freebind", Some((OptLevel::Num(0), 15))),
        ("socket", "acceptconn", Some((OptLevel::Socket, 30))),
        ("ipv6", "faith", None),
        ("socket", "priority", Some((OptLevel::Socket, 12))),
        ("ip", "drop_membership", Some((OptLevel::Num(0), 36))),
        ("ip", "recvtos", Some((OptLevel::Num(0), 13))),
        ("ipv6", "esp_trans_level", None),
        ("ip", "pktoptions", Some((OptLevel::Num(0), 9))),
        ("socket", "broadcast", Some((OptLevel::Socket, 6))),
    ];
    /// `esock_supports_ioctl_requests`.
    pub(super) static IOCTL_REQUESTS: &[(&str, i64)] = &[
        ("sifflags", 35092),
        ("atmark", 35077),
        ("gifaddr", 35093),
        ("gifbrdaddr", 35097),
        ("gifconf", 35090),
        ("gifdstaddr", 35095),
        ("gifflags", 35091),
        ("gifhwaddr", 35111),
        ("gifindex", 35123),
        ("gifmap", 35184),
        ("gifmtu", 35105),
        ("gifname", 35088),
        ("gifnetmask", 35099),
        ("giftxqlen", 35138),
        ("nread", 21531),
        ("sifaddr", 35094),
        ("sifbrdaddr", 35098),
        ("sifdstaddr", 35096),
        ("sifmtu", 35106),
        ("siftxqlen", 35139),
    ];
    /// `esock_supports_ioctl_flags`.
    pub(super) static IOCTL_FLAGS: &[(&str, i64)] = &[
        ("promisc", 256),
        ("lower_up", 65536),
        ("dynamic", 32768),
        ("loopback", 8),
        ("dormant", 131072),
        ("link2", 0),
        ("pointopoint", 16),
        ("debug", 4),
        ("dying", 0),
        ("ppromisc", 0),
        ("private", 0),
        ("renaming", 0),
        ("portsel", 8192),
        ("up", 1),
        ("oactive", 0),
        ("dhcprunning", 0),
        ("automedia", 16384),
        ("notrailers", 32),
        ("running", 64),
        ("slave", 2048),
        ("noarp", 128),
        ("staticarp", 0),
        ("multicast", 4096),
        ("monitor", 0),
        ("broadcast", 2),
        ("allmulti", 512),
        ("nogroup", 0),
        ("cantconfig", 0),
        ("echo", 262144),
        ("simplex", 0),
        ("link0", 0),
        ("link1", 0),
        ("master", 1024),
        ("knowsepoch", 0),
    ];
    /// `esock_supports_msg_flags`.
    pub(super) static MSG_FLAGS: &[(&str, i64)] = &[
        ("more", 32768),
        ("trunc", 32),
        ("dontroute", 4),
        ("cmsg_cloexec", 1073741824),
        ("confirm", 2048),
        ("ctrunc", 8),
        ("eor", 128),
        ("errqueue", 8192),
        ("nosignal", 16384),
        ("notification", 0),
        ("oob", 1),
        ("peek", 2),
    ];
}

#[cfg(target_os = "macos")]
mod os {
    use super::{OptLevel, OptRow};

    /// `esock_supports_0`: the compiled-in features.
    pub(super) static SUPPORTS_0: &[(&str, bool)] = &[
        ("sctp", false),
        ("ipv6", true),
        ("local", true),
        ("netns", false),
        ("sendfile", true),
    ];
    /// `esock_supports_options`: `(Level, Opt, Some((LevelNum, OptNum)))`, `None` when the
    /// option is not compiled in.
    pub(super) static OPTIONS: &[OptRow] = &[
        ("tcp", "nopush", Some((OptLevel::Num(6), 4))),
        ("ip", "multicast_all", None),
        ("ip", "multicast_ttl", Some((OptLevel::Num(0), 10))),
        ("ipv6", "hopopts", None),
        ("ipv6", "add_membership", None),
        ("socket", "rcvbufforce", None),
        ("tcp", "maxseg", Some((OptLevel::Num(6), 2))),
        ("ipv6", "flowinfo", None),
        ("tcp", "keepcnt", Some((OptLevel::Num(6), 258))),
        ("socket", "bindtodevice", Some((OptLevel::Socket, 4404))),
        ("ip", "dontfrag", None),
        ("ipv6", "v6only", Some((OptLevel::Num(41), 27))),
        ("ipv6", "rthdr", None),
        ("ipv6", "mtu", None),
        ("socket", "debug", Some((OptLevel::Socket, 1))),
        ("ipv6", "addrform", None),
        ("tcp", "congestion", None),
        ("socket", "sndbufforce", None),
        ("ip", "msfilter", None),
        ("ip", "transparent", None),
        ("ipv6", "recvtclass", Some((OptLevel::Num(41), 35))),
        ("ip", "hdrincl", Some((OptLevel::Num(0), 2))),
        ("ip", "retopts", Some((OptLevel::Num(0), 8))),
        ("socket", "bsp_state", None),
        ("ip", "recvorigdstaddr", None),
        ("socket", "type", Some((OptLevel::Socket, 4104))),
        ("socket", "linger", Some((OptLevel::Socket, 128))),
        ("socket", "rxq_ovfl", None),
        ("ipv6", "tclass", Some((OptLevel::Num(41), 36))),
        ("ipv6", "unicast_hops", Some((OptLevel::Num(41), 4))),
        ("ip", "tos", Some((OptLevel::Num(0), 3))),
        ("ip", "options", None),
        ("tcp", "info", None),
        ("ipv6", "router_alert", None),
        ("ipv6", "leave_group", None),
        ("socket", "timestampns", None),
        ("ipv6", "pktoptions", None),
        ("ip", "multicast_if", Some((OptLevel::Num(0), 9))),
        ("ip", "multicast_loop", Some((OptLevel::Num(0), 11))),
        ("socket", "maxdg", None),
        ("ip", "recvopts", Some((OptLevel::Num(0), 5))),
        ("socket", "sndbuf", Some((OptLevel::Socket, 4097))),
        ("ip", "unblock_source", Some((OptLevel::Num(0), 73))),
        ("socket", "reuseaddr", Some((OptLevel::Socket, 4))),
        ("ipv6", "auth_level", None),
        ("ip", "block_source", Some((OptLevel::Num(0), 72))),
        ("socket", "error", None),
        ("socket", "peek_off", None),
        ("ip", "mtu", None),
        ("ip", "ttl", Some((OptLevel::Num(0), 4))),
        ("tcp", "nodelay", Some((OptLevel::Num(6), 1))),
        ("ipv6", "use_min_mtu", None),
        ("ip", "add_source_membership", Some((OptLevel::Num(0), 70))),
        ("tcp", "keepidle", None),
        ("ip", "minttl", None),
        ("socket", "mark", None),
        ("ipv6", "multicast_loop", Some((OptLevel::Num(41), 11))),
        ("socket", "oobinline", Some((OptLevel::Socket, 256))),
        ("socket", "rcvbuf", Some((OptLevel::Socket, 4098))),
        ("ipv6", "join_group", None),
        ("socket", "timestamp", Some((OptLevel::Socket, 1024))),
        ("ipv6", "dstopts", None),
        ("socket", "sndtimeo", None),
        ("ipv6", "recverr", None),
        ("socket", "max_msg_size", None),
        ("socket", "exclusiveaddruse", None),
        ("socket", "rcvtimeo", None),
        ("ip", "pktinfo", Some((OptLevel::Num(0), 26))),
        ("udp", "cork", None),
        ("ip", "sendsrcaddr", None),
        ("socket", "setfib", None),
        ("socket", "domain", None),
        ("ipv6", "drop_membership", None),
        ("ipv6", "authhdr", None),
        ("ipv6", "recvhoplimit", None),
        ("socket", "peercred", None),
        ("ip", "recvif", Some((OptLevel::Num(0), 20))),
        ("socket", "sndlowat", Some((OptLevel::Socket, 4099))),
        ("ip", "recverr", None),
        ("ipv6", "multicast_if", Some((OptLevel::Num(41), 9))),
        ("ipv6", "portrange", None),
        ("ip", "mtu_discover", None),
        ("tcp", "keepintvl", Some((OptLevel::Num(6), 257))),
        ("ip", "recvdstaddr", Some((OptLevel::Num(0), 7))),
        ("socket", "busy_poll", None),
        ("ipv6", "multicast_hops", Some((OptLevel::Num(41), 10))),
        ("ipv6", "checksum", None),
        ("socket", "dontroute", Some((OptLevel::Socket, 16))),
        ("socket", "protocol", None),
        ("tcp", "noopt", None),
        ("socket", "acceptfilter", None),
        ("ipv6", "hoplimit", None),
        ("ipv6", "recvpktinfo", None),
        ("tcp", "cork", None),
        ("tcp", "user_timeout", None),
        ("ipv6", "ipcomp_level", None),
        ("ipv6", "mtu_discover", None),
        ("socket", "passcred", None),
        ("socket", "rcvlowat", Some((OptLevel::Socket, 4100))),
        ("socket", "keepalive", Some((OptLevel::Socket, 8))),
        ("socket", "reuseport", Some((OptLevel::Socket, 512))),
        ("tcp", "syncnt", None),
        ("ip", "router_alert", None),
        ("ip", "drop_source_membership", Some((OptLevel::Num(0), 71))),
        ("ip", "recvttl", Some((OptLevel::Num(0), 24))),
        ("ipv6", "esp_network_level", None),
        ("ip", "add_membership", Some((OptLevel::Num(0), 12))),
        ("ip", "nodefrag", None),
        ("tcp", "md5sig", None),
        ("ip", "freebind", None),
        ("socket", "acceptconn", Some((OptLevel::Socket, 2))),
        ("ipv6", "faith", None),
        ("socket", "priority", None),
        ("ip", "drop_membership", Some((OptLevel::Num(0), 13))),
        ("ip", "recvtos", Some((OptLevel::Num(0), 27))),
        ("ipv6", "esp_trans_level", None),
        ("ip", "pktoptions", None),
        ("socket", "broadcast", Some((OptLevel::Socket, 32))),
    ];
    /// `esock_supports_ioctl_requests`.
    pub(super) static IOCTL_REQUESTS: &[(&str, i64)] = &[
        ("sifflags", 2149607696),
        ("atmark", 1074033415),
        ("gifaddr", 3223349537),
        ("gifbrdaddr", 3223349539),
        ("gifconf", 3222038820),
        ("gifdstaddr", 3223349538),
        ("gifflags", 3223349521),
        ("gifmtu", 3223349555),
        ("gifnetmask", 3223349541),
        ("nread", 1074030207),
        ("sifaddr", 2149607692),
        ("sifbrdaddr", 2149607699),
        ("sifdstaddr", 2149607694),
        ("sifmtu", 2149607732),
    ];
    /// `esock_supports_ioctl_flags`.
    pub(super) static IOCTL_FLAGS: &[(&str, i64)] = &[
        ("promisc", 256),
        ("lower_up", 0),
        ("dynamic", 0),
        ("loopback", 8),
        ("dormant", 0),
        ("link2", 16384),
        ("pointopoint", 16),
        ("debug", 4),
        ("dying", 0),
        ("ppromisc", 0),
        ("private", 0),
        ("renaming", 0),
        ("portsel", 0),
        ("up", 1),
        ("oactive", 1024),
        ("dhcprunning", 0),
        ("automedia", 0),
        ("notrailers", 32),
        ("running", 64),
        ("slave", 0),
        ("noarp", 128),
        ("staticarp", 0),
        ("multicast", 32768),
        ("monitor", 0),
        ("broadcast", 2),
        ("allmulti", 512),
        ("nogroup", 0),
        ("cantconfig", 0),
        ("echo", 0),
        ("simplex", 2048),
        ("link0", 4096),
        ("link1", 8192),
        ("master", 0),
        ("knowsepoch", 0),
    ];
    /// `esock_supports_msg_flags`.
    pub(super) static MSG_FLAGS: &[(&str, i64)] = &[
        ("more", 0),
        ("trunc", 16),
        ("dontroute", 4),
        ("cmsg_cloexec", 0),
        ("confirm", 0),
        ("ctrunc", 32),
        ("eor", 8),
        ("errqueue", 0),
        ("nosignal", 524288),
        ("notification", 0),
        ("oob", 1),
        ("peek", 2),
    ];
}
