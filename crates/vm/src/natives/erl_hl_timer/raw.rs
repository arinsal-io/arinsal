//! Raw timer callback entry point shared with `crates/term`.

/// Start `erts_start_timer_callback` on the runtime's shared timer service.
pub(crate) fn start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    erts_start_timer_callback(timeout_ms, callback, arg);
}

/// `erts_start_timer_callback` (`erl_hl_timer.c`): the scheduler timer service invokes the raw
/// callback on its timer wheel after the requested delay. Callable from any thread, as in
/// erts, where the timer service is global state; a scheduler that has stopped runs no more
/// timers, so a request after that is dropped with the wheel.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(timeout_ms: u64, callback: fn(usize), arg: usize) {
    if let Some(scheduler) = crate::erl_init::erts_runtime().and_then(|rt| rt.scheduler().ok()) {
        scheduler.erts_start_timer_callback(timeout_ms, callback, arg);
    }
}
