//! The async request queue of a descriptor: the caller reference, `enq_async` and `deq_async`,
//! the multi-accept queue and the `inet_async` replies.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (enq_async_w_tmo, deq_async, enq_multi_op,
//! init_caller, send_async_*), OTP-29.1.1.

use super::codes::{INFINITY, REQ_ACCEPT};
use super::descriptor::{InetAsyncMultiOp, InetAsyncOp, InetDescriptor, TcpDescriptor};
use super::driver::am;
use super::raw::{self, InetAsyncTmo};
use super::socket::errno_str;
use super::spec::{
    LOAD_ATOM_CNT, LOAD_INT_CNT, LOAD_PORT_CNT, LOAD_TUPLE_CNT, Spec, erl_drv_send_term,
};
use super::timers::MultiTimerData;
use crate::Pid;
use crate::drv::{ErlDrvMonitor, ErlIOVec, Port};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use arinsal_term::Term;
use std::mem::MaybeUninit;
use std::ptr;

// Port of erts/emulator/drivers/common/inet_drv.c:1549 (NEW_ASYNC_ID), OTP-29.1.1.
fn new_async_id(desc: &mut InetDescriptor) -> i32 {
    let id = desc.op_ref & 0xffff;
    desc.op_ref = desc.op_ref.wrapping_add(1);
    id
}

/// `init_caller`: for a process caller, `desc->caller` and its tag (`CallerRef.tag_buf`,
/// `get_int16` length first) from the head of `buf`, and the command data after it; `None`
/// (C's FALSE) when `buf` is too short. Any other caller leaves `desc->caller` and `buf`
/// as they are.
// Port of erts/emulator/drivers/common/inet_drv.c:1853 (init_caller), OTP-29.1.1.
pub(crate) fn init_caller<'a>(
    desc: &mut InetDescriptor,
    caller: Option<Pid>,
    buf: &'a [u8],
) -> Option<&'a [u8]> {
    let Some(caller) = caller else {
        return Some(buf);
    };
    desc.caller = caller.into();
    let n = usize::from(u16::from_be_bytes(buf.get(..2)?.try_into().unwrap()));
    let tag = buf[2..].get(..n)?;
    desc.caller_ref = CallerRef::from_bytes(tag);
    Some(&buf[2 + n..])
}

/// `init_caller` over an `ErlIOVec`: the 16-bit tag length and the tag are taken from the
/// front of the segments, wherever they lie. A caller that is not an internal pid
/// (`prt->caller = NIL` of dist.c dist_port_commandv) leaves `desc->caller` and the data as
/// they are. `false` when the data is shorter than the prefix.
// Port of erts/emulator/drivers/common/inet_drv.c:1827 (init_caller_iov), OTP-29.1.1.
pub(super) fn init_caller_iov(
    desc: &mut InetDescriptor,
    caller: Option<Pid>,
    ev: &mut ErlIOVec,
) -> bool {
    let Some(caller) = caller else {
        return true;
    };
    desc.caller = caller.into();
    if ev.size < 2 {
        return false;
    }
    let mut buf = [0u8; 2];
    raw::iov_memmove(ev.iov, buf.as_mut_ptr(), buf.len());
    ev.size -= 2;
    let n = usize::from(u16::from_be_bytes(buf));
    if ev.size < n {
        return false;
    }
    if n == crate::natives::external::LOCAL_REF_ETF_LEN {
        let mut bytes = [0; crate::natives::external::LOCAL_REF_ETF_LEN];
        raw::iov_memmove(ev.iov, bytes.as_mut_ptr(), n);
        desc.caller_ref = CallerRef::from_bytes(&bytes);
    } else {
        let tag_buf = CallerRef::alloc(n);
        raw::iov_memmove(ev.iov, tag_buf, n);
        desc.caller_ref = CallerRef::External {
            tag_len: n as u16,
            tag_buf,
        };
    }
    ev.size -= n;
    true
}

/// Caller tag from the command header. Ordinary local references can live in the
/// descriptor after validation, including across a busy write or timer callback.
#[derive(Default)]
pub(super) enum CallerRef {
    #[default]
    None,
    External {
        tag_len: u16,
        tag_buf: *mut u8,
    },
    Local([u32; 3]),
    /// Beyond erts: the caller is in [`tcp_inet_send`] and takes the answer from there.
    InCall,
}

impl CallerRef {
    // Port of erts/emulator/drivers/common/inet_drv.c (init_caller), OTP-29.1.1.
    fn alloc(tag_len: usize) -> *mut u8 {
        let tag_buf = crate::drv::binary::alloc(tag_len).cast::<u8>();
        if tag_buf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, tag_len);
        }
        tag_buf
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        if let Some(numbers) = crate::natives::external::decode_local_ref(bytes) {
            return Self::Local(numbers);
        }
        let tag_buf = Self::alloc(bytes.len());
        crate::drv::mem::slice_mut::<MaybeUninit<u8>>(tag_buf.cast(), bytes.len())
            .write_copy_of_slice(bytes);
        Self::External {
            tag_len: bytes.len() as u16,
            tag_buf,
        }
    }
}

