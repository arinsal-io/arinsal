//! Scheduler-owned auxiliary work and delayed scheduler wakeups.
// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData) and erl_process.c
// (schedule_aux_work_wakeup, handle_delayed_aux_work_wakeup), OTP-29.1.1.

use crate::CONTEXT_REDS_SYS;
use crate::ssi::{self, ErtsSchedulerSleepInfo};
use arinsal_thr_progress as thr_progress;
use std::cell::{Cell, RefCell, UnsafeCell};

/// A scheduler has work in its delayed wakeup queue.
pub const ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP: u32 = 1 << 0;
/// The owning thread has allocator delayed deallocations to handle.
pub const ERTS_SSI_AUX_WORK_DD: u32 = 1 << 1;
/// `ERTS_DELAYED_WAKEUP_INFINITY`: no delayed wakeup is pending.
pub const ERTS_DELAYED_WAKEUP_INFINITY: u64 = u64::MAX;
/// `ERTS_DELAYED_WAKEUP_REDUCTIONS`: reductions a delayed wakeup may wait.
pub const ERTS_DELAYED_WAKEUP_REDUCTIONS: u64 = (CONTEXT_REDS_SYS / 2) as u64;
/// Beyond erts (docs/runtime/batched-aux-work.md): reductions a scheduler with processes to run
/// may leave batched work alone, one time slice.
pub const ERTS_AUX_WORK_BATCH_REDUCTIONS: u64 = CONTEXT_REDS_SYS as u64;

/// Per-thread auxiliary state, stored on the scheduler or owned by the auxiliary thread.
pub struct ErtsAuxWorkData {
    /// Auxiliary work thread ID.
    pub sched_id: usize,
    /// `awdp->alloc_data`: this thread's allocator registration.
    pub alloc_data: crate::erl_alloc::ErtsThrAllocData,
    /// `awdp->esdp`, as far as code below the emulator crate reads it:
    /// `&esdp->thr_progress_data` of the owning scheduler, `None` on an auxiliary thread
    /// (`awdp->esdp == NULL`). Set by `init_aux_work_data` once the scheduler data is in place.
    esdp_thr_progress_data: Cell<Option<&'static thr_progress::ErtsThrPrgrData>>,
    /// Sleep info of this auxiliary work thread.
    pub ssi: &'static ErtsSchedulerSleepInfo,
    /// `awdp->delayed_wakeup`.
    pub delayed_wakeup: DelayedAuxWorkWakeup,
    /// Beyond erts: reduction count from which a scheduler with processes to run handles
    /// batched work again.
    pub batch_next: Cell<u64>,
    later: UnsafeCell<thr_progress::AuxWorkLater>,
    /// Thread progress required to handle delayed deallocation.
    pub dd_thr_prgr: Cell<Option<u64>>,
    /// Thread progress required to handle canceled timers.
    pub cncld_tmrs_thr_prgr: Cell<Option<u64>>,
    /// Thread progress required to clean up miscellaneous work.
    pub misc_thr_prgr: Cell<Option<u64>>,
    /// Thread progress required to clean up completed async work.
    pub async_ready_thr_prgr: Cell<Option<u64>>,
    /// `awdp->async_ready.queue`: this normal scheduler's async ready queue
    /// (`erts_get_async_ready_queue`), null on other threads.
    pub async_ready_queue: Cell<*mut std::ffi::c_void>,
    /// Work flags that must finish and the callback they release.
    pub debug_wait_completed: RefCell<DebugWaitCompleted>,
}

/// One `awdp->delayed_wakeup.job[]` entry.
#[derive(Clone, Copy)]
pub struct DelayedAuxWorkWakeupJob {
    /// Target scheduler (sleep info index).
    pub sched: i32,
    /// Aux-work bits to set on it.
    pub aux_work: u32,
}

/// `awdp->delayed_wakeup`.
// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData.delayed_wakeup), OTP-29.1.1.
pub struct DelayedAuxWorkWakeup {
    /// Reduction count at which the queued wakeups are delivered.
    pub next: Cell<u64>,
    /// Job index per target scheduler, -1 when none.
    pub sched2jix: Box<[Cell<i32>]>,
    /// Last used job index.
    pub jix: Cell<i32>,
    /// Queued wakeups.
    pub job: Box<[Cell<DelayedAuxWorkWakeupJob>]>,
}

/// `awdp->debug.wait_completed` in erl_process.h.
pub struct DebugWaitCompleted {
    /// Pending auxiliary work bits.
    pub flags: u32,
    /// Called when the pending work is complete.
    pub callback: Option<fn(*mut ())>,
    /// Argument passed to the callback.
    pub arg: *mut (),
}

impl Default for DebugWaitCompleted {
    fn default() -> Self {
        Self {
            flags: 0,
            callback: None,
            arg: std::ptr::null_mut(),
        }
    }
}

