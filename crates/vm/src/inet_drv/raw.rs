//! Raw libc wrappers used by `inet_drv` / `inet_udp`.
// Port of erts/emulator/drivers/common/inet_drv.c (`sock_setopt`, `sock_getopt`,
// `inet_ctl_open`, and binary buffer management), OTP-29.1.1.

use arinsal_drv::erl_drv_thread::{ErlDrvTSDKey, erl_drv_tsd_get, erl_drv_tsd_set};
use std::ffi::{c_char, c_void};
use std::io::IoSlice;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::os::fd::{BorrowedFd, RawFd};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicI32, Ordering};

use super::descriptor::{InetDescriptor, TcpDescriptor};
use super::socket::last_errno;
use super::spec::Spec;
use super::timers::MultiTimerData;
use crate::drv::{ErlDrvBinary, ErlIOVec, SysIOVec, binary, mem};
use crate::inet_udp::UdpDescriptor;

impl<const N: usize> Spec<'_, N> {
    /// `spec[0..i]`, the words handed to `erl_drv_output_term` or `erl_drv_send_term`.
    #[inline(always)]
    pub(super) fn as_slice(&self) -> &[usize] {
        // SAFETY: `load` writes each word before advancing `i`, and `unload` only shortens
        // the initialized prefix. The returned slice is bounded by that prefix.
        unsafe { self.v[..self.i].assume_init_ref() }
    }
}

/// Copy a payload into a reserved range of a control buffer, which may be uninitialized.
// Port of erts/emulator/drivers/common/inet_drv.c (ctl_reply), OTP-29.1.1.
pub(crate) fn write_control(dst: *mut c_char, offset: usize, bytes: &[u8]) {
    let at = dst.cast::<MaybeUninit<u8>>().wrapping_add(offset);
    mem::slice_mut(at, bytes.len()).write_copy_of_slice(bytes);
}

/// `sysconf(_SC_IOV_MAX)` of `inet_init`.
pub(crate) fn sysconf_iov_max() -> libc::c_long {
    // SAFETY: sysconf only reads a system limit.
    unsafe { libc::sysconf(libc::_SC_IOV_MAX) }
}

/// Set the socket nonblocking.
// Port of erts/emulator/beam/sys.h (SET_NONBLOCKING), OTP-29.1.1.
pub(super) fn set_nonblock(fd: RawFd) {
    // SAFETY: fcntl only changes flags on a descriptor this driver owns.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
}

/// Empty socket address storage for getsockname or getpeername.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl_fdopen), OTP-29.1.1.
pub(super) fn zero_sockaddr_storage() -> libc::sockaddr_storage {
    // SAFETY: all fields of sockaddr_storage accept zero.
    unsafe { std::mem::zeroed() }
}

/// `sock_listen(s, backlog)` on Unix.
// Port of erts/emulator/drivers/common/inet_drv.c:634, OTP-29.1.1.
pub(super) fn sock_listen(s: RawFd, backlog: i32) -> i32 {
    // SAFETY: s is the live socket owned by this descriptor under the port lock.
    unsafe { libc::listen(s, backlog) }
}

/// `sock_shutdown(s, how)` on Unix.
// Port of erts/emulator/drivers/common/inet_drv.c:655, OTP-29.1.1.
pub(super) fn sock_shutdown(s: RawFd, how: i32) -> i32 {
    // SAFETY: s is the live socket owned by this descriptor under the port lock.
    unsafe { libc::shutdown(s, how) }
}

