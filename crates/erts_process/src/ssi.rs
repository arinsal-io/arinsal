//! The scheduler sleep info: the flags word a sleeping scheduler publishes and the thread
//! event it sleeps on, and the operations that sleep and wake through them.
// Port of erts/emulator/beam/erl_process.h:266-282 (ERTS_SSI_FLG_*, ErtsSchedulerSleepInfo)
// and erl_process.c:3029-3165, 3675-3700 (sched_prep_spin_wait, sched_prep_cont_spin_wait,
// sched_spin_wait, sched_set_sleeptype, thr_prgr_wakeup/prep_wait/wait/fin_wait,
// ssi_flags_set_wake, ssi_wake), erl_process.h:3020 (erts_sched_poke) and erl_process.c
// (erts_sched_finish_poke), OTP-29.1.1.

use std::sync::atomic::AtomicPtr;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::time::Duration;

use crate::erl_poll::ErtsPollThread;
use arinsal_thr_progress::WaitResult;
use arinsal_thr_progress::ethread::{
    ErtsTse, erts_tse_reset, erts_tse_return, erts_tse_set, erts_tse_twait, erts_tse_use,
    erts_tse_wait, tse_load, tse_store,
};

pub mod raw;

/// Scheduler has published that it may sleep.
pub const ERTS_SSI_FLG_SLEEPING: u32 = 1 << 0;
/// Scheduler is sleeping in the pollset.
pub const ERTS_SSI_FLG_POLL_SLEEPING: u32 = 1 << 1;
/// Scheduler is sleeping on its thread event.
pub const ERTS_SSI_FLG_TSE_SLEEPING: u32 = 1 << 2;
/// Scheduler is idle and waiting for work.
pub const ERTS_SSI_FLG_WAITING: u32 = 1 << 3;
/// Scheduler is suspended.
pub const ERTS_SSI_FLG_SUSPENDED: u32 = 1 << 4;
/// Scheduler executes while a multi-scheduling block is active.
pub const ERTS_SSI_FLG_MSB_EXEC: u32 = 1 << 5;
/// A scheduler has completed async driver work to handle.
pub const ERTS_SSI_AUX_WORK_ASYNC_READY: u32 = 1 << 8;
/// A scheduler has miscellaneous auxiliary work to handle.
pub const ERTS_SSI_AUX_WORK_MISC: u32 = 1 << 11;
const ERTS_SSI_FLGS_SLEEP_TYPE: u32 = ERTS_SSI_FLG_TSE_SLEEPING | ERTS_SSI_FLG_POLL_SLEEPING;
const ERTS_SSI_FLGS_SLEEP: u32 = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLGS_SLEEP_TYPE;

/// `ERTS_SCHED_SPIN_UNTIL_YIELD`.
pub const ERTS_SCHED_SPIN_UNTIL_YIELD: i32 = 100;

/// The per-scheduler sleep state that also owns the ERTS aux-work word.
// Port of erts/emulator/beam/erl_process.h:362 (ErtsSchedulerSleepInfo), OTP-29.1.1.
#[repr(align(64))]
pub struct ErtsSchedulerSleepInfo {
    /// `ssi->next` and `ssi->prev`, used by a dirty run queue's sleeper list.
    links: raw::SleepListLinks,
    /// The scheduling and sleep state.
    pub flags: AtomicU32,
    /// `ssi->event`: the erts_tse the scheduler sleeps on, fetched by the owning thread at
    /// its start (`sched_thread_func`, `aux_thread`, `sched_dirty_*_thread_func`).
    event: AtomicPtr<ErtsTse>,
    /// Pending auxiliary work bits.
    pub aux_work: AtomicU32,
    /// `erts_check_io_interrupt(ssi->psi, 1)`: interrupt the pollset this thread poll-sleeps
    /// in (the scheduler pollset for a normal scheduler, the fallback pollset for the standard
    /// aux thread; never called for a thread that only TSE-sleeps).
    psi: AtomicPtr<ErtsPollThread>,
}

