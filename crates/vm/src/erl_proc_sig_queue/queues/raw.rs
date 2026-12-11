//! Raw access of the signal queues: `c_p->sig_qs` of a queue view and the `next` links of
//! their nodes.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`), OTP-29.1.1.

use std::ptr::NonNull;

use arinsal_term::ErtsSignalPrivQueues;
use arinsal_term::message::sigtag;

use super::{InqField, NodePtr, OwnedSignal, RecvMarker, Sig, SigCont, SignalHost};
use crate::proc_create::{MonitorInfo, OriginMonitor, ProcessMonitorData};
use crate::{Event, ProcSigRpc, ProcessInfoRequest, Signal, TraceInfo};
pub(super) use arinsal_term::erl_proc_sig_queue::{into_node, owned_signal, typed, value_of};

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming and
// erts_proc_sig_destroy switch on ERTS_PROC_SIG_OP(tag) and read the host structure), OTP-29.1.1.
impl SignalHost for Event {
    const MESSAGE_REF: bool = true;

    unsafe fn take_host(tag: usize, header: NonNull<u8>) -> Self {
        // SAFETY: the contract of `SignalHost::take_host`, passed on.
        let payload = unsafe {
            match sigtag::op(tag) {
                sigtag::OP_PROCESS_INFO => {
                    Signal::ProcessInfo(ProcessInfoRequest::take_host(header))
                }
                sigtag::OP_TRACE_CHANGE_STATE => {
                    Signal::TraceChangeState(TraceInfo::take_host(header))
                }
                sigtag::OP_RPC => Signal::Rpc(ProcSigRpc::take_host(header)),
                sigtag::OP_MONITOR
                | sigtag::OP_DEMONITOR
                | sigtag::OP_MONITOR_DOWN
                | sigtag::OP_LINK => return ProcessMonitorData::take_host(tag, header),
                sigtag::OP_UNLINK | sigtag::OP_UNLINK_ACK => {
                    return crate::monitor_link::UnlinkOp::take_host::<
                        MonitorInfo,
                        OriginMonitor,
                        Event,
                    >(tag, header);
                }
                sigtag::OP_GROUP_LEADER => {
                    Signal::GroupLeader(crate::GroupLeaderRequest::take_host(header))
                }
                op => unreachable!("signal op {op} is not host-overlaid"),
            }
        };
        Self { payload }
    }
}

#[cfg(test)]
impl<T> SignalHost for super::test_value::Val<T> {
    unsafe fn take_host(_: usize, _: NonNull<u8>) -> Self {
        unreachable!("test values are never host-overlaid")
    }
}

#[cfg(test)]
impl SignalHost for super::tests::Counted {
    unsafe fn take_host(_: usize, _: NonNull<u8>) -> Self {
        unreachable!("counted values are never host-overlaid")
    }
}

impl<'a, T: SignalHost> SigCont<'a, T> {
    /// Project the middle queue from the live `c_p->sig_qs` address.
    ///
    /// # Safety
    /// `qs` must point to a live private signal queue the caller holds MAIN for. No other
    /// view of its queue words may be used while this one is, for `'a`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn from_raw(qs: *mut ErtsSignalPrivQueues) -> Self {
        // SAFETY: the live `c_p->sig_qs` field address cannot be null.
        Self::from_bound(unsafe { NonNull::new_unchecked(qs) })
    }
}

/// The signal-owned allocation of `ErtsYieldAdjMsgQ`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (create_yield_adj_msgq_data,
// destroy_adj_msgq_yield_markers), OTP-29.1.1.
pub struct YieldAdjMsgQOwner(NonNull<super::YieldAdjMsgQ>);

// SAFETY: this is the unique owner and both markers belong to the same process as the signal.
unsafe impl Send for YieldAdjMsgQOwner {}

impl Default for YieldAdjMsgQOwner {
    fn default() -> Self {
        use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf};
        let ptr = erts_alloc_fnf(
            ErtsAlcType::SIG_YIELD_DATA,
            std::mem::size_of::<super::YieldAdjMsgQ>(),
        )
        .expect("allocate ErtsYieldAdjMsgQ")
        .cast::<super::YieldAdjMsgQ>();
        // SAFETY: this freshly allocated block is sized and aligned for the two markers.
        unsafe { ptr.as_ptr().write(super::YieldAdjMsgQ::new()) };
        Self(ptr)
    }
}

