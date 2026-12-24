//! The input buffer of a `tcp_inet` descriptor and the packet-length arithmetic over it.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_expand_buffer, tcp_push_buffer, tcp_remain,
//! tcp_packet_get_length), OTP-29.1.1.

use super::codes::TCP_ADDF_NO_READ_AHEAD;
use super::descriptor::TcpDescriptor;
use super::packet::packet_type;
use super::raw::{DrvBinary, alloc_buffer, release_buffer};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use arinsal_packet::{PacketOptions, PacketState, PacketType, packet_get_length};

/// `free_buffer`: a buffer nothing else references goes back to the stack; one a delivered
/// sub-binary still references only loses this reference.
// Port of erts/emulator/drivers/common/inet_drv.c:2163 (free_buffer), OTP-29.1.1.
pub(crate) fn free_buffer(buf: DrvBinary) {
    if buf.refc() == 1 {
        release_buffer(buf);
    }
}

/// Grow the buffer so `len` bytes fit from `i_ptr_start`, keeping `i_ptr_start` and the bytes
/// before it.
// Port of erts/emulator/drivers/common/inet_drv.c:11631 (tcp_expand_buffer), OTP-29.1.1.
pub(super) fn tcp_expand_buffer(inner: &mut TcpDescriptor, len: usize) -> Result<(), ()> {
    let bin = inner.i_buf.as_mut().expect("tcp_expand_buffer needs i_buf");
    let used = inner.i_ptr_start.addr() - bin.bytes_ptr().addr();
    if len > i32::MAX as usize - used {
        return Err(());
    }
    let ulen = used + len;
    if inner.i_bufsz as usize >= ulen {
        // The packet fits.
        return Ok(());
    }
    if bin.len() < ulen {
        let filled = inner.i_ptr.addr() - inner.i_ptr_start.addr();
        if !bin.realloc_fnf(ulen) {
            return Err(());
        }
        inner.i_ptr_start = bin.bytes_ptr().wrapping_add(used);
        inner.i_ptr = inner.i_ptr_start.wrapping_add(filled);
    }
    // A large enough buffer only gets its "virtual" size set.
    inner.i_bufsz = ulen as i32;
    Ok(())
}

/// Put `buf` back in front of the buffered input (`gen_tcp:unrecv/2`).
// Port of erts/emulator/drivers/common/inet_drv.c:11672 (tcp_push_buffer), OTP-29.1.1.
pub(super) fn tcp_push_buffer(inner: &mut TcpDescriptor, buf: &[u8]) -> i32 {
    let len = buf.len();
    match inner.i_buf.as_mut() {
        None => {
            let mut bin = alloc_buffer(len)
                .unwrap_or_else(|| erts_alloc_enomem(ErtsAlcType::DRV_BINARY, len));
            bin.bytes_mut_unique().expect("a fresh driver binary")[..len].write_copy_of_slice(buf);
            inner.i_bufsz = len as i32;
            inner.i_ptr_start = bin.bytes_ptr();
            inner.i_ptr = inner.i_ptr_start.wrapping_add(len);
            inner.i_buf = Some(bin);
        }
        Some(bin) => {
            let sz_before = inner.i_ptr_start.addr() - bin.bytes_ptr().addr();
            let sz_filled = inner.i_ptr.addr() - inner.i_ptr_start.addr();
            if len <= sz_before {
                let bytes = bin.bytes_mut_unique().expect("i_buf is not shared");
                bytes[sz_before - len..sz_before].write_copy_of_slice(buf);
                inner.i_ptr_start = inner.i_ptr_start.wrapping_sub(len);
            } else {
                let size = inner.i_bufsz as usize + len;
                let mut new = alloc_buffer(size)
                    .unwrap_or_else(|| erts_alloc_enomem(ErtsAlcType::DRV_BINARY, size));
                let bytes = new.bytes_mut_unique().expect("a fresh driver binary");
                bytes[..len].write_copy_of_slice(buf);
                bytes[len..len + sz_filled]
                    .write_copy_of_slice(bin.bytes(sz_before..sz_before + sz_filled));
                inner.i_bufsz += len as i32;
                inner.i_ptr_start = new.bytes_ptr();
                inner.i_ptr = inner.i_ptr_start.wrapping_add(sz_filled + len);
                if let Some(old) = inner.i_buf.replace(new) {
                    free_buffer(old);
                }
            }
        }
    }
    inner.i_remain = 0;
    0
}

/// Clear the current input buffer.
// Port of erts/emulator/drivers/common/inet_drv.c:11706 (tcp_clear_input), OTP-29.1.1.
pub(super) fn tcp_clear_input(inner: &mut TcpDescriptor) {
    if let Some(buf) = inner.i_buf.take() {
        free_buffer(buf);
    }
    inner.i_remain = 0;
    inner.i_ptr = std::ptr::null_mut();
    inner.i_ptr_start = std::ptr::null_mut();
    inner.i_bufsz = 0;
}