impl ErtsSchedulerSleepInfo {
    /// Initialize the sleep state before the owning thread starts.
    pub fn new(flags: u32) -> Self {
        Self {
            links: raw::SleepListLinks::default(),
            flags: AtomicU32::new(flags),
            // `ssi->event = NULL; /* initialized in sched_thread_func */`.
            event: AtomicPtr::new(std::ptr::null_mut()),
            aux_work: AtomicU32::new(0),
            psi: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// `ssi->event`.
    pub fn event(&self) -> &'static ErtsTse {
        tse_load(&self.event).expect("ssi->event is set when its thread starts")
    }

    /// `ssi->event = erts_tse_fetch()` on the owning thread before it can sleep.
    pub fn set_event(&self, event: &'static ErtsTse) {
        tse_store(&self.event, Some(event));
    }

    /// `erts_check_io_interrupt(ssi->psi, 1)`.
    fn erts_check_io_interrupt(&self, set: bool) {
        if let Some(psi) = self.poll_thread() {
            psi.erts_check_io_interrupt(set);
        }
    }

    /// The poll thread record associated with this SSI, if it poll-sleeps.
    pub fn poll_thread(&self) -> Option<&'static ErtsPollThread> {
        raw::poll_thread(self)
    }

    /// Associate the concrete poll thread before this scheduler publishes poll-sleep flags.
    pub fn set_poll_thread(&self, psi: &'static ErtsPollThread) {
        self.psi
            .store(std::ptr::from_ref(psi).cast_mut(), Ordering::Release);
    }
}

pub use raw::{ErtsSchedulerSleepList, aligned_sched_sleep_info, init_sched_sleep_info};

/// `erts_no_aux_work_threads`, the number of scheduler sleep-info entries.
// Port of erts/emulator/beam/erl_process.c (`erts_init_scheduling`), OTP-29.1.1.
pub fn erts_no_aux_work_threads() -> u32 {
    aligned_sched_sleep_info().len() as u32
}

/// A finished async job was queued for normal scheduler `no` (one-based).
// Port of erts/emulator/beam/erl_process.c:1992 (erts_notify_check_async_ready_queue), OTP-29.1.1.
pub fn erts_notify_check_async_ready_queue(no: usize) {
    if let Some(ssi) = aligned_sched_sleep_info().get(no) {
        set_aux_work_flags_wakeup_nob(ssi, ERTS_SSI_AUX_WORK_ASYNC_READY);
    }
}

/// Set work and poke the scheduler, using relaxed ordering.
// Port of erts/emulator/beam/erl_process.c:1604 (set_aux_work_flags_wakeup_nob), OTP-29.1.1.
#[inline]
pub fn set_aux_work_flags_wakeup_nob(ssi: &ErtsSchedulerSleepInfo, flags: u32) {
    if ssi.aux_work.load(Ordering::Relaxed) & flags != flags
        && ssi.aux_work.fetch_or(flags, Ordering::Relaxed) & flags != flags
    {
        erts_sched_poke(ssi);
    }
}

/// Publish work and poke the scheduler, using release ordering.
// Port of erts/emulator/beam/erl_process.c:1623 (set_aux_work_flags_wakeup_relb), OTP-29.1.1.
#[inline]
pub fn set_aux_work_flags_wakeup_relb(ssi: &ErtsSchedulerSleepInfo, flags: u32) {
    if ssi.aux_work.fetch_or(flags, Ordering::Release) & flags != flags {
        erts_sched_poke(ssi);
    }
}

/// Clear the work flags before inspecting the queue or resource they protect.
// Port of erts/emulator/beam/erl_process.c (unset_aux_work_flags_mb), OTP-29.1.1.
#[inline]
pub fn unset_aux_work_flags_mb(ssi: &ErtsSchedulerSleepInfo, flags: u32) {
    #[cfg(target_arch = "aarch64")]
    {
        ssi.aux_work.fetch_and(!flags, Ordering::Release);
        fence(Ordering::SeqCst);
    }
    #[cfg(not(target_arch = "aarch64"))]
    ssi.aux_work.fetch_and(!flags, Ordering::SeqCst);
}

/// `ETHR_SPIN_BODY`: `pause` on x86, a compiler barrier on AArch64.
// Port of erts/include/internal/ethread.h:419-439 (ETHR_SPIN_BODY), OTP-29.1.1.
#[inline(always)]
fn ethr_spin_body() {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    std::hint::spin_loop();
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// `sched_prep_spin_wait`: publish SLEEPING|WAITING unless the scheduler is suspended.
pub fn sched_prep_spin_wait(ssi: &ErtsSchedulerSleepInfo) -> u32 {
    let mut xflgs = 0;
    loop {
        let nflgs = (xflgs & ERTS_SSI_FLG_MSB_EXEC) | ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING;
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return nflgs,
            Err(oflgs) => {
                if oflgs & ERTS_SSI_FLG_SUSPENDED != 0 {
                    return oflgs;
                }
                xflgs = oflgs;
            }
        }
    }
}

