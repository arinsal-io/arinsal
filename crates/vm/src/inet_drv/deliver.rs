//! Delivering received data to the owner: `{tcp, S, Data}`, async and port data, passive
//! and error messages.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (tcp_deliver, tcp_reply_data, tcp_message,
//! tcp_data_message), OTP-29.1.1.

use super::async_ops::deq_async;
use super::buffer::{free_buffer, tcp_clear_input, tcp_remain, tcp_restart_input};
use super::close::{FD_CLOSE, FD_READ, sock_select};
use super::codes::{DELIVER_PORT, INET_MODE_BINARY, INET_PASSIVE};
use super::connect::note_active;
use super::descriptor::{InetDescriptor, TcpDescriptor, inet_input_count};
use super::driver::am;
use super::packet::{TcpPacketCallbacks, packet_type};
use super::raw::{DrvBinary, alloc_buffer};
use super::recv::tcp_restart_recv;
use super::spec::{PACKET_ERL_DRV_TERM_DATA_LEN, Spec, erl_drv_output_term, erl_drv_send_term};
use super::timers::{cancel_multi_timer, tcp_inet_recv_timeout};
use crate::Pid;
use crate::drv::Port;
use arinsal_packet::{PacketType, packet_get_body, packet_parse};
use arinsal_term::Term;

/// `{tcp_error, S, Error}` to the owner.
// Port of erts/emulator/drivers/common/inet_drv.c:4079 (tcp_error_message), OTP-29.1.1.
pub(super) fn tcp_error_message(port: Port, reason: &str) -> i32 {
    let mut spec = Spec::<8>::new();
    spec.atom(am().tcp_error)
        .port(port.id())
        .atom(crate::atom_cache::put(reason))
        .tuple(3);
    erl_drv_output_term(port, &spec)
}

/// `{tcp_passive, S}` / `{udp_passive, S}` to the owner, by `sprotocol`.
// Port of erts/emulator/drivers/common/inet_drv.c:4215 (packet_passive_message), OTP-29.1.1.
pub(crate) fn packet_passive_message(port: Port, desc: &InetDescriptor) -> i32 {
    let passive = if desc.sprotocol == libc::IPPROTO_TCP {
        am().tcp_passive
    } else {
        am().udp_passive
    };
    let mut spec = Spec::<6>::new();
    spec.atom(passive).port(port.id()).tuple(2);
    erl_drv_output_term(port, &spec)
}

/// `[H1..Hsz | Data]` of a packet body (`INET_MODE_LIST`, or only headers: a string; else the
/// binary after a `hsz`-byte string head). `bin` set references the driver binary
/// (`LOAD_BINARY`), otherwise the bytes are copied (`LOAD_BUF2BINARY`).
// Port of erts/emulator/drivers/common/inet_drv.c:3987 (tcp_message), 4024 (tcp_binary_message)
// and 3870 (inet_async_binary_data), OTP-29.1.1.
pub(crate) fn load_packet_data<'a, const N: usize>(
    spec: &mut Spec<'a, N>,
    buf: &'a [u8],
    bin: Option<(&'a DrvBinary, usize)>,
    binary: bool,
    hsz: usize,
) {
    if !binary || hsz > buf.len() {
        spec.string(buf);
        return;
    }
    let sz = buf.len() - hsz;
    match bin {
        Some((bin, offs)) => spec.binary(bin, offs + hsz, sz),
        None => spec.buf2binary(&buf[hsz..]),
    };
    if hsz > 0 {
        spec.string_cons(&buf[..hsz]);
    }
}