impl ErtsAuxWorkData {
    /// Allocate the delayed-wakeup slots during scheduler initialization.
    pub fn new(
        sched_id: usize,
        ssi: &'static ErtsSchedulerSleepInfo,
        wakeup_threads: usize,
    ) -> Self {
        Self {
            sched_id,
            alloc_data: crate::erl_alloc::ErtsThrAllocData::new(),
            esdp_thr_progress_data: Cell::new(None),
            ssi,
            delayed_wakeup: DelayedAuxWorkWakeup {
                next: Cell::new(ERTS_DELAYED_WAKEUP_INFINITY),
                job: vec![
                    Cell::new(DelayedAuxWorkWakeupJob {
                        sched: 0,
                        aux_work: 0
                    });
                    wakeup_threads
                ]
                .into_boxed_slice(),
                sched2jix: vec![Cell::new(-1); wakeup_threads].into_boxed_slice(),
                jix: Cell::new(-1),
            },
            batch_next: Cell::new(0),
            later: UnsafeCell::new(thr_progress::AuxWorkLater::new()),
            dd_thr_prgr: Cell::new(None),
            cncld_tmrs_thr_prgr: Cell::new(None),
            misc_thr_prgr: Cell::new(None),
            async_ready_thr_prgr: Cell::new(None),
            async_ready_queue: Cell::new(std::ptr::null_mut()),
            debug_wait_completed: RefCell::new(DebugWaitCompleted::default()),
        }
    }

    /// `awdp->esdp = esdp` of `init_aux_work_data`: `tpd` is `&esdp->thr_progress_data`.
    // Port of erts/emulator/beam/erl_process.c:5935 (init_aux_work_data), OTP-29.1.1.
    pub fn set_esdp(&self, tpd: &'static thr_progress::ErtsThrPrgrData) {
        self.esdp_thr_progress_data.set(Some(tpd));
    }

    /// `erts_thr_prgr_data(awdp->esdp)`: the owning scheduler's embedded tpd, or the
    /// auxiliary thread's from the key.
    // Port of erts/emulator/beam/erl_thr_progress.h:171 (erts_thr_prgr_data), OTP-29.1.1.
    #[inline]
    pub fn erts_thr_prgr_data(&self) -> &'static thr_progress::ErtsThrPrgrData {
        match self.esdp_thr_progress_data.get() {
            Some(tpd) => tpd,
            None => thr_progress::erts_thr_progress_data().expect("aux work on a managed thread"),
        }
    }

    /// The thread-progress and later operations owned by this auxiliary thread.
    pub fn later_cell(&self) -> &UnsafeCell<thr_progress::AuxWorkLater> {
        &self.later
    }

    /// Append a later-op node and notify the scheduler before it sleeps again; returns
    /// `later` for the caller's wakeup.
    // Port of erts/emulator/beam/erl_process.c:2324-2347 (enqueue_later_op), OTP-29.1.1.
    pub fn enqueue_later_op(
        &self,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: *mut thr_progress::ErtsThrPrgrLaterOp,
    ) -> u64 {
        let ssi = self.ssi;
        // A nested schedule from `lop->func` must poke when it sets the flag. The poke leaves
        // ERTS_SSI_FLG_WAITING set so scheduler_wait handles the later op before it resumes waiting.
        thr_progress::enqueue_later_op(
            thr_progress::raw::aux_work_later_mut(self.later_cell()),
            self.erts_thr_prgr_data(),
            || {
                ssi::set_aux_work_flags_wakeup_nob(
                    ssi,
                    thr_progress::SSI_AUX_WORK_THR_PRGR_LATER_OP,
                )
            },
            later_func,
            later_data,
            lop,
        )
    }

    /// `haw_thr_prgr_wakeup(awdp, val)`.
    // Port of erts/emulator/beam/erl_process.c:1665 (haw_thr_prgr_wakeup), OTP-29.1.1.
    pub fn haw_thr_prgr_wakeup(&self, val: u64) {
        thr_progress::haw_thr_prgr_wakeup(
            self.erts_thr_prgr_data(),
            thr_progress::raw::aux_work_later_mut(self.later_cell()),
            val,
        );
    }

    /// `haw_thr_prgr_soft_wakeup(awdp, val)`.
    // Port of erts/emulator/beam/erl_process.c:1677 (haw_thr_prgr_soft_wakeup), OTP-29.1.1.
    pub fn haw_thr_prgr_soft_wakeup(&self, val: u64) {
        thr_progress::haw_thr_prgr_soft_wakeup(
            thr_progress::raw::aux_work_later_mut(self.later_cell()),
            self.erts_thr_prgr_data(),
            val,
        );
    }

    /// `haw_thr_prgr_later_cleanup_op_wakeup(awdp, val, size)`.
    // Port of erts/emulator/beam/erl_process.c:1687 (haw_thr_prgr_later_cleanup_op_wakeup),
    // OTP-29.1.1.
    pub fn haw_thr_prgr_later_cleanup_op_wakeup(&self, val: u64, size: usize) {
        thr_progress::haw_thr_prgr_later_cleanup_op_wakeup(
            self.erts_thr_prgr_data(),
            thr_progress::raw::aux_work_later_mut(self.later_cell()),
            val,
            size,
        );
    }
}

/// Notify the owner of an allocator instance that its delayed-deallocation queue has work.
// Port of erts/emulator/beam/erl_process.c:2079 (erts_alloc_notify_delayed_dealloc), OTP-29.1.1:
// defined in the emulator next to `ErtsSchedulerData`.
#[inline]
pub fn erts_alloc_notify_delayed_dealloc(ix: usize) {
    crate::raw::emulator::erts_alloc_notify_delayed_dealloc(ix);
}

/// Ensure the allocator owner handles its pending carrier deallocations.
// Port of erts/emulator/beam/erl_process.c:2092 (erts_alloc_ensure_handle_delayed_dealloc_call),
// OTP-29.1.1: defined in the emulator next to `ErtsSchedulerData`.
#[inline]
pub fn erts_alloc_ensure_handle_delayed_dealloc_call(ix: usize) {
    crate::raw::emulator::erts_alloc_ensure_handle_delayed_dealloc_call(ix);
}
