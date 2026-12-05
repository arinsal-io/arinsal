//! Port of erts/emulator/nifs/common/prim_socket_nif.c and nifs/unix/unix_socket_syncio.c.

use std::io;
use std::os::fd::IntoRawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use arinsal_term::{MagicBin, Term};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

mod connection;
mod esock_descriptor;
mod ioctl;
mod lifecycle;
mod nifs;
mod options;
mod raw;
mod sendfile;
mod socket_util;
mod supports;
mod syncio;

pub use nifs::prim_socket_nif_init;

use esock_descriptor::INVALID_SOCKET;
pub(crate) use esock_descriptor::{
    RECV_BUFFER_SIZE_DEFAULT, RECV_CTRL_BUFFER_SIZE_DEFAULT, SEND_CTRL_BUFFER_SIZE_DEFAULT,
};

/// The global socket data, `ESockData data`. erts reads and writes `dbg`, `useReg`,
/// `sockDbg` and `regPid` without a lock (`regPid` is set once by `on_load`); relaxed
/// atomics are the Rust form of those plain fields. The counters are under `cntMtx`.
// Port of erts/emulator/nifs/common/prim_socket_int.h (ESockData), OTP-29.1.1.
pub(crate) struct ESockData {
    pub(crate) dbg: AtomicBool,
    pub(crate) use_reg: AtomicBool,
    /// `regPid` as `serial << 32 | number` of the local pid.
    reg_pid: AtomicU64,
    /// `cntMtx` and the counters it locks.
    cnt: Mutex<Totals>,
    pub(crate) sock_dbg: AtomicBool,
}

impl ESockData {
    /// `data.regPid = pid`.
    fn set_reg_pid(&self, pid: ErlNifPid) {
        let (number, serial) = pid.pid.as_pid().expect("a local pid");
        self.reg_pid.store(
            u64::from(serial) << 32 | u64::from(number),
            Ordering::Relaxed,
        );
    }
    /// `data.regPid`.
    fn reg_pid(&self) -> ErlNifPid {
        let word = self.reg_pid.load(Ordering::Relaxed);
        let pid = Term::pid(word as u32, (word >> 32) as u32).expect("regPid is a local pid");
        ErlNifPid { pid }
    }
}

/// `data`.
pub(crate) static DATA: ESockData = ESockData {
    dbg: AtomicBool::new(false),
    use_reg: AtomicBool::new(true),
    reg_pid: AtomicU64::new(0),
    cnt: Mutex::new(Totals::new()),
    sock_dbg: AtomicBool::new(false),
};

/// Socket state bits, `ESOCK_STATE_*`.
#[allow(dead_code)]
pub(crate) mod state_bits {
    pub const BOUND: u32 = 0x0001;
    pub const LISTENING: u32 = 0x0002;
    pub const ACCEPTING: u32 = 0x0004;
    pub const CONNECTING: u32 = 0x0010;
    pub const CONNECTED: u32 = 0x0020;
    pub const SELECTED: u32 = 0x0100;
    pub const CLOSING: u32 = 0x0200;
    pub const CLOSED: u32 = 0x0400;
    pub const DTOR: u32 = 0x8000;

    /// `IS_OPEN`: neither closing nor closed.
    pub fn is_open(state: u32) -> bool {
        state & (CLOSED | CLOSING) == 0
    }
    /// `IS_CLOSING`.
    pub fn is_closing(state: u32) -> bool {
        state & CLOSING != 0
    }
    /// `IS_CLOSED`.
    pub fn is_closed(state: u32) -> bool {
        state & CLOSED != 0
    }
}

/// A process waiting for an operation on the socket, `ESockRequestor` moved out of (or
/// into) its descriptor slot: `ref` lives in `env`, which the requestor owns.
// Port of erts/emulator/nifs/common/prim_socket_int.h (ESockRequestor), OTP-29.1.1.
pub(crate) struct Requestor {
    pub pid: ErlNifPid,
    /// Monitor of `pid` from `enif_monitor_process`, when the process was alive.
    pub mon: Option<u64>,
    pub env: Env,
    pub r#ref: Term,
}

