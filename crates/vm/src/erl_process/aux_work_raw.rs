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

// Port of erts/emulator/beam/erl_process.c (handle_misc_aux_work), OTP-29.1.1.
pub(super) fn handle_misc_aux_work(data: &ErtsAuxWorkData) -> (super::CleanState, u64) {
    // SAFETY: handle_aux_work runs on the sole owner of its ErtsAuxWorkData and queue.
    unsafe { super::misc_aux_work::handle_misc_aux_work(data) }
}

// Port of erts/emulator/beam/erl_process.c (handle_misc_aux_work_thr_prgr), OTP-29.1.1.
pub(super) fn misc_aux_work_clean(data: &ErtsAuxWorkData) -> (super::CleanState, u64) {
    // SAFETY: the owner that drains the queue also handles its deferred cleanup.
    unsafe { super::misc_aux_work::misc_aux_work_clean(data.sched_id) }
}