/// `sock_sendv`: writev(2) of `vsize` entries, which are read before it returns. The system
/// call is made here, not through the C library's cancellation-point wrapper. Data in one piece
/// goes to send(2), which has the same result and does not pass through the file layer
/// (docs/runtime/immediate-port-calls.md).
// Port of erts/emulator/drivers/common/inet_drv.c:649-650, OTP-29.1.1.
#[inline]
pub(super) fn sock_sendv(
    fd: BorrowedFd<'_>,
    iov: *const libc::iovec,
    vsize: i32,
) -> Result<usize, i32> {
    // SAFETY: the driver's vector has `vsize` initialized entries, which borrow the send header,
    // payload or queue segments for the duration of the call. The port lock keeps the queue
    // live. A nonempty entry has a base, and `IoSlice` has the layout of `iovec`.
    unsafe {
        let mut iov = std::slice::from_raw_parts(iov, vsize as usize);
        // The slots of an absent packet header and of the caller tag are empty here.
        while let [first, rest @ ..] = iov
            && first.iov_len == 0
            && !rest.is_empty()
        {
            iov = rest;
        }
        match iov {
            [data] if data.iov_len != 0 => rustix::net::send(
                fd,
                std::slice::from_raw_parts(data.iov_base.cast::<u8>(), data.iov_len),
                rustix::net::SendFlags::empty(),
            ),
            _ => rustix::io::writev(
                fd,
                std::slice::from_raw_parts(iov.as_ptr().cast::<IoSlice<'_>>(), iov.len()),
            ),
        }
    }
    .map_err(rustix::io::Errno::raw_os_error)
}

/// Move the checked prefix out of `ev->iov`, advancing the contributing entries in place.
// Port of erts/emulator/drivers/common/inet_drv.c:1805 (iov_memmove), OTP-29.1.1.
pub(super) fn iov_memmove(mut iov: *mut SysIOVec, mut buf: *mut u8, mut size: usize) {
    while size != 0 {
        // SAFETY: init_caller_iov checked the total. The vector's initialized entries
        // cover that many bytes and each nonempty entry has live readable storage.
        // The destination is disjoint and has room for the original size.
        unsafe {
            let len = (*iov).iov_len;
            if len < size {
                if len != 0 {
                    ptr::copy_nonoverlapping((*iov).iov_base.cast::<u8>(), buf, len);
                    buf = buf.add(len);
                    size -= len;
                    (*iov).iov_base = (*iov).iov_base.cast::<u8>().add(len).cast();
                    (*iov).iov_len = 0;
                }
            } else {
                ptr::copy_nonoverlapping((*iov).iov_base.cast::<u8>(), buf, size);
                (*iov).iov_base = (*iov).iov_base.cast::<u8>().add(size).cast();
                (*iov).iov_len -= size;
                break;
            }
            iov = iov.add(1);
        }
    }
}

/// Install the header in the driver's reserved head slot of a consumed output vector.
// Port of erts/emulator/drivers/common/inet_drv.c:13765-13769 (tcp_sendv), OTP-29.1.1.
pub(super) fn tcp_sendv_header(ev: &mut ErlIOVec, header: &[u8; 4], h_len: usize) {
    // SAFETY: io.c initializes slot zero for the driver. writev consumes the bytes during
    // tcp_sendv, and driver_enqv copies any queued header bytes before the stack frame ends.
    unsafe {
        (*ev.iov).iov_base = header.as_ptr().cast_mut().cast();
        (*ev.iov).iov_len = h_len;
    }
    ev.size += h_len;
}

/// One sendfile(2) call, returning the bytes sent and errno.
// Port of erts/emulator/drivers/common/inet_drv.c:14123-14125 (tcp_inet_sendfile), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(super) fn sendfile_chunk(s: RawFd, file: RawFd, offset: u64, bytes_to_send: u64) -> (i64, i32) {
    let mut offset = offset as libc::off_t;
    // SAFETY: the port owns both descriptors during the call, and offset is a writable local.
    let n = unsafe { libc::sendfile(s, file, &mut offset, bytes_to_send as usize) };
    let err = if n < 0 { last_errno() } else { 0 };
    (n as i64, err)
}

/// One sendfile(2) call, returning the bytes sent and errno.
// Port of erts/emulator/drivers/common/inet_drv.c:14126-14153 (tcp_inet_sendfile), OTP-29.1.1.
#[cfg(target_os = "macos")]
pub(super) fn sendfile_chunk(s: RawFd, file: RawFd, offset: u64, bytes_to_send: u64) -> (i64, i32) {
    let mut bytes_sent = bytes_to_send as libc::off_t;
    // SAFETY: the port owns both descriptors during the call, bytes_sent is a writable local,
    // and no header or trailer vector is passed.
    let error = unsafe {
        libc::sendfile(
            file,
            s,
            offset as libc::off_t,
            &mut bytes_sent,
            std::ptr::null_mut(),
            0,
        )
    };
    let err = if error < 0 { last_errno() } else { 0 };
    let mut n = bytes_sent as i64;
    // EAGAIN/EINTR may leave bytes_sent reporting partial success.
    if error < 0 && ((err != libc::EAGAIN && err != libc::EINTR) || bytes_sent == 0) {
        n = -1;
    }
    (n, err)
}

/// A pending async request holds its timeout value until it enters the multi-accept queue.
// Port of erts/emulator/drivers/common/inet_drv.c (inet_async_op.tmo), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union InetAsyncTmo {
    pub(crate) value: u32,
    pub(crate) mtd: *mut MultiTimerData,
}

impl InetAsyncTmo {
    pub(crate) fn value(self) -> u32 {
        // SAFETY: the single-op queue initializes `value` until moving the op to multi-accept.
        unsafe { self.value }
    }

    pub(crate) fn mtd(self) -> *mut MultiTimerData {
        // SAFETY: every multi-accept queue insertion initializes the timer pointer.
        unsafe { self.mtd }
    }
}

