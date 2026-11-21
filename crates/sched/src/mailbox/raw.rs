//! The live `p->state` word pointer: the only `unsafe` of binding the in-queue to the prefix.
//!
//! Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
//! OTP-29.1.1.

use std::sync::atomic::AtomicU32;

/// The prefix `state` word `bind` stored. The process block outlives the in-queue.
pub(super) fn word<'a>(p: *const AtomicU32) -> &'a AtomicU32 {
    debug_assert!(!p.is_null());
    // SAFETY: `bind` stored `NativeAbi.state` of the process that owns this in-queue;
    // the process block outlives `Incoming`.
    unsafe { &*p }
}
