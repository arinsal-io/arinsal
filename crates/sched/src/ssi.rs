//! The scheduler sleep info: the flags word a sleeping scheduler publishes and the thread
//! event it sleeps on, and the operations that sleep and wake through them.
// Port of erts/emulator/beam/erl_process.h:266-282 (ERTS_SSI_FLG_*, ErtsSchedulerSleepInfo)
// and erl_process.c:3029-3165, 3675-3700 (sched_prep_spin_wait, sched_prep_cont_spin_wait,
// sched_spin_wait, sched_set_sleeptype, thr_prgr_wakeup/prep_wait/wait/fin_wait,
// ssi_flags_set_wake, ssi_wake), erl_process.h:3020 (erts_sched_poke) and erl_process.c
// (erts_sched_finish_poke), OTP-29.1.1.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::thr_progress::ThreadEvent;
use arinsal_thr_progress::ManagedThreadCallbacks;

pub(crate) const ERTS_SSI_FLG_SLEEPING: u32 = 1 << 0;
pub(crate) const ERTS_SSI_FLG_POLL_SLEEPING: u32 = 1 << 1;
pub(crate) const ERTS_SSI_FLG_TSE_SLEEPING: u32 = 1 << 2;
pub(crate) const ERTS_SSI_FLG_WAITING: u32 = 1 << 3;
pub(crate) const ERTS_SSI_FLG_SUSPENDED: u32 = 1 << 4;
pub(crate) const ERTS_SSI_FLG_MSB_EXEC: u32 = 1 << 5;
const ERTS_SSI_FLGS_SLEEP_TYPE: u32 = ERTS_SSI_FLG_TSE_SLEEPING | ERTS_SSI_FLG_POLL_SLEEPING;
const ERTS_SSI_FLGS_SLEEP: u32 = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLGS_SLEEP_TYPE;

/// `ERTS_SCHED_SPIN_UNTIL_YIELD`.
const ERTS_SCHED_SPIN_UNTIL_YIELD: i32 = 100;

/// The per-scheduler sleep state that also owns the ERTS aux-work word.
// Port of erts/emulator/beam/erl_process.h:362 (ErtsSchedulerSleepInfo), OTP-29.1.1.
#[repr(align(64))]
pub(crate) struct ErtsSchedulerSleepInfo {
    pub(crate) flags: AtomicU32,
    /// `ssi->event`: the erts_tse the scheduler sleeps on.
    pub(crate) event: ThreadEvent,
    pub(crate) aux_work: AtomicU32,
    /// `erts_check_io_interrupt(ssi->psi, 1)`: interrupt the pollset this thread poll-sleeps
    /// in (the scheduler pollset for a normal scheduler, the fallback pollset for the standard
    /// aux thread; never called for a thread that only TSE-sleeps).
    psi: fn(),
}

impl ErtsSchedulerSleepInfo {
    pub(crate) fn new(flags: u32, psi: fn()) -> Self {
        Self {
            flags: AtomicU32::new(flags),
            // Port of `ethr_event_init` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
            event: ThreadEvent::new(),
            aux_work: AtomicU32::new(0),
            psi,
        }
    }

    /// `erts_check_io_interrupt(ssi->psi, 1)`.
    pub(crate) fn erts_check_io_interrupt(&self) {
        (self.psi)()
    }
}

// Port of erl_process.c:3121-3160 (thr_prgr_wakeup, thr_prgr_prep_wait,
// thr_prgr_wait, thr_prgr_fin_wait), OTP-29.1.1.
impl ManagedThreadCallbacks for ErtsSchedulerSleepInfo {
    fn wakeup(&self) {
        erts_sched_poke(self, || self.erts_check_io_interrupt());
    }

    fn prepare_wait(&self) {
        thr_prgr_prep_wait(self);
    }

    fn wait(&self) {
        thr_prgr_wait(self);
    }

    fn finalize_wait(&self) {
        thr_prgr_fin_wait(self);
    }
}

/// `aligned_sched_sleep_info`: the standard aux thread, normal schedulers, then extra aux
/// threads. An aux-work TID is the array index (OTP uses `ERTS_SCHED_SLEEP_INFO_IX(tid - 1)`).
static ALIGNED_SCHED_SLEEP_INFO: OnceLock<Box<[Arc<ErtsSchedulerSleepInfo>]>> = OnceLock::new();

