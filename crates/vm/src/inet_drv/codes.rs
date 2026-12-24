//! The numeric codes of the inet driver protocol: `INET_REQ_*`, `INET_OPT_*`, address
//! families, descriptor states, flag bits and the other constants of `inet_int.hrl` and
//! `inet_drv.c`.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (INET_REQ_*, INET_OPT_*, INET_STATE_*),
//! OTP-29.1.1.

use arinsal_term::Term;

// Port of inet_drv.c ERTS_INET_DRV_CONTROL_MAGIC_NUMBER, OTP-29.1.1.
// g_inet_udp
pub(crate) const MAGIC: i64 = 0x03f1_a300;
pub(crate) const INFINITY: u32 = 0xffff_ffff;
pub(super) const TCP_MAX_PACKET: i32 = 0x400_0000;

// Port of erts/emulator/drivers/common/inet_drv.c:853-866 (tcp_add_flags bits), OTP-29.1.1.
/// Send through the delayed-send timer.
pub(super) const TCP_ADDF_DELAY_SEND: i32 = 1;
/// Close sent (active mode only).
pub(super) const TCP_ADDF_CLOSE_SENT: i32 = 2;
/// If receive fails, report `{error, closed}` (passive mode).
pub(super) const TCP_ADDF_DELAYED_CLOSE_RECV: i32 = 4;
/// If send fails, report `{error, closed}` (passive mode).
pub(super) const TCP_ADDF_DELAYED_CLOSE_SEND: i32 = 8;
/// An ECONNRESET error occurred on send or shutdown.
pub(super) const TCP_ADDF_DELAYED_ECONNRESET: i32 = 128;
/// Call shutdown(sock, SHUT_WR) when the queue empties.
pub(super) const TCP_ADDF_PENDING_SHUT_WR: i32 = 16;
/// Call shutdown(sock, SHUT_RDWR) when the queue empties.
pub(super) const TCP_ADDF_PENDING_SHUT_RDWR: i32 = 32;
pub(super) const TCP_ADDF_PENDING_SHUTDOWN: i32 =
    TCP_ADDF_PENDING_SHUT_WR | TCP_ADDF_PENDING_SHUT_RDWR;
/// Tell the user about an incoming RST.
pub(super) const TCP_ADDF_SHOW_ECONNRESET: i32 = 64;
/// A shutdown(sock, SHUT_WR) or SHUT_RDWR was made.
pub(super) const TCP_ADDF_SHUTDOWN_WR_DONE: i32 = 256;
/// Discard driver queue on port close.
pub(super) const TCP_ADDF_LINGER_ZERO: i32 = 512;
/// Send from the descriptor's duplicated file instead of the port output queue.
pub(super) const TCP_ADDF_SENDFILE: i32 = 1024;
/// Don't read ahead in packet modes.
pub(super) const TCP_ADDF_NO_READ_AHEAD: i32 = 2048;

pub(super) const AM_UNDEFINED: Term = Term::atom(arinsal_term::atoms::UNDEFINED);
// Port of erts/emulator/drivers/common/inet_drv.c:1062-1067, OTP-29.1.1.
pub(super) const INET_HIGH_WATERMARK: i32 = 1024 * 8;
pub(super) const INET_LOW_WATERMARK: i32 = 1024 * 4;
pub(super) const INET_INFINITY: i32 = -1;
pub(super) const INET_HIGH_MSGQ_WATERMARK: usize = 1024 * 8;
pub(super) const INET_LOW_MSGQ_WATERMARK: usize = 1024 * 4;