pub(crate) fn sock_setopt(
    fd: RawFd,
    proto: i32,
    ty: i32,
    arg: *const u8,
    arg_sz: libc::socklen_t,
) -> i32 {
    // SAFETY: `fd` is a socket the inet driver owns; `arg`/`arg_sz` is the option payload.
    unsafe { libc::setsockopt(fd, proto, ty, arg.cast(), arg_sz) }
}

pub(crate) fn sock_getopt(
    fd: RawFd,
    proto: i32,
    ty: i32,
    arg: *mut u8,
    arg_sz: *mut libc::socklen_t,
) -> i32 {
    // SAFETY: `fd` is a socket the inet driver owns; `arg`/`arg_sz` is the output buffer.
    unsafe { libc::getsockopt(fd, proto, ty, arg.cast(), arg_sz) }
}

/// Port of `setns(2)` in `inet_ctl_open` (`HAVE_SETNS`).
#[cfg(target_os = "linux")]
pub(crate) fn setns(fd: RawFd, nstype: i32) -> i32 {
    // SAFETY: `fd` is an open namespace file; setns(2) only changes this thread.
    unsafe { libc::setns(fd, nstype) }
}

/// Port of `open(path, O_RDONLY)` in `inet_ctl_open` (`HAVE_SETNS`).
#[cfg(target_os = "linux")]
pub(crate) fn open_rdonly(path: &[u8]) -> Result<RawFd, i32> {
    let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    let cstr = std::ffi::CString::new(&path[..end]).map_err(|_| libc::EINVAL)?;
    // SAFETY: `cstr` is a NUL-terminated path this function owns.
    let fd = unsafe { libc::open(cstr.as_ptr(), libc::O_RDONLY) };
    if fd < 0 {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    } else {
        Ok(fd)
    }
}

