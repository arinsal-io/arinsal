//! `TCP_REQ_SENDFILE`: the sendfile state of a descriptor and its completion.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_inet_sendfile, tcp_sendfile_completed),
//! OTP-29.1.1.

use super::close::{FD_WRITE, sock_select};
use super::codes::{TCP_ADDF_PENDING_SHUTDOWN, TCP_ADDF_SENDFILE};
use super::descriptor::{TcpDescriptor, is_connected};
use super::driver::am;
use super::raw::{self, sendfile_chunk};
use super::reply::{ctl_error, ctl_reply_ok};
use super::send::{release_unbusy, tcp_send_error, tcp_shutdown_async};
use super::socket::{errno_str, last_errno};
use super::spec::{
    LOAD_ATOM_CNT, LOAD_PORT_CNT, LOAD_TUPLE_CNT, LOAD_UINT_CNT, Spec, erl_drv_output_term,
};
use super::subscribe::send_empty_out_q_msgs;
use crate::drv::Port;
use arinsal_term::Term;
use std::borrow::Cow;
use std::ffi::c_char;
use std::os::fd::{AsRawFd, OwnedFd};

/// Port of erts/emulator/drivers/common/inet_drv.c:1498-1511 (`tcp_descriptor.sendfile`),
/// OTP-29.1.1.
#[repr(C)]
#[derive(Default)]
pub(super) struct Sendfile {
    /// Bytes queued when sendfile was issued; they go out before the file.
    pub(super) ioq_skip: usize,
    /// The file handle to send from, duplicated when sendfile is issued.
    pub(super) dup_file_fd: Option<OwnedFd>,
    pub(super) bytes_sent: u64,
    pub(super) offset: u64,
    pub(super) length: u64,
}

// Port of erts/emulator/drivers/common/inet_drv.c:12380-12441 (TCP_REQ_SENDFILE with
// HAVE_SENDFILE), OTP-29.1.1.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn sendfile_req(
    handle: Port,
    inner: &mut TcpDescriptor,
    data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    const REQUIRED_LEN: usize = std::mem::size_of::<i32>() + std::mem::size_of::<u64>() * 2;
    if data.len() != REQUIRED_LEN {
        return ctl_error(libc::EINVAL, rbuf, rsize);
    } else if !is_connected(&inner.inet) || inner.inet.s.as_raw_fd() == -1 {
        return ctl_error(libc::ENOTCONN, rbuf, rsize);
    } else if inner.tcp_add_flags & TCP_ADDF_SENDFILE != 0 {
        // prim_inet.erl lets only the controlling process sendfile; erts checks anyway.
        return ctl_error(libc::EINVAL, rbuf, rsize);
    }
    let raw_file_fd = i32::from_ne_bytes(data[0..4].try_into().unwrap());
    // inet_drv.c:12409 dups the handle with close-on-exec already set.
    let dup_file_fd = match crate::port::duplicate_fd(raw_file_fd) {
        Ok(fd) => fd,
        Err(error) => return ctl_error(error.raw_os_error().unwrap_or(libc::EINVAL), rbuf, rsize),
    };
    let offset = u64::from_be_bytes(data[4..12].try_into().unwrap());
    let length = u64::from_be_bytes(data[12..20].try_into().unwrap());
    inner.sendfile = Sendfile {
        ioq_skip: handle.driver_sizeq(),
        dup_file_fd: Some(dup_file_fd),
        bytes_sent: 0,
        offset,
        length,
    };
    inner.tcp_add_flags |= TCP_ADDF_SENDFILE;
    // See if we can finish sending without selecting & rescheduling.
    if tcp_inet_sendfile(handle, inner) == 0 && inner.sendfile.length > 0 {
        sock_select(handle, &mut inner.inet, FD_WRITE, true);
    }
    ctl_reply_ok(rbuf, rsize)
}

// Port of erts/emulator/drivers/common/inet_drv.c:12442-12444 (TCP_REQ_SENDFILE without
// HAVE_SENDFILE), OTP-29.1.1: configure checks sendfile only on Linux, the BSDs and Darwin.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn sendfile_req(
    _handle: Port,
    _inner: &mut TcpDescriptor,
    _data: &[u8],
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    ctl_error(libc::ENOTSUP, rbuf, rsize)
}

