#![allow(unsafe_code)]

//! Permanent auxiliary thread data.
// Port of erts/emulator/beam/erl_process.c (aligned_aux_work_data, aux_thread,
// setup_thr_debug_wait_completed), OTP-29.1.1.

use super::{ErtsAuxWorkData, ErtsSchedulerSleepInfo};
use std::sync::OnceLock;

#[repr(align(64))]
pub(super) struct AlignedAuxWorkData {
    pub(super) data: ErtsAuxWorkData,
    /// `awdp->alloc_data`: per-thread delayed-dealloc allocator table.
    // Port of erts/emulator/beam/erl_process.h:566 (`ErtsAuxWorkData.alloc_data`), OTP-29.1.1:
    // stored beside `ErtsAuxWorkData` because `arinsal_erts_process` sits below `arinsal_alloc`.
    pub(super) alloc_data: arinsal_alloc::ErtsThrAllocData,
    /// `awdp->yield.alcu_blockscan`: per-thread yielding allocator blockscan queue.
    // Port of erts/emulator/beam/erl_process.h:600 (`ErtsAuxWorkData.yield.alcu_blockscan`),
    // OTP-29.1.1.
    pub(super) alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData,
}

// SAFETY: the array is initialized before auxiliary threads start. After that only the
// auxiliary thread registered for an entry's allocator instance can access the entry.
unsafe impl Sync for AlignedAuxWorkData {}

static ALIGNED_AUX_WORK_DATA: OnceLock<&'static [AlignedAuxWorkData]> = OnceLock::new();

/// Allocate the standard and dirty allocator auxiliary thread data before starting threads.
pub(super) fn init(schedulers: usize, sleep_info: &'static [ErtsSchedulerSleepInfo]) {
    let data = std::iter::once(0)
        .chain(schedulers + 1..sleep_info.len())
        .map(|tid| AlignedAuxWorkData {
            data: ErtsAuxWorkData::new(tid, &sleep_info[tid], 0),
            alloc_data: arinsal_alloc::ErtsThrAllocData::new(),
            alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData::new(),
        })
        .collect();
    assert!(
        ALIGNED_AUX_WORK_DATA.set(Box::leak(data)).is_ok(),
        "auxiliary thread data is initialized once per OS process"
    );
}

/// Resolve an auxiliary thread's permanent data by its allocator instance index `tid`.
// Port of erts/emulator/beam/erl_process.c:3180-3181 (`aligned_aux_work_data[id - 1]`),
// OTP-29.1.1.
pub(super) fn aux_work_data_for_tid(tid: usize, schedulers: usize) -> &'static AlignedAuxWorkData {
    let data = ALIGNED_AUX_WORK_DATA
        .get()
        .expect("auxiliary thread data is initialized");
    let index = if tid == 0 { 0 } else { tid - schedulers };
    &data[index]
}

/// Resolve the auxiliary owner's data from its allocator registration.
pub(super) fn current_aux_work_data(schedulers: usize) -> &'static ErtsAuxWorkData {
    &aux_work_data_for_tid(arinsal_alloc::thread_alloc_ix(), schedulers).data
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

/// The `aux_work_tmo->timer` callback (`aux_work_timeout(vesdp)`).
// Port of erts/emulator/beam/erl_process.c (aux_work_timeout), OTP-29.1.1.
pub(super) fn aux_work_timeout(arg: *mut ()) {
    // SAFETY: start_aux_work_timer stored the scheduler's permanent `ErtsSchedulerData` in
    // `arg`; the callback runs on that scheduler's wheel.
    let esdp = unsafe { &*arg.cast::<super::ErtsSchedulerData>() };
    super::aux_work_timeout(esdp);
}