/// Port of `inet_ctl_open`: `while (close(fd) == INVALID_SOCKET && sock_errno() == EINTR);`
#[cfg(target_os = "linux")]
pub(crate) fn close_eintr(fd: RawFd) {
    loop {
        // SAFETY: the caller transfers unique ownership of `fd`; EINTR retries the same close.
        let rc = unsafe { libc::close(fd) };
        if rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

/// One owned `ErlDrvBinary*`. The descriptor and buffer stack transfer the same reference.
// Port of erts/emulator/beam/io.c (driver_alloc_binary, driver_realloc_binary,
// driver_binary_get_refc, driver_free_binary), OTP-29.1.1.
#[repr(transparent)]
pub(crate) struct DrvBinary(NonNull<ErlDrvBinary>);

impl DrvBinary {
    /// `driver_alloc_binary`.
    pub(crate) fn alloc(size: usize) -> Option<Self> {
        NonNull::new(binary::alloc_binary(size)).map(Self)
    }

    /// `driver_realloc_binary` leaves the old allocation with the caller on failure.
    pub(crate) fn realloc_fnf(&mut self, size: usize) -> bool {
        let Some(bin) = NonNull::new(binary::realloc_binary(self.as_ptr(), size)) else {
            return false;
        };
        self.0 = bin;
        true
    }

    /// The driver binary address for `LOAD_BINARY` and `driver_output_binary`.
    pub(crate) fn as_ptr(&self) -> *mut ErlDrvBinary {
        self.0.as_ptr()
    }

    /// `ErlDrvBinary.orig_bytes`, the base address for inet's receive cursors.
    pub(crate) fn bytes_ptr(&self) -> *mut u8 {
        binary::bytes_ptr(self.as_ptr())
    }

    /// `ErlDrvBinary.orig_size`.
    pub(crate) fn len(&self) -> usize {
        // SAFETY: this owner keeps the binary's initialized header live.
        unsafe { (*self.as_ptr()).orig_size as usize }
    }

    /// `driver_binary_get_refc`.
    pub(crate) fn refc(&self) -> isize {
        binary::get_refc(self.as_ptr())
    }

    /// The portion of the payload already filled by the driver.
    pub(crate) fn bytes(&self, range: Range<usize>) -> &[u8] {
        // SAFETY: the owned allocation contains orig_size payload bytes. Inet passes its
        // initialized receive or packet range, and indexing bounds it to that allocation.
        unsafe {
            let payload = std::slice::from_raw_parts(
                binary::bytes_ptr(self.as_ptr()).cast::<MaybeUninit<u8>>(),
                self.len(),
            );
            let bytes = &payload[range];
            std::slice::from_raw_parts(bytes.as_ptr().cast::<u8>(), bytes.len())
        }
    }

    /// The driver binary payload while this reference is its sole owner.
    pub(crate) fn bytes_mut_unique(&mut self) -> Option<&mut [MaybeUninit<u8>]> {
        (self.refc() == 1)
            .then(|| mem::slice_mut(binary::bytes_ptr(self.as_ptr()).cast(), self.len()))
    }
}

impl Drop for DrvBinary {
    fn drop(&mut self) {
        binary::free_binary(self.as_ptr());
    }
}

const INET_DRV_CACHE_LINE_SIZE: usize = 64;
const BUFFER_STACK_SIZE: i32 = 14;
const BUFFER_STACK_MAX_MEM_SIZE: i32 = 1024 * 1024;

/// Driver thread-specific key for the inet buffer stack, created by `inet_init`.
// Port of erts/emulator/drivers/common/inet_drv.c:2034 (buffer_stack_key), OTP-29.1.1.
pub(crate) static BUFFER_STACK_KEY: AtomicI32 = AtomicI32::new(-1);

// Port of erts/emulator/drivers/common/inet_drv.c:2036 (InetDrvBufStkBase, InetDrvBufStk),
// OTP-29.1.1.
#[repr(C)]
struct InetDrvBufStkBase {
    mem_size: i32,
    pos: i32,
    stk: [MaybeUninit<DrvBinary>; BUFFER_STACK_SIZE as usize],
}

#[repr(C)]
struct InetDrvBufStk {
    buf: InetDrvBufStkBase,
    align: MaybeUninit<
        [u8; size_of::<InetDrvBufStkBase>().next_multiple_of(INET_DRV_CACHE_LINE_SIZE)],
    >,
}

const _: () = {
    assert!(size_of::<DrvBinary>() == size_of::<*mut ErlDrvBinary>());
    assert!(size_of::<InetDrvBufStkBase>() == 120);
    assert!(size_of::<InetDrvBufStk>() == 248);
};

// Port of erts/emulator/drivers/common/inet_drv.c:2048 (get_bufstk), OTP-29.1.1.
fn get_bufstk() -> Option<NonNull<InetDrvBufStk>> {
    let key: ErlDrvTSDKey = BUFFER_STACK_KEY.load(Ordering::Relaxed);
    if let Some(bs) = NonNull::new(erl_drv_tsd_get(key).cast()) {
        return Some(bs);
    }
    let block = NonNull::new(
        binary::alloc(size_of::<InetDrvBufStk>() + INET_DRV_CACHE_LINE_SIZE - 1).cast::<u8>(),
    )?;
    let offset = block.as_ptr().align_offset(INET_DRV_CACHE_LINE_SIZE);
    // SAFETY: for a byte pointer the offset is at most 63, which the allocation includes.
    let bs = unsafe { block.add(offset) }.cast::<InetDrvBufStk>();
    erl_drv_tsd_set(key, bs.as_ptr().cast());
    // SAFETY: the aligned record fits inside the new allocation. Only the two counters
    // need initialization because both the empty stack slots and padding are MaybeUninit.
    unsafe {
        (*bs.as_ptr()).buf.pos = 0;
        (*bs.as_ptr()).buf.mem_size = 0;
    }
    debug_assert_eq!(bs.as_ptr().cast(), erl_drv_tsd_get(key));
    Some(bs)
}

/// Pop only the most recently released buffer, or allocate a new driver binary.
// Port of erts/emulator/drivers/common/inet_drv.c:2070 (alloc_buffer), OTP-29.1.1.
pub(crate) fn alloc_buffer(minsz: usize) -> Option<DrvBinary> {
    if let Some(mut bs) = get_bufstk() {
        // SAFETY: this thread alone accesses the initialized record under buffer_stack_key.
        let bufstk = unsafe { &mut bs.as_mut().buf };
        if bufstk.pos > 0 {
            bufstk.pos -= 1;
            // SAFETY: release_buffer initialized every slot below the old pos.
            let buf = unsafe { bufstk.stk[bufstk.pos as usize].assume_init_read() };
            let size = buf.len();
            bufstk.mem_size -= size as i32;
            debug_assert!((0..=BUFFER_STACK_MAX_MEM_SIZE).contains(&bufstk.mem_size));
            if size >= minsz {
                return Some(buf);
            }
            drop(buf);
        }
        debug_assert!(bufstk.pos != 0 || bufstk.mem_size == 0);
    }
    DrvBinary::alloc(minsz)
}

/// Cache the binary within the byte and entry limits, or release its driver reference.
// Port of erts/emulator/drivers/common/inet_drv.c:2114 (release_buffer), OTP-29.1.1.
pub(crate) fn release_buffer(buf: DrvBinary) {
    let size = buf.len();
    if size > BUFFER_STACK_MAX_MEM_SIZE as usize {
        return;
    }
    let Some(mut bs) = get_bufstk() else {
        return;
    };
    // SAFETY: this thread alone accesses the initialized record under buffer_stack_key.
    let bufstk = unsafe { &mut bs.as_mut().buf };
    let size = size as i32;
    if bufstk.mem_size + size > BUFFER_STACK_MAX_MEM_SIZE || bufstk.pos >= BUFFER_STACK_SIZE {
        std::hint::cold_path();
        return;
    }
    debug_assert!(bufstk.pos != 0 || bufstk.mem_size == 0);
    bufstk.mem_size += size;
    bufstk.stk[bufstk.pos as usize].write(buf);
    bufstk.pos += 1;
    debug_assert!((0..=BUFFER_STACK_MAX_MEM_SIZE).contains(&bufstk.mem_size));
}

/// `desc->s` borrowed for a socket call.
pub(crate) fn sock_borrow(s: &RawFd) -> std::os::fd::BorrowedFd<'_> {
    // SAFETY: `s` is an open socket held by its inet descriptor; it is closed only by
    // `inet_stop_select` after `desc_close` took it out of the descriptor, so it outlives this
    // borrow of the descriptor's field.
    unsafe { std::os::fd::BorrowedFd::borrow_raw(*s) }
}

/// `sock_close(s)`: close(2) of a socket the inet driver owns (`inet_stop_select`).
pub(crate) fn sock_close(s: RawFd) {
    // SAFETY: `s` is the descriptor's socket; check_io released it (stop_select), so nothing
    // else refers to it, and the descriptor no longer holds it.
    unsafe { libc::close(s) };
}

/// `sock_name(s, &name, &sz)`: getsockname(2) into a `sockaddr_storage`.
pub(crate) fn sock_name(s: RawFd, name: &mut libc::sockaddr_storage) -> i32 {
    let mut sz = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `name`/`sz` is a whole `sockaddr_storage` the caller owns.
    unsafe { libc::getsockname(s, (name as *mut libc::sockaddr_storage).cast(), &mut sz) }
}

/// `sock_peer(s, &name, &sz)`: getpeername(2) into a `sockaddr_storage`.
pub(crate) fn sock_peer(s: RawFd, name: &mut libc::sockaddr_storage) -> i32 {
    let mut sz = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: `name`/`sz` is a whole `sockaddr_storage` the caller owns.
    unsafe { libc::getpeername(s, (name as *mut libc::sockaddr_storage).cast(), &mut sz) }
}

/// `sock_hostname(buf, len)`: gethostname(2) into `buf`.
pub(crate) fn sock_hostname(buf: &mut [u8]) -> i32 {
    // SAFETY: `buf` is a writable buffer of `buf.len()` bytes.
    unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) }
}

