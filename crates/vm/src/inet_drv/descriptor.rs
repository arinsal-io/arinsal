//! The descriptors: `inet_descriptor` shared with `udp_inet`, `tcp_descriptor`, the queued async
//! operations, the socket fd, the state predicates, the byte counters and the layout tests.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (inet_descriptor, tcp_descriptor,
//! prep_tcp_inet_start), OTP-29.1.1.

use super::async_ops::CallerRef;
use super::codes::{
    AM_UNDEFINED, INET_BUFFER_DEFAULT, INET_DELIVER_TERM, INET_F_BUSY, INET_F_CON, INET_F_OPEN,
    INET_FLG_IS_IGNORED, INET_HIGH_WATERMARK, INET_IGNORE_PASSIVE, INET_IGNORE_READ,
    INET_IGNORE_WRITE, INET_INFINITY, INET_LOW_WATERMARK, INET_MODE_LIST, INET_PASSIVE,
    INET_STATE_CLOSED, INET_STATE_CONNECTED,
};
use super::inet_ctl::InetAddress;
use super::raw::{self, DrvBinary, InetAsyncTmo, write_control};
use super::reply::INET_REP_OK;
use super::sendfile::Sendfile;
use super::subscribe::SubsList;
use super::timers::MultiTimerData;
use crate::Pid;
use crate::drv::{DrvData, DrvPortPtr, ErlDrvMonitor, Port};
use arinsal_packet::PacketState;
use arinsal_term::Term;
use std::ffi::c_char;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::ptr;

pub(crate) fn is_open(desc: &InetDescriptor) -> bool {
    desc.state & INET_F_OPEN == INET_F_OPEN
}

pub(crate) fn is_connected(desc: &InetDescriptor) -> bool {
    desc.state & INET_STATE_CONNECTED == INET_STATE_CONNECTED
}

pub(super) fn is_connecting(desc: &InetDescriptor) -> bool {
    desc.state & INET_F_CON == INET_F_CON
}

pub(super) fn is_busy(desc: &InetDescriptor) -> bool {
    desc.state & INET_F_BUSY == INET_F_BUSY
}

/// `INET_REQ_GETSTAT`: `put_int32` keeps the low 32 bits of each `unsigned long`.
// Port of erts/emulator/drivers/common/inet_drv.c:10732 (inet_fill_stat), OTP-29.1.1.
pub(super) fn inet_fill_stat(
    port: Port,
    desc: &InetDescriptor,
    data: &[u8],
    dst: *mut c_char,
) -> isize {
    let mut used = 1;
    write_control(dst, 0, &[INET_REP_OK]);
    for &op in data {
        write_control(dst, used, &[op]);
        used += 1;
        let val: u64 = match op {
            1 => desc.recv_cnt,
            2 => desc.recv_max,
            3 => desc.recv_avg as u64,
            4 => desc.recv_dvi.abs() as u64,
            5 => desc.send_cnt,
            6 => desc.send_max,
            7 => desc.send_avg as u64,
            8 => port.driver_sizeq() as u64,
            9 | 10 => {
                let val = if op == 9 {
                    desc.recv_oct
                } else {
                    desc.send_oct
                };
                write_control(dst, used, &val.to_be_bytes());
                used += 8;
                continue;
            }
            _ => return -1,
        };
        write_control(dst, used, &(val as u32).to_be_bytes());
        used += 4;
    }
    used as isize
}

/// Update the statistics on output packets.
// Port of erts/emulator/drivers/common/inet_drv.c:11560 (inet_output_count), OTP-29.1.1.
pub(crate) fn inet_output_count(desc: &mut InetDescriptor, len: usize) {
    let mut n = desc.send_cnt.wrapping_add(1);
    let avg = desc.send_avg;
    desc.send_oct = desc.send_oct.wrapping_add(len as u64);
    if n == 0 {
        // WRAP, use old avg as input to a new sequence
        n = 1;
    }
    desc.send_avg += (len as f64 - avg) / n as f64;
    if len as u64 > desc.send_max {
        desc.send_max = len as u64;
    }
    desc.send_cnt = n;
}