impl Drop for CallerRef {
    // Port of erts/emulator/drivers/common/inet_drv.c (end_caller_ref), OTP-29.1.1.
    fn drop(&mut self) {
        if let Self::External { tag_buf, .. } = self {
            crate::drv::binary::free(tag_buf.cast());
        }
    }
}

/// `{inet_async, Port, Ref, ok}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2492 (send_async_ok), OTP-29.1.1.
fn send_async_ok(port: Port, aref: i32, recipient: Pid) -> i32 {
    let mut spec =
        Spec::<{ 2 * LOAD_ATOM_CNT + LOAD_PORT_CNT + LOAD_INT_CNT + LOAD_TUPLE_CNT }>::new();
    spec.atom(am().inet_async)
        .port(port.id())
        .int(i64::from(aref))
        .atom(Term::atom(arinsal_term::atoms::OK))
        .tuple(4);
    erl_drv_send_term(port, recipient, &spec)
}

/// `{inet_async, Port, Ref, {ok, Port2}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2514 (send_async_ok_port), OTP-29.1.1.
pub(super) fn send_async_ok_port(port: Port, aref: i32, recipient: Pid, port2: Term) -> i32 {
    let mut spec = Spec::<
        { 2 * LOAD_ATOM_CNT + 2 * LOAD_PORT_CNT + LOAD_INT_CNT + 2 * LOAD_TUPLE_CNT },
    >::new();
    spec.atom(am().inet_async)
        .port(port.id())
        .int(i64::from(aref))
        .atom(Term::atom(arinsal_term::atoms::OK))
        .port(port2)
        .tuple(2)
        .tuple(4);
    erl_drv_send_term(port, recipient, &spec)
}

/// `{inet_async, Port, Ref, {error, Reason}}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2540 (send_async_error), OTP-29.1.1.
pub(super) fn send_async_error(port: Port, aref: i32, recipient: Pid, reason: &str) -> i32 {
    let mut spec =
        Spec::<{ 3 * LOAD_ATOM_CNT + LOAD_PORT_CNT + LOAD_INT_CNT + 2 * LOAD_TUPLE_CNT }>::new();
    spec.atom(am().inet_async)
        .port(port.id())
        .int(i64::from(aref))
        .atom(Term::atom(arinsal_term::atoms::ERROR))
        .atom(crate::atom_cache::put(reason))
        .tuple(2)
        .tuple(4);
    erl_drv_send_term(port, recipient, &spec)
}

/// `enq_async_w_tmo`: a new async id for `driver_caller` as the one op of `desc->opt`
/// (`INET_MAX_ASYNC` is 1); `None` when the queue is full.
// Port of erts/emulator/drivers/common/inet_drv.c:2413 (enq_async_w_tmo), OTP-29.1.1.
pub(super) fn enq_async_w_tmo(
    port: Port,
    desc: &mut InetDescriptor,
    (req, length): (i32, i32),
    timeout: u32,
    monitor: Option<ErlDrvMonitor>,
) -> Option<u16> {
    let id = new_async_id(desc);
    if !desc.oph.is_null() {
        // Queue full.
        return None;
    }
    let slot = desc.op_queue[0].write(InetAsyncOp {
        id,
        caller: Pid::from_internal(port.caller()),
        req,
        length,
        tmo: InetAsyncTmo { value: timeout },
        monitor: monitor.unwrap_or_else(ErlDrvMonitor::uninit),
    });
    let slot = ptr::from_mut(slot);
    desc.oph = slot;
    desc.opt = slot;
    Some(id as u16)
}

// Port of erts/emulator/drivers/common/inet_drv.c:2448 (enq_async), OTP-29.1.1.
pub(crate) fn enq_async(port: Port, desc: &mut InetDescriptor, req: i32) -> Option<u16> {
    enq_async_w_tmo(port, desc, (req, 0), INFINITY, None)
}

/// `deq_async` / `deq_async_w_tmo`: the op of `desc->opt`, which leaves the queue.
// Port of erts/emulator/drivers/common/inet_drv.c:2453 (deq_async_w_tmo), OTP-29.1.1.
pub(crate) fn deq_async(desc: &mut InetDescriptor) -> Option<InetAsyncOp> {
    let op = *desc.async_op()?;
    desc.opt = ptr::null_mut();
    desc.oph = ptr::null_mut();
    Some(op)
}

