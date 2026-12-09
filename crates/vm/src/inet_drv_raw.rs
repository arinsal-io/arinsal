//! Raw libc wrappers used by `inet_drv` / `inet_udp`.
// Port of erts/emulator/drivers/common/inet_drv.c (`sock_setopt`, `sock_getopt`,
// `inet_ctl_open` `HAVE_SETNS`), OTP-29.1.1.

use std::os::fd::RawFd;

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

/// `get_bufstk`: the calling thread's inet buffer stack, stored under `key` in the driver
/// thread-specific data and allocated on first use; `f` runs with it.
// Port of erts/emulator/drivers/common/inet_drv.c:2048 (get_bufstk), OTP-29.1.1.
pub(crate) fn with_bufstk<T: Default, R>(
    key: arinsal_drv::erl_drv_thread::ErlDrvTSDKey,
    f: impl FnOnce(&mut T) -> R,
) -> R {
    use arinsal_drv::erl_drv_thread::{erl_drv_tsd_get, erl_drv_tsd_set};
    let mut bs = erl_drv_tsd_get(key).cast::<T>();
    if bs.is_null() {
        bs = Box::into_raw(Box::<T>::default());
        erl_drv_tsd_set(key, bs.cast());
    }
    // SAFETY: the pointer under `key` is this thread's own stack, set above from a `Box<T>`
    // and never freed (erts keeps it for the thread's life); only this thread reads it, and
    // `f` cannot reach `with_bufstk` again, so the borrow is exclusive.
    f(unsafe { &mut *bs })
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
/// `NXT_CMSG_HDR` walking a buffer the kernel filled). Only `inet_fill_pktoptions` (`IP_PKTOPTIONS`, Linux) walks one.
#[cfg(target_os = "linux")]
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
pub(crate) fn sock_ifconf(s: RawFd, buf: &mut [u8]) -> Result<usize, i32> {
    let mut ifc = libc::ifconf {
        ifc_len: buf.len() as i32,
        ifc_ifcu: libc::__c_anonymous_ifc_ifcu {
            ifcu_buf: buf.as_mut_ptr().cast(),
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
