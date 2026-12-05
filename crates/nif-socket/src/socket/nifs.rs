//! Static `prim_socket` NIF library: `ERL_NIF_INIT` entry, C-ABI bodies and `on_load`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (`esock_funcs`, `on_load`,
// `ERL_NIF_INIT`), OTP-29.1.1.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicPtr, Ordering};

use arinsal_etf::OwnedTerm as O;
use arinsal_nif::{
    ERL_NIF_DIRTY_JOB_IO_BOUND, ERL_NIF_RT_CREATE, ErlNifEntry, ErlNifEnv, ErlNifFunc,
    ErlNifResourceTypeInit,
};
use arinsal_term::{ProcessHeap, Term, from_owned, to_owned};

use super::raw;
use super::{Fail, dispatch};

const IO: u32 = ERL_NIF_DIRTY_JOB_IO_BOUND;

/// `esocks`: the `sockets` resource type `on_load` opens.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (`esocks`), OTP-29.1.1.
pub(super) static SOCKET_RESOURCE_TYPE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// `esock_funcs`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:18696-18748 (esock_funcs), OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 40] = [
    ErlNifFunc::new(c"nif_info", 0, nif_info, 0),
    ErlNifFunc::new(c"nif_info", 1, nif_info, 0),
    ErlNifFunc::new(c"nif_supports", 0, nif_supports, 0),
    ErlNifFunc::new(c"nif_supports", 1, nif_supports, 0),
    ErlNifFunc::new(c"nif_command", 1, nif_command, 0),
    ErlNifFunc::new(c"nif_open", 2, nif_open, 0),
    ErlNifFunc::new(c"nif_open", 4, nif_open, 0),
    ErlNifFunc::new(c"nif_bind", 2, nif_bind, 0),
    ErlNifFunc::new(c"nif_bind", 3, nif_bind, 0),
    ErlNifFunc::new(c"nif_connect", 1, nif_connect, 0),
    ErlNifFunc::new(c"nif_connect", 3, nif_connect, 0),
    ErlNifFunc::new(c"nif_listen", 2, nif_listen, 0),
    ErlNifFunc::new(c"nif_accept", 2, nif_accept, 0),
    ErlNifFunc::new(c"nif_peeloff", 2, nif_peeloff, 0),
    ErlNifFunc::new(c"nif_send", 4, nif_send, 0),
    ErlNifFunc::new(c"nif_sendto", 5, nif_sendto, 0),
    ErlNifFunc::new(c"nif_sendmsg", 5, nif_sendmsg, 0),
    ErlNifFunc::new(c"nif_sendmmsg", 4, nif_sendmmsg, 0),
    ErlNifFunc::new(c"nif_sendv", 3, nif_sendv, 0),
    ErlNifFunc::new(c"nif_sendfile", 5, nif_sendfile, IO),
    ErlNifFunc::new(c"nif_sendfile", 4, nif_sendfile, IO),
    ErlNifFunc::new(c"nif_sendfile", 1, nif_sendfile, IO),
    ErlNifFunc::new(c"nif_recv", 4, nif_recv, 0),
    ErlNifFunc::new(c"nif_recvfrom", 4, nif_recvfrom, 0),
    ErlNifFunc::new(c"nif_recvmsg", 5, nif_recvmsg, 0),
    ErlNifFunc::new(c"nif_recvmmsg", 6, nif_recvmmsg, 0),
    ErlNifFunc::new(c"nif_close", 1, nif_close, 0),
    ErlNifFunc::new(c"nif_shutdown", 2, nif_shutdown, 0),
    ErlNifFunc::new(c"nif_setopt", 5, nif_setopt, 0),
    ErlNifFunc::new(c"nif_getopt", 3, nif_getopt, 0),
    ErlNifFunc::new(c"nif_getopt", 5, nif_getopt, 0),
    ErlNifFunc::new(c"nif_sockname", 1, nif_sockname, 0),
    ErlNifFunc::new(c"nif_socknames", 2, nif_socknames, 0),
    ErlNifFunc::new(c"nif_peername", 1, nif_peername, 0),
    ErlNifFunc::new(c"nif_peernames", 2, nif_peernames, 0),
    ErlNifFunc::new(c"nif_ioctl", 2, nif_ioctl, IO),
    ErlNifFunc::new(c"nif_ioctl", 3, nif_ioctl, IO),
    ErlNifFunc::new(c"nif_ioctl", 4, nif_ioctl, IO),
    ErlNifFunc::new(c"nif_cancel", 3, nif_cancel, 0),
    ErlNifFunc::new(c"nif_finalize_close", 1, nif_finalize_close, IO),
];