/// `sched_prep_cont_spin_wait`: re-publish SLEEPING after a wait that left WAITING set.
pub fn sched_prep_cont_spin_wait(ssi: &ErtsSchedulerSleepInfo) -> u32 {
    let mut nflgs = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING;
    let mut xflgs = ERTS_SSI_FLG_WAITING;
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return nflgs,
            Err(oflgs) => {
                if oflgs & ERTS_SSI_FLG_WAITING == 0 {
                    return oflgs;
                }
                xflgs = oflgs;
                nflgs |= oflgs & (ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC);
            }
        }
    }
}

/// `sched_spin_wait`: spin while SLEEPING|WAITING stays set, `spincount` rounds at most.
pub fn sched_spin_wait(ssi: &ErtsSchedulerSleepInfo, spincount: u32) -> u32 {
    let mut until_yield = ERTS_SCHED_SPIN_UNTIL_YIELD;
    let mut sc = spincount;
    loop {
        let flgs = ssi.flags.load(Ordering::Acquire);
        if flgs & (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
            != (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
        {
            return flgs;
        }
        ethr_spin_body();
        until_yield -= 1;
        if until_yield == 0 {
            until_yield = ERTS_SCHED_SPIN_UNTIL_YIELD;
            std::thread::yield_now();
        }
        // `do { } while (--sc > 0)`: a zero count still reads the flags once.
        sc = sc.saturating_sub(1);
        if sc == 0 {
            return flgs;
        }
    }
}

/// `sched_set_sleeptype`: commit to `sleep_type` (TSE or poll) unless woken meanwhile.
/// For a TSE sleep the event is taken (`erts_tse_use`; the caller returns it after the
/// sleep) and reset first. For a poll sleep the pollset clears a stale
/// pollset interrupt (`erts_check_io_interrupt(ssi->psi, 0)`).
pub fn sched_set_sleeptype(ssi: &ErtsSchedulerSleepInfo, sleep_type: u32) -> u32 {
    let mut nflgs = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING | sleep_type;
    let mut xflgs = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING;
    if sleep_type == ERTS_SSI_FLG_TSE_SLEEPING {
        erts_tse_use(ssi.event());
        erts_tse_reset(ssi.event());
    } else {
        debug_assert_eq!(sleep_type, ERTS_SSI_FLG_POLL_SLEEPING);
        ssi.erts_check_io_interrupt(false);
    }
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return nflgs,
            Err(oflgs) => {
                if oflgs & (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
                    != (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
                {
                    return oflgs;
                }
                xflgs = oflgs;
                nflgs |= oflgs & (ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC);
            }
        }
    }
}

/// The end of `scheduler_wait`: clear every flag but SUSPENDED and MSB_EXEC.
pub fn sched_wait_clear(ssi: &ErtsSchedulerSleepInfo, flgs: u32) {
    if flgs & !(ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC) != 0 {
        ssi.flags.fetch_and(
            ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC,
            Ordering::SeqCst,
        );
    }
}

/// `erts_tse_twait(ssi->event, timeout)`: timed wait on `ssi->event` for `timeout_ns`
/// nanoseconds, returning [`WaitResult::Signaled`], [`WaitResult::TimedOut`], or
/// [`WaitResult::Interrupted`] (`EINTR`).
// Port of erts/emulator/beam/erl_process.c:3602 (scheduler_wait) and
// erts/lib_src/pthread/ethr_event.c (ethr_event_twait), OTP-29.1.1.
pub fn tse_twait(ssi: &ErtsSchedulerSleepInfo, timeout_ns: u64) -> WaitResult {
    erts_tse_twait(ssi.event(), Duration::from_nanos(timeout_ns))
}

const ERTS_SSI_FLGS_SUSPENDED_WAIT: u32 =
    ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING | ERTS_SSI_FLG_SUSPENDED;

/// `ERTS_SCHED_SUSPEND_SLEEP_SPINCOUNT`.
const ERTS_SCHED_SUSPEND_SLEEP_SPINCOUNT: u32 = 0;

/// `sched_prep_spin_suspended`: publish SLEEPING|WAITING|SUSPENDED while SUSPENDED stays set;
/// returns the flags seen when the scheduler is no longer suspended.
// Port of erts/emulator/beam/erl_process.c:7366 (sched_prep_spin_suspended), OTP-29.1.1.
pub fn sched_prep_spin_suspended(ssi: &ErtsSchedulerSleepInfo, xpct: u32) -> u32 {
    let nflgs = ERTS_SSI_FLGS_SUSPENDED_WAIT;
    let mut xflgs = xpct;
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return nflgs,
            Err(oflgs) => {
                if oflgs & ERTS_SSI_FLG_SUSPENDED == 0 {
                    return oflgs;
                }
                xflgs = oflgs;
            }
        }
    }
}