/// Update the statistics on input packets.
// Port of erts/emulator/drivers/common/inet_drv.c:11585 (inet_input_count), OTP-29.1.1.
pub(crate) fn inet_input_count(desc: &mut InetDescriptor, len: usize) {
    let mut n = desc.recv_cnt.wrapping_add(1);
    let mut avg = desc.recv_avg;
    desc.recv_oct = desc.recv_oct.wrapping_add(len as u64);
    if n == 0 {
        // WRAP
        n = 1;
    }
    // average packet length
    avg += (len as f64 - avg) / n as f64;
    desc.recv_avg = avg;
    if len as u64 > desc.recv_max {
        desc.recv_max = len as u64;
    }
    // average deviation from average packet length
    let dvi = desc.recv_dvi;
    desc.recv_dvi = dvi + ((len as f64 - avg) - dvi) / n as f64;
    desc.recv_cnt = n;
}

/// `desc->s`: the socket of an inet port (`INVALID_SOCKET` is `None`). The descriptor does
/// not close it: `desc_close` deselects it with `ERL_DRV_USE` and `inet_stop_select` closes
/// it once check_io lets go of it; a prebound socket (`inet_ctl_fdopen`) is never closed.
#[repr(transparent)]
pub(crate) struct SockFd {
    pub(super) fd: RawFd,
}

impl SockFd {
    /// `desc->s = s`: the descriptor takes the socket over; from here only
    /// `inet_stop_select` closes it.
    pub(super) fn new(fd: OwnedFd) -> Self {
        Self {
            fd: fd.into_raw_fd(),
        }
    }
}

impl AsRawFd for SockFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl AsFd for SockFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        raw::sock_borrow(&self.fd)
    }
}

/// `INET_IGNORED(desc)`.
pub(super) fn inet_ignored(desc: &InetDescriptor) -> bool {
    desc.flags & INET_FLG_IS_IGNORED != 0
}

/// `INET_IGNORE_CLEAR(desc)`.
pub(super) fn inet_ignore_clear(desc: &InetDescriptor) -> i32 {
    desc.flags & !(INET_IGNORE_READ | INET_IGNORE_WRITE | INET_IGNORE_PASSIVE)
}

