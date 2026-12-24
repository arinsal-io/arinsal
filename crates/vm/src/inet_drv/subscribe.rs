//! The `INET_REQ_SUBSCRIBE` list: subscribers of the output queue's empty events.
//!
//! Port of erts/emulator/drivers/common/inet_drv.c (save_subscriber, send_to_subscribers),
//! OTP-29.1.1.

use super::descriptor::TcpDescriptor;
use super::driver::am;
use super::spec::{Spec, erl_drv_send_term};
use crate::Pid;
use crate::drv::Port;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::Term;
use std::ptr;

/// A subscriber list starts in `inet_descriptor`; only later subscribers need a node.
// Port of erts/emulator/drivers/common/inet_drv.c (subs_list), OTP-29.1.1.
#[repr(C)]
pub(super) struct SubsList {
    pub(super) subscriber: Term,
    pub(super) next: *mut SubsList,
}

/// `save_subscriber`: the first subscriber stays at the head, later ones go right behind it.
// Port of erts/emulator/drivers/common/inet_drv.c (save_subscriber), OTP-29.1.1.
pub(super) fn save_subscriber(subs: &mut SubsList, pid: Pid) -> bool {
    if subs.subscriber == Term::NON_VALUE {
        subs.subscriber = pid.into();
        subs.next = ptr::null_mut();
    } else {
        let next = crate::drv::drv_data_alloc(
            ErtsAlcType::DRV,
            SubsList {
                subscriber: pid.into(),
                next: subs.next,
            },
        );
        if next.is_null() {
            return false;
        }
        subs.next = next.cast();
    }
    true
}

// Port of erts/emulator/drivers/common/inet_drv.c (free_subscribers), OTP-29.1.1.
pub(super) fn free_subscribers(subs: &mut SubsList) {
    let mut at = subs.next;
    while let Some(node) = crate::drv::mem::deref(at) {
        let next = node.next;
        crate::drv::drv_data_free::<SubsList>(ErtsAlcType::DRV, at.cast());
        at = next;
    }
    subs.subscriber = Term::NON_VALUE;
    subs.next = ptr::null_mut();
}

/// Send `{empty_out_q, S}` to every subscriber and free the list.
// Port of erts/emulator/drivers/common/inet_drv.c:10794 (send_empty_out_q_msgs), OTP-29.1.1.
pub(super) fn send_empty_out_q_msgs(handle: Port, inner: &mut TcpDescriptor) {
    let subs = &mut inner.inet.empty_out_q_subs;
    if subs.subscriber == Term::NON_VALUE {
        return;
    }
    let mut spec = Spec::<6>::new();
    spec.atom(am().empty_out_q).port(inner.inet.dport).tuple(2);
    send_to_subscribers(handle, subs, true, &spec);
}

// Port of erts/emulator/drivers/common/inet_drv.c:15844 (send_to_subscribers), OTP-29.1.1.
fn send_to_subscribers<const N: usize>(
    port: Port,
    subs: &mut SubsList,
    free_subs: bool,
    msg: &Spec<'_, N>,
) {
    if subs.subscriber == Term::NON_VALUE {
        return;
    }
    erl_drv_send_term(port, Pid::from_internal(subs.subscriber), msg);
    let mut at = subs.next;
    while let Some(node) = crate::drv::mem::deref(at) {
        erl_drv_send_term(port, Pid::from_internal(node.subscriber), msg);
        let next = node.next;
        if free_subs {
            crate::drv::drv_data_free::<SubsList>(ErtsAlcType::DRV, at.cast());
        }
        at = next;
    }
    if free_subs {
        subs.subscriber = Term::NON_VALUE;
        subs.next = ptr::null_mut();
    }
}
