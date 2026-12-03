//! Process-wide services behind driver API functions that take no port:
//! the clock, the OS environment, and the scheduler count.
//! Port of erts/emulator/beam/io.c, OTP-29.1.1.

use std::sync::{Arc, OnceLock};

/// What the VM provides to the driver API besides per-port [`crate::PortHost`] calls.
pub trait SystemHooks: Send + Sync {
    /// `erlang:monotonic_time(nanosecond)`.
    fn monotonic_nanos(&self) -> i128;
    /// `erlang:time_offset(nanosecond)`.
    fn time_offset_nanos(&self) -> i128;
    /// The VM's copy of the OS environment (`os:getenv/1`).
    fn getenv(&self, key: &[u8]) -> Option<Vec<u8>>;
    /// `os:putenv/2`.
    fn putenv(&self, key: &[u8], value: &[u8]);
    /// Number of async threads (`driver_system_info`).
    fn async_threads(&self) -> usize;
    /// Number of schedulers (`driver_system_info`).
    fn scheduler_threads(&self) -> usize;
}

static HOOKS: OnceLock<Arc<dyn SystemHooks>> = OnceLock::new();

/// Install the VM's hooks; the first call wins.
pub fn set_system_hooks(hooks: Arc<dyn SystemHooks>) {
    let _ = HOOKS.set(hooks);
}

pub(crate) fn hooks() -> Option<&'static Arc<dyn SystemHooks>> {
    HOOKS.get()
}