/// `inet_descriptor`: the part of the driver data common to `tcp_inet` and `udp_inet`,
/// `desc->inet` of a `tcp_descriptor` / `udp_descriptor` (`INETP(desc)`).
// Port of erts/emulator/drivers/common/inet_drv.c:1223 (inet_descriptor), OTP-29.1.1.
#[repr(C)]
pub(crate) struct InetDescriptor {
    /// `s`: the socket, `INVALID_SOCKET` before open.
    pub(crate) s: SockFd,
    /// Unix uses the socket itself as the poll event.
    pub(super) event: libc::c_long,
    /// `event_mask`: the events `sock_select` turned on.
    pub(super) event_mask: libc::c_long,
    /// Driver port and its term representation from `driver_mk_port`.
    pub(super) port: DrvPortPtr,
    pub(crate) dport: Term,
    /// `state`: `INET_STATE_*` with `INET_F_BUSY` on top.
    pub(crate) state: u32,
    /// `prebound`: opened by `inet_ctl_fdopen`; the port never closes the socket.
    pub(super) prebound: i32,
    /// `mode`: `INET_MODE_LIST` / `INET_MODE_BINARY`.
    pub(crate) mode: i32,
    /// `exitf`: exit the port when an active socket closes.
    pub(super) exitf: i32,
    /// `deliver`: `INET_DELIVER_TERM` / `INET_DELIVER_PORT`.
    pub(crate) deliver: i32,
    /// Sender and tag of a reply waiting on the busy port.
    pub(super) caller: Term,
    pub(super) caller_ref: CallerRef,
    /// The one-entry async request queue; both cursors are null while it is empty.
    pub(super) oph: *mut InetAsyncOp,
    pub(super) opt: *mut InetAsyncOp,
    pub(super) op_queue: [MaybeUninit<InetAsyncOp>; 1],
    /// `op_ref`: the last async id (`NEW_ASYNC_ID`).
    pub(super) op_ref: i32,
    /// `active`: `INET_PASSIVE`, `INET_ACTIVE`, `INET_ONCE`, `INET_MULTI` (any int is kept).
    pub(crate) active: i32,
    /// `active_count`: the counter of `{active, N}`.
    pub(crate) active_count: i16,
    /// `stype`: `SOCK_STREAM` / `SOCK_DGRAM`, -1 before open.
    pub(super) stype: i32,
    /// `sprotocol`: `IPPROTO_TCP` / `IPPROTO_UDP`, the driver's protocol from `inet_start`;
    /// written only there, it tags the enclosing driver descriptor (`InetDescPtr` casts).
    pub(super) sprotocol: i32,
    /// `sfamily`: the address family, -1 before open.
    pub(crate) sfamily: i32,
    /// `htype`: the packet type (`enum PacketParseType`).
    pub(super) htype: i32,
    /// `psize`: the maximum packet size, 0 for no check.
    pub(super) psize: u32,
    /// `remote`: the remote address of a connected socket.
    pub(crate) remote: InetAddress,
    /// `peer_addr` / `name_addr`: the fake peer and local addresses of
    /// `INET_REQ_SETPEER` / `INET_REQ_SETNAME`.
    pub(super) peer_addr: InetAddress,
    pub(super) name_addr: InetAddress,
    /// Points to the corresponding inline address while the override is in use.
    pub(super) peer_ptr: *const InetAddress,
    pub(super) name_ptr: *const InetAddress,
    /// `peer_addr_len` / `name_addr_len`: the fake addresses' sizes.
    pub(super) peer_addr_len: u32,
    pub(super) name_addr_len: u32,
    /// `bufsz`: the minimum buffer constraint.
    pub(crate) bufsz: i32,
    /// `hsz`: the list header size.
    pub(crate) hsz: u32,
    /// Statistics: `recv_oct` .. `send_avg`.
    pub(super) recv_oct: u64,
    pub(super) recv_cnt: u64,
    pub(super) recv_max: u64,
    pub(super) recv_avg: f64,
    pub(super) recv_dvi: f64,
    pub(super) send_oct: u64,
    /// `delimiter`: the line delimiter of `{packet, line}`.
    pub(super) delimiter: u8,
    pub(super) send_cnt: u64,
    pub(super) send_max: u64,
    pub(super) send_avg: f64,
    /// Inline head of the `empty_out_q` subscriber list.
    pub(super) empty_out_q_subs: SubsList,
    /// `flags`: `INET_FLG_*`.
    pub(super) flags: i32,
    /// `netns` (`HAVE_SETNS`): the path stored by `INET_LOPT_NETNS`.
    #[cfg(target_os = "linux")]
    pub(super) netns: *mut std::ffi::c_char,
    /// `recv_cmsgflags`: `INET_CMSG_*`, the ancillary data to expect.
    pub(crate) recv_cmsgflags: i32,
    /// `debug`.
    pub(super) debug: i32,
}

impl InetDescriptor {
    /// `desc->sprotocol`.
    pub(super) fn sprotocol(&self) -> i32 {
        self.sprotocol
    }