pub(crate) const REQ_OPEN: i64 = 1;
pub(crate) const REQ_CLOSE: i64 = 2;
pub(crate) const REQ_CONNECT: i64 = 3;
pub(super) const REQ_PEER: i64 = 4;
pub(super) const REQ_NAME: i64 = 5;
pub(super) const REQ_BIND: i64 = 6;
pub(super) const REQ_SETOPTS: i64 = 7;
pub(super) const REQ_GETOPTS: i64 = 8;
pub(super) const REQ_GETSTAT: i64 = 11;
pub(crate) const REQ_FDOPEN: i64 = 13;
pub(super) const REQ_GETFD: i64 = 14;
pub(super) const REQ_GETTYPE: i64 = 15;
pub(super) const REQ_GETSTATUS: i64 = 16;
pub(super) const REQ_GETIFLIST: i64 = 21;
pub(super) const REQ_IFGET: i64 = 22;
pub(super) const REQ_SUBSCRIBE: i64 = 24;
pub(super) const REQ_GETSERVBYNAME: i64 = 17;
pub(super) const REQ_GETSERVBYPORT: i64 = 18;
pub(super) const REQ_GETIFADDRS: i64 = 25;
pub(super) const REQ_ACCEPT: i64 = 26;
pub(crate) const REQ_LISTEN: i64 = 27;
pub(super) const TCP_REQ_RECV: i64 = 42;
pub(super) const TCP_REQ_UNRECV: i64 = 43;
pub(super) const TCP_REQ_SHUTDOWN: i64 = 44;
pub(super) const TCP_REQ_SENDFILE: i64 = 45;

// Port of erts/emulator/drivers/common/inet_drv.c:766-775 (INET_TYPE_*, INET_PROTO_*),
// OTP-29.1.1.
pub(crate) const INET_TYPE_STREAM: u8 = 1;
pub(crate) const INET_TYPE_DGRAM: u8 = 2;
pub(crate) const INET_PROTO_DEFAULT: u8 = 0;
pub(super) const INET_PROTO_TCP: u8 = 1;
pub(crate) const INET_PROTO_UDP: u8 = 2;
#[cfg(target_os = "linux")]
pub(super) const INET_PROTO_MPTCP: u8 = 4;
pub(crate) const AF_INET_CODE: u8 = 1;
pub(crate) const AF_INET6_CODE: u8 = 2;
pub(super) const AF_ANY: u8 = 3;
pub(super) const AF_LOOPBACK: u8 = 4;
pub(crate) const AF_LOCAL_CODE: u8 = 5;

