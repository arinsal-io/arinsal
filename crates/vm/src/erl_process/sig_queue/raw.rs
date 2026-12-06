//! Raw access of the signal queues: the overlays of `ErtsSignalPrivQueues` (the message queue
//! and the middle queue words) and the `next` links of their nodes.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`), OTP-29.1.1.

use std::ptr::NonNull;

use arinsal_term::ErtsSignalPrivQueues;
use arinsal_term::message::sigtag;

use super::{InqField, NodePtr, OwnedSignal, RecvMarker, Sig, SigCont, SignalHost, SignalNode};
use crate::{Event, ProcSigRpc, ProcessInfoRequest, Signal, TraceInfo};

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
                _ => crate::process::Message::take_host(tag, header),
            }
        };
        Self { payload }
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

/// First four words of `ErtsSignalPrivQueues` (`first`/`last`/`save`/`mq_len`).
#[repr(C)]
pub(super) struct PrivQInner {
    pub first: Option<NodePtr>,
    pub last: InqField,
    pub save: InqField,
    pub len: usize,
}

/// Overlay the inner-queue words of `qs`.
pub(super) fn privq_inner<'a>(qs: *const ErtsSignalPrivQueues) -> &'a PrivQInner {
    debug_assert!(!qs.is_null());
    // SAFETY: `qs` is a live `ErtsSignalPrivQueues`; its first four words match `PrivQInner`.
    unsafe { &*qs.cast() }
}

/// Overlay the inner-queue words of `qs`, mutably.
pub(super) fn privq_inner_mut<'a>(qs: *mut ErtsSignalPrivQueues) -> &'a mut PrivQInner {
    debug_assert!(!qs.is_null());
    // SAFETY: as `privq_inner`; the caller holds exclusive access to those words.
    unsafe { &mut *qs.cast() }
}

/// `c_p->sig_qs.recv_mrk_blk` of `qs`.
pub(super) fn privq_recv_mrk_blk_mut<'a>(
    qs: *mut ErtsSignalPrivQueues,
) -> &'a mut *mut std::ffi::c_void {
    debug_assert!(!qs.is_null());
    // SAFETY: as `privq_inner_mut`; the field is apart from the queue words the overlays name.
    unsafe { &mut (*qs).recv_mrk_blk }
}

/// The node a `next` field names (`*sig_qs.save` / `*last` / `*first`).
#[inline(always)]
pub(super) fn load_next(field: InqField) -> Option<NodePtr> {
    debug_assert!(!field.is_null());
    // SAFETY: `field` is a live `ErtsMessage **`: the head or a node's next slot.
    unsafe { *field }
}

/// `sig_qs.flags`.
pub(super) fn privq_flags<'a>(qs: *const ErtsSignalPrivQueues) -> &'a u32 {
    debug_assert!(!qs.is_null());
    // SAFETY: `qs` is a live `ErtsSignalPrivQueues`.
    unsafe { &(*qs).flags }
}

/// `sig_qs.flags`, mutably.
pub(super) fn privq_flags_mut<'a>(qs: *mut ErtsSignalPrivQueues) -> &'a mut u32 {
    debug_assert!(!qs.is_null());
    // SAFETY: `qs` is a live `ErtsSignalPrivQueues`.
    unsafe { &mut (*qs).flags }
}

/// `sig_qs.cont` / `sig_qs.cont_last`: the middle queue's `first` and the `next` field its
/// end is linked at (`ErtsMessage **cont_last`).
#[repr(C)]
pub(super) struct PrivQCont {
    pub cont: Option<NodePtr>,
    pub cont_last: InqField,
    /// `sig_qs.nmsigs.next`: the field that points at the first non-message signal.
    pub nmsigs_next: InqField,
    /// `sig_qs.nmsigs.last`: the field that points at the last non-message signal.
    pub nmsigs_last: InqField,
    /// `sig_qs.mlenoffs`: messages after the last non-message signal.
    pub mlenoffs: isize,
}