/// The `cmsghdr` at `off` of a control buffer, `None` past its end (`CMSG_FIRSTHDR` /
/// `NXT_CMSG_HDR` walking a buffer the kernel filled).
pub(crate) fn cmsg_hdr(control: &[u8], off: usize) -> Option<libc::cmsghdr> {
    let end = off.checked_add(std::mem::size_of::<libc::cmsghdr>())?;
    if end > control.len() {
        return None;
    }
    // SAFETY: `off..end` is inside `control`, and `cmsghdr` is plain integers, valid for any
    // bytes; `read_unaligned` does not need the buffer's alignment.
    Some(unsafe { std::ptr::read_unaligned(control[off..].as_ptr().cast()) })
}

/// `sock_bind(s, &addr.sa, len)`: bind(2) to the first `len` bytes of an `inet_address`.
pub(crate) fn sock_bind(s: RawFd, addr: &crate::inet_drv::InetAddress, len: usize) -> i32 {
    let len = len.min(addr.0.len());
    // SAFETY: `addr` is a whole `inet_address` (the sockaddr union), `len` within it; bind(2)
    // only reads it.
    unsafe { libc::bind(s, addr.0.as_ptr().cast(), len as libc::socklen_t) }
}

/// `sock_connect(s, &addr.sa, len)`: connect(2) to the first `len` bytes of an
/// `inet_address`.
pub(crate) fn sock_connect(s: RawFd, addr: &crate::inet_drv::InetAddress, len: usize) -> i32 {
    let len = len.min(addr.0.len());
    // SAFETY: as `sock_bind`; connect(2) only reads the address.
    unsafe { libc::connect(s, addr.0.as_ptr().cast(), len as libc::socklen_t) }
}

/// `sock_name(s, &addr.sa, &sz)`: getsockname(2) into an `inet_address`.
pub(crate) fn sock_name_addr(
    s: RawFd,
    addr: &mut crate::inet_drv::InetAddress,
    sz: &mut usize,
) -> i32 {
    let mut len = crate::inet_drv::INET_ADDRESS_SIZE as libc::socklen_t;
    // SAFETY: `addr` is a whole `inet_address` (the union of the sockaddr members), `len` its
    // size.
    let rc = unsafe { libc::getsockname(s, addr.0.as_mut_ptr().cast(), &mut len) };
    *sz = len as usize;
    rc
}