// Port of erts/emulator/beam/erl_process.c:6225 (erts_init_scheduling), OTP-29.1.1.
pub(crate) fn init_sched_sleep_info(
    schedulers: usize,
    dirty_allocators: usize,
) -> &'static [Arc<ErtsSchedulerSleepInfo>] {
    let aux = Arc::new(ErtsSchedulerSleepInfo::new(0, crate::aux_poll_interrupt));
    let normal = (0..schedulers)
        .map(|_| Arc::new(ErtsSchedulerSleepInfo::new(0, crate::sched_poll_interrupt)));
    let extra = (0..dirty_allocators).map(|_| Arc::new(ErtsSchedulerSleepInfo::new(0, || {})));
    let entries = std::iter::once(aux).chain(normal).chain(extra).collect();
    assert!(
        ALIGNED_SCHED_SLEEP_INFO.set(entries).is_ok(),
        "scheduler sleep info is initialized once per OS process, as in erts"
    );
    aligned_sched_sleep_info()
}

pub(crate) fn aligned_sched_sleep_info() -> &'static [Arc<ErtsSchedulerSleepInfo>] {
    ALIGNED_SCHED_SLEEP_INFO.get().map_or(&[], Box::as_ref)
}

// Port of erts/emulator/beam/erl_process.c:1604 (set_aux_work_flags_wakeup_nob), OTP-29.1.1.
#[inline]
pub(crate) fn set_aux_work_flags_wakeup_nob(ssi: &ErtsSchedulerSleepInfo, flags: u32) {
    if ssi.aux_work.load(Ordering::Relaxed) & flags != flags
        && ssi.aux_work.fetch_or(flags, Ordering::Relaxed) & flags != flags
    {
        erts_sched_poke(ssi, || ssi.erts_check_io_interrupt());
    }
}

