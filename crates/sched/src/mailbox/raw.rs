//! The prefix `p->state` word at its fixed offset from the in-queue: the only `unsafe` of the
//! state word.
//!
//! Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
//! OTP-29.1.1.

use std::sync::atomic::AtomicU32;

/// The word `delta` bytes from the in-queue's own `state` field (`SignalHost::STATE_WORD_DELTA`).
#[inline(always)]
pub(super) fn prefix_word(own: &AtomicU32, delta: isize) -> &AtomicU32 {
    // SAFETY: a host type with `STATE_WORD_DELTA` set has its in-queues only inside the process
    // struct of its task (`Process<T>.shared.input`), where `delta` is the offset from this
    // field to the prefix `state` word of the same struct (`state_word_delta`); the word is an
    // aligned `AtomicU32` and lives as long as the struct.
    unsafe {
        &*std::ptr::from_ref(own)
            .cast::<u8>()
            .offset(delta)
            .cast::<AtomicU32>()
    }
}