/// `sock_peer(s, &addr.sa, &sz)`: getpeername(2) into an `inet_address`.
pub(crate) fn sock_peer_addr(
    s: RawFd,
    addr: &mut crate::inet_drv::InetAddress,
    sz: &mut usize,
) -> i32 {
    let mut len = crate::inet_drv::INET_ADDRESS_SIZE as libc::socklen_t;
    // SAFETY: as `sock_name_addr`.
    let rc = unsafe { libc::getpeername(s, addr.0.as_mut_ptr().cast(), &mut len) };
    *sz = len as usize;
    rc
}

/// `sock_send(s, buf, len, 0)`: send(2) on a connected datagram socket.
pub(crate) fn sock_send(s: RawFd, buf: &[u8]) -> isize {
    // SAFETY: `buf` is a readable slice; `s` is the descriptor's socket (or -1: EBADF).
    unsafe { libc::send(s, buf.as_ptr().cast(), buf.len(), 0) }
}

/// Unix `sock_recv` into the packet receive buffer.
// Port of erts/emulator/drivers/common/inet_drv.c (packet_inet_input), OTP-29.1.1.
pub(crate) fn sock_recv(s: RawFd, data: *mut c_void, len: usize) -> isize {
    // SAFETY: the datagram descriptor owns len writable bytes at data for the call.
    unsafe { libc::recv(s, data, len, 0) }
}

/// Unix `sock_recvmsg` into the packet receive, address, and ancillary buffers.
// Port of erts/emulator/drivers/common/inet_drv.c (packet_inet_input), OTP-29.1.1.
pub(crate) fn sock_recvmsg(s: RawFd, msg: &mut libc::msghdr) -> isize {
    // SAFETY: the caller keeps the address, iovec, packet, and control storage live and
    // writable for the lengths in msg.
    unsafe { libc::recvmsg(s, msg, 0) }
}

/// Unix `sock_recvfrom` into the packet receive buffer and source address.
// Port of erts/emulator/drivers/common/inet_drv.c (packet_inet_input), OTP-29.1.1.
pub(crate) fn sock_recvfrom(
    s: RawFd,
    data: *mut c_void,
    len: usize,
    name: *mut libc::sockaddr,
    name_len: &mut libc::socklen_t,
) -> isize {
    // SAFETY: data and name point to separate, live writable buffers of len and *name_len.
    unsafe { libc::recvfrom(s, data, len, 0, name, name_len) }
}

/// `sock_sendto(s, buf, len, 0, &other.sa, sz)`: sendto(2).
pub(crate) fn sock_sendto(
    s: RawFd,
    buf: &[u8],
    other: &crate::inet_drv::InetAddress,
    sz: usize,
) -> isize {
    let sz = sz.min(other.0.len());
    // SAFETY: `buf` is a readable slice; `other` a whole `inet_address`, `sz` within it.
    unsafe {
        libc::sendto(
            s,
            buf.as_ptr().cast(),
            buf.len(),
            0,
            other.0.as_ptr().cast(),
            sz as libc::socklen_t,
        )
    }
}

/// `sock_sendmsg(s, &mhdr, 0)` of one data buffer with the ancillary `control` bytes, to
/// `name` (`msg_name` / `msg_namelen`) or, connected, to none.
pub(crate) fn sock_sendmsg(
    s: RawFd,
    name: Option<(&crate::inet_drv::InetAddress, usize)>,
    control: &[u8],
    buf: &[u8],
) -> isize {
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr().cast_mut().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: `msghdr` is plain integers and pointers, valid all-zero.
    let mut mhdr: libc::msghdr = unsafe { std::mem::zeroed() };
    if let Some((addr, sz)) = name {
        mhdr.msg_name = addr.0.as_ptr().cast_mut().cast();
        mhdr.msg_namelen = sz.min(addr.0.len()) as libc::socklen_t;
    }
    mhdr.msg_iov = &mut iov;
    mhdr.msg_iovlen = 1;
    mhdr.msg_control = control.as_ptr().cast_mut().cast();
    mhdr.msg_controllen = control.len() as _;
    // SAFETY: `mhdr` points at `iov` (over `buf`), `control` and the caller's address, all
    // alive across the call; sendmsg(2) only reads them.
    unsafe { libc::sendmsg(s, &mhdr, 0) }
}

/// `struct ifreq` of `inet_ctl_ifget` / `inet_ctl_ifset`, kept as its bytes: `ifr_name`, then
/// the `ifr_ifru` union (`ifr_addr`, `ifr_flags`, `ifr_mtu`, ... all at its start).
#[repr(C, align(8))]
pub(crate) struct IfReq([u8; std::mem::size_of::<libc::ifreq>()]);

