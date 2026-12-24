//! Socket system calls: option set and get, opening in a network namespace, `errno` text.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (sock_setopt, sock_getopt, inet_set_opts
//! helpers, open_inet_socket), OTP-29.1.1.

use super::raw;
use std::borrow::Cow;
#[cfg(target_os = "linux")]
use std::os::fd::IntoRawFd;
use std::os::fd::{OwnedFd, RawFd};

pub(super) fn sock_getopt_int(fd: RawFd, level: i32, name: i32) -> Option<i32> {
    let mut val = 0i32;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    let rc = raw::sock_getopt(fd, level, name, (&mut val as *mut i32).cast(), &mut len);
    (rc == 0).then_some(val)
}

/// Port of inet_drv.c:6831 (`inet_setopt`), OTP-29.1.1.
pub(super) fn inet_setopt(
    fd: Option<RawFd>,
    proto: i32,
    ty: i32,
    arg: *const u8,
    arg_sz: libc::socklen_t,
    propagate: bool,
) -> bool {
    let Some(fd) = fd else {
        return !propagate;
    };
    #[cfg(target_os = "linux")]
    {
        setopt_prio_tos_trick(fd, proto, ty, arg, arg_sz, propagate)
    }
    #[cfg(not(target_os = "linux"))]
    {
        raw::sock_setopt(fd, proto, ty, arg, arg_sz) == 0 || !propagate
    }
}

pub(super) fn inet_setopt_int(
    fd: Option<RawFd>,
    proto: i32,
    ty: i32,
    val: i32,
    propagate: bool,
) -> bool {
    inet_setopt(
        fd,
        proto,
        ty,
        (&val as *const i32).cast(),
        std::mem::size_of::<i32>() as libc::socklen_t,
        propagate,
    )
}

/// Port of inet_drv.c:6773 (`setopt_prio_tos_trick`), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn setopt_prio_tos_trick(
    fd: RawFd,
    proto: i32,
    ty: i32,
    arg: *const u8,
    arg_sz: libc::socklen_t,
    propagate: bool,
) -> bool {
    let mut prio = 0i32;
    let mut prio_sz = std::mem::size_of::<i32>() as libc::socklen_t;
    let res_prio = raw::sock_getopt(
        fd,
        libc::SOL_SOCKET,
        libc::SO_PRIORITY,
        (&mut prio as *mut i32).cast(),
        &mut prio_sz,
    );
    let mut tos = 0i32;
    let mut tos_sz = std::mem::size_of::<i32>() as libc::socklen_t;
    let res_tos = raw::sock_getopt(
        fd,
        libc::IPPROTO_IP,
        libc::IP_TOS,
        (&mut tos as *mut i32).cast(),
        &mut tos_sz,
    );
    let mut res = raw::sock_setopt(fd, proto, ty, arg, arg_sz);
    if res == 0 && ty != libc::SO_PRIORITY {
        if ty != libc::IP_TOS && res_tos == 0 {
            let restored = raw::sock_setopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_TOS,
                (&tos as *const i32).cast(),
                tos_sz,
            );
            if propagate {
                res = restored;
            }
        }
        if res == 0 && res_prio == 0 {
            let restored = raw::sock_setopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PRIORITY,
                (&prio as *const i32).cast(),
                prio_sz,
            );
            if propagate {
                if restored != 0 && last_errno() == libc::EPERM {
                    res = 0;
                } else {
                    res = restored;
                }
            }
        }
    }
    res == 0 || !propagate
}

/// Port of inet_drv.c:5118 (`inet_ctl_open`, including `HAVE_SETNS`), OTP-29.1.1.
pub(super) fn open_inet_socket(
    domain: i32,
    ty: i32,
    proto: i32,
    netns: Option<&[u8]>,
) -> Result<OwnedFd, i32> {
    let proto = if domain == libc::AF_UNIX { 0 } else { proto };
    #[cfg(target_os = "linux")]
    if let Some(path) = netns {
        return open_socket_in_netns(domain, ty, proto, path);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = netns;
    crate::port::socket_cloexec(domain, ty, proto)
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))
}

#[cfg(target_os = "linux")]
fn open_socket_in_netns(domain: i32, ty: i32, proto: i32, path: &[u8]) -> Result<OwnedFd, i32> {
    // Port of inet_drv.c:5133-5199 (`inet_ctl_open` `HAVE_SETNS`), OTP-29.1.1.
    let current_ns = raw::open_rdonly(b"/proc/self/ns/net")?;
    let new_ns = match raw::open_rdonly(path) {
        Ok(fd) => fd,
        Err(save_errno) => {
            raw::close_eintr(current_ns);
            return Err(save_errno);
        }
    };
    if raw::setns(new_ns, libc::CLONE_NEWNET) != 0 {
        let save_errno = last_errno();
        raw::close_eintr(new_ns);
        raw::close_eintr(current_ns);
        return Err(save_errno);
    }
    raw::close_eintr(new_ns);

    let opened = crate::port::socket_cloexec(domain, ty, proto);
    if raw::setns(current_ns, libc::CLONE_NEWNET) != 0 {
        let save_errno = if opened.is_ok() {
            last_errno()
        } else {
            opened
                .as_ref()
                .err()
                .and_then(|error| error.raw_os_error())
                .unwrap_or(libc::EIO)
        };
        if let Ok(fd) = opened {
            raw::close_eintr(fd.into_raw_fd());
        }
        raw::close_eintr(current_ns);
        return Err(save_errno);
    }
    raw::close_eintr(current_ns);
    opened.map_err(io_errno)
}

#[cfg(target_os = "linux")]
fn io_errno(error: std::io::Error) -> i32 {
    error.raw_os_error().unwrap_or(libc::EIO)
}

// g_inet_udp
pub(crate) fn last_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

/// The driver reserves this value outside the POSIX errno range.
// Port of erts/emulator/drivers/common/inet_drv.c (INET_ERRNO_SYSTEM_LIMIT), OTP-29.1.1.
pub(super) const INET_ERRNO_SYSTEM_LIMIT: i32 = 15 << 8;

/// The name shared by control errors and asynchronous socket errors.
// Port of erts/emulator/drivers/common/inet_drv.c:2249 (errno_str), OTP-29.1.1.
pub(crate) fn errno_str(err: i32) -> Cow<'static, str> {
    match err {
        INET_ERRNO_SYSTEM_LIMIT => Cow::Borrowed("system_limit"),
        _ => Cow::Borrowed(
            arinsal_drv::erl_errno_id(err)
                .to_str()
                .expect("errno names are ASCII"),
        ),
    }
}

// Darwin's SO_BINDTODEVICE is 0x1134 (sys/socket.h); the libc crate does not name it there.
#[cfg(all(have_so_bindtodevice, target_os = "macos"))]
pub(super) const SO_BINDTODEVICE: i32 = 0x1134;
#[cfg(all(have_so_bindtodevice, not(target_os = "macos")))]
pub(super) const SO_BINDTODEVICE: i32 = libc::SO_BINDTODEVICE;