impl Clone for YieldAdjMsgQOwner {
    fn clone(&self) -> Self {
        debug_assert_eq!(self.next.in_msgq, 0);
        debug_assert_eq!(self.last.in_msgq, 0);
        Self::default()
    }
}

impl std::fmt::Debug for YieldAdjMsgQOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl PartialEq for YieldAdjMsgQOwner {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for YieldAdjMsgQOwner {}

impl std::ops::Deref for YieldAdjMsgQOwner {
    type Target = super::YieldAdjMsgQ;

    fn deref(&self) -> &Self::Target {
        // SAFETY: this owner keeps the initialized allocation alive.
        unsafe { self.0.as_ref() }
    }
}

impl std::ops::DerefMut for YieldAdjMsgQOwner {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the marker allocation is exclusively owned.
        unsafe { self.0.as_mut() }
    }
}

impl Drop for YieldAdjMsgQOwner {
    fn drop(&mut self) {
        // The contained markers own no memory and have been unlinked by the handler.
        arinsal_alloc::typed::erts_free(
            arinsal_alloc::typed::ErtsAlcType::SIG_YIELD_DATA,
            self.0.cast(),
        );
    }
}

/// `c_p->sig_qs` of a queue view.
#[inline(always)]
pub(super) fn privq<'a>(qs: NonNull<ErtsSignalPrivQueues>) -> &'a ErtsSignalPrivQueues {
    // SAFETY: a queue view holds `qs` from `&mut c_p->sig_qs` (or MAIN) for its lifetime and
    // makes one borrow of the struct at a time.
    unsafe { qs.as_ref() }
}

/// `c_p->sig_qs` of a queue view, mutably.
#[inline(always)]
pub(super) fn privq_mut<'a>(qs: NonNull<ErtsSignalPrivQueues>) -> &'a mut ErtsSignalPrivQueues {
    // SAFETY: as `privq`; the view has exclusive use of the queue words.
    unsafe { &mut *qs.as_ptr() }
}

/// Lend a live node to a handler that updates its message without unlinking it.
pub(super) fn with_signal_mut<T: SignalHost, R>(
    node: NodePtr,
    f: impl FnOnce(&mut T, Option<arinsal_term::message::FragmentMut<'_>>) -> R,
) -> R {
    // SAFETY: the caller exclusively borrows the queue and lends its node without dropping it.
    unsafe { OwnedSignal::with_parts_mut(node.cast(), f) }
}

/// [`with_signal_mut`] of a message node.
pub(super) fn with_message_mut<T: SignalHost, R>(
    node: NodePtr,
    f: impl FnOnce(
        &mut arinsal_term::message::MessageWords,
        Option<arinsal_term::message::FragmentMut<'_>>,
    ) -> R,
) -> R {
    // The caller exclusively borrows the queue and lends its node without dropping it.
    OwnedSignal::<T>::with_message_parts_mut(node.cast(), f)
}

pub(super) fn marker_at<'a>(field: InqField) -> Option<&'a RecvMarker> {
    let marker = RecvMarker::of(Sig::load_next(field)?)?;
    // SAFETY: the marker tag identifies the initialized marker the queue borrows from its block.
    unsafe { Some(marker.as_ref()) }
}

pub(super) fn handled_marker(node: NodePtr) -> bool {
    RecvMarker::of(node).is_some_and(|marker| {
        // SAFETY: the marker tag establishes that this live node is an ErtsRecvMarker.
        unsafe { marker.as_ref().in_msgq != 0 }
    })
}

pub(super) fn set_marker_prev_next(node: Option<NodePtr>, field: InqField) {
    if let Some(node) = node {
        RecvMarker::set_prev_next_at(node, field);
    }
}

/// Set the `prev_next` of the receive marker `marker` names.
pub(super) fn set_prev_next(marker: NonNull<RecvMarker>, field: InqField) {
    // SAFETY: the marker tag identified this live node as a queue-owned ErtsRecvMarker.
    unsafe { (*marker.as_ptr()).prev_next = field };
}

/// `*field` of a `next` field of the middle queue (`sig_qs.cont` or a node's `next`).
pub(super) fn deref_field(field: InqField) -> Option<NodePtr> {
    Sig::load_next(field)
}
