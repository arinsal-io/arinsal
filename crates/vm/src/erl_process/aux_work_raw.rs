#![allow(unsafe_code)]

//! Permanent auxiliary thread data.
// Port of erts/emulator/beam/erl_process.c (aligned_aux_work_data, aux_thread,
// setup_thr_debug_wait_completed), OTP-29.1.1.

use super::{ErtsAuxWorkData, ErtsSchedulerSleepInfo};
use std::sync::OnceLock;

#[repr(align(64))]
struct AlignedAuxWorkData(ErtsAuxWorkData);

// SAFETY: the array is initialized before auxiliary threads start. After that only the
// auxiliary thread registered for an entry's allocator instance can access the entry.
unsafe impl Sync for AlignedAuxWorkData {}

static ALIGNED_AUX_WORK_DATA: OnceLock<&'static [AlignedAuxWorkData]> = OnceLock::new();

/// Allocate the standard and dirty allocator auxiliary thread data before starting threads.
pub(super) fn init(schedulers: usize, sleep_info: &'static [ErtsSchedulerSleepInfo]) {
    let data = std::iter::once(0)
        .chain(schedulers + 1..sleep_info.len())
        .map(|tid| AlignedAuxWorkData(ErtsAuxWorkData::new(tid, &sleep_info[tid], 0)))
        .collect();
    assert!(
        ALIGNED_AUX_WORK_DATA.set(Box::leak(data)).is_ok(),
        "auxiliary thread data is initialized once per OS process"
    );
}

/// Resolve the auxiliary owner's data from its allocator registration. The two callers are the
/// registered auxiliary thread's loop and its misc aux work callback.
pub(super) fn current_aux_work_data(schedulers: usize) -> &'static ErtsAuxWorkData {
    let data = ALIGNED_AUX_WORK_DATA
        .get()
        .expect("auxiliary thread data is initialized");
    let tid = arinsal_alloc::thread_alloc_ix();
    let index = if tid == 0 { 0 } else { tid - schedulers };
    &data[index].0
}