// Port of erts/emulator/nifs/common/prim_socket_nif.c:19212
// (`ERL_NIF_INIT(prim_socket, esock_funcs, on_load, NULL, NULL, NULL)`), OTP-29.1.1.
static ENTRY: ErlNifEntry = ErlNifEntry::new(c"prim_socket", &NIF_FUNCS, Some(on_load), None, None);

/// `prim_socket_nif_init`: the entry of the static `prim_socket` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn prim_socket_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

/// `LOCAL_ATOMS`, `GLOBAL_ATOMS`, `GLOBAL_ERROR_REASON_ATOMS`, `$socket`, `$esock_name`,
/// then the `sockets` resource type name.
// Port of erts/emulator/nifs/common/prim_socket_nif.c:18785 (on_load), OTP-29.1.1.
const LOAD_ATOMS: &[&str] = &[
    "accepting",
    "active",
    "adaptation_layer",
    "add",
    "address",
    "addr_over",
    "addr_unreach",
    "adm_prohibited",
    "association",
    "assoc_id",
    "atmark",
    "authentication",
    "boolean",
    "bound",
    "bufsz",
    "close",
    "closing",
    "code",
    "cookie_life",
    "counter_wrap",
    "ctype",
    "cwnd",
    "data_io",
    "debug_filename",
    "del",
    "dest_unreach",
    "disable_heartbeats",
    "disable_pmtu_discovery",
    "disable_sack",
    "do",
    "dont",
    "dscp",
    "dtor",
    "eei",
    "enable_heartbeats",
    "enable_pmtu_discovery",
    "enable_sack",
    "eof",
    "exclude",
    "false",
    "fragmentation_point",
    "frag_needed",
    "gap_ack_recv",
    "genaddr",
    "gifaddr",
    "gifbrdaddr",
    "gifconf",
    "gifdstaddr",
    "gifflags",
    "gifhwaddr",
    "gifindex",
    "gifmap",
    "gifmtu",
    "gifname",
    "gifnetmask",
    "giftxqlen",
    "heartbeat_interval",
    "host_unknown",
    "host_unreach",
    "how",
    "inactive",
    "include",
    "indication",
    "initial",
    "interface",
    "integer",
    "in_ctrl_chunks",
    "in_dup_chunks",
    "in_ordered_chunks",
    "in_packets",
    "in_sacks",
    "in_streams",
    "in_unordered_chunks",
    "in4_sockaddr",
    "in6_sockaddr",
    "ioctl_flags",
    "ioctl_requests",
    "iov_max",
    "iow",
    "io_backend",
    "io_num_threads",
    "ipv6_flowlabel",
    "listening",
    "local_addr",
    "local_rwnd",
    "map",
    "max",
    "max_attempts",
    "max_init_timeo",
    "max_instreams",
    "max_rto",
    "max_rto_addr",
    "asocmaxrxt",
    "min",
    "missing",
    "mode",
    "msg",
    "msg_flags",
    "mtu",
    "multiaddr",
    "net_unknown",
    "net_unreach",
    "nogroup",
    "none",
    "noroute",
    "not_neighbour",
    "nread",
    "nspace",
    "nwrite",
    "null",
    "num_acceptors",
    "num_cnt_bits",
    "num_dinet",
    "num_dinet6",
    "num_dlocal",
    "num_outstreams",
    "number_peer_destinations",
    "num_pip",
    "num_psctp",
    "num_ptcp",
    "num_pudp",
    "num_readers",
    "num_sockets",
    "num_tdgrams",
    "num_tseqpkgs",
    "num_tstreams",
    "num_writers",
    "offender",
    "onoff",
    "options",
    "origin",
    "otp",
    "otp_socket_option",
    "out_ctrl_chunks",
    "out_dup_chunks",
    "out_ordered_chunks",
    "out_of_seq_tsns",
    "out_packets",
    "out_sacks",
    "out_streams",
    "out_unordered_chunks",
    "owner",
    "path_max_rxt",
    "path_mtu",
    "peer_error",
    "peer_rwnd",
    "pending_data",
    "pkt_toobig",
    "policy_fail",
    "port",
    "port_unreach",
    "potentially_failed",
    "primary",
    "probe",
    "protocols",
    "rcvall",
    "rcvall_igmpmcast",
    "rcvall_mcast",
    "rcvctrlbuf",
    "read",
    "read_pkg_max",
    "read_waits",
    "read_write",
    "rto",
    "rtx_chunks",
    "rwnd",
    "registry",
    "reject_route",
    "remote",
    "remote_addr",
    "rstates",
    "sack_delay",
    "selected",
    "send_failure",
    "send_heartbeat_immediately",
    "set_heartbeat_delay_to_zero",
    "shutdown",
    "sifaddr",
    "sifbrdaddr",
    "sifdstaddr",
    "sifflags",
    "sifmtu",
    "sifnetmask",
    "siftxqlen",
    "slist",
    "sndctrlbuf",
    "socket_level",
    "socket_option",
    "sourceaddr",
    "srtt",
    "tcp_info",
    "time_exceeded",
    "true",
    "txstatus",
    "txtime",
    "unacked_data",
    "unconfirmed",
    "unordered",
    "want",
    "write",
    "write_pkg_max",
    "wstates",
    "zerocopy",
    "6to4",
    "abort",
    "accept",
    "acceptconn",
    "acceptfilter",
    "acc_success",
    "acc_fails",
    "acc_tries",
    "acc_waits",
    "action",
    "adaptation_event",
    "adaptation_indication",
    "adaptation_layer",
    "add",
    "addr",
    "addrform",
    "addr_added",
    "addr_available",
    "addr_confirmed",
    "addr_made_prim",
    "addr_over",
    "addr_potentially_failed",
    "addr_removed",
    "addr_unreachable",
    "add_membership",
    "add_socket",
    "add_source_membership",
    "af11",
    "af12",
    "af13",
    "af21",
    "af22",
    "af23",
    "af31",
    "af32",
    "af33",
    "af41",
    "af42",
    "af43",
    "alen",
    "allmulti",
    "already",
    "altkeynumber",
    "any",
    "appletlk",
    "arcnet",
    "associnfo",
    "assoc_change",
    "assoc_id",
    "assoc_reset",
    "atm",
    "authhdr",
    "authinfo",
    "authkey",
    "auth_active_key",
    "auth_asconf",
    "auth_chunk",
    "auth_delete_key",
    "auth_key",
    "auth_level",
    "autoclose",
    "automedia",
    "ax25",
    "bad_data",
    "base_addr",
    "bindtodevice",
    "block_source",
    "bound",
    "bridge",
    "broadcast",
    "bsp_state",
    "busy_poll",
    "bytes_in",
    "bytes_in_flight",
    "bytes_out",
    "bytes_reordered",
    "bytes_retrans",
    "cancel",
    "cancelled",
    "cantconfig",
    "cant_str_assoc",
    "cellular",
    "chaos",
    "checksum",
    "close",
    "closed",
    "close_wait",
    "closing",
    "cmsg_cloexec",
    "command",
    "comm_lost",
    "comm_up",
    "completion",
    "completion_status",
    "confirm",
    "congestion",
    "connect",
    "connected",
    "connecting",
    "connection_time",
    "context",
    "cookie_echoed",
    "cookie_wait",
    "cork",
    "counters",
    "credentials",
    "critical_ecp",
    "cs0",
    "cs1",
    "cs2",
    "cs3",
    "cs4",
    "cs5",
    "cs6",
    "cs7",
    "ctrl",
    "ctrunc",
    "cum_tsn",
    "cwnd",
    "data",
    "data_sent",
    "data_size",
    "data_unsent",
    "debug",
    "default",
    "default_send_param",
    "delayed_ack_time",
    "denied",
    "dgram",
    "dhcprunning",
    "disabled",
    "disable_fragments",
    "dlci",
    "dma",
    "domain",
    "dontfrag",
    "dontroute",
    "dormant",
    "drop_membership",
    "drop_source_membership",
    "dstaddrv4",
    "dstaddrv6",
    "dscp",
    "dstopts",
    "dup",
    "dup_acks_in",
    "dying",
    "dynamic",
    "echo",
    "eether",
    "ef",
    "efile",
    "egp",
    "empty",
    "enabled",
    "enotsup",
    "eof",
    "eor",
    "error",
    "errqueue",
    "esp_network_level",
    "esp_trans_level",
    "established",
    "ether",
    "eui64",
    "events",
    "exclusiveaddruse",
    "explicit_eor",
    "failed",
    "faith",
    "false",
    "family",
    "fastroute",
    "fast_retrans",
    "file_not_found",
    "fin_wait_1",
    "fin_wait_2",
    "flags",
    "flash",
    "flashoverride",
    "flowinfo",
    "fragment_interleave",
    "freebind",
    "frelay",
    "get_assoc_stats",
    "get_overlapped_result",
    "get_peer_addr_info",
    "gif",
    "hatype",
    "hdh1822",
    "hdrincl",
    "hmac_ident",
    "hoplimit",
    "hopopts",
    "host",
    "hwaddr",
    "icmp",
    "icmp6",
    "ieee802",
    "ieee1394",
    "ifindex",
    "igmp",
    "immediate",
    "implink",
    "inbound_streams",
    "incoming_ssn",
    "index",
    "indication",
    "inet",
    "inet6",
    "infiniband",
    "info",
    "init",
    "initmsg",
    "integer_range",
    "internetcontrol",
    "invalid",
    "iov",
    "ip",
    "ipcomp_level",
    "ipip",
    "iplevel",
    "ipv4",
    "ipv6",
    "irq",
    "i_want_mapped_v4_addr",
    "join_group",
    "keepalive",
    "keepcnt",
    "keepidle",
    "keepintvl",
    "kernel",
    "keynumber",
    "key_number",
    "knowsepoch",
    "last_ack",
    "le",
    "leave_group",
    "length",
    "level",
    "linger",
    "link",
    "link0",
    "link1",
    "link2",
    "listen",
    "local",
    "localtlk",
    "local_auth_chunks",
    "local_tsn",
    "loop",
    "loopback",
    "lowdelay",
    "lower_up",
    "mark",
    "master",
    "max",
    "maxburst",
    "maxdg",
    "maxseg",
    "max_attempts",
    "max_init_timeo",
    "max_instreams",
    "max_msg_size",
    "md5sig",
    "mem_end",
    "mem_start",
    "metricom",
    "mincost",
    "minttl",
    "min_rtt",
    "monitor",
    "more",
    "mptcp",
    "msfilter",
    "mss",
    "mtu",
    "mtu_discover",
    "multicast",
    "multicast_all",
    "multicast_hops",
    "multicast_if",
    "multicast_loop",
    "multicast_ttl",
    "name",
    "native",
    "netcontrol",
    "netns",
    "netrom",
    "nlen",
    "noarp",
    "nodelay",
    "nodefrag",
    "nogroup",
    "none",
    "noopt",
    "nopush",
    "nosignal",
    "notification",
    "notrailers",
    "not_bound",
    "not_found",
    "not_owner",
    "nqb",
    "num_general_errors",
    "num_ostreams",
    "num_threads",
    "num_unexpected_accepts",
    "num_unexpected_connects",
    "num_unexpected_reads",
    "num_unexpected_writes",
    "num_unknown_cmds",
    "nxtinfo",
    "oactive",
    "off",
    "ok",
    "on",
    "oob",
    "oobinline",
    "options",
    "origdstaddr",
    "other",
    "otherhost",
    "outbound_streams",
    "outgoing",
    "outgoing_ssn",
    "packet",
    "partial_delivery",
    "passcred",
    "path",
    "peek",
    "peek_off",
    "peer_addr_change",
    "peer_addr_params",
    "peer_auth_chunks",
    "peercred",
    "pktinfo",
    "pktoptions",
    "pkttype",
    "pointopoint",
    "policy",
    "port",
    "portrange",
    "portsel",
    "ppid",
    "ppp",
    "ppromisc",
    "precedence",
    "primary_addr",
    "prim_file",
    "prinfo",
    "priority",
    "private",
    "promisc",
    "pronet",
    "protocol",
    "pup",
    "raw",
    "rawip",
    "rcvbuf",
    "rcvbufforce",
    "rcvinfo",
    "rcvlowat",
    "rcvtimeo",
    "rcv_buf",
    "rcv_wnd",
    "rdm",
    "read_byte",
    "read_fails",
    "read_pkg",
    "read_tries",
    "read_waits",
    "recv",
    "recvdstaddr",
    "recverr",
    "recvfrom",
    "recvhoplimit",
    "recvif",
    "recvmmsg",
    "recvmsg",
    "recvopts",
    "recvorigdstaddr",
    "recvpktinfo",
    "recvtclass",
    "recvtos",
    "recvttl",
    "reliability",
    "remote_causes",
    "remote_error",
    "remote_tsn",
    "remove",
    "renaming",
    "reset_streams",
    "restart",
    "retopts",
    "reuseaddr",
    "reuseport",
    "rights",
    "rm",
    "router_alert",
    "routine",
    "rthdr",
    "rtoinfo",
    "rtt",
    "running",
    "rxq_ovfl",
    "scope_id",
    "sctp",
    "sctp_notification",
    "sec",
    "select",
    "select_failed",
    "select_sent",
    "send",
    "sender_dry",
    "sendfile",
    "sendfile_byte",
    "sendfile_deferred_close",
    "sendfile_fails",
    "sendfile_max",
    "sendfile_pkg",
    "sendfile_pkg_max",
    "sendfile_tries",
    "sendfile_waits",
    "sendmmsg",
    "sendmsg",
    "sendsrcaddr",
    "sendto",
    "sendv",
    "send_failed",
    "send_failed_event",
    "seq",
    "seqpacket",
    "setfib",
    "set_peer_primary_addr",
    "shutdown_ack_sent",
    "shutdown_comp",
    "shutdown_event",
    "shutdown_pending",
    "shutdown_received",
    "shutdown_sent",
    "sid",
    "simplex",
    "slave",
    "slen",
    "sndbuf",
    "sndbufforce",
    "sndinfo",
    "sndlowat",
    "sndrcv",
    "sndtimeo",
    "snd_wnd",
    "sockaddr",
    "socket",
    "socket_debug",
    "socket_tag",
    "socktype",
    "spec_dst",
    "ssn",
    "staticarp",
    "state",
    "status",
    "stf",
    "stream",
    "streams",
    "stream_change",
    "stream_reset",
    "syncnt",
    "syn_rcvd",
    "syn_retrans",
    "syn_sent",
    "tclass",
    "tcp",
    "throughput",
    "timestamp",
    "timestampns",
    "tos",
    "transparent",
    "timeout",
    "timeout_episodes",
    "timestamp_enabled",
    "time_to_live",
    "time_wait",
    "true",
    "trunc",
    "tsn",
    "ttl",
    "tunnel",
    "tunnel6",
    "txqlen",
    "type",
    "udp",
    "unblock_source",
    "undefined",
    "unicast_hops",
    "unknown",
    "unordered",
    "unspec",
    "up",
    "update_accept_context",
    "update_connect_context",
    "usec",
    "nsec",
    "user",
    "user_timeout",
    "use_ext_recvinfo",
    "use_min_mtu",
    "use_registry",
    "value",
    "voice_admit",
    "void",
    "v6only",
    "write_byte",
    "write_fails",
    "write_pkg",
    "write_tries",
    "write_waits",
    "x25ddn",
    "x25",
    "zero",
    "create_accept_socket",
    "eagain",
    "einval",
    "select_read",
    "select_write",
    "$socket",
    "$esock_name",
    "sockets",
];

