//! The type-erased owner of a signal node: the only `unsafe` of the scheduler's pending
//! signal slot.
//!
//! Port of erts/emulator/beam/erl_process.h (`esdp->pending_signal.sig`, a `void *` the
//! scheduler holds until its next send), OTP-29.1.1. The slot is not generic over the
//! message type, so the node is held as a raw pointer plus the drop glue of its type.

use std::ptr::NonNull;

use arinsal_term::ErtsSignalPrivQueues;

use super::{InSignal, OwnedSignal, SignalHost, SignalNode, SignalQueue};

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

/// The live `first` of a middle queue: `sig_qs.cont` when bound, else the queue's own field.
pub(super) fn signal_queue_first<T: SignalHost>(
    queue: &SignalQueue<T>,
) -> Option<NonNull<SignalNode<T>>> {
    if queue.bound_first.is_null() {
        queue.first
    } else {
        // SAFETY: `bind` set this to `sig_qs.cont` of the process prefix, or the field is null.
        unsafe { *queue.bound_first }
    }
}

/// [`signal_queue_first`], mutably.
pub(super) fn signal_queue_first_mut<T: SignalHost>(
    queue: &mut SignalQueue<T>,
) -> &mut Option<NonNull<SignalNode<T>>> {
    if queue.bound_first.is_null() {
        &mut queue.first
    } else {
        // SAFETY: as `signal_queue_first`.
        unsafe { &mut *queue.bound_first }
    }
}

/// A signal node held outside any queue with its type erased, for the scheduler's pending
/// signal slot, which is not generic (`esdp->pending_signal.sig`, erl_process.h:735).
pub(crate) struct HeldNode {
    node: NonNull<u8>,
    type_id: std::any::TypeId,
    drop_node: unsafe fn(NonNull<u8>),
}

/// # Safety
///
/// `node` came from `OwnedSignal::<T>::into_raw` and has no other owner.
unsafe fn drop_held_node<T: SignalHost>(node: NonNull<u8>) {
    // SAFETY: guaranteed by the caller.
    drop(unsafe { OwnedSignal::<T>::from_raw(node.cast()) });
}

impl HeldNode {
    pub(crate) fn new<T: SignalHost + 'static>(signal: OwnedSignal<T>) -> Self {
        Self {
            node: signal.into_raw().cast(),
            type_id: std::any::TypeId::of::<T>(),
            drop_node: drop_held_node::<T>,
        }
    }

    /// The node back as its signal; panics when it was held as another type.
    pub(crate) fn into_signal<T: SignalHost + 'static>(self) -> OwnedSignal<T> {
        assert_eq!(
            self.type_id,
            std::any::TypeId::of::<T>(),
            "held signal type changed"
        );
        let node = self.node;
        std::mem::forget(self);
        // SAFETY: `new` took the node from `OwnedSignal::<T>::into_raw` (the type id matches)
        // and this handle was its only owner.
        unsafe { OwnedSignal::from_raw(node.cast()) }
    }
}

/// Link a signal at `first` while retaining queue ownership and signal counts.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:367-382 (`save_delayed_nm_signal`), OTP-29.1.1.
pub(super) fn push_front<T: InSignal>(queue: &mut SignalQueue<T>, signal: OwnedSignal<T>) {
    let non_message = super::non_message_signal(&signal);
    let node = signal.into_raw();
    // SAFETY: the queue owns `node`, and `first` is either empty or the first node it owns.
    unsafe {
        (*node.as_ptr()).next = signal_queue_first(queue);
        *signal_queue_first_mut(queue) = Some(node);
    }
    if queue.last.is_none() {
        queue.last = Some(node);
    }
    queue.len += 1;
    queue.non_messages += usize::from(non_message);
}

impl Drop for HeldNode {
    fn drop(&mut self) {
        // SAFETY: `drop_node` is `drop_held_node` of the type `new` took the node from.
        unsafe { (self.drop_node)(self.node) }
    }
}
