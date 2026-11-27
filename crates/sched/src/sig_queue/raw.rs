//! Raw access of the signal queues: the overlays of `ErtsSignalPrivQueues` (the message queue
//! and the middle queue words) and the `next` links of their nodes.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues`), OTP-29.1.1.

use std::ptr::NonNull;

use arinsal_term::ErtsSignalPrivQueues;

use super::{OwnedSignal, SignalHost, SignalNode};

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
    // SAFETY: `field` is `sig_qs.first`, `last`, or `save` (or the owned copy): a live
    // `ErtsMessage **` of this list.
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
}

/// Overlay the middle-queue words of `qs`.
pub(super) fn privq_cont<'a, T: SignalHost>(qs: NonNull<ErtsSignalPrivQueues>) -> &'a PrivQCont<T> {
    // SAFETY: `qs` is a live `ErtsSignalPrivQueues`; `cont` and `cont_last` are adjacent words
    // that match `PrivQCont`.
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
    // SAFETY: `field` is `sig_qs.cont` or the `next` field of the last node of the middle
    // queue, which the queue owns.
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
