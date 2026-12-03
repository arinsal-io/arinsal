//! Port of erts/emulator/beam/erl_thr_progress.c (unmanaged registration), OTP-29.1.1.

use arinsal_sched::{
    ErtsThrPrgrCallbacks, UnmanagedRegistration, erts_thr_progress_register_unmanaged_thread,
};
use std::ptr;

pub(super) fn register_ets_test_thread() -> UnmanagedRegistration {
    let callbacks = ErtsThrPrgrCallbacks::unmanaged(ptr::null_mut(), |_| {});
    // SAFETY: This test caller does not sleep on thread progress. Its wakeup ignores the argument.
    unsafe { erts_thr_progress_register_unmanaged_thread(callbacks) }
}