/// Overlay the middle-queue words of `qs`.
pub(super) fn privq_cont<'a>(qs: NonNull<ErtsSignalPrivQueues>) -> &'a PrivQCont {
    // SAFETY: `qs` is a live `ErtsSignalPrivQueues`; `cont`, `cont_last`, `nmsigs` and
    // `mlenoffs` are adjacent words that match `PrivQCont`.
    unsafe { &*std::ptr::addr_of!((*qs.as_ptr()).cont).cast() }
}

/// Overlay the middle-queue words of `qs`, mutably.
pub(super) fn privq_cont_mut<'a>(qs: NonNull<ErtsSignalPrivQueues>) -> &'a mut PrivQCont {
    // SAFETY: as `privq_cont`; the view holding `qs` has exclusive access to those words.
    unsafe { &mut *std::ptr::addr_of_mut!((*qs.as_ptr()).cont).cast() }
}

/// Store `node` at the `next` field `field` names (`*cont_last = node`).
#[inline(always)]
pub(super) fn store_next(field: InqField, node: Option<NodePtr>) {
    debug_assert!(!field.is_null());
    // SAFETY: `field` is the queue's head or the `next` field of a node it owns.
    unsafe { *field = node }
}

/// `&node->next`.
#[inline(always)]
pub(super) fn next_field(node: NodePtr) -> InqField {
    Sig::next_field(node)
}

/// Unlink the successor of `node` (`node->next`, then clear it).
#[inline(always)]
pub(super) fn take_next(node: NodePtr) -> Option<NodePtr> {
    let field = next_field(node);
    let next = load_next(field);
    store_next(field, None);
    next
}

/// The node of an owned signal, given up to a queue.
#[inline(always)]
pub(super) fn into_node<T: SignalHost>(signal: OwnedSignal<T>) -> NodePtr {
    signal.into_raw().cast()
}

/// The typed view of a node a queue holds, for the handler of its tag.
#[inline(always)]
pub(super) fn typed<T: SignalHost>(node: NodePtr) -> NonNull<SignalNode<T>> {
    node.cast()
}

/// The signal a node unlinked from a queue holds.
pub(super) fn owned_signal<T: SignalHost>(node: NodePtr) -> OwnedSignal<T> {
    // SAFETY: the queue owned the node, which came from `OwnedSignal::into_raw` of the queue's
    // signal type, and the caller has unlinked it.
    unsafe { OwnedSignal::from_raw(node.cast()) }
}

/// The value of a node a queue holds; `None` for a host-overlaid node.
#[inline(always)]
pub(super) fn value_of<'a, T: SignalHost>(node: NodePtr) -> Option<&'a T> {
    OwnedSignal::value_of(node.cast())
}

/// [`value_of`], mutably.
#[inline(always)]
pub(super) fn value_mut_of<'a, T: SignalHost>(node: NodePtr) -> Option<&'a mut T> {
    OwnedSignal::value_mut_of(node.cast())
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
    let marker = RecvMarker::of(load_next(field)?)?;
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
    if let Some(mut marker) = node.and_then(RecvMarker::of) {
        // SAFETY: this marker has just been linked at field and is exclusively queue-owned.
        unsafe { marker.as_mut().prev_next = field };
    }
}

/// Set the `prev_next` of the receive marker `marker` names.
pub(super) fn set_prev_next(marker: NonNull<RecvMarker>, field: InqField) {
    // SAFETY: the marker tag identified this live node as a queue-owned ErtsRecvMarker.
    unsafe { (*marker.as_ptr()).prev_next = field };
}

impl RecvMarker {
    /// Repair a successor receive marker's `prev_next` after unlinking a message.
    ///
    /// # Safety
    ///
    /// The caller holds MAIN and has just linked this live node at `field`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2378-2379, OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn set_prev_next_at(node: NodePtr, field: InqField) {
        set_marker_prev_next(Some(node), field);
    }
}

/// `*field` of a `next` field of the middle queue (`sig_qs.cont` or a node's `next`).
pub(super) fn deref_field(field: InqField) -> Option<NodePtr> {
    load_next(field)
}

const _: () = {
    let cont = std::mem::offset_of!(ErtsSignalPrivQueues, cont);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, cont_last) == cont + 8);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, nmsigs_next) == cont + 16);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, nmsigs_last) == cont + 24);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, mlenoffs) == cont + 32);
};
