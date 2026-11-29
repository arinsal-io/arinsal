// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_foreign_size), OTP-29.1.1.

use super::Slot;
use std::collections::BTreeSet;
use std::sync::MutexGuard;

#[allow(unsafe_code)]
pub(super) fn unclaimed_blocks_size(
    slot: &Slot,
    instance: usize,
    claims: &MutexGuard<'_, BTreeSet<usize>>,
) -> usize {
    debug_assert!(!claims.contains(&instance));
    // SAFETY: the caller holds the registration lock and this scheduler instance has no owner.
    // Shared instances use their own mutex and never enter this path.
    let state = unsafe { &*slot.state.0.get() };
    state.allocator.blocks_size()
}
