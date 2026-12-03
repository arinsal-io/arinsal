//! The live `p->state` word: `Incoming` holds it for tasks without a prefix; a task whose
//! prefix holds it (`NativeAbi.state`, erts `offsetof(Process, state)`) has it at a fixed
//! offset from the in-queue, [`SignalHost::STATE_WORD_DELTA`].
//!
//! Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
//! OTP-29.1.1.

use std::sync::atomic::{AtomicU32, Ordering};

use super::Incoming;
use crate::sig_queue::SignalHost;

/// Copy the initial `ERTS_PSFLG_*` value the in-queue was created with into the prefix word,
/// once the task sits in the process struct and before the process is published.
pub(super) fn publish_initial<T: SignalHost + Send + 'static>(incoming: &Incoming<T>) {
    if T::STATE_WORD_DELTA.is_some() {
        let state = word(incoming);
        state.store(
            state.load(Ordering::Relaxed) | incoming.state.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }
}

/// The live state word: the prefix word at its fixed offset, otherwise the in-queue's own.
#[inline(always)]
pub(super) fn word<T: SignalHost + Send + 'static>(incoming: &Incoming<T>) -> &AtomicU32 {
    match T::STATE_WORD_DELTA {
        Some(delta) => super::raw::prefix_word(&incoming.state, delta),
        None => &incoming.state,
    }
}
