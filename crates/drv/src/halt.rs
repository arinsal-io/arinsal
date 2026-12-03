//! Port of erts/emulator/beam/erl_process.c (erts_halt_progress), OTP-29.1.1.

use std::sync::atomic::{AtomicI32, Ordering};

static HALT_PROGRESS: AtomicI32 = AtomicI32::new(-1);
static HALT_CODE: AtomicI32 = AtomicI32::new(i32::MIN);

/// Claim `erts_halt_progress` and initialize the work published to the schedulers.
// Port of erts/emulator/beam/erl_process.c:15240 (erts_halt), OTP-29.1.1.
pub fn begin(schedulers: usize) -> bool {
    HALT_PROGRESS
        .compare_exchange(-1, schedulers as i32, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// Publish `erts_halt_code` after marking the dirty run queues halting.
// Port of erts/emulator/beam/erl_process.c:15253 (erts_halt), OTP-29.1.1.
pub fn set_code(code: i32) {
    HALT_CODE.store(code, Ordering::Relaxed);
}

/// The exit status passed to `erts_flush_exit`.
pub fn code() -> i32 {
    HALT_CODE.load(Ordering::Relaxed)
}

/// Account for a port before sending its `killed` exit signal.
// Port of erts/emulator/beam/erl_process.c:2571 (handle_reap_ports), OTP-29.1.1.
pub fn port_started() {
    HALT_PROGRESS.fetch_add(1, Ordering::Relaxed);
}

/// Account for a port after `kill_port` has removed it from the table.
// Port of erts/emulator/beam/io.c:3782 (terminate_port), OTP-29.1.1.
pub fn port_finished() -> bool {
    HALT_PROGRESS.fetch_sub(1, Ordering::Relaxed) == 1
}

/// The last scheduler to reach the halt reaps the remaining ports.
// Port of erts/emulator/beam/erl_process.c:2542 (handle_reap_ports), OTP-29.1.1.
pub fn scheduler_reached_halt() -> bool {
    if HALT_PROGRESS.fetch_sub(1, Ordering::Acquire) != 1 {
        return false;
    }
    // The sentinel keeps the halt alive while the last scheduler enumerates ports.
    HALT_PROGRESS.store(1, Ordering::Relaxed);
    true
}