impl IfReq {
    const NAME: usize = std::mem::offset_of!(libc::ifreq, ifr_name);
    const IFRU: usize = std::mem::offset_of!(libc::ifreq, ifr_ifru);

    /// `sys_memset(ifreq.ifr_name, 0, IFNAMSIZ)`, then the name, cut to `IFNAMSIZ - 1`.
    pub(crate) fn new(name: &[u8]) -> Self {
        let mut ifreq = Self([0; std::mem::size_of::<libc::ifreq>()]);
        let n = name.len().min(libc::IFNAMSIZ - 1);
        ifreq.0[Self::NAME..Self::NAME + n].copy_from_slice(&name[..n]);
        ifreq
    }

    /// The `ifr_ifru` union.
    pub(crate) fn ifru(&self) -> &[u8] {
        &self.0[Self::IFRU..]
    }

    pub(crate) fn ifru_mut(&mut self) -> &mut [u8] {
        &mut self.0[Self::IFRU..]
    }

    /// `ioctl(s, req, (char*)&ifreq)`.
    pub(crate) fn ioctl(&mut self, s: RawFd, req: libc::c_ulong) -> i32 {
        // SAFETY: `self` is a whole `struct ifreq` (same size, aligned), the argument every
        // SIOC[GS]IF* request takes; the kernel reads and writes only inside it.
        unsafe { libc::ioctl(s, req as _, self.0.as_mut_ptr()) }
    }
}

/// `ioctl(s, SIOCGIFCONF, ifcp)` of `get_ifconf` into `buf`; the `ifc_len` it set.
pub(crate) fn sock_ifconf(s: RawFd, buf: *mut u8, buflen: usize) -> Result<usize, i32> {
    let mut ifc = libc::ifconf {
        ifc_len: buflen as i32,
        ifc_ifcu: libc::__c_anonymous_ifc_ifcu {
            ifcu_buf: buf.cast(),
        },
    };
    // SAFETY: `ifc` points at `buf` with its length; the kernel writes at most that much.
    let rc = unsafe { libc::ioctl(s, libc::SIOCGIFCONF as _, &mut ifc) };
    if rc < 0 {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    } else {
        Ok(ifc.ifc_len as usize)
    }
}

/// The `struct ifaddrs` list of `call_getifaddrs`, released with `freeifaddrs` on drop.
pub(crate) struct IfAddrs(*mut libc::ifaddrs);

/// One `struct ifaddrs` node: the fields `inet_ctl_getifaddrs` and `inet_ctl_ifget` read,
/// each `sockaddr` as its bytes.
pub(crate) struct IfAddr<'a> {
    /// `ifa_name`, without its NUL.
    pub(crate) name: &'a [u8],
    /// `ifa_flags`.
    pub(crate) flags: u32,
    /// `ifa_addr`, `None` for C's NULL.
    pub(crate) addr: Option<&'a [u8]>,
    /// `ifa_netmask`.
    pub(crate) netmask: Option<&'a [u8]>,
    /// `ifa_dstaddr` / `ifa_broadaddr` (one union).
    pub(crate) dstaddr: Option<&'a [u8]>,
}

/// `getifaddrs(ifa_pp)`; the errno on failure.
pub(crate) fn getifaddrs() -> Result<IfAddrs, i32> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs(3) writes a list head into `head`, owned by the returned IfAddrs.
    if unsafe { libc::getifaddrs(&mut head) } < 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    Ok(IfAddrs(head))
}

impl Drop for IfAddrs {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the list came from getifaddrs(3) and is freed once.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
}

impl IfAddrs {
    /// `for (ifa_p = ...; ifa_p; ifa_p = ifa_p->ifa_next)`.
    pub(crate) fn iter(&self) -> impl Iterator<Item = IfAddr<'_>> {
        let mut cur = self.0;
        std::iter::from_fn(move || {
            if cur.is_null() {
                return None;
            }
            // SAFETY: `cur` is a node of the list `self` keeps alive.
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;
            let name = if ifa.ifa_name.is_null() {
                &[][..]
            } else {
                // SAFETY: getifaddrs names are NUL-terminated and live with the list.
                unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_bytes()
            };
            #[cfg(target_os = "linux")]
            let dst = ifa.ifa_ifu;
            #[cfg(not(target_os = "linux"))]
            let dst = ifa.ifa_dstaddr;
            Some(IfAddr {
                name,
                flags: ifa.ifa_flags,
                addr: sockaddr_bytes(ifa.ifa_addr),
                netmask: sockaddr_bytes(ifa.ifa_netmask),
                dstaddr: sockaddr_bytes(dst),
            })
        })
    }
}

