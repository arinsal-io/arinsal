//! The live `p->state` word: `Incoming` either holds it (tasks without a prefix) or
//! names `NativeAbi.state` of the process block (erts `offsetof(Process, state)`).
//!
//! Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
//! OTP-29.1.1.

use std::sync::atomic::{AtomicU32, Ordering};

use super::Incoming;
use crate::sig_queue::SignalHost;

/// Point this in-queue at the process prefix's `state` word, copying the bits already
/// stored here (the spawn initial `ERTS_PSFLG_*` value).
pub(super) fn bind<T: SignalHost + Send + 'static>(incoming: &Incoming<T>, live: &AtomicU32) {
    live.store(incoming.state.load(Ordering::Relaxed), Ordering::Relaxed);
    incoming
        .state_live
        .store(std::ptr::from_ref(live).cast_mut(), Ordering::Release);
}

/// The live state word: the prefix word after [`bind`], otherwise the in-queue's own.
pub(super) fn word<T: SignalHost + Send + 'static>(incoming: &Incoming<T>) -> &AtomicU32 {
    let p = incoming.state_live.load(Ordering::Acquire);
    if p.is_null() {
        &incoming.state
    } else {
        super::raw::word(p)
    }
}