/// Send the queue's head and then the file: 0 while the socket would block, else the
/// completion's or the error's result (`-1` after a socket error).
///
/// Port of erts/emulator/drivers/common/inet_drv.c:14077-14227 (tcp_inet_sendfile),
/// OTP-29.1.1.
pub(super) fn tcp_inet_sendfile(port: Port, inner: &mut TcpDescriptor) -> i32 {
    enum Step {
        Blocked,
        Completed,
        SocketError(i32),
    }
    let s = inner.inet.s.as_raw_fd();
    if s == -1 {
        return 0;
    }
    let step = 'done: {
        let sf = &mut inner.sendfile;
        // If there was any data in the queue by the time sendfile was issued, it goes
        // first. Busy status is not cleared until the file is sent.
        while sf.ioq_skip > 0 {
            assert!(
                port.driver_sizeq() >= sf.ioq_skip,
                "ioq smaller than sendfile.ioq_skip"
            );
            let (iov, _) = port.driver_peekq();
            let head = crate::drv::mem::deref(iov).expect("ioq empty when sendfile.ioq_skip > 0");
            let bytes_to_send = sf.ioq_skip.min(head.iov_len);
            let bytes = crate::drv::mem::slice(head.iov_base.cast::<u8>(), bytes_to_send);
            let n = raw::sock_send(s, bytes);
            if n >= 0 {
                sf.ioq_skip -= n as usize;
                port.driver_deq(n as usize);
            } else {
                let err = last_errno();
                if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                    break 'done Step::Blocked;
                } else if err != libc::EINTR {
                    break 'done Step::SocketError(err);
                }
            }
        }
        while sf.length > 0 {
            // For some reason the maximum ssize_t cannot be used as the max size.
            // 1GB seems to work on all platforms.
            const SENDFILE_CHUNK_SIZE: u64 = (1 << 30) - 1;
            let bytes_to_send = SENDFILE_CHUNK_SIZE.min(sf.length);
            let file = sf
                .dup_file_fd
                .as_ref()
                .expect("sendfile owns its duplicate");
            let (n, err) = sendfile_chunk(s, file.as_raw_fd(), sf.offset, bytes_to_send);
            if n > 0 {
                sf.bytes_sent += n as u64;
                sf.offset += n as u64;
                sf.length -= n as u64;
            } else if n == 0 {
                // EOF.
                sf.length = 0;
                break;
            } else if err != libc::EINTR {
                if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
                    break 'done Step::SocketError(err);
                }
                break;
            }
        }
        if sf.length == 0 {
            Step::Completed
        } else {
            Step::Blocked
        }
    };
    match step {
        Step::Blocked => 0,
        Step::Completed => tcp_sendfile_completed(port, inner),
        Step::SocketError(err) => {
            tcp_sendfile_aborted(port, err);
            // tcp_send_error closes the socket; the sendfile state stays until the port
            // stops, as in erts.
            tcp_send_error(port, inner, err)
        }
    }
}

/// Port of erts/emulator/drivers/common/inet_drv.c:13987-14046 (tcp_sendfile_completed),
/// OTP-29.1.1.
fn tcp_sendfile_completed(handle: Port, inner: &mut TcpDescriptor) -> i32 {
    // Clears TCP_ADDF_SENDFILE and closes the dup'ed descriptor.
    let bytes_sent = inner.sendfile.bytes_sent;
    inner.tcp_add_flags &= !TCP_ADDF_SENDFILE;
    drop(inner.sendfile.dup_file_fd.take());
    // Busy status was deferred until now; more data may have been queued meanwhile.
    let queued = handle.driver_sizeq();
    release_unbusy(handle, inner, queued);
    if queued == 0 {
        sock_select(handle, &mut inner.inet, FD_WRITE, false);
        send_empty_out_q_msgs(handle, inner);
        // tcp_shutdown_async
        if inner.tcp_add_flags & TCP_ADDF_PENDING_SHUTDOWN != 0 {
            tcp_shutdown_async(handle, inner);
        }
    }
    let mut spec = Spec::<
        { LOAD_PORT_CNT + LOAD_TUPLE_CNT * 2 + LOAD_ATOM_CNT * 2 + LOAD_UINT_CNT * 2 },
    >::new();
    spec.atom(am().sendfile)
        .port(handle.id())
        .atom(Term::atom(arinsal_term::atoms::OK))
        .uint(bytes_sent & 0xFFFF_FFFF)
        .uint(bytes_sent >> 32)
        .tuple(3)
        .tuple(3);
    erl_drv_output_term(handle, &spec)
}

/// Port of erts/emulator/drivers/common/inet_drv.c:14048-14075 (tcp_sendfile_aborted),
/// OTP-29.1.1: the reason in `{sendfile, S, {error, Reason}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:14047 (tcp_sendfile_aborted), OTP-29.1.1.
pub(super) fn tcp_sendfile_aborted(handle: Port, socket_error: i32) -> i32 {
    let reason = match socket_error {
        libc::ECONNRESET | libc::ENOTCONN | libc::EPIPE => Cow::Borrowed("closed"),
        _ => errno_str(socket_error),
    };
    let mut spec = Spec::<{ LOAD_PORT_CNT + LOAD_TUPLE_CNT * 2 + LOAD_ATOM_CNT * 3 }>::new();
    spec.atom(am().sendfile)
        .port(handle.id())
        .atom(Term::atom(arinsal_term::atoms::ERROR))
        .atom(crate::atom_cache::put(&reason))
        .tuple(2)
        .tuple(3);
    erl_drv_output_term(handle, &spec)
}
