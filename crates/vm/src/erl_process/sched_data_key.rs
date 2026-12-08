//! The scheduler data of the calling thread (`erts_get_scheduler_data()`).
//!
//! erts keeps a pointer to each scheduler thread's `ErtsSchedulerData` in thread-specific
//! data under `sched_data_key`; code that has no `esdp` at hand reads it from there, and gets
//! NULL on a thread that is not a scheduler.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data: erts_tsd_get(
// erts_sched_data_key)) and erl_process.c (sched_thread_func / sched_dirty_*_thread_func:
// erts_tsd_set(erts_sched_data_key, esdp)), OTP-29.1.1.

mod raw;

pub use raw::{ProcSchedData, SchedDataAddr};
pub(crate) use raw::{
    erts_dirty_cpu_scheduler_ix, erts_dirty_cpu_schedulers, erts_dirty_io_scheduler_ix,
    erts_dirty_io_schedulers, erts_init_scheduler_data, erts_normal_schedulers, erts_scheduler_ix,
};

use crate::ErtsSchedulerData;
use arinsal_erts_process::{SchedulerType, sched_random, ssi, unique};

/// The binding of one scheduler thread's data to the thread; dropping it clears the key, as
/// a scheduler thread's data is torn down with the thread.
pub(crate) struct SchedDataKey(raw::Previous);

impl SchedDataKey {
    /// `erts_tsd_set(erts_sched_data_key, esdp)`: `esdp` stays bound until the returned
    /// guard drops; the caller keeps `esdp` in place and reaches it only through shared
    /// references for that time.
    pub(crate) fn set(esdp: &'static ErtsSchedulerData) -> Self {
        Self(raw::set(esdp))
    }
}

impl Drop for SchedDataKey {
    fn drop(&mut self) {
        raw::restore(&self.0);
    }
}

/// `erts_get_scheduler_data()`: runs `f` on the calling scheduler thread's data, or returns
/// `None` on a thread that is not a scheduler (erts: NULL).
#[inline]
pub fn erts_get_scheduler_data<R>(f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R) -> Option<R> {
    raw::with(|esdp| esdp.map(f))
}

/// `erts_get_scheduler_id()`: normal scheduler number, or zero on any other thread.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_id), OTP-29.1.1.
#[inline]
pub fn erts_get_scheduler_id() -> usize {
    erts_get_scheduler_data(|esdp| {
        if esdp.sched_type == SchedulerType::Normal {
            esdp.worker.map_or(0, |worker| worker + 1)
        } else {
            0
        }
    })
    .unwrap_or(0)
}

/// Scheduler type of the calling thread (`esdp->type`), normal off-scheduler.
#[inline]
pub fn current_scheduler_type() -> SchedulerType {
    erts_get_scheduler_data(|esdp| esdp.sched_type).unwrap_or(SchedulerType::Normal)
}

/// Zero-based index of the normal scheduler running on the calling thread (`esdp->no - 1`).
// Port of erts/emulator/beam/erl_process.h (`erts_get_scheduler_data`, `erts_get_scheduler_id`),
// OTP-29.1.1.
#[inline]
pub fn current_normal_scheduler() -> Option<usize> {
    erts_get_scheduler_data(|esdp| esdp.worker).flatten()
}

/// `erts_no_schedulers` as seen from a scheduler thread.
// Port of erts/emulator/beam/erl_process.c (`erts_init_scheduling`), OTP-29.1.1.
pub fn current_normal_scheduler_count() -> Option<usize> {
    erts_get_scheduler_data(|_| unique::normal_scheduler_count() as usize)
}

/// `erts_sched_local_random(additional_seed)`: hash of the calling scheduler's advancing
/// `rand_state`, or of the shared no-scheduler state.
// Port of erts/emulator/beam/erl_process.h (erts_sched_local_random), OTP-29.1.1.
#[inline]
pub fn erts_sched_local_random(additional_seed: u64) -> u32 {
    erts_get_scheduler_data(|esdp| {
        let state = esdp.rand_state.get();
        esdp.rand_state.set(state.wrapping_add(1));
        state
    })
    .map_or_else(
        || sched_random::erts_sched_local_random_no_scheduler(additional_seed),
        |state| {
            sched_random::erts_sched_local_random_hash_64_to_32_shift(
                state.wrapping_add(additional_seed),
            )
        },
    )
}

/// Write the next ordinary-reference numbers from the current scheduler, or the global counter
/// off-scheduler, into `ref_n`.
// Port of erts/emulator/beam/erl_bif_unique.c:101-114 (`erts_make_ref_in_array`), OTP-29.1.1.
#[inline]
pub fn erts_make_ref_in_array(ref_n: &mut [u32; 3]) {
    if erts_get_scheduler_data(|esdp| esdp.ref_unique.erts_sched_make_ref_in_array(ref_n)).is_none()
    {
        unique::global_make_ref_in_array(0, ref_n);
    }
}

/// Next non-monotonic unique integer: the scheduler's `thr_id` and `unique` counter, or the
/// global counter off-scheduler.
// Port of erts/emulator/beam/erl_bif_unique.c (`unique_integer_bif`, `bld_unique_integer_term`),
// OTP-29.1.1.
#[inline]
pub fn erts_unique_integer(positive: bool) -> i128 {
    erts_get_scheduler_data(|esdp| esdp.ref_unique.bump_unique(positive))
        .unwrap_or_else(|| unique::global_unique_integer(positive))
}

