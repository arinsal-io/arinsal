//! `nif_supports`: the platform's compiled-in feature, option, flag and ioctl tables.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_supports, esock_supports_0,
// esock_supports_1, esock_supports_protocols, esock_supports_options,
// esock_supports_msg_flags, esock_supports_ioctl_requests, esock_supports_ioctl_flags),
// OTP-29.1.1.
//
// erts builds these lists from `#ifdef`'d C tables. `options` walks `optLevels`
// (`opt_tables`); the `os` modules below are the `msg_flags`, `ioctl_requests` and
// `ioctl_flags` tables for each supported OS, generated from the OTP 29.1.1 runtime's own
// answers on that OS.

use super::*;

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
        _ => esock_make_error(env, atom(A::einval)),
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
    let is = |a: A| arinsal_nif::enif_is_identical(key, atom(a)) != 0;
    if is(A::msg_flags) {
        esock_supports_msg_flags(env)
    } else if is(A::protocols) {
        esock_supports_protocols(env)
    } else if is(A::ioctl_requests) {
        esock_supports_table(env, os::IOCTL_REQUESTS)
    } else if is(A::ioctl_flags) {
        esock_supports_table(env, os::IOCTL_FLAGS)
    } else if is(A::options) {
        esock_supports_options(env)
    } else {
        Term::NIL
    }
}

pub(super) use os::ESOCK_MSG_FLAGS;

/// `esock_supports_msg_flags`: `[{Name, Flag}]` of `esock_msg_flags`, built by prepending.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_supports_msg_flags), OTP-29.1.1.
fn esock_supports_msg_flags(env: Env) -> Term {
    let mut result = Term::NIL;
    for &(flag_name, flag) in ESOCK_MSG_FLAGS {
        let item = mk_tuple(env, &[atom(flag_name), mk_int(env, flag.into())]);
        result = arinsal_nif::enif_make_list_cell(env, item, result);
    }
    result
}

/// `esock_supports_ioctl_requests`, `esock_supports_ioctl_flags`: `[{Name, Value}]`.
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

/// `esock_supports_options`: `[{Level, LevelNum, [{Opt, OptNum} | Opt]}]` from `optLevels`,
/// each list built by prepending as erts does.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_supports_options), OTP-29.1.1.
fn esock_supports_options(env: Env) -> Term {
    let mut levels = Term::NIL;
    for level in &super::opt_tables::OPT_LEVELS {
        let mut options = Term::NIL;
        for opt in level.opts {
            let option = if opt.setopt.is_none() && opt.getopt.is_none() {
                atom(opt.name_p)
            } else {
                mk_tuple(env, &[atom(opt.name_p), mk_int(env, opt.opt.into())])
            };
            options = arinsal_nif::enif_make_list_cell(env, option, options);
        }
        let entry = mk_tuple(
            env,
            &[atom(level.name_p), mk_int(env, level.level.into()), options],
        );
        levels = arinsal_nif::enif_make_list_cell(env, entry, levels);
    }
    levels
}

fn mk_atom_bytes(env: Env, name: &[u8]) -> Term {
    arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len())
}

/// `esock_supports_protocols`: `[{[Name | Aliases], Number}]`, newest entry first.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:5396 (esock_supports_protocols),
// OTP-29.1.1. Atoms are created in the C order (each entry's aliases, then its
// name) because their table indices are observable through map key order.
fn esock_supports_protocols(env: Env) -> Term {
    let mut protocols = arinsal_nif::enif_make_list_from_array(env, std::ptr::null(), 0);
    let mtx = DATA
        .protocols_mtx
        .load(std::sync::atomic::Ordering::Relaxed);
    raw::mlock(mtx);
    raw::each_protoent(|name, aliases, number| {
        let mut names = arinsal_nif::enif_make_list_from_array(env, std::ptr::null(), 0);
        for alias in aliases {
            names = arinsal_nif::enif_make_list_cell(env, mk_atom_bytes(env, alias), names);
        }
        names = arinsal_nif::enif_make_list_cell(env, mk_atom_bytes(env, name), names);
        let entry = mk_tuple(env, &[names, mk_int(env, i64::from(number))]);
        protocols = arinsal_nif::enif_make_list_cell(env, entry, protocols);
    });
    raw::munlock(mtx);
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
        let entry = mk_tuple(env, &[names, mk_int(env, number)]);
        protocols = arinsal_nif::enif_make_list_cell(env, entry, protocols);
    }
    protocols
}

#[cfg(target_os = "linux")]
mod os {
    use super::A;

    /// `esock_supports_0`: the compiled-in features.
    pub(super) static SUPPORTS_0: &[(&str, bool)] = &[
        ("sctp", false),
        ("ipv6", true),
        ("local", true),
        ("netns", true),
        ("sendfile", true),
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
    /// `esock_msg_flags`: the flag of each name, 0 where the C macro is undefined.
    pub(in super::super) static ESOCK_MSG_FLAGS: &[(A, i32)] = &[
        (A::cmsg_cloexec, 1073741824),
        (A::confirm, 2048),
        (A::ctrunc, 8),
        (A::dontroute, 4),
        (A::eor, 128),
        (A::errqueue, 8192),
        (A::more, 32768),
        (A::nosignal, 16384),
        (A::oob, 1),
        (A::peek, 2),
        (A::trunc, 32),
        (A::notification, 0),
    ];
}

#[cfg(target_os = "macos")]
mod os {
    use super::A;

    /// `esock_supports_0`: the compiled-in features.
    pub(super) static SUPPORTS_0: &[(&str, bool)] = &[
        ("sctp", false),
        ("ipv6", true),
        ("local", true),
        ("netns", false),
        ("sendfile", true),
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
    /// `esock_msg_flags`: the flag of each name, 0 where the C macro is undefined.
    pub(in super::super) static ESOCK_MSG_FLAGS: &[(A, i32)] = &[
        (A::cmsg_cloexec, 0),
        (A::confirm, 0),
        (A::ctrunc, 32),
        (A::dontroute, 4),
        (A::eor, 8),
        (A::errqueue, 0),
        (A::more, 0),
        (A::nosignal, 524288),
        (A::oob, 1),
        (A::peek, 2),
        (A::trunc, 16),
        (A::notification, 0),
    ];
}
