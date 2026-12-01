//! Scheduler-owned auxiliary work and delayed scheduler wakeups.
// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData) and erl_process.c
// (schedule_aux_work_wakeup, handle_delayed_aux_work_wakeup), OTP-29.1.1.

use crate::ssi::{self, ErtsSchedulerSleepInfo};
use crate::{CONTEXT_REDS_SYS, ErtsSchedulerData};
use arinsal_thr_progress as thr_progress;
use std::cell::{Cell, RefCell, UnsafeCell};
use std::sync::atomic::Ordering;

/// A scheduler has work in its delayed wakeup queue.
pub const ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP: u32 = 1 << 0;
/// The owning thread has allocator delayed deallocations to handle.
pub const ERTS_SSI_AUX_WORK_DD: u32 = 1 << 1;
const ERTS_DELAYED_WAKEUP_INFINITY: u64 = u64::MAX;
const ERTS_DELAYED_WAKEUP_REDUCTIONS: u64 = (CONTEXT_REDS_SYS / 2) as u64;

/// Per-thread auxiliary state, stored on the scheduler or owned by the auxiliary thread.
pub struct ErtsAuxWorkData {
    /// Auxiliary work thread ID.
    pub sched_id: usize,
    /// Sleep info of this auxiliary work thread.
    pub ssi: &'static ErtsSchedulerSleepInfo,
    delayed_wakeup: DelayedAuxWorkWakeup,
    later: UnsafeCell<thr_progress::AuxWorkLater>,
    /// Thread progress required to handle delayed deallocation.
    pub dd_thr_prgr: Cell<Option<u64>>,
    /// Thread progress required to handle canceled timers.
    pub cncld_tmrs_thr_prgr: Cell<Option<u64>>,
    /// Thread progress required to clean up miscellaneous work.
    pub misc_thr_prgr: Cell<Option<u64>>,
    /// Thread progress required to clean up completed async work.
    pub async_ready_thr_prgr: Cell<Option<u64>>,
    /// Work flags that must finish and the callback they release.
    pub debug_wait_completed: RefCell<DebugWaitCompleted>,
}

#[derive(Clone, Copy)]
struct DelayedAuxWorkWakeupJob {
    sched: i32,
    aux_work: u32,
}

struct DelayedAuxWorkWakeup {
    next: Cell<u64>,
    sched2jix: Box<[Cell<i32>]>,
    jix: Cell<i32>,
    job: Box<[Cell<DelayedAuxWorkWakeupJob>]>,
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
            later: UnsafeCell::new(thr_progress::AuxWorkLater::new()),
            dd_thr_prgr: Cell::new(None),
            cncld_tmrs_thr_prgr: Cell::new(None),
            misc_thr_prgr: Cell::new(None),
            async_ready_thr_prgr: Cell::new(None),
            debug_wait_completed: RefCell::new(DebugWaitCompleted::default()),
        }
    }

    /// The thread-progress and later operations owned by this auxiliary thread.
    pub fn later_cell(&self) -> &UnsafeCell<thr_progress::AuxWorkLater> {
        &self.later
    }

    /// Append a later-op node and notify the scheduler before it sleeps again.
    // Port of erts/emulator/beam/erl_process.c:2324-2347 (enqueue_later_op), OTP-29.1.1.
    pub fn enqueue_later_op(&self, args: thr_progress::raw::LaterOpArgs) {
        let ssi = self.ssi;
        // A nested schedule from `lop->func` must poke when it sets the flag. The poke leaves
        // ERTS_SSI_FLG_WAITING set so scheduler_wait handles the later op before it resumes waiting.
        thr_progress::enqueue_later_op_args(
            thr_progress::raw::aux_work_later_mut(self.later_cell()),
            || {
                ssi::set_aux_work_flags_wakeup_nob(
                    ssi,
                    thr_progress::SSI_AUX_WORK_THR_PRGR_LATER_OP,
                )
            },
            args,
        );
    }
}

impl ErtsSchedulerData {
    /// Coalesce aux-work bits by target scheduler until this scheduler reaches the next
    /// wakeup deadline or waits for work.
    // Port of erts/emulator/beam/erl_process.c:1767 (schedule_aux_work_wakeup), OTP-29.1.1.
    pub fn schedule_aux_work_wakeup(&self, sched: usize, aux_work: u32) {
        let delayed = &self.aux_work_data.delayed_wakeup;
        let jix = delayed.sched2jix[sched].get();
        if jix >= 0 {
            let job = &delayed.job[jix as usize];
            let mut entry = job.get();
            debug_assert_eq!(entry.sched as usize, sched);
            entry.aux_work |= aux_work;
            job.set(entry);
        } else {
            let jix = delayed.jix.get() + 1;
            delayed.jix.set(jix);
            delayed.sched2jix[sched].set(jix);
            delayed.job[jix as usize].set(DelayedAuxWorkWakeupJob {
                sched: sched as i32,
                aux_work,
            });
        }
        if delayed.next.get() == ERTS_DELAYED_WAKEUP_INFINITY {
            delayed.next.set(
                self.reductions
                    .load(Ordering::Relaxed)
                    .wrapping_add(ERTS_DELAYED_WAKEUP_REDUCTIONS),
            );
            ssi::set_aux_work_flags_wakeup_nob(self.ssi, ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP);
        }
    }

    /// Deliver pending aux-work bits once the reduction deadline is due or on entry to wait.
    // Port of erts/emulator/beam/erl_process.c:1738 (handle_delayed_aux_work_wakeup), OTP-29.1.1.
    pub fn handle_delayed_aux_work_wakeup(&self, aux_work: u32, waiting: bool) -> u32 {
        let delayed = &self.aux_work_data.delayed_wakeup;
        if !waiting && delayed.next.get() > self.reductions.load(Ordering::Relaxed) {
            return aux_work;
        }
        let flag = ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP;
        ssi::unset_aux_work_flags_mb(self.ssi, flag);
        let max_jix = delayed.jix.replace(-1);
        let ssi = ssi::aligned_sched_sleep_info();
        for jix in 0..=max_jix {
            let DelayedAuxWorkWakeupJob { sched, aux_work } = delayed.job[jix as usize].get();
            let sched = sched as usize;
            debug_assert_eq!(delayed.sched2jix[sched].get(), jix);
            delayed.sched2jix[sched].set(-1);
            ssi::set_aux_work_flags_wakeup_nob(&ssi[sched], aux_work);
        }
        delayed.next.set(ERTS_DELAYED_WAKEUP_INFINITY);
        aux_work & !flag
    }
}

/// Notify the owner of an allocator instance that its delayed-deallocation queue has work.
// Port of erts/emulator/beam/erl_process.c:2079 (erts_alloc_notify_delayed_dealloc), OTP-29.1.1.
#[inline]
pub fn erts_alloc_notify_delayed_dealloc(ix: usize) {
    let flags = ERTS_SSI_AUX_WORK_DD;
    match crate::with_head(|esdp| {
        if esdp.sched_type == crate::SchedulerType::Normal {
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
        crate::with_head(|esdp| esdp.sched_type.is_dirty() || ix == esdp.aux_work_data.sched_id)
            .unwrap_or(true)
    );
    ssi::set_aux_work_flags_wakeup_nob(&ssi::aligned_sched_sleep_info()[ix], ERTS_SSI_AUX_WORK_DD);
}