/// Notify the owner of an allocator instance that its delayed-deallocation queue has work.
// Port of erts/emulator/beam/erl_process.c:2079 (erts_alloc_notify_delayed_dealloc), OTP-29.1.1.
#[inline]
pub fn erts_alloc_notify_delayed_dealloc(ix: usize) {
    let flags = arinsal_erts_process::ERTS_SSI_AUX_WORK_DD;
    match erts_get_scheduler_data(|esdp| {
        if esdp.sched_type == SchedulerType::Normal {
            esdp.schedule_aux_work_wakeup(ix, flags);
            true
        } else {
            false
        }
    }) {
        Some(true) => {}
        _ => ssi::set_aux_work_flags_wakeup_relb(&ssi::aligned_sched_sleep_info()[ix], flags),
    }
}

/// Ensure the allocator owner handles its pending carrier deallocations.
// Port of erts/emulator/beam/erl_process.c:2092 (erts_alloc_ensure_handle_delayed_dealloc_call),
// OTP-29.1.1.
#[inline]
pub fn erts_alloc_ensure_handle_delayed_dealloc_call(ix: usize) {
    debug_assert!(
        erts_get_scheduler_data(
            |esdp| esdp.sched_type.is_dirty() || ix == esdp.aux_work_data.sched_id
        )
        .unwrap_or(true)
    );
    ssi::set_aux_work_flags_wakeup_nob(
        &ssi::aligned_sched_sleep_info()[ix],
        arinsal_erts_process::ERTS_SSI_AUX_WORK_DD,
    );
}

/// `erts_get_scheduler_data()` for a caller that keeps the pointer: the permanent data of
/// the calling scheduler thread, `None` elsewhere.
#[inline]
pub(crate) fn erts_get_scheduler_data_ref() -> Option<&'static ErtsSchedulerData> {
    raw::with_static()
}

/// Bind the optional scheduler data returned by `erts_get_scheduler_data()` to a call.
#[inline]
pub(super) fn with_scheduler_data<R>(
    f: impl for<'a> FnOnce(Option<&'a ErtsSchedulerData>) -> R,
) -> R {
    raw::with(f)
}

impl Default for ProcSchedData {
    fn default() -> Self {
        Self::null()
    }
}

impl ProcSchedData {
    /// `c_p->scheduler_data != NULL`: the process is scheduled in on a normal scheduler (erts
    /// sets it for no other type), whose thread is a managed thread; code acting for `c_p`
    /// reads the process table without a thread-progress delay (`erts_proc_lookup_raw`).
    // Port of erts/emulator/beam/erl_process.c:10232 and erl_process.h:2595
    // (erts_proc_sched_data), OTP-29.1.1.
    #[inline(always)]
    pub fn on_normal_scheduler(&self) -> bool {
        self.is_set()
    }

    /// Resolve `erts_proc_sched_data(c_p)` using just the process's scheduler-data field.
    // Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data), OTP-29.1.1.
    #[inline]
    pub fn erts_proc_sched_data<R>(
        &self,
        f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R,
    ) -> Option<R> {
        raw::with_addr(raw::proc_sched_data(self), f)
    }

    /// `p->scheduler_data = esdp` when a normal scheduler selects the process to run, `NULL`
    /// at its schedule-out.
    // Port of erts/emulator/beam/erl_process.c:10232 and :9756 (erts_schedule), OTP-29.1.1.
    pub(crate) fn set_scheduler(&self, esdp: Option<&ErtsSchedulerData>) {
        debug_assert!(
            esdp.is_none() || !self.is_set(),
            "ASSERT(!p->scheduler_data)"
        );
        self.set(esdp);
    }
}

/// `erts_proc_sched_data(c_p)`: runs `f` on `c_p` and the data of the scheduler `c_p` runs
/// on, reached through `c_p->scheduler_data` on a normal scheduler and through
/// `erts_get_scheduler_data()` otherwise (a dirty scheduler, or code running on behalf of
/// another process). `None` on a thread that is no scheduler (erts asserts).
// Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data), OTP-29.1.1.
#[inline]
pub fn erts_proc_sched_data<R>(
    c_p: &mut crate::CP<'_>,
    f: impl for<'a> FnOnce(&mut crate::CP<'_>, &'a ErtsSchedulerData) -> R,
) -> Option<R> {
    let esdp = raw::proc_sched_data(c_p.process().scheduler_data());
    raw::with_addr(esdp, |esdp| f(c_p, esdp))
}

/// `erts_proc_sched_data(p)` for the `Process *` of a C caller on a normal scheduler: `f` on
/// the `p->scheduler_data` the caller read, `None` when it is null.
// Port of erts/emulator/beam/erl_process.c:9630-9640 (erts_schedule: `esdp =
// p->scheduler_data` when `p` is non-NULL), OTP-29.1.1.
#[inline]
pub fn erts_proc_sched_data_addr<R>(
    esdp: raw::SchedDataAddr,
    f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R,
) -> Option<R> {
    raw::with_addr(esdp, f)
}

/// Runs `f` on the scheduler data reached through `c_p->scheduler_data`, or through the
/// calling scheduler's data when the process has no normal scheduler pointer.
#[inline]
pub fn erts_proc_sched_data_ref<R>(
    c_p: &crate::Process,
    f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R,
) -> Option<R> {
    raw::with_addr(raw::proc_sched_data(c_p.scheduler_data()), f)
}