// Port of erts/emulator/beam/erl_process.c:1623 (set_aux_work_flags_wakeup_relb), OTP-29.1.1.
#[inline]
pub(crate) fn set_aux_work_flags_wakeup_relb(ssi: &ErtsSchedulerSleepInfo, flags: u32) {
    if ssi.aux_work.fetch_or(flags, Ordering::Release) & flags != flags {
        erts_sched_poke(ssi, || ssi.erts_check_io_interrupt());
    }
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
pub(crate) fn sched_prep_spin_wait(ssi: &ErtsSchedulerSleepInfo) -> u32 {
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
pub(crate) fn sched_prep_cont_spin_wait(ssi: &ErtsSchedulerSleepInfo) -> u32 {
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
pub(crate) fn sched_spin_wait(ssi: &ErtsSchedulerSleepInfo, spincount: u32) -> u32 {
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
/// For a TSE sleep the event is reset first; for a poll sleep `reset_poll` clears a stale
/// pollset interrupt (`erts_check_io_interrupt(ssi->psi, 0)`).
pub(crate) fn sched_set_sleeptype(
    ssi: &ErtsSchedulerSleepInfo,
    sleep_type: u32,
    reset_poll: impl FnOnce(),
) -> u32 {
    let mut nflgs = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING | sleep_type;
    let mut xflgs = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING;
    if sleep_type == ERTS_SSI_FLG_TSE_SLEEPING {
        ssi.event.reset();
    } else {
        debug_assert_eq!(sleep_type, ERTS_SSI_FLG_POLL_SLEEPING);
        reset_poll();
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
pub(crate) fn sched_wait_clear(ssi: &ErtsSchedulerSleepInfo, flgs: u32) {
    if flgs & !(ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC) != 0 {
        ssi.flags.fetch_and(
            ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC,
            Ordering::SeqCst,
        );
    }
}

/// `erts_tse_twait(ssi->event, timeout)` repeated while it returns EINTR, as `scheduler_wait`
/// does: returns when the event is set or `deadline` passes. The event checks a pending set
/// before treating a zero timeout as expired, as `wait__` does.
// Port of erts/emulator/beam/erl_process.c (scheduler_wait) and
// erts/lib_src/pthread/ethr_event.c (wait__), OTP-29.1.1.
pub(crate) fn tse_twait_until(ssi: &ErtsSchedulerSleepInfo, deadline: Instant) {
    #[cfg(target_os = "macos")]
    {
        loop {
            let timeout = deadline.saturating_duration_since(Instant::now());
            if ssi.event.twait(timeout) {
                return;
            }
            if Instant::now() >= deadline {
                return;
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            if ssi
                .event
                .twait((deadline - now).max(Duration::from_micros(1)))
            {
                return;
            }
        }
    }
}

const ERTS_SSI_FLGS_SUSPENDED_WAIT: u32 =
    ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING | ERTS_SSI_FLG_SUSPENDED;

/// `ERTS_SCHED_SUSPEND_SLEEP_SPINCOUNT`.
const ERTS_SCHED_SUSPEND_SLEEP_SPINCOUNT: u32 = 0;

/// `sched_prep_spin_suspended`: publish SLEEPING|WAITING|SUSPENDED while SUSPENDED stays set;
/// returns the flags seen when the scheduler is no longer suspended.
// Port of erts/emulator/beam/erl_process.c:7366 (sched_prep_spin_suspended), OTP-29.1.1.
pub(crate) fn sched_prep_spin_suspended(ssi: &ErtsSchedulerSleepInfo, xpct: u32) -> u32 {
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
    ssi.event.reset();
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
/// flags. A dirty scheduler (`normal_sched == 0`) passes no deadline and waits without a
/// timeout; a normal one waits until its next timer at most.
// Port of erts/emulator/beam/erl_process.c:7742 (suspend_scheduler_sleep), OTP-29.1.1.
pub(crate) fn suspend_scheduler_sleep(ssi: &ErtsSchedulerSleepInfo, timeout_time: Option<Instant>) {
    let flgs = sched_spin_suspended(ssi, ERTS_SCHED_SUSPEND_SLEEP_SPINCOUNT);
    if flgs == ERTS_SSI_FLGS_SUSPENDED_WAIT {
        let flgs = sched_set_suspended_sleeptype(ssi);
        if flgs == ERTS_SSI_FLGS_SUSPENDED_WAIT | ERTS_SSI_FLG_TSE_SLEEPING {
            match timeout_time {
                None => ssi.event.wait(),
                Some(deadline) => tse_twait_until(ssi, deadline),
            }
        }
    }
}

/// `sched_resume_wake__`: clear SUSPENDED (and the sleep flags) and wake the scheduler if it
/// slept.
// Port of erts/emulator/beam/erl_process.c:7330 (sched_resume_wake__), OTP-29.1.1.
pub(crate) fn sched_resume_wake(ssi: &ErtsSchedulerSleepInfo) {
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
                erts_sched_finish_poke(ssi, oflgs, || {});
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
pub(crate) fn ssi_flags_read_bset(ssi: &ErtsSchedulerSleepInfo, mask: u32, set: u32) -> u32 {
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
fn ssi_flags_set_wake(ssi: &ErtsSchedulerSleepInfo) -> u32 {
    let mut nflgs = 0;
    let mut xflgs = ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING;
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(oflgs) => return oflgs,
            Err(oflgs) => {
                nflgs = oflgs & (ERTS_SSI_FLG_SUSPENDED | ERTS_SSI_FLG_MSB_EXEC);
                xflgs = oflgs;
            }
        }
    }
}

/// `erts_sched_finish_poke`: signal the primitive the scheduler sleeps on. `interrupt_poll`
/// is `erts_check_io_interrupt(ssi->psi, 1)`.
pub(crate) fn erts_sched_finish_poke(
    ssi: &ErtsSchedulerSleepInfo,
    flags: u32,
    interrupt_poll: impl FnOnce(),
) {
    match flags & ERTS_SSI_FLGS_SLEEP_TYPE {
        ERTS_SSI_FLG_POLL_SLEEPING => interrupt_poll(),
        // Thread progress blocking while poll sleeping: signal both.
        ERTS_SSI_FLGS_SLEEP_TYPE => {
            interrupt_poll();
            ssi.event.signal();
        }
        ERTS_SSI_FLG_TSE_SLEEPING => ssi.event.signal(),
        _ => {}
    }
}

/// `ssi_wake`.
pub(crate) fn ssi_wake(ssi: &ErtsSchedulerSleepInfo, interrupt_poll: impl FnOnce()) {
    erts_sched_finish_poke(ssi, ssi_flags_set_wake(ssi), interrupt_poll);
}

/// `erts_sched_poke`: wake the thread only if it sleeps, leaving WAITING as it is.
pub(crate) fn erts_sched_poke(ssi: &ErtsSchedulerSleepInfo, interrupt_poll: impl FnOnce()) {
    std::sync::atomic::fence(Ordering::SeqCst);
    if ssi.flags.load(Ordering::Relaxed) & ERTS_SSI_FLG_SLEEPING != 0 {
        let flags = ssi.flags.fetch_and(!ERTS_SSI_FLGS_SLEEP, Ordering::SeqCst);
        erts_sched_finish_poke(ssi, flags, interrupt_poll);
    }
}

/// `thr_prgr_prep_wait`.
pub(crate) fn thr_prgr_prep_wait(ssi: &ErtsSchedulerSleepInfo) {
    ssi.flags.fetch_or(ERTS_SSI_FLG_SLEEPING, Ordering::SeqCst);
}

/// `thr_prgr_wait`.
pub(crate) fn thr_prgr_wait(ssi: &ErtsSchedulerSleepInfo) {
    let mut xflgs = ERTS_SSI_FLG_SLEEPING;
    ssi.event.reset();
    loop {
        let nflgs = xflgs | ERTS_SSI_FLG_TSE_SLEEPING;
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => {
                ssi.event.wait();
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
}

/// `thr_prgr_fin_wait`.
pub(crate) fn thr_prgr_fin_wait(ssi: &ErtsSchedulerSleepInfo) {
    ssi.flags.fetch_and(
        !(ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_TSE_SLEEPING),
        Ordering::Relaxed,
    );
}