    /// The descriptor `inet_start` initialises for a port of `protocol`.
    // Port of erts/emulator/drivers/common/inet_drv.c:10891 (inet_start), OTP-29.1.1.
    pub(crate) fn inet_start(port: DrvPortPtr, protocol: i32) -> Self {
        Self {
            s: SockFd { fd: -1 },
            event: -1,
            event_mask: 0,
            port,
            dport: crate::drv::drvport2port(port).id(),
            state: INET_STATE_CLOSED,
            prebound: 0,
            // INET_BUFFER_TCP_DEFAULT and INET_BUFFER_UDP_DEFAULT are both 9216.
            bufsz: INET_BUFFER_DEFAULT,
            hsz: 0,
            htype: 0, // TCP_PB_RAW
            psize: 0,
            remote: InetAddress::zeroed(),
            peer_addr: InetAddress::zeroed(),
            name_addr: InetAddress::zeroed(),
            peer_ptr: ptr::null(),
            name_ptr: ptr::null(),
            peer_addr_len: 0,
            name_addr_len: 0,
            stype: -1,
            sfamily: -1,
            sprotocol: protocol,
            mode: INET_MODE_LIST,
            exitf: 1,
            deliver: INET_DELIVER_TERM,
            active: INET_PASSIVE,
            active_count: 0,
            delimiter: b'\n',
            oph: ptr::null_mut(),
            opt: ptr::null_mut(),
            op_queue: [MaybeUninit::uninit(); 1],
            op_ref: 0,
            caller: AM_UNDEFINED,
            caller_ref: CallerRef::default(),
            recv_oct: 0,
            recv_cnt: 0,
            recv_max: 0,
            recv_avg: 0.0,
            recv_dvi: 0.0,
            send_oct: 0,
            send_cnt: 0,
            send_max: 0,
            send_avg: 0.0,
            empty_out_q_subs: SubsList {
                subscriber: Term::NON_VALUE,
                next: ptr::null_mut(),
            },
            flags: 0,
            #[cfg(target_os = "linux")]
            netns: ptr::null_mut(),
            recv_cmsgflags: 0,
            debug: 0,
        }
    }

    /// The port whose lock serializes callbacks for this descriptor.
    pub(crate) fn port(&self) -> Port {
        crate::drv::drvport2port(self.port)
    }

    // INET_MAX_ASYNC is 1. Borrow the slot from this descriptor instead of borrowing it
    // through the cursor of an earlier exclusive callback.
    pub(crate) fn async_op(&self) -> Option<&InetAsyncOp> {
        if self.opt.is_null() {
            return None;
        }
        crate::drv::mem::deref(self.op_queue[0].as_ptr())
    }
}

/// One queued async request (connect, accept, recv): its reply id, the caller the
/// `inet_async` reply goes to, the request, its timeout and the monitor of an acceptor.
// Port of erts/emulator/drivers/common/inet_drv.c:1194 (inet_async_op), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct InetAsyncOp {
    pub(crate) id: i32,
    pub(crate) caller: Pid,
    pub(super) req: i32,
    /// The length a `TCP_REQ_RECV` asked for, else 0. Beyond erts, in the record's padding: a
    /// receive that waits while the socket is active starts again when it is passive.
    pub(super) length: i32,
    pub(super) tmo: InetAsyncTmo,
    /// `driver_monitor_process` of an accepting process.
    pub(super) monitor: ErlDrvMonitor,
}

/// A pending multi-accept request in the descriptor's singly linked queue.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_async_multi_op), OTP-29.1.1.
#[repr(C)]
pub(super) struct InetAsyncMultiOp {
    pub(super) op: InetAsyncOp,
    pub(super) next: *mut InetAsyncMultiOp,
}

