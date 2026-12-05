//! The socket option tables `optLevelSocket`, `optLevelIP`, `optLevelIPV6`, `optLevelTCP`,
//! `optLevelUDP` and `optLevels`, as `initOpts` leaves them: each table sorted on the option
//! number and `optLevels` on the level number, so `lookupOpt` can binary search them. The
//! entries are those the C tables compile to under each OS's `#ifdef`s (Linux: checked
//! against the preprocessed C tables; both: checked against `prim_socket` `supports`).
// Port of erts/emulator/nifs/common/prim_socket_nif.c (optLevelSocket, optLevelIP,
// optLevelIPV6, optLevelTCP, optLevelUDP, optLevels, initOpts), OTP-29.1.1.

use super::A;
use super::options::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    /// `optLevelSocket` after `initOpts`.
    pub(super) static OPT_LEVEL_SOCKET: [ESockOpt; 38] = [
        ESockOpt::new(0, None, None, A::acceptfilter),
        ESockOpt::new(0, None, None, A::busy_poll),
        ESockOpt::new(0, None, None, A::bsp_state),
        ESockOpt::new(0, None, None, A::busy_poll),
        ESockOpt::new(0, None, None, A::error),
        ESockOpt::new(0, None, None, A::exclusiveaddruse),
        ESockOpt::new(0, None, None, A::mark),
        ESockOpt::new(0, None, None, A::maxdg),
        ESockOpt::new(0, None, None, A::max_msg_size),
        ESockOpt::new(0, None, None, A::peercred),
        ESockOpt::new(0, None, None, A::rcvbufforce),
        ESockOpt::new(0, None, None, A::rcvtimeo),
        ESockOpt::new(0, None, None, A::rxq_ovfl),
        ESockOpt::new(0, None, None, A::setfib),
        ESockOpt::new(0, None, None, A::sndbufforce),
        ESockOpt::new(0, None, None, A::sndtimeo),
        ESockOpt::new(
            1,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::debug,
        ),
        ESockOpt::new(
            2,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::reuseaddr,
        ),
        ESockOpt::new(3, None, Some(esock_getopt_sock_type), A::r#type),
        ESockOpt::new(
            5,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::dontroute,
        ),
        ESockOpt::new(
            6,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::broadcast,
        ),
        ESockOpt::new(
            7,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::sndbuf,
        ),
        ESockOpt::new(
            8,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::rcvbuf,
        ),
        ESockOpt::new(
            9,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::keepalive,
        ),
        ESockOpt::new(
            10,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::oobinline,
        ),
        ESockOpt::new(
            12,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::priority,
        ),
        ESockOpt::new(
            13,
            Some(esock_setopt_linger),
            Some(esock_getopt_linger),
            A::linger,
        ),
        ESockOpt::new(
            15,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::reuseport,
        ),
        ESockOpt::new(
            16,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::passcred,
        ),
        ESockOpt::new(
            18,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::rcvlowat,
        ),
        ESockOpt::new(
            19,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::sndlowat,
        ),
        ESockOpt::new(
            25,
            Some(esock_setopt_so_bindtodevice),
            Some(esock_getopt_so_bindtodevice),
            A::bindtodevice,
        ),
        ESockOpt::new(
            29,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::timestamp,
        ),
        ESockOpt::new(
            30,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::acceptconn,
        ),
        ESockOpt::new(
            35,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::timestampns,
        ),
        ESockOpt::new(38, None, Some(esock_getopt_sock_protocol), A::protocol),
        ESockOpt::new(39, None, Some(esock_getopt_sock_domain), A::domain),
        ESockOpt::new(
            42,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::peek_off,
        ),
    ];
    /// `optLevelIP` after `initOpts`.
    pub(super) static OPT_LEVEL_IP: [ESockOpt; 34] = [
        ESockOpt::new(0, None, None, A::dontfrag),
        ESockOpt::new(0, None, None, A::options),
        ESockOpt::new(0, None, None, A::recvdstaddr),
        ESockOpt::new(0, None, None, A::recvif),
        ESockOpt::new(0, None, None, A::sendsrcaddr),
        ESockOpt::new(1, Some(esock_setopt_tos), Some(esock_getopt_tos), A::tos),
        ESockOpt::new(
            2,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::ttl,
        ),
        ESockOpt::new(
            3,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::hdrincl,
        ),
        ESockOpt::new(
            5,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::router_alert,
        ),
        ESockOpt::new(
            6,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvopts,
        ),
        ESockOpt::new(
            7,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::retopts,
        ),
        ESockOpt::new(
            8,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::pktinfo,
        ),
        ESockOpt::new(9, None, Some(esock_getopt_pktoptions), A::pktoptions),
        ESockOpt::new(
            10,
            Some(esock_setopt_ip_mtu_discover),
            Some(esock_getopt_ip_mtu_discover),
            A::mtu_discover,
        ),
        ESockOpt::new(
            11,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recverr,
        ),
        ESockOpt::new(
            12,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvttl,
        ),
        ESockOpt::new(
            13,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvtos,
        ),
        ESockOpt::new(14, None, Some(esock_getopt_int_opt), A::mtu),
        ESockOpt::new(
            15,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::freebind,
        ),
        ESockOpt::new(
            19,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::transparent,
        ),
        ESockOpt::new(
            20,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvorigdstaddr,
        ),
        ESockOpt::new(
            21,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::minttl,
        ),
        ESockOpt::new(
            22,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::nodefrag,
        ),
        ESockOpt::new(
            32,
            Some(esock_setopt_multicast_if),
            Some(esock_getopt_multicast_if),
            A::multicast_if,
        ),
        ESockOpt::new(
            33,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::multicast_ttl,
        ),
        ESockOpt::new(
            34,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::multicast_loop,
        ),
        ESockOpt::new(
            35,
            Some(esock_setopt_in_update_membership),
            None,
            A::add_membership,
        ),
        ESockOpt::new(
            36,
            Some(esock_setopt_in_update_membership),
            None,
            A::drop_membership,
        ),
        ESockOpt::new(
            37,
            Some(esock_setopt_in_update_source),
            None,
            A::unblock_source,
        ),
        ESockOpt::new(
            38,
            Some(esock_setopt_in_update_source),
            None,
            A::block_source,
        ),
        ESockOpt::new(
            39,
            Some(esock_setopt_in_update_source),
            None,
            A::add_source_membership,
        ),
        ESockOpt::new(
            40,
            Some(esock_setopt_in_update_source),
            None,
            A::drop_source_membership,
        ),
        ESockOpt::new(41, Some(esock_setopt_msfilter), None, A::msfilter),
        ESockOpt::new(
            49,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::multicast_all,
        ),
    ];
    /// `optLevelIPV6` after `initOpts`.
    pub(super) static OPT_LEVEL_IPV6: [ESockOpt; 33] = [
        ESockOpt::new(0, None, None, A::auth_level),
        ESockOpt::new(0, None, None, A::checksum),
        ESockOpt::new(0, None, None, A::esp_network_level),
        ESockOpt::new(0, None, None, A::esp_trans_level),
        ESockOpt::new(0, None, None, A::faith),
        ESockOpt::new(0, None, None, A::ipcomp_level),
        ESockOpt::new(0, None, None, A::join_group),
        ESockOpt::new(0, None, None, A::leave_group),
        ESockOpt::new(0, None, None, A::portrange),
        ESockOpt::new(0, None, None, A::pktoptions),
        ESockOpt::new(0, None, None, A::use_min_mtu),
        ESockOpt::new(1, Some(esock_setopt_addrform), None, A::addrform),
        ESockOpt::new(
            10,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::authhdr,
        ),
        ESockOpt::new(
            11,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::flowinfo,
        ),
        ESockOpt::new(
            16,
            Some(esock_setopt_hops),
            Some(esock_getopt_int_opt),
            A::unicast_hops,
        ),
        ESockOpt::new(
            17,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::multicast_if,
        ),
        ESockOpt::new(
            18,
            Some(esock_setopt_hops),
            Some(esock_getopt_int_opt),
            A::multicast_hops,
        ),
        ESockOpt::new(
            19,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::multicast_loop,
        ),
        ESockOpt::new(
            20,
            Some(esock_setopt_in6_update_membership),
            None,
            A::add_membership,
        ),
        ESockOpt::new(
            21,
            Some(esock_setopt_in6_update_membership),
            None,
            A::drop_membership,
        ),
        ESockOpt::new(
            22,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::router_alert,
        ),
        ESockOpt::new(
            23,
            Some(esock_setopt_ipv6_mtu_discover),
            Some(esock_getopt_ipv6_mtu_discover),
            A::mtu_discover,
        ),
        ESockOpt::new(
            24,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::mtu,
        ),
        ESockOpt::new(
            25,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recverr,
        ),
        ESockOpt::new(
            26,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::v6only,
        ),
        ESockOpt::new(
            49,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvpktinfo,
        ),
        ESockOpt::new(
            51,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvhoplimit,
        ),
        ESockOpt::new(
            52,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::hoplimit,
        ),
        ESockOpt::new(
            54,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::hopopts,
        ),
        ESockOpt::new(
            57,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::rthdr,
        ),
        ESockOpt::new(
            59,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::dstopts,
        ),
        ESockOpt::new(
            66,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvtclass,
        ),
        ESockOpt::new(
            67,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::tclass,
        ),
    ];
    /// `optLevelTCP` after `initOpts`.
    pub(super) static OPT_LEVEL_TCP: [ESockOpt; 13] = [
        ESockOpt::new(0, None, None, A::info),
        ESockOpt::new(0, None, None, A::md5sig),
        ESockOpt::new(0, None, None, A::noopt),
        ESockOpt::new(0, None, None, A::nopush),
        ESockOpt::new(0, None, None, A::syncnt),
        ESockOpt::new(
            1,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::nodelay,
        ),
        ESockOpt::new(
            2,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::maxseg,
        ),
        ESockOpt::new(
            3,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::cork,
        ),
        ESockOpt::new(
            4,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::keepidle,
        ),
        ESockOpt::new(
            5,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::keepintvl,
        ),
        ESockOpt::new(
            6,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::keepcnt,
        ),
        ESockOpt::new(
            13,
            Some(esock_setopt_tcp_congestion),
            Some(esock_getopt_tcp_congestion),
            A::congestion,
        ),
        ESockOpt::new(
            18,
            Some(esock_setopt_uint_opt),
            Some(esock_getopt_uint_opt),
            A::user_timeout,
        ),
    ];
    /// `optLevelUDP` after `initOpts`.
    pub(super) static OPT_LEVEL_UDP: [ESockOpt; 1] = [ESockOpt::new(
        1,
        Some(esock_setopt_bool_opt),
        Some(esock_getopt_bool_opt),
        A::cork,
    )];
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    /// `optLevelSocket` after `initOpts`.
    pub(super) static OPT_LEVEL_SOCKET: [ESockOpt; 38] = [
        ESockOpt::new(0, None, None, A::acceptfilter),
        ESockOpt::new(0, None, None, A::busy_poll),
        ESockOpt::new(0, None, None, A::bsp_state),
        ESockOpt::new(0, None, None, A::busy_poll),
        ESockOpt::new(0, None, None, A::domain),
        ESockOpt::new(0, None, None, A::error),
        ESockOpt::new(0, None, None, A::exclusiveaddruse),
        ESockOpt::new(0, None, None, A::mark),
        ESockOpt::new(0, None, None, A::maxdg),
        ESockOpt::new(0, None, None, A::max_msg_size),
        ESockOpt::new(0, None, None, A::passcred),
        ESockOpt::new(0, None, None, A::peek_off),
        ESockOpt::new(0, None, None, A::peercred),
        ESockOpt::new(0, None, None, A::priority),
        ESockOpt::new(0, None, None, A::protocol),
        ESockOpt::new(0, None, None, A::rcvbufforce),
        ESockOpt::new(0, None, None, A::rcvtimeo),
        ESockOpt::new(0, None, None, A::rxq_ovfl),
        ESockOpt::new(0, None, None, A::setfib),
        ESockOpt::new(0, None, None, A::sndbufforce),
        ESockOpt::new(0, None, None, A::sndtimeo),
        ESockOpt::new(0, None, None, A::timestampns),
        ESockOpt::new(
            1,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::debug,
        ),
        ESockOpt::new(
            2,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::acceptconn,
        ),
        ESockOpt::new(
            4,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::reuseaddr,
        ),
        ESockOpt::new(
            8,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::keepalive,
        ),
        ESockOpt::new(
            16,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::dontroute,
        ),
        ESockOpt::new(
            32,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::broadcast,
        ),
        ESockOpt::new(
            128,
            Some(esock_setopt_linger),
            Some(esock_getopt_linger),
            A::linger,
        ),
        ESockOpt::new(
            256,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::oobinline,
        ),
        ESockOpt::new(
            512,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::reuseport,
        ),
        ESockOpt::new(
            1024,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::timestamp,
        ),
        ESockOpt::new(
            4097,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::sndbuf,
        ),
        ESockOpt::new(
            4098,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::rcvbuf,
        ),
        ESockOpt::new(
            4099,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::sndlowat,
        ),
        ESockOpt::new(
            4100,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::rcvlowat,
        ),
        ESockOpt::new(4104, None, Some(esock_getopt_sock_type), A::r#type),
        ESockOpt::new(
            4404,
            Some(esock_setopt_so_bindtodevice),
            Some(esock_getopt_so_bindtodevice),
            A::bindtodevice,
        ),
    ];
    /// `optLevelIP` after `initOpts`.
    pub(super) static OPT_LEVEL_IP: [ESockOpt; 34] = [
        ESockOpt::new(0, None, None, A::dontfrag),
        ESockOpt::new(0, None, None, A::freebind),
        ESockOpt::new(0, None, None, A::minttl),
        ESockOpt::new(0, None, None, A::msfilter),
        ESockOpt::new(0, None, None, A::mtu),
        ESockOpt::new(0, None, None, A::mtu_discover),
        ESockOpt::new(0, None, None, A::multicast_all),
        ESockOpt::new(0, None, None, A::nodefrag),
        ESockOpt::new(0, None, None, A::options),
        ESockOpt::new(0, None, None, A::pktoptions),
        ESockOpt::new(0, None, None, A::recverr),
        ESockOpt::new(0, None, None, A::recvorigdstaddr),
        ESockOpt::new(0, None, None, A::router_alert),
        ESockOpt::new(0, None, None, A::sendsrcaddr),
        ESockOpt::new(0, None, None, A::transparent),
        ESockOpt::new(
            2,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::hdrincl,
        ),
        ESockOpt::new(3, Some(esock_setopt_tos), Some(esock_getopt_tos), A::tos),
        ESockOpt::new(
            4,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::ttl,
        ),
        ESockOpt::new(
            5,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvopts,
        ),
        ESockOpt::new(
            7,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvdstaddr,
        ),
        ESockOpt::new(
            8,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::retopts,
        ),
        ESockOpt::new(
            9,
            Some(esock_setopt_multicast_if),
            Some(esock_getopt_multicast_if),
            A::multicast_if,
        ),
        ESockOpt::new(
            10,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::multicast_ttl,
        ),
        ESockOpt::new(
            11,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::multicast_loop,
        ),
        ESockOpt::new(
            12,
            Some(esock_setopt_in_update_membership),
            None,
            A::add_membership,
        ),
        ESockOpt::new(
            13,
            Some(esock_setopt_in_update_membership),
            None,
            A::drop_membership,
        ),
        ESockOpt::new(
            20,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvif,
        ),
        ESockOpt::new(
            24,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvttl,
        ),
        ESockOpt::new(
            26,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::pktinfo,
        ),
        ESockOpt::new(
            27,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvtos,
        ),
        ESockOpt::new(
            70,
            Some(esock_setopt_in_update_source),
            None,
            A::add_source_membership,
        ),
        ESockOpt::new(
            71,
            Some(esock_setopt_in_update_source),
            None,
            A::drop_source_membership,
        ),
        ESockOpt::new(
            72,
            Some(esock_setopt_in_update_source),
            None,
            A::block_source,
        ),
        ESockOpt::new(
            73,
            Some(esock_setopt_in_update_source),
            None,
            A::unblock_source,
        ),
    ];
    /// `optLevelIPV6` after `initOpts`.
    pub(super) static OPT_LEVEL_IPV6: [ESockOpt; 33] = [
        ESockOpt::new(0, None, None, A::addrform),
        ESockOpt::new(0, None, None, A::add_membership),
        ESockOpt::new(0, None, None, A::authhdr),
        ESockOpt::new(0, None, None, A::auth_level),
        ESockOpt::new(0, None, None, A::checksum),
        ESockOpt::new(0, None, None, A::drop_membership),
        ESockOpt::new(0, None, None, A::dstopts),
        ESockOpt::new(0, None, None, A::esp_network_level),
        ESockOpt::new(0, None, None, A::esp_trans_level),
        ESockOpt::new(0, None, None, A::faith),
        ESockOpt::new(0, None, None, A::flowinfo),
        ESockOpt::new(0, None, None, A::hoplimit),
        ESockOpt::new(0, None, None, A::hopopts),
        ESockOpt::new(0, None, None, A::ipcomp_level),
        ESockOpt::new(0, None, None, A::join_group),
        ESockOpt::new(0, None, None, A::leave_group),
        ESockOpt::new(0, None, None, A::mtu),
        ESockOpt::new(0, None, None, A::mtu_discover),
        ESockOpt::new(0, None, None, A::portrange),
        ESockOpt::new(0, None, None, A::pktoptions),
        ESockOpt::new(0, None, None, A::recverr),
        ESockOpt::new(0, None, None, A::recvhoplimit),
        ESockOpt::new(0, None, None, A::recvpktinfo),
        ESockOpt::new(0, None, None, A::router_alert),
        ESockOpt::new(0, None, None, A::rthdr),
        ESockOpt::new(0, None, None, A::use_min_mtu),
        ESockOpt::new(
            4,
            Some(esock_setopt_hops),
            Some(esock_getopt_int_opt),
            A::unicast_hops,
        ),
        ESockOpt::new(
            9,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::multicast_if,
        ),
        ESockOpt::new(
            10,
            Some(esock_setopt_hops),
            Some(esock_getopt_int_opt),
            A::multicast_hops,
        ),
        ESockOpt::new(
            11,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::multicast_loop,
        ),
        ESockOpt::new(
            27,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::v6only,
        ),
        ESockOpt::new(
            35,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::recvtclass,
        ),
        ESockOpt::new(
            36,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::tclass,
        ),
    ];
    /// `optLevelTCP` after `initOpts`.
    pub(super) static OPT_LEVEL_TCP: [ESockOpt; 13] = [
        ESockOpt::new(0, None, None, A::congestion),
        ESockOpt::new(0, None, None, A::cork),
        ESockOpt::new(0, None, None, A::info),
        ESockOpt::new(0, None, None, A::keepidle),
        ESockOpt::new(0, None, None, A::md5sig),
        ESockOpt::new(0, None, None, A::noopt),
        ESockOpt::new(0, None, None, A::syncnt),
        ESockOpt::new(0, None, None, A::user_timeout),
        ESockOpt::new(
            1,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::nodelay,
        ),
        ESockOpt::new(
            2,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::maxseg,
        ),
        ESockOpt::new(
            4,
            Some(esock_setopt_bool_opt),
            Some(esock_getopt_bool_opt),
            A::nopush,
        ),
        ESockOpt::new(
            257,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::keepintvl,
        ),
        ESockOpt::new(
            258,
            Some(esock_setopt_int_opt),
            Some(esock_getopt_int_opt),
            A::keepcnt,
        ),
    ];
    /// `optLevelUDP` after `initOpts`.
    pub(super) static OPT_LEVEL_UDP: [ESockOpt; 1] = [ESockOpt::new(0, None, None, A::cork)];
}

#[cfg(target_os = "linux")]
use linux::*;
#[cfg(target_os = "macos")]
use macos::*;

/// `optLevels` after `initOpts`: sorted on the level number.
pub(super) static OPT_LEVELS: [ESockOptLevel; 5] = {
    let mut levels = [
        ESockOptLevel::new(libc::SOL_SOCKET, &OPT_LEVEL_SOCKET, A::socket),
        ESockOptLevel::new(libc::IPPROTO_IP, &OPT_LEVEL_IP, A::ip),
        ESockOptLevel::new(libc::IPPROTO_IPV6, &OPT_LEVEL_IPV6, A::ipv6),
        ESockOptLevel::new(libc::IPPROTO_UDP, &OPT_LEVEL_UDP, A::udp),
        ESockOptLevel::new(libc::IPPROTO_TCP, &OPT_LEVEL_TCP, A::tcp),
    ];
    // ESOCK_SORT_TABLE(optLevels, cmpESockOptLevel)
    let mut i = 1;
    while i < levels.len() {
        let mut j = i;
        while j > 0 && levels[j - 1].level > levels[j].level {
            levels.swap(j - 1, j);
            j -= 1;
        }
        i += 1;
    }
    levels
};