// Port of inet_drv.c:874 (INET_OPT_* / INET_LOPT_* / TCP_OPT_*), OTP-29.1.1.
pub(super) const OPT_REUSEADDR: u8 = 0;
pub(super) const OPT_KEEPALIVE: u8 = 1;
pub(super) const OPT_DONTROUTE: u8 = 2;
pub(super) const OPT_LINGER: u8 = 3;
pub(super) const OPT_BROADCAST: u8 = 4;
pub(super) const OPT_OOBINLINE: u8 = 5;
pub(super) const OPT_SNDBUF: u8 = 6;
pub(super) const OPT_RCVBUF: u8 = 7;
pub(super) const OPT_PRIORITY: u8 = 8;
pub(crate) const OPT_TOS: u8 = 9;
pub(super) const OPT_NODELAY: u8 = 10;
pub(super) const OPT_MULTICAST_IF: u8 = 11;
pub(super) const OPT_MULTICAST_TTL: u8 = 12;
pub(super) const OPT_MULTICAST_LOOP: u8 = 13;
pub(super) const OPT_ADD_MEMBERSHIP: u8 = 14;
pub(super) const OPT_DROP_MEMBERSHIP: u8 = 15;
pub(super) const OPT_V6ONLY: u8 = 16;
pub(super) const OPT_REUSEPORT: u8 = 17;
pub(super) const OPT_REUSEPORT_LB: u8 = 18;
pub(super) const OPT_EXCLUSIVEADDRUSE: u8 = 19;
pub(super) const OPT_NON_BLOCK_SEND: u8 = 50;
pub(super) const OPT_BUFFER: u8 = 20;
pub(super) const OPT_HEADER: u8 = 21;
pub(super) const OPT_ACTIVE: u8 = 22;
pub(super) const OPT_PACKET: u8 = 23;
pub(super) const OPT_MODE: u8 = 24;
pub(super) const OPT_DELIVER: u8 = 25;
pub(super) const OPT_EXIT: u8 = 26;
pub(super) const OPT_HIGH: u8 = 27;
pub(super) const OPT_LOW: u8 = 28;
pub(super) const OPT_SEND_TIMEOUT: u8 = 30;
pub(super) const OPT_DELAY_SEND: u8 = 31;
pub(super) const OPT_PACKET_SIZE: u8 = 32;
pub(super) const OPT_READ_PACKETS: u8 = 33;
pub(super) const OPT_RAW: u8 = 34;
pub(super) const OPT_SEND_TIMEOUT_CLOSE: u8 = 35;
pub(super) const OPT_MSGQ_HIGH: u8 = 36;
pub(super) const OPT_MSGQ_LOW: u8 = 37;
// HAVE_SETNS: Linux OTP 29.1.1 defines it, Darwin does not.
#[cfg(target_os = "linux")]
pub(super) const OPT_NETNS: u8 = 38;
pub(super) const OPT_SHOW_ECONNRESET: u8 = 39;
pub(super) const OPT_LINE: u8 = 40;
pub(crate) const OPT_TCLASS: u8 = 41;
#[cfg(have_so_bindtodevice)]
pub(super) const OPT_BIND_TO_DEVICE: u8 = 42;
pub(super) const OPT_RECVTOS: u8 = 43;
pub(super) const OPT_RECVTCLASS: u8 = 44;
pub(super) const OPT_PKTOPTIONS: u8 = 45;
pub(crate) const OPT_TTL: u8 = 46;
pub(super) const OPT_RECVTTL: u8 = 47;
pub(super) const OPT_NOPUSH: u8 = 48;
pub(super) const OPT_READ_AHEAD: u8 = 49;
#[cfg(target_os = "linux")]
pub(super) const OPT_KEEPCNT: u8 = 51;
#[cfg(target_os = "linux")]
pub(super) const OPT_KEEPIDLE: u8 = 52;
#[cfg(target_os = "linux")]
pub(super) const OPT_KEEPINTVL: u8 = 53;
#[cfg(target_os = "linux")]
pub(super) const OPT_USER_TIMEOUT: u8 = 54;
pub(super) const OPT_DEBUG: u8 = 99;

// Port of erts/emulator/drivers/common/inet_drv.c:951-958 (INET_IFOPT_*) and :973-983
// (INET_IFF_*), OTP-29.1.1.
pub(super) const INET_IFOPT_ADDR: u8 = 1;
pub(super) const INET_IFOPT_BROADADDR: u8 = 2;
pub(super) const INET_IFOPT_DSTADDR: u8 = 3;
pub(super) const INET_IFOPT_MTU: u8 = 4;
pub(super) const INET_IFOPT_NETMASK: u8 = 5;
pub(super) const INET_IFOPT_FLAGS: u8 = 6;
pub(super) const INET_IFOPT_HWADDR: u8 = 7;

pub(super) const INET_IFF_UP: i32 = 0x0001;
pub(super) const INET_IFF_BROADCAST: i32 = 0x0002;
pub(super) const INET_IFF_LOOPBACK: i32 = 0x0004;
pub(super) const INET_IFF_POINTTOPOINT: i32 = 0x0008;
pub(super) const INET_IFF_RUNNING: i32 = 0x0010;
pub(super) const INET_IFF_MULTICAST: i32 = 0x0020;
pub(super) const INET_IFF_DOWN: i32 = 0x0100;
pub(super) const INET_IFF_NBROADCAST: i32 = 0x0200;
pub(super) const INET_IFF_NPOINTTOPOINT: i32 = 0x0800;

pub(super) const DELIVER_PORT: i32 = 0;
pub(super) const MAX_OPT_BUFFER: usize = 64 * 1024;

