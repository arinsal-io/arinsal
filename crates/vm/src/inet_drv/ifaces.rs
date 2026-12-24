//! The interface list and flag conversion for `INET_REQ_GETIFLIST` and `INET_REQ_IFGET`.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (inet_ctl_getiflist, ifget_flags), OTP-29.1.1.

use super::codes::{
    INET_IFF_BROADCAST, INET_IFF_LOOPBACK, INET_IFF_MULTICAST, INET_IFF_POINTTOPOINT,
    INET_IFF_RUNNING, INET_IFF_UP,
};
use super::descriptor::InetDescriptor;
use super::raw::{self, write_control};
use super::reply::{INET_REP_OK, ctl_error};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use std::ffi::c_char;
use std::os::fd::{AsRawFd, RawFd};

/// `INET_REQ_GETIFLIST`: the names of the interfaces with an IPv4 or IPv6 address, from
/// `SIOCGIFCONF` on the port's socket.
// Port of erts/emulator/drivers/common/inet_drv.c:5671 (inet_ctl_getiflist), OTP-29.1.1.
pub(super) fn inet_ctl_getiflist(
    desc: &InetDescriptor,
    rbuf: &mut *mut c_char,
    rsize: usize,
) -> isize {
    let s = desc.s.as_raw_fd();
    let (ifbuf, ifc_len) = match get_ifconf(s) {
        Ok(buf) => buf,
        Err(err) => return ctl_error(err, rbuf, rsize),
    };
    let buf = crate::drv::mem::slice(ifbuf, ifc_len);
    let sbuf = crate::drv::binary::alloc(ifc_len + 1).cast::<c_char>();
    if sbuf.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, ifc_len + 1);
    }
    write_control(sbuf, 0, &[INET_REP_OK]);
    let mut used = 1;
    let mut i = 0;
    let ifreq = std::mem::size_of::<libc::ifreq>();
    let name_len = libc::IFNAMSIZ;
    loop {
        if i + name_len + 2 > buf.len() {
            break;
        }
        // n = sizeof(ifr_name) + SIZEA(ifr_addr): BSD sockaddrs carry sa_len and a one-byte
        // family; Linux entries are all sizeof(struct ifreq) with a native-endian family.
        #[cfg(target_os = "macos")]
        let (n, family) = {
            let sa_len = buf[i + name_len] as usize;
            let sa_size = sa_len.max(std::mem::size_of::<libc::sockaddr>());
            (
                (name_len + sa_size).max(ifreq),
                i32::from(buf[i + name_len + 1]),
            )
        };
        #[cfg(not(target_os = "macos"))]
        let (n, family) = (
            ifreq,
            i32::from(u16::from_ne_bytes([
                buf[i + name_len],
                buf[i + name_len + 1],
            ])),
        );
        if i + n > buf.len() {
            break;
        }
        if family == libc::AF_INET6 || family == libc::AF_INET {
            let name = &buf[i..i + name_len];
            let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
            write_control(sbuf, used, &name[..end]);
            used += end;
            write_control(sbuf, used, &[0]);
            used += 1;
        }
        i += n;
        if i >= buf.len() {
            break;
        }
    }
    crate::drv::binary::free(ifbuf.cast());
    *rbuf = sbuf;
    used as isize
}

/// `get_ifconf`: `SIOCGIFCONF` into a buffer grown until the kernel's answer stops growing.
// Port of erts/emulator/drivers/common/inet_drv.c:5643 (get_ifconf), OTP-29.1.1.
fn get_ifconf(s: RawFd) -> Result<(*mut u8, usize), i32> {
    let mut ifc_len = 0;
    let mut buflen = 100 * std::mem::size_of::<libc::ifreq>();
    let mut buf = crate::drv::binary::alloc(buflen).cast::<u8>();
    if buf.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, buflen);
    }
    loop {
        match raw::sock_ifconf(s, buf, buflen) {
            Err(res) => {
                if res != libc::EINVAL || ifc_len != 0 {
                    crate::drv::binary::free(buf.cast());
                    return Err(res);
                }
            }
            Ok(len) => {
                if len == ifc_len {
                    // buf large enough
                    return Ok((buf, len));
                }
                ifc_len = len;
            }
        }
        buflen += 10 * std::mem::size_of::<libc::ifreq>();
        buf = crate::drv::binary::realloc(buf.cast(), buflen).cast();
        if buf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, buflen);
        }
    }
}

/// `IFGET_FLAGS(cflags)`.
pub(super) fn ifget_flags(cflags: u32) -> i32 {
    // Port of inet_drv.c:5476 (IFGET_FLAGS), OTP-29.1.1.
    let mut flags = 0i32;
    if cflags & libc::IFF_UP as u32 != 0 {
        flags |= INET_IFF_UP | INET_IFF_RUNNING;
    }
    if cflags & libc::IFF_BROADCAST as u32 != 0 {
        flags |= INET_IFF_BROADCAST;
    }
    if cflags & libc::IFF_LOOPBACK as u32 != 0 {
        flags |= INET_IFF_LOOPBACK;
    }
    if cflags & libc::IFF_POINTOPOINT as u32 != 0 {
        flags |= INET_IFF_POINTTOPOINT;
    }
    if cflags & libc::IFF_MULTICAST as u32 != 0 {
        flags |= INET_IFF_MULTICAST;
    }
    flags
}
