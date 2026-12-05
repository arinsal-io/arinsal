//! Raw thread-specific slot of `erts_sched_data_key`.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data), OTP-29.1.1.

use crate::ErtsSchedulerData;
use std::cell::Cell;

// erts_tsd_get(erts_sched_data_key): the `ErtsSchedulerData *` of the calling scheduler
// thread, NULL elsewhere.
type Slot = *const ErtsSchedulerData;

thread_local! {
    static SCHED_DATA: Cell<Slot> = const { Cell::new(std::ptr::null()) };
}

/// The scheduler data that was bound before the current binding.
pub struct Previous(Slot);

/// Bind this thread's scheduler data.
///
/// # Safety
/// The data must stay live on this thread until the previous binding is restored.
/// `data` is the first field of the full scheduler data of the binding runtime.
pub unsafe fn set(data: *const ErtsSchedulerData) -> Previous {
    Previous(SCHED_DATA.with(|key| key.replace(data)))
}

/// Restore the previous binding on this thread.
///
/// # Safety
/// Restore the binding on the thread that set it, in reverse binding order.
pub unsafe fn restore(previous: &Previous) {
    SCHED_DATA.with(|key| key.set(previous.0));
}

/// `erts_tsd_get(erts_sched_data_key)`: the bound scheduler data address, or null.
#[inline]
pub fn data() -> *const ErtsSchedulerData {
    SCHED_DATA.with(Cell::get)
}

/// Read the calling thread's scheduler data, if it is a scheduler.
#[inline]
pub fn with_head<R>(f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R) -> Option<R> {
    let data = SCHED_DATA.with(Cell::get);
    // SAFETY: Each TLS binding names live scheduler data on its own thread. The callback
    // runs synchronously and cannot retain the reference.
    unsafe { data.as_ref() }.map(f)
}
