//! `tcp_inet` / `tcp_inet6` port driver.
//!
//! Erlang `prim_inet` talks to this port with `port_control` (`INET_REQ_*`,
//! `TCP_REQ_*` in `inet_int.hrl`, plus `16#03f1a300`) and `port_command`.
//! Replies are `{inet_reply, …}`, `{inet_async, …}`, `{tcp, S, Data}`,
//! `{tcp_closed, S}` and `{tcp_passive, S}`.
//!
//! Port of `erts/emulator/drivers/common/inet_drv.c` (`tcp_inet_ctl`,
//! `tcp_inet_command`, `tcp_message`, `tcp_closed_message`), OTP-29.1.1.
#![deny(unsafe_code)]

pub(crate) use self::raw::{alloc_buffer, release_buffer};

mod async_ops;
mod buffer;
mod close;
mod codes;
mod connect;
mod ctl;
mod deliver;
mod descriptor;
mod driver;
mod ifaces;
mod inet_ctl;
mod packet;
#[allow(unsafe_code)]
pub(crate) mod raw;
mod recv;
mod reply;
mod send;
mod sendfile;
mod socket;
mod spec;
mod subscribe;
mod timers;
pub(crate) use self::async_ops::{
    async_error, async_error_am, async_error_am_all, deq_async, enq_async, init_caller,
};
pub(crate) use self::buffer::free_buffer;
pub(crate) use self::close::{
    FD_CLOSE, erl_inet_close, inet_emergency_close, inet_stop, inet_stop_select, sock_select,
};
pub(crate) use self::codes::{
    AF_INET_CODE, AF_INET6_CODE, AF_LOCAL_CODE, INET_F_ACTIVE, INET_MODE_BINARY, INET_MULTI,
    INET_ONCE, INET_PASSIVE, INET_PROTO_DEFAULT, INET_PROTO_UDP, INET_TYPE_DGRAM, INET_TYPE_STREAM,
    INFINITY, MAGIC, OPT_TCLASS, OPT_TOS, OPT_TTL, REQ_CLOSE, REQ_CONNECT, REQ_FDOPEN, REQ_LISTEN,
    REQ_OPEN,
};
pub(crate) use self::ctl::{inet_ctl_fdopen, inet_ctl_open};
pub(crate) use self::deliver::{inet_port_binary_data, load_packet_data, packet_passive_message};
#[cfg(target_os = "linux")]
pub(crate) use self::descriptor::is_connected;
pub(crate) use self::descriptor::{InetDescriptor, inet_input_count, inet_output_count, is_open};
pub(crate) use self::driver::{
    INET_DRIVER_ENTRY, TCP_INET_DRIVER_ENTRY, am, set_default_msgq_limits,
};
pub(crate) use self::inet_ctl::{
    INET_ADDRESS_SIZE, INET_AF_UNSPEC, InetAddress, inet_ctl, inet_get_address, inet_set_faddress,
};
pub(crate) use self::reply::{
    INET_REP_ERROR, INET_REP_OK, ctl_error, ctl_reply, ctl_reply_ok, ctl_xerror,
    inet_reply_error_am, inet_reply_ok,
};
pub(crate) use self::send::{tcp_inet_answers_at_once, tcp_inet_send};
pub(crate) use self::socket::{errno_str, last_errno};
pub(crate) use self::spec::{
    LOAD_ATOM_CNT, LOAD_PORT_CNT, LOAD_TUPLE_CNT, PACKET_ERL_DRV_TERM_DATA_LEN, Spec,
    erl_drv_output_term, erl_drv_send_term,
};
