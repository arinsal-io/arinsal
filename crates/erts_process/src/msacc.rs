//! Per-thread microstate accounting.
//!
//! Port of erts/emulator/beam/erl_msacc.h and erl_msacc.c (OTP-29.1.1).

pub mod raw;

use crate::MsaccState;

/// An msacc request sent to each managed thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MsAccAction {
    /// Start accounting on a thread.
    Enable,
    /// Stop accounting on a thread.
    Disable,
    /// Clear the thread's accumulated state counters.
    Reset,
}

/// A thread's counters copied by erts_msacc_request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MsAccSnapshot {
    /// The type passed to erts_msacc_init_thread.
    pub thread_type: String,
    /// The thread id passed to erts_msacc_init_thread.
    pub id: i64,
    /// Accumulated performance-counter ticks in MsaccState order.
    pub counters: [u64; crate::MSACC_STATE_COUNT],
}

pub use raw::erts_msacc_early_init;

/// Whether the VM-wide microstate accounting switch is on.
pub fn erts_msacc_enabled() -> bool {
    raw::enabled()
}

/// Whether this thread's `erts_msacc_key` currently holds an `ErtsMsAcc`.
// Port of erts/emulator/beam/erl_msacc.h (`ERTS_MSACC_TSD_GET`), OTP-29.1.1.
pub fn erts_msacc_tsd() -> bool {
    raw::tsd_is_set()
}

/// Change the current thread's accounting state through its TSD key.
// Port of erts/emulator/beam/erl_msacc.h (ERTS_MSACC_SET_STATE), OTP-29.1.1.
#[inline]
pub fn erts_msacc_set_state(state: MsaccState) {
    raw::set_current_state(state);
}

/// Save the current state until the returned guard is dropped; the caller sets the new
/// state with `erts_msacc_set_state`.
// Port of erts/emulator/beam/erl_msacc.h (ERTS_MSACC_PUSH_STATE / POP_STATE), OTP-29.1.1.
#[inline(always)]
pub fn erts_msacc_push_state() -> MsAccStateGuard {
    MsAccStateGuard(raw::push_state())
}

/// Save the current state and switch to state until the returned guard is dropped.
// Port of erts/emulator/beam/erl_msacc.h (ERTS_MSACC_PUSH_AND_SET_STATE / POP_STATE), OTP-29.1.1.
pub fn erts_msacc_push_and_set_state(state: MsaccState) -> MsAccStateGuard {
    MsAccStateGuard(raw::push_and_set_state(state))
}

/// Restores the state saved by erts_msacc_push_and_set_state.
pub struct MsAccStateGuard(Option<raw::CachedMsAccState>);

impl MsAccStateGuard {
    /// Switch the state through the accounting this guard cached when it pushed.
    // Port of erts/emulator/beam/erl_msacc.h (ERTS_MSACC_SET_STATE_CACHED_M), OTP-29.1.1.
    #[inline]
    pub fn set_state_cached(&self, state: MsaccState) {
        raw::set_cached_state(self.0.as_ref(), state);
    }
}

impl Drop for MsAccStateGuard {
    #[inline(always)]
    fn drop(&mut self) {
        raw::restore_state(self.0.take());
    }
}

/// Apply a request to all unmanaged threads.
pub fn erts_msacc_request_unmanaged(action: MsAccAction) {
    raw::request_unmanaged(action);
}

/// Set the global accounting switch.
pub fn erts_msacc_set_enabled(enabled: bool) {
    raw::set_enabled(enabled);
}

/// Read counters on the calling managed thread.
pub fn erts_msacc_gather_current_managed() -> MsAccSnapshot {
    raw::gather_current_managed()
}

/// Read counters from all unmanaged threads.
pub fn erts_msacc_gather_unmanaged() -> Vec<MsAccSnapshot> {
    raw::gather_unmanaged()
}

/// Apply a request to the calling managed thread.
pub fn erts_msacc_apply_current_managed(action: MsAccAction) {
    raw::apply_current_managed(action);
}