// Port of erts/emulator/drivers/common/inet_drv.c:792-800 (INET_F_*) and :1026-1044
// (INET_STATE_*, IS_OPEN, IS_CONNECTED, IS_CONNECTING, IS_BUSY), OTP-29.1.1.
pub(super) const INET_F_OPEN: u32 = 0x0001;
pub(crate) const INET_F_ACTIVE: u32 = 0x0004;
const INET_F_LISTEN: u32 = 0x0008;
pub(super) const INET_F_CON: u32 = 0x0010;
const INET_F_ACC: u32 = 0x0020;
pub(super) const INET_F_BUSY: u32 = 0x0080;
/// Multiple clients for one descriptor, i.e. multi-accept.
pub(super) const INET_F_MULTI_CLIENT: u32 = 0x0100;

pub(super) const INET_STATE_CLOSED: u32 = 0;
pub(super) const INET_STATE_OPEN: u32 = INET_F_OPEN;
pub(super) const INET_STATE_CONNECTED: u32 = INET_STATE_OPEN | INET_F_ACTIVE;
pub(super) const INET_STATE_LISTENING: u32 = INET_STATE_OPEN | INET_F_LISTEN;
pub(super) const INET_STATE_CONNECTING: u32 = INET_STATE_OPEN | INET_F_CON;
pub(super) const INET_STATE_ACCEPTING: u32 = INET_STATE_LISTENING | INET_F_ACC;
pub(super) const INET_STATE_MULTI_ACCEPTING: u32 = INET_STATE_ACCEPTING | INET_F_MULTI_CLIENT;

/// `desc->mode`.
// Port of erts/emulator/drivers/common/inet_drv.c:778-779 (INET_MODE_*), OTP-29.1.1.
pub(super) const INET_MODE_LIST: i32 = 0;
pub(crate) const INET_MODE_BINARY: i32 = 1;
/// `desc->active`.
// Port of erts/emulator/drivers/common/inet_drv.c:786-789 (INET_PASSIVE ..), OTP-29.1.1.
pub(crate) const INET_PASSIVE: i32 = 0;
pub(crate) const INET_ONCE: i32 = 2;
pub(crate) const INET_MULTI: i32 = 3;
/// `desc->deliver`.
pub(super) const INET_DELIVER_TERM: i32 = 1;
/// `desc->recv_cmsgflags`.
// Port of erts/emulator/drivers/common/inet_drv.c:1008-1010 (INET_CMSG_*), OTP-29.1.1.
pub(super) const INET_CMSG_RECVTOS: i32 = 1 << 0;
pub(super) const INET_CMSG_RECVTCLASS: i32 = 1 << 1;
pub(super) const INET_CMSG_RECVTTL: i32 = 1 << 2;
/// `desc->flags`.
// Port of erts/emulator/drivers/common/inet_drv.c:1013 (INET_FLG_BUFFER_SET), OTP-29.1.1.
pub(super) const INET_FLG_BUFFER_SET: i32 = 1 << 0;
// Port of erts/emulator/drivers/common/inet_drv.c:1014-1019 (INET_FLG_IS_IGNORED*) and
// :1078-1082 (INET_IGNORE_*), OTP-29.1.1.
/// The fd is ignored by the inet driver (`INET_REQ_IGNOREFD`): another user selects on it.
pub(super) const INET_FLG_IS_IGNORED: i32 = 1 << 1;
pub(super) const INET_FLG_IS_IGNORED_RD: i32 = 1 << 2;
pub(super) const INET_FLG_IS_IGNORED_WR: i32 = 1 << 3;
pub(super) const INET_FLG_IS_IGNORED_PASS: i32 = 1 << 4;
pub(super) const INET_IGNORE_READ: i32 = INET_FLG_IS_IGNORED | INET_FLG_IS_IGNORED_RD;
pub(super) const INET_IGNORE_WRITE: i32 = INET_FLG_IS_IGNORED | INET_FLG_IS_IGNORED_WR;
pub(super) const INET_IGNORE_PASSIVE: i32 = INET_FLG_IS_IGNORED | INET_FLG_IS_IGNORED_PASS;

/// `INET_BUFFER_TCP_DEFAULT` / `INET_BUFFER_UDP_DEFAULT` and `INET_BUFFER_MIN`.
pub(super) const INET_BUFFER_DEFAULT: i32 = 9216;
pub(super) const INET_BUFFER_MIN: i32 = 1;
