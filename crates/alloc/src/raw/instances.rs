// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_foreign_size), OTP-29.1.1.

use super::{Instance, Slot};
use std::collections::BTreeMap;
use std::sync::MutexGuard;

#[allow(unsafe_code)]
pub(super) fn read_stopped_instance<R>(
    slot: &Slot,
    instance: usize,
    claims: &MutexGuard<'_, BTreeMap<usize, bool>>,
    read: impl FnOnce(&Instance) -> R,
) -> R {
    if let Some(managed) = claims.get(&instance) {
        assert!(
            *managed && arinsal_thr_progress::erts_thr_progress_is_blocking(),
            "reading a foreign scheduler allocator requires its owner to be stopped"
        );
    }
    // SAFETY: The claim lock excludes a new owner. Any existing owner is managed and
    // stopped by the caller's thread-progress block. Shared instances take their own mutex.
    let state = unsafe { &*slot.state.0.get() };
    read(state)
}