/// The bytes of a getifaddrs `sockaddr`: `sa_len` of them on BSD (it may be shorter than
/// the family's struct: a netmask without its trailing zero bytes); elsewhere the size of
/// the struct the family names, as glibc allocates it.
fn sockaddr_bytes<'a>(sa: *const libc::sockaddr) -> Option<&'a [u8]> {
    if sa.is_null() {
        return None;
    }
    // A zero sa_len still has the family: BSD getifaddrs rounds each sockaddr up to a
    // 32-bit word (SA_RLEN).
    #[cfg(target_os = "macos")]
    // SAFETY: `sa` is a non-null getifaddrs sockaddr; `sa_len` is its first byte.
    let len = usize::from(unsafe { (*sa).sa_len }).max(2);
    #[cfg(not(target_os = "macos"))]
    let len = {
        // SAFETY: `sa` is a non-null getifaddrs sockaddr; every one starts with sa_family.
        let family = i32::from(unsafe { (*sa).sa_family });
        match family {
            libc::AF_INET => std::mem::size_of::<libc::sockaddr_in>(),
            libc::AF_INET6 => std::mem::size_of::<libc::sockaddr_in6>(),
            #[cfg(target_os = "linux")]
            libc::AF_PACKET => std::mem::size_of::<libc::sockaddr_ll>(),
            _ => std::mem::size_of::<libc::sockaddr>(),
        }
    };
    // SAFETY: getifaddrs allocates each sockaddr with at least `len` bytes (BSD: sa_len;
    // glibc: the family's struct), alive as long as the list.
    Some(unsafe { std::slice::from_raw_parts(sa.cast::<u8>(), len) })
}

/// `inet_descriptor* desc`: what `tcp_inet_ctl` / `packet_inet_ctl` pass to `inet_ctl`,
/// `inet_set_opts` and `inet_fill_opts` as `INETP(desc)`. `inet` is the first member of
/// both `#[repr(C)]` driver descriptors, so the pointer is the descriptor's address; it keeps
/// the provenance of the whole driver descriptor, so the casts back to `tcp_descriptor*` /
/// `udp_descriptor*` are valid.
// Port of erts/emulator/drivers/common/inet_drv.c:1381 (INETP), :1480 (tcp_descriptor),
// :1534 (udp_descriptor), OTP-29.1.1.
pub(crate) struct InetDescPtr<'a> {
    desc: NonNull<InetDescriptor>,
    _desc: PhantomData<&'a mut InetDescriptor>,
}

impl<'a> InetDescPtr<'a> {
    /// `INETP(desc)` of a `tcp_descriptor`.
    pub(crate) fn tcp(desc: &'a mut TcpDescriptor) -> Self {
        Self {
            desc: NonNull::from(desc).cast(),
            _desc: PhantomData,
        }
    }

    /// `INETP(udesc)` of a `udp_descriptor`.
    pub(crate) fn udp(desc: &'a mut UdpDescriptor) -> Self {
        Self {
            desc: NonNull::from(desc).cast(),
            _desc: PhantomData,
        }
    }

    /// `*desc`.
    pub(crate) fn inet(&mut self) -> &mut InetDescriptor {
        // SAFETY: `desc` is the first member of the driver descriptor borrowed mutably for
        // 'a; the returned borrow is tied to `&mut self`, so no other borrow of it is live.
        unsafe { self.desc.as_mut() }
    }

    /// `(tcp_descriptor*) desc`: `inet_start` gives a descriptor `sprotocol` `IPPROTO_TCP`
    /// only from `tcp_inet_start`, so the tag names the enclosing descriptor. inet_drv.c
    /// casts after an `stype == SOCK_STREAM` check too, which a `udp_inet` stream socket
    /// also passes; there the cast is declined instead of reading past `udp_descriptor`.
    pub(crate) fn as_tcp(&mut self) -> Option<&mut TcpDescriptor> {
        if self.inet().sprotocol() != libc::IPPROTO_TCP {
            return None;
        }
        // SAFETY: `sprotocol` is `IPPROTO_TCP`, so `desc` heads a `#[repr(C)]`
        // `TcpDescriptor` whose provenance it carries (`InetDescPtr::tcp`); the borrow is
        // tied to `&mut self`.
        Some(unsafe { self.desc.cast::<TcpDescriptor>().as_mut() })
    }

    /// `(udp_descriptor*) desc`: every non-TCP `inet_start` is `packet_inet_start`.
    pub(crate) fn as_udp(&mut self) -> Option<&mut UdpDescriptor> {
        if self.inet().sprotocol() == libc::IPPROTO_TCP {
            return None;
        }
        // SAFETY: `sprotocol` is not `IPPROTO_TCP`, so `desc` heads a `#[repr(C)]`
        // `UdpDescriptor` whose provenance it carries (`InetDescPtr::udp`); the borrow is
        // tied to `&mut self`.
        Some(unsafe { self.desc.cast::<UdpDescriptor>().as_mut() })
    }
}
