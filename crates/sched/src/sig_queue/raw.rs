//! Raw access of the signal queues: the overlays of `ErtsSignalPrivQueues` (the message queue
//! and the middle queue words) and the `next` links of their nodes.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`), OTP-29.1.1.

use std::ptr::NonNull;

use arinsal_term::ErtsSignalPrivQueues;

use super::{OwnedSignal, RecvMarker, SigCont, SigContToken, SignalHost, SignalNode};

impl<'a, T: SignalHost> SigCont<'a, T> {
    /// Project the middle queue from the live `c_p->sig_qs` address.
    ///
    /// # Safety
    /// `qs` must point to a live private signal queue, and `token` must be its MAIN-owned
    /// middle-queue token. The middle queue must stay accessible and exclusively borrowed
    /// for the lifetime of the token borrow.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn from_raw(qs: *mut ErtsSignalPrivQueues, token: &'a mut SigContToken) -> Self {
        // SAFETY: the live `c_p->sig_qs` field address cannot be null.
        Self::from_bound(unsafe { NonNull::new_unchecked(qs) }, token)
    }
}

/// The signal-owned allocation of `ErtsYieldAdjMsgQ`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (create_yield_adj_msgq_data,
// destroy_adj_msgq_yield_markers), OTP-29.1.1.
pub struct YieldAdjMsgQOwner<T: SignalHost>(NonNull<super::YieldAdjMsgQ<T>>);

// SAFETY: this is the unique owner and both markers belong to the same process as the signal.
unsafe impl<T: SignalHost + Send> Send for YieldAdjMsgQOwner<T> {}

impl<T: SignalHost> Default for YieldAdjMsgQOwner<T> {
    fn default() -> Self {
        use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf};
        let ptr = erts_alloc_fnf(
            ErtsAlcType::SIG_YIELD_DATA,
            std::mem::size_of::<super::YieldAdjMsgQ<T>>(),
        )
        .expect("allocate ErtsYieldAdjMsgQ")
        .cast::<super::YieldAdjMsgQ<T>>();
        // SAFETY: this freshly allocated block is sized and aligned for the two markers.
        unsafe { ptr.as_ptr().write(super::YieldAdjMsgQ::new()) };
        Self(ptr)
    }
}

impl<T: SignalHost> Clone for YieldAdjMsgQOwner<T> {
    fn clone(&self) -> Self {
        debug_assert_eq!(self.next.in_msgq, 0);
        debug_assert_eq!(self.last.in_msgq, 0);
        Self::default()
    }
}

impl<T: SignalHost> std::fmt::Debug for YieldAdjMsgQOwner<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl<T: SignalHost> PartialEq for YieldAdjMsgQOwner<T> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T: SignalHost> Eq for YieldAdjMsgQOwner<T> {}

impl<T: SignalHost> std::ops::Deref for YieldAdjMsgQOwner<T> {
    type Target = super::YieldAdjMsgQ<T>;

    fn deref(&self) -> &Self::Target {
        // SAFETY: this owner keeps the initialized allocation alive.
        unsafe { self.0.as_ref() }
    }
}

impl<T: SignalHost> std::ops::DerefMut for YieldAdjMsgQOwner<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the marker allocation is exclusively owned.
        unsafe { self.0.as_mut() }
    }
}

impl<T: SignalHost> Drop for YieldAdjMsgQOwner<T> {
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
pub(super) struct PrivQInner<T: SignalHost> {
    pub first: Option<NonNull<SignalNode<T>>>,
    pub last: *mut Option<NonNull<SignalNode<T>>>,
    pub save: *mut Option<NonNull<SignalNode<T>>>,
    pub len: usize,
}

/// Overlay the inner-queue words of `qs`.
pub(super) fn privq_inner<'a, T: SignalHost>(qs: *const ErtsSignalPrivQueues) -> &'a PrivQInner<T> {
    debug_assert!(!qs.is_null());
    // SAFETY: `qs` is a live `ErtsSignalPrivQueues`; its first four words match `PrivQInner`.
    unsafe { &*qs.cast() }
}

/// Overlay the inner-queue words of `qs`, mutably.
pub(super) fn privq_inner_mut<'a, T: SignalHost>(
    qs: *mut ErtsSignalPrivQueues,
) -> &'a mut PrivQInner<T> {
    debug_assert!(!qs.is_null());
    // SAFETY: as `privq_inner`; the caller holds exclusive access to those words.
    unsafe { &mut *qs.cast() }
}