// Port of erts/emulator/drivers/common/inet_drv.c:2563 (async_ok), OTP-29.1.1.
pub(super) fn async_ok(port: Port, desc: &mut InetDescriptor) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_ok(port, op.id, op.caller),
        None => -1,
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:2574 (async_ok_port), OTP-29.1.1.
pub(super) fn async_ok_port(port: Port, desc: &mut InetDescriptor, port2: Term) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_ok_port(port, op.id, op.caller, port2),
        None => -1,
    }
}

// Port of erts/emulator/drivers/common/inet_drv.c:2585 (async_error_am), OTP-29.1.1.
pub(crate) fn async_error_am(port: Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    match deq_async(desc) {
        Some(op) => send_async_error(port, op.id, op.caller, reason),
        None => -1,
    }
}

/// Dequeue all operations, each gets `{error, Reason}`.
// Port of erts/emulator/drivers/common/inet_drv.c:2597 (async_error_am_all), OTP-29.1.1.
pub(crate) fn async_error_am_all(port: Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    while let Some(op) = deq_async(desc) {
        send_async_error(port, op.id, op.caller, reason);
    }
    0
}

// Port of erts/emulator/drivers/common/inet_drv.c:2610 (async_error), OTP-29.1.1.
pub(crate) fn async_error(port: Port, desc: &mut InetDescriptor, err: i32) -> i32 {
    async_error_am(port, desc, &errno_str(err))
}

/// Append an op to the `multi_first` .. `multi_last` queue, keeping its id.
// Port of erts/emulator/drivers/common/inet_drv.c:2320 (enq_old_multi_op), OTP-29.1.1.
pub(super) fn enq_old_multi_op(inner: &mut TcpDescriptor, op: InetAsyncOp) {
    let node = crate::drv::drv_data_alloc(
        ErtsAlcType::DRV,
        InetAsyncMultiOp {
            op,
            next: ptr::null_mut(),
        },
    )
    .cast::<InetAsyncMultiOp>();
    if node.is_null() {
        erts_alloc_enomem(ErtsAlcType::DRV, std::mem::size_of::<InetAsyncMultiOp>());
    }
    if let Some(last) = crate::drv::mem::deref_mut(inner.multi_last) {
        last.next = node;
    } else {
        inner.multi_first = node;
    }
    inner.multi_last = node;
}

/// Append an op with a new async id.
// Port of erts/emulator/drivers/common/inet_drv.c:2343 (enq_multi_op), OTP-29.1.1.
pub(super) fn enq_multi_op(
    inner: &mut TcpDescriptor,
    caller: Pid,
    timeout: *mut MultiTimerData,
    monitor: ErlDrvMonitor,
) -> u16 {
    let id = new_async_id(&mut inner.inet);
    enq_old_multi_op(
        inner,
        InetAsyncOp {
            id,
            caller,
            req: REQ_ACCEPT as i32,
            length: 0,
            tmo: InetAsyncTmo { mtd: timeout },
            monitor,
        },
    );
    id as u16
}

/// The head of the multi queue; the queue is freed once empty (`multi_first == NULL`).
// Port of erts/emulator/drivers/common/inet_drv.c:2353 (deq_multi_op), OTP-29.1.1.
pub(super) fn deq_multi_op(inner: &mut TcpDescriptor) -> Option<InetAsyncOp> {
    let head = inner.multi_first;
    let node = crate::drv::mem::deref(head)?;
    inner.multi_first = node.next;
    if inner.multi_first.is_null() {
        inner.multi_last = ptr::null_mut();
    }
    let op = node.op;
    crate::drv::drv_data_free::<InetAsyncMultiOp>(ErtsAlcType::DRV, head.cast());
    Some(op)
}

/// The first queued op of `caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2379 (remove_multi_op), OTP-29.1.1.
pub(super) fn remove_multi_op(inner: &mut TcpDescriptor, caller: Pid) -> Option<InetAsyncOp> {
    let mut at = inner.multi_first;
    let mut prev = ptr::null_mut::<InetAsyncMultiOp>();
    while let Some(node) = crate::drv::mem::deref(at) {
        if node.op.caller == caller {
            if let Some(prev) = crate::drv::mem::deref_mut(prev) {
                prev.next = node.next;
            } else {
                inner.multi_first = node.next;
            }
            if at == inner.multi_last {
                inner.multi_last = prev;
            }
            let op = node.op;
            crate::drv::drv_data_free::<InetAsyncMultiOp>(ErtsAlcType::DRV, at.cast());
            return Some(op);
        }
        prev = at;
        at = node.next;
    }
    None
}

/// `driver_demonitor_process` of an op's monitor.
pub(super) fn demonitor_op(port: Port, op: &InetAsyncOp) {
    debug_assert_eq!(op.req, REQ_ACCEPT as i32);
    port.demonitor_process(&op.monitor);
}