/// `tcp_descriptor`, allocated as the port's driver data by `prep_tcp_inet_start`.
// Port of erts/emulator/drivers/common/inet_drv.c:1480 (tcp_descriptor), OTP-29.1.1.
#[repr(C)]
pub(crate) struct TcpDescriptor {
    /// `inet`: the common data structure.
    pub(super) inet: InetDescriptor,
    /// `high` / `low`: the output queue watermarks.
    pub(super) high: i32,
    pub(super) low: i32,
    /// `send_timeout` / `send_timeout_close`.
    pub(super) send_timeout: i32,
    pub(super) send_timeout_close: i32,
    /// `busy_on_send`: busy on send with a `tcp_inet_send_timeout` multi-timer.
    pub(super) busy_on_send: i32,
    /// Logical capacity, which can be smaller than the cached binary's allocation.
    pub(super) i_bufsz: i32,
    /// Current driver binary and cursors for the next read and packet start.
    pub(super) i_buf: Option<DrvBinary>,
    pub(super) i_ptr: *mut u8,
    pub(super) i_ptr_start: *mut u8,
    /// Bytes still to read when the packet length is known.
    pub(super) i_remain: i32,
    /// `tcp_add_flags`: `TCP_ADDF_*`.
    pub(super) tcp_add_flags: i32,
    /// `http_state`.
    pub(super) http_state: PacketState,
    /// The acceptors of `INET_STATE_MULTI_ACCEPTING`, in request order.
    pub(super) multi_first: *mut InetAsyncMultiOp,
    pub(super) multi_last: *mut InetAsyncMultiOp,
    /// Multi-timers sorted by expiry and one detached node for reuse.
    pub(super) mtd: *mut MultiTimerData,
    pub(super) mtd_cache: *mut MultiTimerData,
    /// State of a `TCP_ADDF_SENDFILE` operation.
    pub(super) sendfile: Sendfile,
}

// Port of erts/emulator/drivers/common/inet_drv.c (inet_start, prep_tcp_inet_start),
// OTP-29.1.1.
pub(super) fn prep_tcp_inet_start(port: DrvPortPtr) -> DrvData {
    crate::drv::drv_data_alloc(
        arinsal_alloc::typed::ErtsAlcType::DRV,
        TcpDescriptor {
            inet: InetDescriptor::inet_start(port, libc::IPPROTO_TCP),
            high: INET_HIGH_WATERMARK,
            low: INET_LOW_WATERMARK,
            send_timeout: INET_INFINITY,
            send_timeout_close: 0,
            busy_on_send: 0,
            i_bufsz: 0,
            i_buf: None,
            i_ptr: std::ptr::null_mut(),
            i_ptr_start: std::ptr::null_mut(),
            i_remain: 0,
            tcp_add_flags: 0,
            http_state: PacketState::default(),
            multi_first: ptr::null_mut(),
            multi_last: ptr::null_mut(),
            mtd: ptr::null_mut(),
            mtd_cache: ptr::null_mut(),
            sendfile: Sendfile::default(),
        },
    )
}

#[cfg(test)]
mod layout_tests {
    use super::{
        CallerRef, InetAsyncMultiOp, InetAsyncOp, InetDescriptor, MultiTimerData, Sendfile,
        TcpDescriptor,
    };
    use std::mem::{offset_of, size_of};

    #[test]
    fn reports_tcp_socket_layout() {
        eprintln!(
            "tcp_descriptor={} inet_descriptor={} {}",
            size_of::<TcpDescriptor>(),
            size_of::<InetDescriptor>(),
            crate::port::layout_sizes().join(" "),
        );
    }

