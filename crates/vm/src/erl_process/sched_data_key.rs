//! The scheduler data of the calling thread (`erts_get_scheduler_data()`).
//!
//! erts keeps a pointer to each scheduler thread's `ErtsSchedulerData` in thread-specific
//! data under `sched_data_key`; code that has no `esdp` at hand reads it from there, and gets
//! NULL on a thread that is not a scheduler.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data: erts_tsd_get(
// erts_sched_data_key)) and erl_process.c (sched_thread_func / sched_dirty_*_thread_func:
// erts_tsd_set(erts_sched_data_key, esdp)), OTP-29.1.1.

mod raw;

pub use arinsal_erts_process::erts_get_scheduler_id;
pub use raw::{ProcSchedData, SchedDataAddr};
pub(crate) use raw::{
    erts_dirty_cpu_scheduler_ix, erts_dirty_cpu_schedulers, erts_dirty_io_scheduler_ix,
    erts_dirty_io_schedulers, erts_init_scheduler_data, erts_normal_schedulers, erts_scheduler_ix,
};

use crate::ErtsSchedulerData;

/// The binding of one scheduler thread's data to the thread; dropping it clears the key, as
/// a scheduler thread's data is torn down with the thread.
pub(crate) struct SchedDataKey(raw::Previous);

impl SchedDataKey {
    /// `erts_tsd_set(erts_sched_data_key, esdp)`: `esdp` stays bound until the returned
    /// guard drops; the caller keeps `esdp` in place and reaches it only through shared
    /// references for that time.
    pub(crate) fn set(esdp: &ErtsSchedulerData) -> Self {
        Self(raw::set(esdp))
    }
}

impl Drop for SchedDataKey {
    fn drop(&mut self) {
        raw::restore(&self.0);
    }
}

/// `erts_get_scheduler_data()`: runs `f` on the calling scheduler thread's data, or returns
/// `None` on a thread that is not a scheduler of a `T` runtime (erts: NULL).
#[inline]
pub fn erts_get_scheduler_data<R>(f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R) -> Option<R> {
    raw::with(|esdp| esdp.map(f))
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