impl Requestor {
    /// `reqP->env = esock_alloc_env(..); reqP->ref = CP_TERM(reqP->env, ref)`.
    pub(crate) fn new(pid: ErlNifPid, mon: Option<u64>, reference: Term) -> Self {
        let env = arinsal_nif::enif_alloc_env();
        let r#ref = arinsal_nif::enif_make_copy(env, reference);
        Self {
            pid,
            mon,
            env,
            r#ref,
        }
    }
}

impl Drop for Requestor {
    /// `esock_free_env(reqP->env)`.
    fn drop(&mut self) {
        raw::esock_free_env(self.env);
    }
}

/// A requestor read in place in its descriptor slot (`descP->currentXP->...`); `ref` is a
/// term of the slot's env and is valid while the slot holds it.
#[derive(Clone, Copy)]
pub(crate) struct ReqView {
    pub pid: ErlNifPid,
    pub mon: Option<u64>,
    pub r#ref: Term,
}

/// Which request queue of a socket an operation concerns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Which request queue of a socket an operation concerns.
#[allow(dead_code)]
pub(crate) enum Kind {
    Acceptor,
    Writer,
    Reader,
}

pub(crate) use esock_descriptor::{DescLock as State, ErlNifPid, Handle};

/// The socket resource, `ESockDescriptor`: the payload of a magic reference, as the
/// descriptor is the data of a NIF resource. The resource destructor runs when the last
/// reference to the magic reference is released.
#[derive(Clone)]
#[repr(transparent)]
pub(crate) struct Sock(MagicBin);

impl Sock {
    /// `descP`: the resource data pointer.
    pub(crate) fn data(&self) -> *mut std::ffi::c_void {
        resource_data(&self.0).expect("a socket resource")
    }
    /// `enif_make_resource(env, descP)`.
    pub(crate) fn make_resource(&self, env: Env) -> arinsal_term::Term {
        arinsal_nif::enif_make_resource(env, self.data())
    }
}

impl std::ops::Deref for Sock {
    type Target = Handle;
    fn deref(&self) -> &Handle {
        raw::descriptor(&self.0).expect("a socket resource holds a descriptor")
    }
}

pub(crate) fn resource_data(bin: &MagicBin) -> Option<*mut std::ffi::c_void> {
    arinsal_nif::resource_data_for_type(bin, nifs::SOCKET_RESOURCE_TYPE.load(Ordering::Acquire))
}

/// `descP->type == SOCK_STREAM`. Domain/type/protocol are set at alloc and not mutated.
fn is_stream(h: &Handle) -> bool {
    h.type_ == libc::SOCK_STREAM
}