/// `sched_spin_suspended`.
// Port of erts/emulator/beam/erl_process.c:7385 (sched_spin_suspended), OTP-29.1.1.
fn sched_spin_suspended(ssi: &ErtsSchedulerSleepInfo, spincount: u32) -> u32 {
    let mut until_yield = ERTS_SCHED_SPIN_UNTIL_YIELD;
    let mut sc = spincount;
    loop {
        let flgs = ssi.flags.load(Ordering::Acquire);
        if flgs & ERTS_SSI_FLGS_SUSPENDED_WAIT != ERTS_SSI_FLGS_SUSPENDED_WAIT {
            return flgs;
        }
        ethr_spin_body();
        until_yield -= 1;
        if until_yield == 0 {
            until_yield = ERTS_SCHED_SPIN_UNTIL_YIELD;
            std::thread::yield_now();
        }
        sc = sc.saturating_sub(1);
        if sc == 0 {
            return flgs;
        }
    }
}

/// `sched_set_suspended_sleeptype` with `ERTS_SSI_FLG_TSE_SLEEPING`.
// Port of erts/emulator/beam/erl_process.c:7409 (sched_set_suspended_sleeptype), OTP-29.1.1.
fn sched_set_suspended_sleeptype(ssi: &ErtsSchedulerSleepInfo) -> u32 {
    let nflgs = ERTS_SSI_FLGS_SUSPENDED_WAIT | ERTS_SSI_FLG_TSE_SLEEPING;
    let mut xflgs = ERTS_SSI_FLGS_SUSPENDED_WAIT;
    erts_tse_use(ssi.event());
    erts_tse_reset(ssi.event());
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return nflgs,
            Err(oflgs) => {
                if oflgs & ERTS_SSI_FLGS_SUSPENDED_WAIT != ERTS_SSI_FLGS_SUSPENDED_WAIT {
                    return oflgs;
                }
                xflgs = oflgs;
            }
        }
    }
}

/// `suspend_scheduler_sleep`: sleep on `ssi->event` until a wake clears the suspended wait
/// flags. A dirty scheduler (`normal_sched == 0`) passes `None` and waits without a timeout;
/// a normal one passes `Some((initial_time, timeout_time))` in native monotonic nanoseconds
/// and retries only on `EINTR` (`WaitResult::Interrupted`), recomputing `timeout` from
/// `get_time`.
// Port of erts/emulator/beam/erl_process.c:7742-7787 (suspend_scheduler_sleep), OTP-29.1.1.
pub fn suspend_scheduler_sleep(
    ssi: &ErtsSchedulerSleepInfo,
    timeout: Option<(u64, u64)>,
    mut get_time: impl FnMut() -> u64,
) {
    let flgs = sched_spin_suspended(ssi, ERTS_SCHED_SUSPEND_SLEEP_SPINCOUNT);
    if flgs == ERTS_SSI_FLGS_SUSPENDED_WAIT {
        let flgs = sched_set_suspended_sleeptype(ssi);
        if flgs == ERTS_SSI_FLGS_SUSPENDED_WAIT | ERTS_SSI_FLG_TSE_SLEEPING {
            match timeout {
                None => while erts_tse_wait(ssi.event()) == libc::EINTR {},
                Some((initial_time, timeout_time)) => {
                    let mut current_time = initial_time;
                    loop {
                        let timeout_ns = timeout_time.saturating_sub(current_time);
                        if tse_twait(ssi, timeout_ns) != WaitResult::Interrupted {
                            break;
                        }
                        current_time = get_time();
                        if current_time >= timeout_time {
                            break;
                        }
                    }
                }
            }
        }
        erts_tse_return(ssi.event());
    }
}

/// `sched_resume_wake__`: clear SUSPENDED (and the sleep flags) and wake the scheduler if it
/// slept.
// Port of erts/emulator/beam/erl_process.c:7330 (sched_resume_wake__), OTP-29.1.1.
pub fn sched_resume_wake(ssi: &ErtsSchedulerSleepInfo) {
    let mut xflgs = ERTS_SSI_FLG_SLEEPING
        | ERTS_SSI_FLG_TSE_SLEEPING
        | ERTS_SSI_FLG_WAITING
        | ERTS_SSI_FLG_SUSPENDED;
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, 0, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(oflgs) => {
                erts_sched_finish_poke(ssi, oflgs);
                return;
            }
            Err(oflgs) => {
                if oflgs & (ERTS_SSI_FLG_MSB_EXEC | ERTS_SSI_FLG_SUSPENDED) == 0 {
                    return;
                }
                xflgs = oflgs;
            }
        }
    }
}