    #[test]
    fn tcp_descriptor_layout() {
        // Offsets relative to the common descriptor in 64-bit inet_drv.c.
        let inet = size_of::<InetDescriptor>();
        assert_eq!(offset_of!(TcpDescriptor, inet), 0);
        assert_eq!(offset_of!(TcpDescriptor, high), inet);
        assert_eq!(offset_of!(TcpDescriptor, low), inet + 4);
        assert_eq!(offset_of!(TcpDescriptor, send_timeout), inet + 8);
        assert_eq!(offset_of!(TcpDescriptor, send_timeout_close), inet + 12);
        assert_eq!(offset_of!(TcpDescriptor, busy_on_send), inet + 16);
        assert_eq!(offset_of!(TcpDescriptor, i_bufsz), inet + 20);
        assert_eq!(offset_of!(TcpDescriptor, i_buf), inet + 24);
        assert_eq!(offset_of!(TcpDescriptor, i_ptr), inet + 32);
        assert_eq!(offset_of!(TcpDescriptor, i_ptr_start), inet + 40);
        assert_eq!(offset_of!(TcpDescriptor, i_remain), inet + 48);
        assert_eq!(offset_of!(TcpDescriptor, tcp_add_flags), inet + 52);
        assert_eq!(offset_of!(TcpDescriptor, http_state), inet + 56);
        assert_eq!(offset_of!(TcpDescriptor, multi_first), inet + 64);
        assert_eq!(offset_of!(TcpDescriptor, multi_last), inet + 72);
        assert_eq!(offset_of!(TcpDescriptor, mtd), inet + 80);
        assert_eq!(offset_of!(TcpDescriptor, mtd_cache), inet + 88);
        assert_eq!(offset_of!(TcpDescriptor, sendfile), inet + 96);
        assert_eq!(size_of::<TcpDescriptor>(), inet + 136);
        assert_eq!(offset_of!(Sendfile, ioq_skip), 0);
        assert_eq!(offset_of!(Sendfile, dup_file_fd), 8);
        assert_eq!(offset_of!(Sendfile, bytes_sent), 16);
        assert_eq!(offset_of!(Sendfile, offset), 24);
        assert_eq!(offset_of!(Sendfile, length), 32);
        assert_eq!(size_of::<Sendfile>(), 40);
        assert_eq!(offset_of!(MultiTimerData, when), 0);
        assert_eq!(offset_of!(MultiTimerData, caller), 8);
        assert_eq!(offset_of!(MultiTimerData, timeout_function), 16);
        assert_eq!(offset_of!(MultiTimerData, next), 24);
        assert_eq!(offset_of!(MultiTimerData, prev), 32);
        assert_eq!(size_of::<MultiTimerData>(), 40);
        assert_eq!(offset_of!(InetAsyncMultiOp, op), 0);
        assert_eq!(offset_of!(InetAsyncMultiOp, next), 64);
        assert_eq!(size_of::<InetAsyncMultiOp>(), 72);
        assert_eq!(offset_of!(InetAsyncOp, id), 0);
        assert_eq!(offset_of!(InetAsyncOp, caller), 8);
        assert_eq!(offset_of!(InetAsyncOp, req), 16);
        assert_eq!(offset_of!(InetAsyncOp, length), 20);
        assert_eq!(offset_of!(InetAsyncOp, tmo), 24);
        assert_eq!(offset_of!(InetAsyncOp, monitor), 32);
        assert_eq!(size_of::<InetAsyncOp>(), 64);
        assert_eq!(size_of::<CallerRef>(), 16);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inet_descriptor_layout() {
        // Offsets from the OTP 29.1.1 inet_drv.c record on 64-bit Linux.
        macro_rules! fields {
            ($($field:ident = $offset:literal),+ $(,)?) => {
                $(assert_eq!(offset_of!(InetDescriptor, $field), $offset, stringify!($field));)+
            };
        }
        fields!(
            s = 0,
            event = 8,
            event_mask = 16,
            port = 24,
            dport = 32,
            state = 40,
            prebound = 44,
            mode = 48,
            exitf = 52,
            deliver = 56,
            caller = 64,
            caller_ref = 72,
            oph = 88,
            opt = 96,
            op_queue = 104,
            op_ref = 168,
            active = 172,
            active_count = 176,
            stype = 180,
            sprotocol = 184,
            sfamily = 188,
            htype = 192,
            psize = 196,
            remote = 200,
            peer_addr = 312,
            name_addr = 424,
            peer_ptr = 536,
            name_ptr = 544,
            peer_addr_len = 552,
            name_addr_len = 556,
            bufsz = 560,
            hsz = 564,
            recv_oct = 568,
            recv_cnt = 576,
            recv_max = 584,
            recv_avg = 592,
            recv_dvi = 600,
            send_oct = 608,
            delimiter = 616,
            send_cnt = 624,
            send_max = 632,
            send_avg = 640,
            empty_out_q_subs = 648,
            flags = 664,
            netns = 672,
            recv_cmsgflags = 680,
            debug = 684,
        );
        assert_eq!(size_of::<InetDescriptor>(), 688);
    }
}