/// The node a `next` field names (`*sig_qs.save` / `*last` / `*first`).
pub(super) fn load_next<T: SignalHost>(
    field: *mut Option<NonNull<SignalNode<T>>>,
) -> Option<NonNull<SignalNode<T>>> {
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
pub(super) struct PrivQCont<T: SignalHost> {
    pub cont: Option<NonNull<SignalNode<T>>>,
    pub cont_last: *mut Option<NonNull<SignalNode<T>>>,
    /// `sig_qs.nmsigs.next`: the field that points at the first non-message signal.
    pub nmsigs_next: *mut Option<NonNull<SignalNode<T>>>,
    /// `sig_qs.nmsigs.last`: the field that points at the last non-message signal.
    pub nmsigs_last: *mut Option<NonNull<SignalNode<T>>>,
    /// `sig_qs.mlenoffs`: messages after the last non-message signal.
    pub mlenoffs: isize,
}

/// Overlay the middle-queue words of `qs`.
pub(super) fn privq_cont<'a, T: SignalHost>(qs: NonNull<ErtsSignalPrivQueues>) -> &'a PrivQCont<T> {
    // SAFETY: `qs` is a live `ErtsSignalPrivQueues`; `cont`, `cont_last`, `nmsigs` and
    // `mlenoffs` are adjacent words that match `PrivQCont`.
    unsafe { &*std::ptr::addr_of!((*qs.as_ptr()).cont).cast() }
}

/// Overlay the middle-queue words of `qs`, mutably.
pub(super) fn privq_cont_mut<'a, T: SignalHost>(
    qs: NonNull<ErtsSignalPrivQueues>,
) -> &'a mut PrivQCont<T> {
    // SAFETY: as `privq_cont`; the view holding `qs` has exclusive access to those words.
    unsafe { &mut *std::ptr::addr_of_mut!((*qs.as_ptr()).cont).cast() }
}

/// Store `node` at the `next` field `field` names (`*cont_last = node`).
pub(super) fn store_next<T: SignalHost>(
    field: *mut Option<NonNull<SignalNode<T>>>,
    node: Option<NonNull<SignalNode<T>>>,
) {
    debug_assert!(!field.is_null());
    // SAFETY: `field` is the queue's head or the `next` field of a node it owns.
    unsafe { *field = node }
}

/// `&node->next`.
pub(super) fn next_field<T: SignalHost>(
    node: NonNull<SignalNode<T>>,
) -> *mut Option<NonNull<SignalNode<T>>> {
    // SAFETY: `node` is a live node a queue owns.
    unsafe { &raw mut (*node.as_ptr()).next }
}

/// Unlink the successor of `node` (`node->next`, then clear it).
pub(super) fn take_next<T: SignalHost>(
    node: NonNull<SignalNode<T>>,
) -> Option<NonNull<SignalNode<T>>> {
    // SAFETY: `node` is a live node the caller owns.
    unsafe { (*node.as_ptr()).next.take() }
}

/// The signal a node unlinked from the middle queue holds.
pub(super) fn owned_signal<T: SignalHost>(node: NonNull<SignalNode<T>>) -> OwnedSignal<T> {
    // SAFETY: the middle queue owned the node, which came from `OwnedSignal::into_raw`, and
    // the caller has unlinked it.
    unsafe { OwnedSignal::from_raw(node) }
}

/// Lend a live node to a handler that updates its message without unlinking it.
pub(super) fn with_signal_mut<T: SignalHost, R>(
    node: NonNull<SignalNode<T>>,
    f: impl FnOnce(&mut T, Option<arinsal_term::message::FragmentMut<'_>>) -> R,
) -> R {
    // SAFETY: the caller exclusively borrows the queue and lends its node without dropping it.
    unsafe { OwnedSignal::with_parts_mut(node, f) }
}

pub(super) fn marker_at<'a, T: SignalHost>(field: super::InqField<T>) -> Option<&'a RecvMarker<T>> {
    let marker = RecvMarker::of(load_next(field)?)?;
    // SAFETY: the marker tag identifies the initialized marker the queue borrows from its block.
    unsafe { Some(marker.as_ref()) }
}

pub(super) fn handled_marker<T: SignalHost>(node: NonNull<SignalNode<T>>) -> bool {
    RecvMarker::of(node).is_some_and(|marker| {
        // SAFETY: the marker tag establishes that this live node is an ErtsRecvMarker.
        unsafe { marker.as_ref().in_msgq != 0 }
    })
}

pub(super) fn set_marker_prev_next<T: SignalHost>(
    node: Option<NonNull<SignalNode<T>>>,
    field: *mut Option<NonNull<SignalNode<T>>>,
) {
    if let Some(mut marker) = node.and_then(RecvMarker::of) {
        // SAFETY: this marker has just been linked at field and is exclusively queue-owned.
        unsafe { marker.as_mut().prev_next = field };
    }
}

impl<T: SignalHost> RecvMarker<T> {
    /// Repair a successor receive marker's `prev_next` after unlinking a message.
    ///
    /// # Safety
    ///
    /// The caller holds MAIN and has just linked this live node at `field`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2378-2379, OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn set_prev_next_at(
        node: NonNull<SignalNode<T>>,
        field: *mut Option<NonNull<SignalNode<T>>>,
    ) {
        set_marker_prev_next(Some(node), field);
    }
}

/// `*field` of a `next` field of the middle queue (`sig_qs.cont` or a node's `next`).
pub(super) fn deref_field<T: SignalHost>(
    field: *mut Option<NonNull<SignalNode<T>>>,
) -> Option<NonNull<SignalNode<T>>> {
    load_next(field)
}

const _: () = {
    let cont = std::mem::offset_of!(ErtsSignalPrivQueues, cont);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, cont_last) == cont + 8);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, nmsigs_next) == cont + 16);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, nmsigs_last) == cont + 24);
    assert!(std::mem::offset_of!(ErtsSignalPrivQueues, mlenoffs) == cont + 32);
};