/// Move the buffered bytes so `i_ptr_start` is the start of `i_buf`.
// Port of erts/emulator/drivers/common/inet_drv.c:11729 (tcp_restart_input), OTP-29.1.1.
pub(super) fn tcp_restart_input(inner: &mut TcpDescriptor) {
    let bin = inner.i_buf.as_mut().expect("tcp_restart_input needs i_buf");
    let base = bin.bytes_ptr();
    if inner.i_ptr_start != base {
        let n = inner.i_ptr.addr() - inner.i_ptr_start.addr();
        let start = inner.i_ptr_start.addr() - base.addr();
        bin.bytes_mut_unique()
            .expect("i_buf is not shared")
            .copy_within(start..start + n, 0);
        inner.i_ptr_start = base;
        inner.i_ptr = base.wrapping_add(n);
    }
}

/// How many more bytes make `packet_get_length` return the length when it could not
/// (`TCP_ADDF_NO_READ_AHEAD`); 0 reads ahead.
// Port of erts/emulator/drivers/common/inet_drv.c:12895 (packet_header_length), OTP-29.1.1.
pub(super) fn packet_header_length(inner: &TcpDescriptor) -> usize {
    if inner.tcp_add_flags & TCP_ADDF_NO_READ_AHEAD == 0 {
        return 0;
    }
    let hlen = match packet_type(inner.inet.htype) {
        Some(PacketType::Raw) => return 0,
        Some(PacketType::Length1) => 1,
        Some(PacketType::Length2) => 2,
        Some(PacketType::Length4 | PacketType::Sunrm | PacketType::Tpkt) => 4,
        Some(PacketType::Asn1) => 2,
        Some(PacketType::SslTls) => 5,
        Some(PacketType::Cdr) => 12,
        Some(PacketType::Fcgi) => 8,
        _ => return 1,
    };
    let n = inner.i_ptr.addr() - inner.i_ptr_start.addr();
    if hlen > n { hlen - n } else { 1 }
}

/// `packet_get_length` on the buffered input with the socket's options; `i_bufsz` truncates.
fn tcp_packet_get_length(inner: &TcpDescriptor, state: &mut PacketState) -> isize {
    // packet_get_length: an unknown packet type is a packet error.
    let Some(ty) = packet_type(inner.inet.htype) else {
        return -1;
    };
    let opts = PacketOptions {
        packet_size: inner.inet.psize,
        line_length: inner.i_bufsz as u32,
        line_delimiter: inner.inet.delimiter,
    };
    let bytes = inner.i_buf.as_ref().map_or(&[][..], |bin| {
        let base = bin.bytes_ptr().addr();
        bin.bytes(inner.i_ptr_start.addr() - base..inner.i_ptr.addr() - base)
    });
    packet_get_length(ty, bytes, opts, state)
}

/// The bytes still to read before a packet can be delivered: 0 with a complete packet of
/// `*len` bytes buffered, `> 0` bytes to read (`*len` is the packet length, or 0 when it is
/// not known yet), `< 0` on a packet error.
// Port of erts/emulator/drivers/common/inet_drv.c:12967 (tcp_remain), OTP-29.1.1.
pub(super) fn tcp_remain(inner: &mut TcpDescriptor, len: &mut usize) -> isize {
    let bin = inner.i_buf.as_ref().expect("tcp_remain needs i_buf");
    let nfill = inner.i_ptr.addr() - bin.bytes_ptr().addr();
    let nsz = inner.i_bufsz as isize - nfill as isize;
    let n = inner.i_ptr.addr() - inner.i_ptr_start.addr();
    let mut state = inner.http_state;
    let tlen = tcp_packet_get_length(inner, &mut state);
    inner.http_state = state;
    if tlen > 0 {
        let tlen = tlen as usize;
        *len = tlen;
        if tlen <= n {
            // Got a packet.
            return 0;
        }
        // Need a known amount more.
        if tcp_expand_buffer(inner, tlen).is_err() {
            return -1;
        }
        return (tlen - n) as isize;
    }
    if tlen < 0 {
        return -1;
    }
    // Need an unknown amount more.
    *len = 0;
    let nread = packet_header_length(inner);
    if nread != 0 {
        tcp_restart_input(inner);
        return nread as isize;
    }
    if nsz == 0 {
        // No remaining space: the buffer is full.
        if nfill == n {
            // The current packet itself fills the buffer.
            let psize = inner.inet.psize as usize;
            if psize != 0 && psize > nfill {
                // A max packet size larger than the buffer: expand to it.
                if tcp_expand_buffer(inner, psize).is_err() {
                    return -1;
                }
                return (psize - n) as isize;
            }
            return -1;
        }
        tcp_restart_input(inner);
        // The unused space before i_ptr_start.
        return (nfill - n) as isize;
    }
    tcp_restart_input(inner);
    // Remaining buffer space.
    nsz
}
