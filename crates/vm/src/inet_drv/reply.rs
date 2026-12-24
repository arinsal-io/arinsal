//! The replies of the driver to the caller: control replies and `{inet_reply, S, Result}`.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (ctl_reply, send_inet_reply, inet_reply_ok),
//! OTP-29.1.1.

use super::async_ops::CallerRef;
use super::codes::AM_UNDEFINED;
use super::descriptor::InetDescriptor;
use super::driver::am;
use super::raw::write_control;
use super::socket::errno_str;
use super::spec::{
    LOAD_ATOM_CNT, LOAD_EXT_CNT, LOAD_PORT_CNT, LOAD_TUPLE_CNT, Spec, erl_drv_send_term,
};
use crate::Pid;
use crate::drv::Port;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem};
use arinsal_term::Term;
use std::ffi::c_char;

/// `INET_REP_ERROR`: the first byte of an error reply.
pub(crate) const INET_REP_ERROR: u8 = 0;
/// `INET_REP_OK`: the first byte of an ok reply.
pub(crate) const INET_REP_OK: u8 = 1;

/// Write the reply tag followed by the payload.
// Port of erts/emulator/drivers/common/inet_drv.c:2260 (ctl_reply), OTP-29.1.1.
pub(crate) fn ctl_reply(rep: u8, data: &[u8], rbuf: &mut *mut c_char, rsize: usize) -> isize {
    let len = data.len() + 1;
    if len > rsize {
        *rbuf = crate::drv::binary::alloc(len).cast();
        if rbuf.is_null() {
            erts_alloc_enomem(ErtsAlcType::DRV, len);
        }
    }
    write_control(*rbuf, 0, &[rep]);
    write_control(*rbuf, 1, data);
    len as isize
}

/// Reply with just `INET_REP_OK`.
// Port of erts/emulator/drivers/common/inet_drv.c:2280 (ctl_reply_ok), OTP-29.1.1.
pub(crate) fn ctl_reply_ok(rbuf: &mut *mut c_char, rsize: usize) -> isize {
    ctl_reply(INET_REP_OK, &[], rbuf, rsize)
}

/// Write a control reply with a POSIX error identifier.
// Port of erts/emulator/drivers/common/inet_drv.c:2300 (ctl_error), OTP-29.1.1.
pub(crate) fn ctl_error(err: i32, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    ctl_reply(INET_REP_ERROR, errno_str(err).as_bytes(), rbuf, rsize)
}

/// Write a control reply with an explicit error identifier.
// Port of erts/emulator/drivers/common/inet_drv.c:2307 (ctl_xerror), OTP-29.1.1.
pub(crate) fn ctl_xerror(err: &str, rbuf: &mut *mut c_char, rsize: usize) -> isize {
    ctl_reply(INET_REP_ERROR, err.as_bytes(), rbuf, rsize)
}

/// Append the caller tag, then send to `desc->caller`, which is then forgotten
/// (`desc->caller = am_undefined; end_caller_ref`). No caller: nothing is sent.
// Port of erts/emulator/drivers/common/inet_drv.c:2618 (inet_reply_finish), OTP-29.1.1.
fn inet_reply_finish(port: Port, desc: &mut InetDescriptor, atom: Term, error: bool) -> i32 {
    let result = Pid::from_term(desc.caller).map_or(0, |caller| {
        if let CallerRef::InCall = desc.caller_ref {
            // `ok` or the reason of the error, which is never `ok`.
            debug_assert_eq!(error, atom != Term::atom(arinsal_term::atoms::OK));
            port.set_caller(atom);
            return 1;
        }
        send_inet_reply(port, desc.dport, caller, &desc.caller_ref, atom, error)
    });
    desc.caller = AM_UNDEFINED;
    desc.caller_ref = CallerRef::default();
    result
}

fn send_inet_reply(
    port: Port,
    dport: Term,
    caller: Pid,
    tag: &CallerRef,
    atom: Term,
    error: bool,
) -> i32 {
    if let CallerRef::Local(numbers) = *tag {
        let prt = match crate::port::io::deliver_term_check_port(port.id(), false) {
            Ok((prt, _)) => prt,
            Err(result) => return result,
        };
        let words = 5 + arinsal_term::raw::ERTS_REF_THING_SIZE + 3 * usize::from(error);
        let build = |factory: &mut arinsal_term::HeapFactory| {
            let mut builder = arinsal_term::TermBuilder::new(factory);
            let reference = builder.local_ref(numbers);
            let status = if error {
                builder.tuple2(Term::atom(arinsal_term::atoms::ERROR), atom)
            } else {
                atom
            };
            Some(builder.tuple4(am().inet_reply, dport, status, reference))
        };
        return crate::port::io::driver_deliver_inet_message(prt, caller, words, build);
    }
    let mut spec =
        Spec::<{ 3 * LOAD_ATOM_CNT + LOAD_PORT_CNT + 2 * LOAD_TUPLE_CNT + LOAD_EXT_CNT }>::new();
    spec.atom(am().inet_reply).port(dport);
    if error {
        spec.atom(Term::atom(arinsal_term::atoms::ERROR))
            .atom(atom)
            .tuple(2);
    } else {
        spec.atom(atom);
    }
    if let CallerRef::External { tag_buf, tag_len } = *tag {
        let bytes = crate::drv::mem::slice(tag_buf, usize::from(tag_len));
        spec.ext(bytes).tuple(4);
    } else {
        spec.tuple(3);
    }
    erl_drv_send_term(port, caller, &spec)
}

/// `{inet_reply, S, Atom, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2668 (inet_reply_am), OTP-29.1.1.
fn inet_reply_am(port: Port, desc: &mut InetDescriptor, atom: Term) -> i32 {
    inet_reply_finish(port, desc, atom, false)
}

/// `{inet_reply, S, ok, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2689 (inet_reply_ok), OTP-29.1.1.
pub(crate) fn inet_reply_ok(port: Port, desc: &mut InetDescriptor) -> i32 {
    inet_reply_am(port, desc, Term::atom(arinsal_term::atoms::OK))
}

/// `{inet_reply, S, {error, Reason}, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2719 (inet_reply_error_am), OTP-29.1.1.
pub(crate) fn inet_reply_error_am(port: Port, desc: &mut InetDescriptor, reason: &str) -> i32 {
    inet_reply_finish(port, desc, crate::atom_cache::put(reason), true)
}

/// `{inet_reply, S, {error, Errno}, CallerTag}` to `desc->caller`.
// Port of erts/emulator/drivers/common/inet_drv.c:2745 (inet_reply_error), OTP-29.1.1.
pub(super) fn inet_reply_error(port: Port, desc: &mut InetDescriptor, err: i32) -> i32 {
    inet_reply_error_am(port, desc, &errno_str(err))
}