/// Deliver all ready packets; with `len == 0`, first check for a ready packet. Returns the
/// number of packets delivered or a negative status from framing or delivery.
// Port of erts/emulator/drivers/common/inet_drv.c:13042 (tcp_deliver), OTP-29.1.1.
pub(super) fn tcp_deliver(handle: Port, inner: &mut TcpDescriptor, mut len: usize) -> i32 {
    let mut count = 0;
    // Poll for a ready packet.
    if len == 0 {
        // Empty buffer or waiting for more input.
        if inner.i_buf.is_none() || inner.i_remain > 0 {
            return 0;
        }
        let n = tcp_remain(inner, &mut len);
        if n < 0 {
            return n as i32;
        } else if n > 0 {
            if len > 0 {
                inner.i_remain = n as i32;
            }
            return 0;
        }
    }
    while len > 0 {
        // tcp_reply_data: deliver = port goes to the owner; a passive socket answers the
        // queued receive (deq_async).
        let active = inner.inet.active != INET_PASSIVE;
        let who = if active || inner.inet.deliver == DELIVER_PORT {
            DataWho::Active
        } else {
            // inet_async_data: deq_async.
            let Some(op) = deq_async(&mut inner.inet) else {
                std::hint::cold_path();
                return -1;
            };
            DataWho::Async(op.caller, op.id)
        };
        inet_input_count(&mut inner.inet, len);
        let orig_size = inner.i_buf.as_ref().map_or(0, |bin| bin.len());
        // Deliver binary? (>= 75% of the buffer.)
        let binary = len >= orig_size - (orig_size >> 2);
        let code = tcp_reply_data(handle, inner, who, len, binary);
        if code < 0 {
            std::hint::cold_path();
            return code;
        }
        if binary {
            let ptr_end = inner.i_ptr_start.wrapping_add(len);
            if ptr_end == inner.i_ptr {
                // Nothing after it.
                tcp_clear_input(inner);
            } else {
                // Move the trail to the beginning of a new buffer.
                std::hint::cold_path();
                let Some(mut bin) = alloc_buffer(inner.i_bufsz as usize) else {
                    return -1;
                };
                let sz = inner.i_ptr.addr() - ptr_end.addr();
                let old = inner.i_buf.as_ref().expect("tcp_deliver has a buffer");
                let offset = ptr_end.addr() - old.bytes_ptr().addr();
                bin.bytes_mut_unique().expect("a fresh driver binary")[..sz]
                    .write_copy_of_slice(old.bytes(offset..offset + sz));
                inner.i_ptr_start = bin.bytes_ptr();
                inner.i_ptr = inner.i_ptr_start.wrapping_add(sz);
                if let Some(old) = inner.i_buf.replace(bin) {
                    free_buffer(old);
                }
                inner.i_remain = 0;
            }
        } else {
            inner.i_ptr_start = inner.i_ptr_start.wrapping_add(len);
            if inner.i_ptr_start == inner.i_ptr {
                tcp_clear_input(inner);
            } else {
                inner.i_remain = 0;
            }
        }
        count += 1;
        if inner.inet.active == INET_PASSIVE {
            if active && inner.inet.async_op().is_some() {
                tcp_restart_recv(handle, inner);
                return count;
            }
            cancel_multi_timer(handle, inner, tcp_inet_recv_timeout);
            sock_select(handle, &mut inner.inet, FD_READ | FD_CLOSE, false);
            if inner.i_buf.is_some() {
                tcp_restart_input(inner);
            }
            len = 0;
        } else if inner.i_buf.is_none() {
            len = 0;
        } else {
            let n = tcp_remain(inner, &mut len);
            if n < 0 {
                return n as i32;
            } else if n > 0 {
                if len > 0 {
                    inner.i_remain = n as i32;
                }
                len = 0;
            }
        }
    }
    count
}

#[derive(Clone, Copy)]
pub(super) enum DataWho {
    Active,
    Async(Pid, i32),
}

/// Deliver the `len`-byte packet at `i_ptr_start`: the body to a `deliver = port` owner, else
/// `packet_parse` with `packet_callbacks_inetdrv`, and the plain body when the packet type has
/// no parsing. `binary` is `tcp_reply_binary_data`: the body is a sub-binary of `i_buf`.
// Port of erts/emulator/drivers/common/inet_drv.c:4279 (tcp_reply_data) and :4305
// (tcp_reply_binary_data), OTP-29.1.1.
fn tcp_reply_data(
    handle: Port,
    inner: &mut TcpDescriptor,
    who: DataWho,
    len: usize,
    binary: bool,
) -> i32 {
    let ty = packet_type(inner.inet.htype).expect("tcp_remain found a packet");
    let bin = inner.i_buf.as_ref().expect("tcp_deliver has a buffer");
    let start = inner.i_ptr_start.addr() - bin.bytes_ptr().addr();
    let buf = bin.bytes(start..start + len);
    let body = packet_get_body(ty, buf);
    let offs = start + (body.as_ptr() as usize - buf.as_ptr() as usize);
    let code = if inner.inet.deliver == DELIVER_PORT {
        if binary {
            let mode = (inner.inet.mode == INET_MODE_BINARY, inner.inet.hsz as usize);
            inet_port_binary_data(handle, mode, bin, offs, body.len())
        } else {
            inet_port_data(handle, inner, body)
        }
    } else {
        let mut desc = TcpPacketCallbacks {
            handle,
            who,
            string_as_bin: matches!(ty, PacketType::HttpBin | PacketType::HttphBin),
        };
        let parsed = packet_parse(ty, buf, &mut inner.http_state, &mut desc);
        if parsed == 0 {
            match (who, binary) {
                (DataWho::Active, false) => tcp_message(handle, &inner.inet, body),
                (DataWho::Active, true) => tcp_binary_message(handle, &inner.inet, bin, offs, body),
                (DataWho::Async(caller, aref), false) => {
                    return inet_async_data(handle, &inner.inet, caller, aref, body);
                }
                (DataWho::Async(caller, aref), true) => {
                    return inet_async_binary_data(
                        handle,
                        &inner.inet,
                        (caller, aref),
                        bin,
                        offs,
                        body,
                    );
                }
            }
        } else {
            parsed
        }
    };
    if code >= 0 {
        note_active(handle, inner);
    }
    code
}