// Port of erts/emulator/nifs/common/prim_socket_nif.c:18785-19201 (on_load), OTP-29.1.1.
extern "C" fn on_load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, info: Term) -> c_int {
    for name in LOAD_ATOMS {
        arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len());
    }
    let init = ErlNifResourceTypeInit::with_stop_and_down(
        Some(raw::esock_dtor),
        Some(raw::esock_stop),
        Some(raw::esock_down),
    );
    let kind = arinsal_nif::enif_open_resource_type_x(
        env,
        c"sockets".as_ptr(),
        &init,
        ERL_NIF_RT_CREATE,
        std::ptr::null_mut(),
    );
    SOCKET_RESOURCE_TYPE.store(kind, Ordering::Release);
    raw::put_priv(priv_data, std::ptr::null_mut());
    if let Ok(info) = to_owned(info) {
        super::load_info(&info);
    }
    i32::from(kind.is_null())
}

extern "C" fn nif_info(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_info")
}
extern "C" fn nif_supports(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_supports")
}
extern "C" fn nif_command(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_command")
}
extern "C" fn nif_open(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_open")
}
extern "C" fn nif_bind(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_bind")
}
extern "C" fn nif_connect(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_connect")
}
extern "C" fn nif_listen(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_listen")
}
extern "C" fn nif_accept(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_accept")
}
extern "C" fn nif_peeloff(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_peeloff")
}
extern "C" fn nif_send(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_send")
}
extern "C" fn nif_sendto(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_sendto")
}
extern "C" fn nif_sendmsg(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_sendmsg")
}
extern "C" fn nif_sendmmsg(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_sendmmsg")
}
extern "C" fn nif_sendv(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_sendv")
}
extern "C" fn nif_sendfile(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let mark = super::created_mark();
    let args = raw::args(argc, argv);
    let result = match decode(args) {
        Ok(mut owned) => {
            if owned.len() == 5
                && let Some(fd) = arinsal_nif_file::handle_fd(args[4])
            {
                owned[4] = O::Int(fd.into());
            }
            finish(env, dispatch(env, "nif_sendfile", &owned))
        }
        Err(_) => arinsal_nif::enif_make_badarg(env),
    };
    super::release_created(mark);
    result
}
extern "C" fn nif_recv(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_recv")
}
extern "C" fn nif_recvfrom(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_recvfrom")
}
extern "C" fn nif_recvmsg(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_recvmsg")
}
extern "C" fn nif_recvmmsg(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_recvmmsg")
}
extern "C" fn nif_close(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_close")
}
extern "C" fn nif_shutdown(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_shutdown")
}
extern "C" fn nif_setopt(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_setopt")
}
extern "C" fn nif_getopt(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_getopt")
}
extern "C" fn nif_sockname(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_sockname")
}
extern "C" fn nif_socknames(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_socknames")
}
extern "C" fn nif_peername(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_peername")
}
extern "C" fn nif_peernames(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_peernames")
}
extern "C" fn nif_ioctl(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_ioctl")
}
extern "C" fn nif_cancel(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_cancel")
}
extern "C" fn nif_finalize_close(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, "nif_finalize_close")
}

