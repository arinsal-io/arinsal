//! Raw timer callback entry point shared with `crates/term`.

use crate::Process;

/// Start `erts_start_timer_callback` on the runtime's shared timer service.
pub(crate) fn start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    erts_start_timer_callback(timeout_ms, callback, arg);
}

/// `erts_start_timer_callback` (`erl_hl_timer.c`): the scheduler timer service invokes the raw
/// callback on its timer wheel after the requested delay.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    arinsal_sched::erts_start_timer_callback::<Process>(timeout_ms, callback, arg);
}