/// `inet_port_data`: `driver_output2` of the body, the first `hsz` bytes as list header
/// (all of it in list mode or when shorter).
// Port of erts/emulator/drivers/common/inet_drv.c:2753 (inet_port_data), OTP-29.1.1.
fn inet_port_data(handle: Port, inner: &TcpDescriptor, buf: &[u8]) -> i32 {
    let hsz = inner.inet.hsz as usize;
    if inner.inet.mode != INET_MODE_BINARY || hsz > buf.len() {
        handle.driver_output2(buf, None)
    } else if hsz > 0 {
        handle.driver_output2(&buf[..hsz], Some(&buf[hsz..]))
    } else {
        handle.driver_output(Some(buf))
    }
}

/// `inet_port_binary_data`: `driver_output_binary` of the body after the `hsz`-byte list
/// header, referencing `bin`.
// Port of erts/emulator/drivers/common/inet_drv.c:2772 (inet_port_binary_data), OTP-29.1.1.
pub(crate) fn inet_port_binary_data(
    handle: Port,
    (binary, hsz): (bool, usize),
    bin: &DrvBinary,
    offs: usize,
    len: usize,
) -> i32 {
    let buf = bin.bytes(offs..offs + len);
    if !binary || hsz > len {
        handle.driver_output2(buf, None)
    } else {
        handle.driver_output_binary(&buf[..hsz], bin.as_ptr(), offs + hsz, len - hsz)
    }
}

/// `{tcp, S, Data}` with a copied packet body.
// Port of erts/emulator/drivers/common/inet_drv.c:3987 (tcp_message), OTP-29.1.1.
fn tcp_message(handle: Port, desc: &InetDescriptor, buf: &[u8]) -> i32 {
    tcp_data_message(handle, desc, buf, None)
}

/// `{tcp, S, Data}` with a body referencing the receive binary.
// Port of erts/emulator/drivers/common/inet_drv.c:4026 (tcp_binary_message), OTP-29.1.1.
fn tcp_binary_message(
    handle: Port,
    desc: &InetDescriptor,
    bin: &DrvBinary,
    offs: usize,
    buf: &[u8],
) -> i32 {
    tcp_data_message(handle, desc, buf, Some((bin, offs)))
}

fn tcp_data_message(
    handle: Port,
    desc: &InetDescriptor,
    buf: &[u8],
    bin: Option<(&DrvBinary, usize)>,
) -> i32 {
    if desc.mode == INET_MODE_BINARY && desc.hsz == 0 {
        return match crate::port::io::deliver_term_check_port(handle.id(), true) {
            Ok((prt, owner)) => {
                crate::port::io::driver_deliver_inet_data(prt, owner, buf, bin, 4, |b, data| {
                    b.tuple3(am().tcp, desc.dport, data)
                })
            }
            Err(result) => result,
        };
    }
    let mut spec = Spec::<20>::new();
    spec.atom(am().tcp).port(desc.dport);
    let binary = desc.mode == INET_MODE_BINARY;
    load_packet_data(&mut spec, buf, bin, binary, desc.hsz as usize);
    spec.tuple(3);
    erl_drv_output_term(handle, &spec)
}

/// `{inet_async, S, Ref, {ok, Data}}` with a copied packet body.
// Port of erts/emulator/drivers/common/inet_drv.c:3162 (inet_async_data), OTP-29.1.1.
fn inet_async_data(handle: Port, desc: &InetDescriptor, caller: Pid, aref: i32, buf: &[u8]) -> i32 {
    inet_async_result(handle, desc, (caller, aref), buf, None)
}

/// `{inet_async, S, Ref, {ok, Data}}` with a body referencing the receive binary.
// Port of erts/emulator/drivers/common/inet_drv.c:3870 (inet_async_binary_data), OTP-29.1.1.
fn inet_async_binary_data(
    handle: Port,
    desc: &InetDescriptor,
    op: (Pid, i32),
    bin: &DrvBinary,
    offs: usize,
    buf: &[u8],
) -> i32 {
    inet_async_result(handle, desc, op, buf, Some((bin, offs)))
}

fn inet_async_result(
    handle: Port,
    desc: &InetDescriptor,
    (caller, aref): (Pid, i32),
    buf: &[u8],
    bin: Option<(&DrvBinary, usize)>,
) -> i32 {
    let ok = Term::atom(arinsal_term::atoms::OK);
    if desc.mode == INET_MODE_BINARY && desc.hsz == 0 {
        return match crate::port::io::deliver_term_check_port(handle.id(), false) {
            Ok((prt, _)) => {
                let (to, words) = (Some(caller), 5 + 3);
                let aref = Term::make_small(i64::from(aref));
                crate::port::io::driver_deliver_inet_data(prt, to, buf, bin, words, |b, data| {
                    let result = b.tuple2(ok, data);
                    b.tuple4(am().inet_async, desc.dport, aref, result)
                })
            }
            Err(result) => result,
        };
    }
    let mut spec = Spec::<PACKET_ERL_DRV_TERM_DATA_LEN>::new();
    spec.atom(am().inet_async)
        .port(desc.dport)
        .int(i64::from(aref))
        .atom(ok);
    let binary = desc.mode == INET_MODE_BINARY;
    load_packet_data(&mut spec, buf, bin, binary, desc.hsz as usize);
    spec.tuple(2).tuple(4);
    erl_drv_send_term(handle, caller, &spec)
}