fn call(env: *mut ErlNifEnv, argc: c_int, argv: *const Term, name: &str) -> Term {
    let mark = super::created_mark();
    let result = match decode(raw::args(argc, argv)) {
        Ok(owned) => finish(env, dispatch(env, name, &owned)),
        Err(_) => arinsal_nif::enif_make_badarg(env),
    };
    super::release_created(mark);
    result
}

fn decode(args: &[Term]) -> Result<Vec<O>, Fail> {
    args.iter()
        .map(|arg| to_owned(*arg).map_err(|_| Fail::Badarg))
        .collect()
}

fn finish(env: *mut ErlNifEnv, outcome: Result<O, Fail>) -> Term {
    match outcome {
        Ok(value) => make(env, &value),
        Err(Fail::Badarg) => arinsal_nif::enif_make_badarg(env),
        Err(Fail::Raise(reason)) => {
            let reason = make(env, &reason);
            arinsal_nif::enif_raise_exception(env, reason)
        }
    }
}

pub(super) fn make(env: *mut ErlNifEnv, value: &O) -> Term {
    match value {
        O::Atom(name) => arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len()),
        O::Int(n) => arinsal_nif::enif_make_int64(env, *n),
        O::BigInt(_) => copy_owned(env, value),
        O::Float(f) => arinsal_nif::enif_make_double(env, *f),
        O::Binary(bytes) => {
            raw::make_binary(env, bytes).unwrap_or_else(|| arinsal_nif::enif_make_badarg(env))
        }
        O::Tuple(items) => {
            let items: Vec<Term> = items.iter().map(|item| make(env, item)).collect();
            arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), items.len() as u32)
        }
        O::Nil => Term::NIL,
        O::List { elems, tail } if **tail == O::Nil => {
            let items: Vec<Term> = elems.iter().map(|item| make(env, item)).collect();
            arinsal_nif::enif_make_list_from_array(env, items.as_ptr(), items.len() as u32)
        }
        O::Map(entries) => {
            let keys: Vec<Term> = entries.iter().map(|(key, _)| make(env, key)).collect();
            let vals: Vec<Term> = entries.iter().map(|(_, value)| make(env, value)).collect();
            let mut out = Term::NIL;
            if arinsal_nif::enif_make_map_from_arrays(
                env,
                keys.as_ptr(),
                vals.as_ptr(),
                keys.len(),
                &mut out,
            ) == 0
            {
                return arinsal_nif::enif_make_badarg(env);
            }
            out
        }
        _ => copy_owned(env, value),
    }
}

fn copy_owned(env: *mut ErlNifEnv, value: &O) -> Term {
    let mut heap = ProcessHeap::with_words(1024);
    match from_owned(value, &mut heap) {
        Ok(term) => arinsal_nif::enif_make_copy(env, term),
        Err(_) => arinsal_nif::enif_make_badarg(env),
    }
}