/// The global socket counters of `ESockData`.
struct Totals {
    sockets: u64,
    dgrams: u64,
    streams: u64,
    seqpkgs: u64,
    dom_local: u64,
    dom_inet: u64,
    dom_inet6: u64,
    proto_ip: u64,
    proto_tcp: u64,
    proto_udp: u64,
    proto_sctp: u64,
}
impl Totals {
    const fn new() -> Self {
        Self {
            sockets: 0,
            dgrams: 0,
            streams: 0,
            seqpkgs: 0,
            dom_local: 0,
            dom_inet: 0,
            dom_inet6: 0,
            proto_ip: 0,
            proto_tcp: 0,
            proto_udp: 0,
            proto_sctp: 0,
        }
    }
    /// `esock_inc_socket` and `esock_dec_socket`: erts counts `local` sockets in the
    /// `inet6` domain counter, and so does this.
    fn update(&mut self, domain: i32, type_: i32, protocol: i32, add: bool) {
        let step = |counter: &mut u64| {
            *counter = if add {
                *counter + 1
            } else {
                counter.saturating_sub(1)
            }
        };
        step(&mut self.sockets);
        match domain {
            libc::AF_INET => step(&mut self.dom_inet),
            libc::AF_INET6 | libc::AF_UNIX => step(&mut self.dom_inet6),
            _ => {}
        }
        match type_ {
            libc::SOCK_STREAM => step(&mut self.streams),
            libc::SOCK_DGRAM => step(&mut self.dgrams),
            libc::SOCK_SEQPACKET => step(&mut self.seqpkgs),
            _ => {}
        }
        match protocol {
            libc::IPPROTO_IP => step(&mut self.proto_ip),
            libc::IPPROTO_TCP => step(&mut self.proto_tcp),
            libc::IPPROTO_UDP => step(&mut self.proto_udp),
            _ => {}
        }
    }
}
/// `MLOCK(data.cntMtx)`.
fn totals() -> std::sync::MutexGuard<'static, Totals> {
    DATA.cnt
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
/// `esock_inc_socket`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_inc_socket), OTP-29.1.1.
pub(crate) fn esock_inc_socket(domain: i32, type_: i32, protocol: i32) {
    totals().update(domain, type_, protocol, true);
}
/// `esock_dec_socket`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_dec_socket), OTP-29.1.1.
pub(crate) fn esock_dec_socket(domain: i32, type_: i32, protocol: i32) {
    totals().update(domain, type_, protocol, false);
}
/// `esock_alloc_descriptor` with `descP->ctrlPid = self` and the rest of the fields the
/// open functions set before `enif_make_resource`.
#[allow(clippy::too_many_arguments)]
fn alloc_descriptor(
    sock: i32,
    domain: i32,
    type_: i32,
    protocol: i32,
    owner: ErlNifPid,
    dbg: bool,
    use_registry: bool,
    orig_fd: i32,
    close_on_close: bool,
) -> Sock {
    Sock(raw::alloc_descriptor(
        nifs::SOCKET_RESOURCE_TYPE.load(Ordering::Acquire),
        || {
            let desc = esock_descriptor::alloc(
                sock,
                domain,
                type_,
                protocol,
                orig_fd,
                close_on_close,
                dbg,
                use_registry,
            );
            raw::store_pid(&desc.ctrl_pid, Some(&owner));
            desc
        },
    ))
}
/// The tail of `essio_open_plain` / `essio_open_with_fd` after `enif_make_resource`:
/// `MONP` of the controlling process, `esock_inc_socket` and the registry `add` message.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_open_plain), OTP-29.1.1.
fn open_descriptor(env: Env, h: &Handle, sock_ref: Term) {
    let mut st = h.lock_both();
    if let Some(owner) = st.ctrl_pid() {
        let mon = monitor_process(env, h, &owner);
        st.set_ctrl_mon(mon);
    }
    let registered = st.use_reg();
    drop(st);
    esock_inc_socket(h.domain, h.type_, h.protocol);
    if registered {
        send_reg_add_msg(env, sock_ref);
    }
}
/// `mk_reg_msg`: `{'$socket', add | del, Socket}`.
fn mk_reg_msg(env: Env, tag: &str, sock_ref: Term) -> Term {
    let socket = mk_socket(env, sock_ref);
    let tag = mk_atom(env, tag);
    mk_tuple(env, &[mk_atom(env, "$socket"), tag, socket])
}
/// `esock_send_reg_add_msg` and `esock_send_reg_del_msg` to `data.regPid`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_send_reg_add_msg,
// esock_send_reg_del_msg), OTP-29.1.1.
fn send_reg_msg(env: Env, tag: &str, sock_ref: Term) {
    let message = mk_reg_msg(env, tag, sock_ref);
    send_msg(env, &DATA.reg_pid(), message, std::ptr::null_mut());
}
pub(crate) fn send_reg_add_msg(env: Env, sock_ref: Term) {
    send_reg_msg(env, "add", sock_ref);
}
pub(crate) fn send_reg_del_msg(env: Env, sock_ref: Term) {
    send_reg_msg(env, "del", sock_ref);
}
/// The part of `on_load` that reads the `load_nif` info map: `data.regPid` (the load
/// fails without it), `data.useReg`, `data.dbg` and `data.sockDbg`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (on_load, esock_extract_pid_from_map),
// OTP-29.1.1.
pub(super) fn esock_load_info(env: Env, load_info: Term) -> bool {
    let mut pid = Term::NIL;
    let found = map_value(env, load_info, "registry")
        .is_some_and(|epid| arinsal_nif::enif_get_local_pid(env, epid, &mut pid) != 0);
    if !found {
        return false;
    }
    DATA.set_reg_pid(ErlNifPid { pid });
    DATA.use_reg.store(
        esock_get_bool_from_map(env, load_info, "use_registry", true),
        Ordering::Relaxed,
    );
    DATA.dbg.store(
        esock_get_bool_from_map(env, load_info, "debug", false),
        Ordering::Relaxed,
    );
    DATA.sock_dbg.store(
        esock_get_bool_from_map(env, load_info, "socket_debug", false),
        Ordering::Relaxed,
    );
    true
}
/// The calling NIF's (or resource callback's) environment, `ErlNifEnv*`.
pub(crate) type Env = *mut arinsal_nif::ErlNifEnv;
fn mk_atom(env: Env, name: &str) -> arinsal_term::Term {
    arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len())
}
fn mk_tuple(env: Env, items: &[arinsal_term::Term]) -> arinsal_term::Term {
    arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), items.len() as u32)
}
/// `esock_mk_socket`: `{'$socket', SockRef}`.
fn mk_socket(env: Env, sock_ref: arinsal_term::Term) -> arinsal_term::Term {
    mk_tuple(env, &[mk_atom(env, "$socket"), sock_ref])
}
/// `esock_mk_socket_msg`: `{'$socket', Socket, Tag, Info}`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_mk_socket_msg), OTP-29.1.1.
pub(crate) fn mk_socket_msg(
    env: Env,
    sock_ref: arinsal_term::Term,
    tag: &str,
    info: arinsal_term::Term,
) -> arinsal_term::Term {
    let socket = mk_socket(env, sock_ref);
    mk_tuple(
        env,
        &[mk_atom(env, "$socket"), socket, mk_atom(env, tag), info],
    )
}
/// `esock_send_msg`: `enif_send(env, pid, msgEnv, msg)`, then `esock_free_env(msgEnv)`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_send_msg), OTP-29.1.1.
pub(crate) fn send_msg(env: Env, pid: &ErlNifPid, message: Term, msg_env: Env) -> bool {
    let sent = raw::enif_send(env, &pid.pid, msg_env, message);
    raw::esock_free_env(msg_env);
    sent
}
/// The process making the NIF call, `enif_self`.
pub(crate) fn self_pid(env: Env) -> Option<ErlNifPid> {
    let mut pid = Term::NIL;
    if arinsal_nif::enif_self(env, &mut pid).is_null() {
        return None;
    }
    Some(ErlNifPid { pid })
}
const SELECT_READ: i32 = 1;
const SELECT_WRITE: i32 = 1 << 1;
const SELECT_STOP: i32 = 1 << 2;
const SELECT_CANCEL: i32 = 1 << 3;
const SELECT_CUSTOM_MSG: i32 = 1 << 4;
/// `esock_select_read`/`esock_select_write`: `enif_select_x` with the custom
/// `{'$socket', Socket, select, SelectRef}` message. With `pid` `None` the message goes
/// to the calling process.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_select_read, mk_select_msg),
// OTP-29.1.1.
fn select_mode(
    env: Env,
    h: &Handle,
    fd: i32,
    mode: i32,
    pid: Option<&ErlNifPid>,
    select_ref: Term,
) -> i32 {
    let sock_ref = h.make_resource(env);
    let message = mk_socket_msg(env, sock_ref, "select", select_ref);
    raw::enif_select_x(
        env,
        fd,
        mode | SELECT_CUSTOM_MSG,
        h.data(),
        pid.map(|pid| &pid.pid),
        message,
    )
}
/// `esock_select_read`.
pub(crate) fn select_read(
    env: Env,
    h: &Handle,
    fd: i32,
    pid: Option<&ErlNifPid>,
    select_ref: Term,
) -> i32 {
    select_mode(env, h, fd, SELECT_READ, pid, select_ref)
}
/// `esock_select_write`; see [`select_read`].
pub(crate) fn select_write(
    env: Env,
    h: &Handle,
    fd: i32,
    pid: Option<&ErlNifPid>,
    select_ref: Term,
) -> i32 {
    select_mode(env, h, fd, SELECT_WRITE, pid, select_ref)
}
/// `esock_select_stop`: `enif_select(env, fd, ERL_NIF_SELECT_STOP, descP, NULL, undefined)`.
pub(crate) fn select_stop(env: Env, h: &Handle, fd: i32) -> i32 {
    let undefined = mk_atom(env, "undefined");
    raw::enif_select_x(env, fd, SELECT_STOP, h.data(), None, undefined)
}
/// `esock_select_cancel`: `enif_select(env, fd, ERL_NIF_SELECT_CANCEL | mode, descP, NULL,
/// undefined)`.
pub(crate) fn select_cancel(env: Env, h: &Handle, fd: i32, read: bool) -> i32 {
    let mode = if read { SELECT_READ } else { SELECT_WRITE };
    let undefined = mk_atom(env, "undefined");
    raw::enif_select_x(env, fd, SELECT_CANCEL | mode, h.data(), None, undefined)
}
/// `esock_cancel_mode_select`: `ok` when the select was cancelled, `select_sent`
/// when its message was already sent.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_cancel_mode_select),
// OTP-29.1.1.
pub(crate) fn esock_cancel_mode_select(env: Env, h: &Handle, fd: i32, read: bool) -> Term {
    let cancelled = if read {
        crate::SELECT_READ_CANCELLED
    } else {
        crate::SELECT_WRITE_CANCELLED
    };
    let result = select_cancel(env, h, fd, read);
    if result < 0 {
        mk_atom(env, "not_found")
    } else if result & cancelled != 0 {
        mk_atom(env, "ok")
    } else {
        mk_atom(env, "select_sent")
    }
}
/// `esock_make_ok2`: `{ok, Any}`.
// Port of erts/emulator/nifs/common/socket_util.c (esock_make_ok2, esock_make_error,
// esock_make_error_closed, esock_make_error_errno, esock_raise_invalid), OTP-29.1.1.
pub(crate) fn esock_make_ok2(env: Env, any: Term) -> Term {
    mk_tuple(env, &[mk_atom(env, "ok"), any])
}
/// `esock_make_error`: `{error, Reason}`.
pub(crate) fn esock_make_error(env: Env, reason: Term) -> Term {
    mk_tuple(env, &[mk_atom(env, "error"), reason])
}
/// `esock_make_error_closed`: `{error, closed}`.
pub(crate) fn esock_make_error_closed(env: Env) -> Term {
    esock_make_error(env, mk_atom(env, "closed"))
}
/// `esock_make_error_errno`: `{error, erl_errno_id(Errno)}`.
pub(crate) fn esock_make_error_errno(env: Env, err: i32) -> Term {
    esock_make_error(env, mk_atom(env, &arinsal_drv::errno_id(err)))
}
/// `esock_make_invalid`: `{invalid, What}`.
pub(crate) fn esock_make_invalid(env: Env, what: &str) -> Term {
    mk_tuple(env, &[mk_atom(env, "invalid"), mk_atom(env, what)])
}
/// `esock_raise_invalid`: raise `{invalid, What}`.
pub(crate) fn esock_raise_invalid(env: Env, what: &str) -> Term {
    let reason = esock_make_invalid(env, what);
    arinsal_nif::enif_raise_exception(env, reason)
}
/// `esock_send_abort_msg`: `{'$socket', Socket, abort, {Ref, Reason}}` built in the
/// requestor's env and sent with it; the env is consumed (`reqP->env = NULL`).
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_send_abort_msg, mk_abort_msg),
// OTP-29.1.1.
pub(crate) fn send_abort_msg(env: Env, sock_ref: Term, req: &mut Requestor, reason: Term) {
    let msg_env = req.env;
    let sock_ref = arinsal_nif::enif_make_copy(msg_env, sock_ref);
    let reason = arinsal_nif::enif_make_copy(msg_env, reason);
    let info = mk_tuple(msg_env, &[req.r#ref, reason]);
    let message = mk_socket_msg(msg_env, sock_ref, "abort", info);
    send_msg(env, &req.pid, message, msg_env);
    req.env = std::ptr::null_mut();
}
/// `MONP`: `enif_monitor_process(env, descP, pid, &mon)`.
pub(crate) fn monitor_process(env: Env, h: &Handle, pid: &ErlNifPid) -> Option<u64> {
    let mut mon = [0u8; 32];
    (arinsal_nif::enif_monitor_process(env, h.data(), &pid.pid, &mut mon) == 0)
        .then(|| u64::from_ne_bytes(mon[..8].try_into().unwrap()))
}
/// `DEMONP`: `enif_demonitor_process(env, descP, &mon)`.
pub(crate) fn demonitor_process(env: Env, h: &Handle, monitor: Option<u64>) {
    if let Some(monitor) = monitor {
        let mut mon = [0u8; 32];
        mon[..8].copy_from_slice(&monitor.to_ne_bytes());
        arinsal_nif::enif_demonitor_process(env, h.data(), &mon);
    }
}
/// `esock_requestor_release`.
pub(crate) fn requestor_release(env: Env, h: &Handle, st: &mut State, kind: Kind) {
    if let Some(req) = st.take_current(kind) {
        demonitor_process(env, h, req.mon);
    }
}
/// `esock_activate_next_{acceptor,writer,reader}`: pop the queue and select for the
/// next requestor with its own pid. A failed select aborts that requestor with
/// `{select_failed, Sres}` and the next one is tried.
pub(crate) fn activate_next(env: Env, h: &Handle, st: &mut State, fd: i32, kind: Kind) -> bool {
    loop {
        if !st.pop(kind) {
            return false;
        }
        let Some(req) = st.current(kind) else {
            return false;
        };
        let sres = match kind {
            Kind::Acceptor | Kind::Reader => select_read(env, h, fd, Some(&req.pid), req.r#ref),
            Kind::Writer => select_write(env, h, fd, Some(&req.pid), req.r#ref),
        };
        if sres < 0 {
            let reason = mk_tuple(
                env,
                &[
                    mk_atom(env, "select_failed"),
                    arinsal_nif::enif_make_int(env, sres),
                ],
            );
            if let Some(mut req) = st.take_current(kind) {
                send_abort_msg(env, h.make_resource(env), &mut req, reason);
                demonitor_process(env, h, req.mon);
            }
        } else {
            match kind {
                Kind::Writer => st.or_write_state(state_bits::SELECTED),
                _ => st.or_read_state(state_bits::SELECTED),
            }
            return true;
        }
    }
}

/// `IS_INTEGER`.
fn is_integer_term(t: Term) -> bool {
    t.classify() == arinsal_term::TermKind::Number && t.float_value().is_none()
}
/// `GET_INT`.
fn get_int_term(env: Env, t: Term) -> Option<i32> {
    let mut value = 0;
    (arinsal_nif::enif_get_int(env, t, &mut value) != 0).then_some(value)
}
/// `esock_make_error_integer_range`: `{invalid, {integer_range, I}}`.
// Port of erts/emulator/nifs/common/socket_util.c (esock_make_error_integer_range),
// OTP-29.1.1.
fn esock_make_error_integer_range(env: Env, i: Term) -> Term {
    let range = mk_tuple(env, &[mk_atom(env, "integer_range"), i]);
    mk_tuple(env, &[mk_atom(env, "invalid"), range])
}
/// `GET_MAP_VAL(env, map, atom, &value)`.
fn map_value(env: Env, map: Term, key: &str) -> Option<Term> {
    let mut value = Term::NIL;
    (arinsal_nif::enif_get_map_value(env, map, mk_atom(env, key), &mut value) != 0).then_some(value)
}
/// `esock_get_bool_from_map`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (esock_get_bool_from_map),
// OTP-29.1.1.
fn esock_get_bool_from_map(env: Env, map: Term, key: &str, def: bool) -> bool {
    match map_value(env, map, key) {
        Some(value) if arinsal_nif::enif_is_identical(value, mk_atom(env, "true")) != 0 => true,
        Some(value) if arinsal_nif::enif_is_identical(value, mk_atom(env, "false")) != 0 => false,
        _ => def,
    }
}
/// `esock_decode_domain`: 1 for a domain atom, -1 for an integer, 0 otherwise.
// Port of erts/emulator/nifs/common/socket_util.c (esock_decode_domain), OTP-29.1.1.
fn esock_decode_domain(env: Env, edomain: Term, domain: &mut i32) -> i32 {
    let is = |name: &str| arinsal_nif::enif_is_identical(edomain, mk_atom(env, name)) != 0;
    *domain = if is("inet") {
        libc::AF_INET
    } else if is("inet6") {
        libc::AF_INET6
    } else if is("local") {
        libc::AF_UNIX
    } else if is("unspec") {
        libc::AF_UNSPEC
    } else {
        return match get_int_term(env, edomain) {
            Some(d) => {
                *domain = d;
                -1
            }
            None => 0,
        };
    };
    1
}
/// `esock_decode_type`.
// Port of erts/emulator/nifs/common/socket_util.c (esock_decode_type), OTP-29.1.1.
fn esock_decode_type(env: Env, etype: Term) -> Option<i32> {
    let is = |name: &str| arinsal_nif::enif_is_identical(etype, mk_atom(env, name)) != 0;
    if is("stream") {
        Some(libc::SOCK_STREAM)
    } else if is("seqpacket") {
        Some(libc::SOCK_SEQPACKET)
    } else if is("dgram") {
        Some(libc::SOCK_DGRAM)
    } else if is("raw") {
        Some(libc::SOCK_RAW)
    } else {
        get_int_term(env, etype)
    }
}
/// `nif_open(FD, Opts)` and `nif_open(Domain, Type, Protocol, Opts)`.
// Port of erts/emulator/nifs/common/prim_socket_nif.c (nif_open), OTP-29.1.1.
pub(super) fn nif_open(env: Env, argv: &[Term]) -> Term {
    if argv.len() == 2 {
        let Some(fd) = get_int_term(env, argv[0]) else {
            return if is_integer_term(argv[0]) {
                esock_make_error_integer_range(env, argv[0])
            } else {
                arinsal_nif::enif_make_badarg(env)
            };
        };
        if arinsal_nif::enif_is_map(env, argv[1]) == 0 {
            return arinsal_nif::enif_make_badarg(env);
        }
        essio_open_with_fd(env, fd, argv[1])
    } else {
        let Some(proto) = get_int_term(env, argv[2]) else {
            return if is_integer_term(argv[2]) {
                esock_make_error_integer_range(env, argv[2])
            } else {
                arinsal_nif::enif_make_badarg(env)
            };
        };
        if arinsal_nif::enif_is_map(env, argv[3]) == 0 {
            return arinsal_nif::enif_make_badarg(env);
        }
        let mut domain = 0;
        if esock_decode_domain(env, argv[0], &mut domain) == 0 {
            return esock_make_invalid(env, "domain");
        }
        let Some(type_) = esock_decode_type(env, argv[1]) else {
            return esock_make_invalid(env, "type");
        };
        essio_open_plain(env, domain, type_, proto, argv[3])
    }
}
/// `esock_open_which_protocol`: `SO_PROTOCOL` where the platform has it.
fn esock_open_which_protocol(sock: i32) -> Option<i32> {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        options::esock_getopt_int(sock, libc::SOL_SOCKET, libc::SO_PROTOCOL).ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        let _ = sock;
        None
    }
}
/// `open_which_domain`: `SO_DOMAIN` where the platform has it.
fn open_which_domain(sock: i32) -> Option<i32> {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        options::esock_getopt_int(sock, libc::SOL_SOCKET, libc::SO_DOMAIN).ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    {
        let _ = sock;
        None
    }
}
/// `SET_NONBLOCKING`.
fn set_nonblocking(sock: i32) {
    let _ = raw::with_sock(sock, |s| s.set_nonblocking(true));
}
/// The `enif_make_resource` + `enif_release_resource` step of the open functions.
fn open_resource(env: Env, h: Sock) -> Term {
    let sock_ref = h.make_resource(env);
    open_descriptor(env, &h, sock_ref);
    esock_make_ok2(env, sock_ref)
}
/// `essio_open_with_fd`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_open_with_fd), OTP-29.1.1.
fn essio_open_with_fd(env: Env, fd: i32, eopts: Term) -> Term {
    let dbg = esock_get_bool_from_map(env, eopts, "debug", DATA.sock_dbg.load(Ordering::Relaxed));
    let use_reg = esock_get_bool_from_map(
        env,
        eopts,
        "use_registry",
        DATA.use_reg.load(Ordering::Relaxed),
    );
    let Some(me) = self_pid(env) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let domain = match open_which_domain(fd) {
        Some(domain) => domain,
        None => {
            let mut domain = 0;
            match map_value(env, eopts, "domain") {
                Some(edomain) if esock_decode_domain(env, edomain, &mut domain) != 0 => domain,
                _ => return esock_make_invalid(env, "domain"),
            }
        }
    };
    let type_ = match options::esock_getopt_int(fd, libc::SOL_SOCKET, libc::SO_TYPE).ok() {
        Some(type_) => type_,
        None => match map_value(env, eopts, "type").and_then(|t| esock_decode_type(env, t)) {
            Some(type_) => type_,
            None => return esock_make_invalid(env, "type"),
        },
    };
    let protocol = esock_open_which_protocol(fd)
        .or_else(|| map_value(env, eopts, "protocol").and_then(|p| get_int_term(env, p)))
        .unwrap_or(0);
    let (sock, close_on_close) = if esock_get_bool_from_map(env, eopts, "dup", true) {
        let sock = raw::dup(fd);
        if sock < 0 {
            return esock_make_error_errno(
                env,
                io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EBADF),
            );
        }
        (sock, true)
    } else {
        (fd, false)
    };
    set_nonblocking(sock);
    let h = alloc_descriptor(
        sock,
        domain,
        type_,
        protocol,
        me,
        dbg,
        use_reg,
        fd,
        close_on_close,
    );
    if raw::with_sock(sock, |s| s.peer_addr()).is_ok() {
        h.lock_both().or_write_state(state_bits::CONNECTED);
    }
    open_resource(env, h)
}
/// `essio_open_plain`.
// Port of erts/emulator/nifs/unix/unix_socket_syncio.c (essio_open_plain), OTP-29.1.1.
fn essio_open_plain(env: Env, domain: i32, type_: i32, protocol: i32, eopts: Term) -> Term {
    let dbg = esock_get_bool_from_map(env, eopts, "debug", DATA.sock_dbg.load(Ordering::Relaxed));
    let use_reg = esock_get_bool_from_map(
        env,
        eopts,
        "use_registry",
        DATA.use_reg.load(Ordering::Relaxed),
    );
    let Some(me) = self_pid(env) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let socket = match Socket::new(
        Domain::from(domain),
        Type::from(type_),
        Some(Protocol::from(protocol)),
    ) {
        Ok(socket) => socket,
        Err(e) => return esock_make_error_errno(env, e.raw_os_error().unwrap_or(libc::EINVAL)),
    };
    let sock = socket.into_raw_fd();
    let proto = if protocol == 0 {
        esock_open_which_protocol(sock).unwrap_or(protocol)
    } else {
        protocol
    };
    set_nonblocking(sock);
    let h = alloc_descriptor(
        sock,
        domain,
        type_,
        proto,
        me,
        dbg,
        use_reg,
        INVALID_SOCKET,
        false,
    );
    open_resource(env, h)
}