/// `erts_atomic32_read_bset_mb(&ssi->flags, mask, set)`: replace the `mask` bits of the flags
/// with `set` in one atomic step, returning the old flags.
// Port of erts/include/internal/ethr_atomics.h (ethr_atomic32_read_bset_mb), OTP-29.1.1.
pub fn ssi_flags_read_bset(ssi: &ErtsSchedulerSleepInfo, mask: u32, set: u32) -> u32 {
    let mut oflgs = ssi.flags.load(Ordering::Relaxed);
    loop {
        match ssi.flags.compare_exchange_weak(
            oflgs,
            (oflgs & !mask) | set,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            Ok(old) => return old,
            Err(old) => oflgs = old,
        }
    }
}

/// `ssi_flags_set_wake`: reset every flag but SUSPENDED and MSB_EXEC, returning the old ones.
///
/// Beyond erts (docs/runtime/process-locks.md), which first guesses a sleeping scheduler: the
/// flags are read, so waking one that polls or runs takes one locked instruction, not two.
fn ssi_flags_set_wake(ssi: &ErtsSchedulerSleepInfo) -> u32 {
    let mut xflgs = ssi.flags.load(Ordering::Relaxed);
    loop {
        let nflgs = xflgs & (ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC);
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(oflgs) => return oflgs,
            Err(oflgs) => xflgs = oflgs,
        }
    }
}

/// `erts_sched_finish_poke`: signal the primitive the scheduler sleeps on. `interrupt_poll`
/// is `erts_check_io_interrupt(ssi->psi, 1)`.
fn erts_sched_finish_poke(ssi: &ErtsSchedulerSleepInfo, flags: u32) {
    match flags & ERTS_SSI_FLGS_SLEEP_TYPE {
        ERTS_SSI_FLG_POLL_SLEEPING => ssi.erts_check_io_interrupt(true),
        // Thread progress blocking while poll sleeping: signal both.
        ERTS_SSI_FLGS_SLEEP_TYPE => {
            ssi.erts_check_io_interrupt(true);
            erts_tse_set(ssi.event());
        }
        ERTS_SSI_FLG_TSE_SLEEPING => erts_tse_set(ssi.event()),
        _ => {}
    }
}

/// `ssi_wake`.
#[inline]
pub fn ssi_wake(ssi: &ErtsSchedulerSleepInfo) {
    erts_sched_finish_poke(ssi, ssi_flags_set_wake(ssi));
}

/// `erts_sched_poke`: wake the thread only if it sleeps, leaving WAITING as it is.
#[inline]
pub fn erts_sched_poke(ssi: &ErtsSchedulerSleepInfo) {
    fence(Ordering::SeqCst);
    if ssi.flags.load(Ordering::Relaxed) & ERTS_SSI_FLG_SLEEPING != 0 {
        let flags = ssi.flags.fetch_and(!ERTS_SSI_FLGS_SLEEP, Ordering::Relaxed);
        erts_sched_finish_poke(ssi, flags);
    }
}

/// `thr_prgr_prep_wait`.
pub(crate) fn thr_prgr_prep_wait(ssi: &ErtsSchedulerSleepInfo) {
    ssi.flags.fetch_or(ERTS_SSI_FLG_SLEEPING, Ordering::Acquire);
    // `block_thread` reads LFLG_BLOCK next: either it sees the block ended or the unblocker
    // sees this flag and wakes the thread.
    arinsal_thr_progress::mb_after_write();
}

/// `thr_prgr_wait`.
pub(crate) fn thr_prgr_wait(ssi: &ErtsSchedulerSleepInfo) {
    let mut xflgs = ERTS_SSI_FLG_SLEEPING;
    erts_tse_use(ssi.event());
    erts_tse_reset(ssi.event());
    loop {
        let nflgs = xflgs | ERTS_SSI_FLG_TSE_SLEEPING;
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::Acquire, Ordering::Acquire)
        {
            Ok(_) => {
                erts_tse_wait(ssi.event());
                break;
            }
            Err(aflgs) => {
                if aflgs & ERTS_SSI_FLG_SLEEPING == 0 {
                    break;
                }
                xflgs = aflgs;
            }
        }
    }
    erts_tse_return(ssi.event());
}

/// `thr_prgr_fin_wait`.
pub(crate) fn thr_prgr_fin_wait(ssi: &ErtsSchedulerSleepInfo) {
    ssi.flags.fetch_and(
        !(ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_TSE_SLEEPING),
        Ordering::Relaxed,
    );
}
