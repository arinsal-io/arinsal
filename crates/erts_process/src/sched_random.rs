//! Port of erts/emulator/beam/erl_process.h (erts_sched_local_random) and erl_process.c
//! (erts_sched_local_random_nosched_state), OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicU64, Ordering};

erts_cache_aligned! {
    static NOSCHED_RANDOM_STATE: AtomicU64 = AtomicU64::new(0);
}

/// Generate a random number from the calling scheduler's state and the supplied seed.
// Port of erts/emulator/beam/erl_process.h (erts_sched_local_random), OTP-29.1.1: defined in
// the emulator next to `ErtsSchedulerData`, whose `rand_state` it advances.
#[inline]
pub fn erts_sched_local_random(additional_seed: u64) -> u32 {
    crate::raw::emulator::erts_sched_local_random(additional_seed)
}

/// Generate a random number from the atomic state for threads without scheduler data.
pub fn erts_sched_local_random_no_scheduler(additional_seed: u64) -> u32 {
    let state = NOSCHED_RANDOM_STATE.fetch_add(1, Ordering::Relaxed);
    erts_sched_local_random_hash_64_to_32_shift(state.wrapping_add(additional_seed))
}

/// Hash the scheduler state or a quicksort pivot seed.
// Port of erts/emulator/beam/erl_process.h (erts_sched_local_random_hash_64_to_32_shift), OTP-29.1.1.
#[inline]
pub fn erts_sched_local_random_hash_64_to_32_shift(mut key: u64) -> u32 {
    key = (!key).wrapping_add(key << 18);
    key ^= key >> 31;
    key = key.wrapping_add(key << 2).wrapping_add(key << 4);
    key ^= key >> 11;
    key = key.wrapping_add(key << 6);
    key ^= key >> 22;
    key as u32
}
