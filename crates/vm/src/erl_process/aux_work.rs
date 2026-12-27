// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    AsyncReadyClean, CP, DebugWaitCompleted, DirtyKind, ErtsAuxWorkData, ErtsSchedulerData,
    ErtsThrPrgrLaterOp, MsAccAction, MsAccSnapshot, MsaccState, ProcRef, Process, Scheduler,
    SchedulerType, TimerCallback, aux_work_raw, aux_work_tmo, balance, debug_wait_raw,
    dirty_run_queue, erl_time_sup, erts_break_requested, erts_check_io, erts_create_pollset_thread,
    erts_current_proc_ref, erts_dirty_cpu_schedulers, erts_dirty_io_schedulers,
    erts_get_scheduler_data, erts_msacc_init_thread, erts_no_schedulers, erts_normal_schedulers,
    erts_sched_poll_enabled, msacc_request_raw, resume_process, sched_data_key, ssi, thr_progress,
    thr_queue, timer, twheel,
};
use super::{
    ERTS_POLL_INF_TIMEOUT, ERTS_PROC_LOCK_MAIN, erts_tse_fetch, erts_tse_return, erts_tse_wait,
};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// `erts_sched_set_wake_cleanup_threshold(str)`: sets `thr_prgr_later_cleanup_op_threshold`.
// Port of erts/emulator/beam/erl_process.c:5889 (erts_sched_set_wake_cleanup_threshold),
// OTP-29.1.1.
pub(crate) fn erts_sched_set_wake_cleanup_threshold(arg: &str) -> i32 {
    use arinsal_thr_progress as tp;
    let threshold = match arg {
        "very_lazy" => tp::ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_VERY_LAZY,
        "lazy" => tp::ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_LAZY,
        "medium" => tp::ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_MEDIUM,
        "eager" => tp::ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_EAGER,
        "very_eager" => tp::ERTS_THR_PRGR_LATER_CLEANUP_OP_THRESHOLD_VERY_EAGER,
        _ => return libc::EINVAL,
    };
    tp::THR_PRGR_LATER_CLEANUP_OP_THRESHOLD.store(threshold, Ordering::Relaxed);
    0
}

/// The SSI flag positions from OTP-29.1.1, erl_process.h:299-316.
#[allow(dead_code)]
pub(crate) mod ssi_aux_work_flags {
    pub use arinsal_erts_process::ERTS_SSI_AUX_WORK_DD;
    pub use arinsal_erts_process::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP;
    pub const ERTS_SSI_AUX_WORK_DD_THR_PRGR: u32 = 1 << 2;
    // The allocator (erl_alloc_util.c) produces and consumes the fix alloc bits itself.
    pub use arinsal_alloc::instances::{
        ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC, ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM,
    };
    pub use arinsal_thr_progress::SSI_AUX_WORK_THR_PRGR_LATER_OP as ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;
    pub const ERTS_SSI_AUX_WORK_CNCLD_TMRS: u32 = 1 << 6;
    pub const ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR: u32 = 1 << 7;
    pub use arinsal_erts_process::ssi::ERTS_SSI_AUX_WORK_ASYNC_READY;
    pub const ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN: u32 = 1 << 9;
    pub const ERTS_SSI_AUX_WORK_MISC_THR_PRGR: u32 = 1 << 10;
    pub use arinsal_erts_process::aux_work_tmo::{
        ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK, ERTS_SSI_AUX_WORK_SET_TMO,
    };
    pub use arinsal_erts_process::ssi::ERTS_SSI_AUX_WORK_MISC;
    pub const ERTS_SSI_AUX_WORK_YIELD: u32 = 1 << 14;
    pub const ERTS_SSI_AUX_WORK_REAP_PORTS: u32 = 1 << 15;
    pub const ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED: u32 = 1 << 16;
    /// Beyond erts: the optimizing tier's sample ring has filled.
    pub const ERTS_SSI_AUX_WORK_TIER2: u32 = 1 << 17;
    /// Beyond erts: a look at the free blocks of the scheduler's allocator instances.
    pub use arinsal_alloc::alloc_util::ERTS_SSI_AUX_WORK_FREE_PAGES;
}

/// Wait kinds of `erts_debug:set_internal_state(wait, _)`.
// Port of erts/emulator/beam/erl_process.h:2220-2223 (ERTS_DEBUG_WAIT_COMPLETED_*), OTP-29.1.1.
pub mod debug_wait_flags {
    /// `ERTS_DEBUG_WAIT_COMPLETED_DEALLOCATIONS`.
    pub const ERTS_DEBUG_WAIT_COMPLETED_DEALLOCATIONS: u32 = 1 << 0;
    /// `ERTS_DEBUG_WAIT_COMPLETED_TIMER_CANCELLATIONS`.
    pub const ERTS_DEBUG_WAIT_COMPLETED_TIMER_CANCELLATIONS: u32 = 1 << 1;
    /// `ERTS_DEBUG_WAIT_COMPLETED_AUX_WORK`.
    pub const ERTS_DEBUG_WAIT_COMPLETED_AUX_WORK: u32 = 1 << 2;
    /// `ERTS_DEBUG_WAIT_COMPLETED_THREAD_PROGRESS`.
    pub const ERTS_DEBUG_WAIT_COMPLETED_THREAD_PROGRESS: u32 = 1 << 3;
}

// Port of erts/emulator/beam/erl_process.c:2400-2401 (debug wait globals), OTP-29.1.1.
static DEBUG_WAIT_COMPLETED_COUNT: AtomicU32 = AtomicU32::new(0);
static DEBUG_WAIT_COMPLETED_FLAGS: AtomicU32 = AtomicU32::new(0);

/// `struct debug_lop`: the later-op node and the `proc` it carries.
#[repr(C)]
pub(super) struct DebugWaitLaterOp {
    pub(super) later_op: ErtsThrPrgrLaterOp,
    pub(super) proc: *mut Process,
}

/// Run once thread progress passed every scheduler's flushed later-ops: set up the waits on all
/// aux-work threads.
// Port of erts/emulator/beam/erl_process.c:2460-2477 (later_thr_debug_wait_completed), OTP-29.1.1.
fn later_thr_debug_wait_completed(data: *mut ()) {
    if DEBUG_WAIT_COMPLETED_COUNT.fetch_sub(1, Ordering::SeqCst) == 2 {
        let threads = ssi::erts_no_aux_work_threads();
        DEBUG_WAIT_COMPLETED_COUNT.store(threads, Ordering::Relaxed);
        debug_wait_raw::schedule_setup(threads as usize, debug_wait_raw::later_op_proc(data));
    }
    debug_wait_raw::free_later_op(data);
}

/// `thr_debug_wait_completed`: the thread that brings the count to zero resumes the caller.
// Port of erts/emulator/beam/erl_process.c:2403-2410 (thr_debug_wait_completed), OTP-29.1.1.
fn thr_debug_wait_completed(vproc: *mut ()) {
    if DEBUG_WAIT_COMPLETED_COUNT.fetch_sub(1, Ordering::SeqCst) == 1 {
        let proc = debug_wait_raw::take_proc(vproc);
        resume_process(&proc);
    }
}

/// `init_thr_debug_wait_completed`, run as misc aux work on every normal scheduler.
// Port of erts/emulator/beam/erl_process.c:2479-2496, OTP-29.1.1.
pub(super) fn init_thr_debug_wait_completed(arg: *mut std::ffi::c_void) {
    let vproc = arg.cast::<()>();
    if DEBUG_WAIT_COMPLETED_FLAGS.load(Ordering::Relaxed)
        == debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_AUX_WORK
    {
        if DEBUG_WAIT_COMPLETED_COUNT.fetch_sub(1, Ordering::SeqCst) == 2 {
            DEBUG_WAIT_COMPLETED_COUNT.store(0, Ordering::Relaxed);
            let proc = debug_wait_raw::take_proc(vproc);
            resume_process(&proc);
        }
    } else {
        let lop = debug_wait_raw::alloc_later_op(arg.cast());
        erts_schedule_thr_prgr_later_op(
            later_thr_debug_wait_completed,
            lop.as_ptr().cast(),
            debug_wait_raw::later_op_node(lop),
        );
    }
}

/// `setup_thr_debug_wait_completed`, run as misc aux work on every aux-work thread.
// Port of erts/emulator/beam/erl_process.c:2412-2457, OTP-29.1.1.
pub(super) fn setup_thr_debug_wait_completed(arg: *mut std::ffi::c_void) {
    let vproc = arg.cast::<()>();
    let setup = |aux_work_data: &ErtsAuxWorkData, is_normal_scheduler: bool| {
        let tid = aux_work_data.sched_id;
        let flags = DEBUG_WAIT_COMPLETED_FLAGS.load(Ordering::Relaxed);
        let mut wait_flags = 0;
        let mut aux_work_flags = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED;
        if flags & debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_DEALLOCATIONS != 0 {
            arinsal_alloc::typed::erts_alloc_fix_alloc_shrink(tid, 0);
            wait_flags |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD
                | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
            aux_work_flags |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
        }
        if flags & debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_TIMER_CANCELLATIONS != 0 {
            wait_flags |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS
                | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
            if is_normal_scheduler {
                aux_work_flags |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
            }
        }
        ssi::set_aux_work_flags_wakeup_nob(aux_work_data.ssi, aux_work_flags);
        *aux_work_data.debug_wait_completed.borrow_mut() = DebugWaitCompleted {
            flags: wait_flags,
            callback: Some(thr_debug_wait_completed),
            arg: vproc,
        };
    };
    // A normal scheduler finds its data in `esdp`, an aux thread through its allocator index.
    if erts_get_scheduler_data(|esdp| setup(&esdp.aux_work_data, true)).is_none() {
        let workers = erts_normal_schedulers().len();
        setup(aux_work_raw::current_aux_work_data(workers), false);
    }
}

/// Port of erts/emulator/beam/erl_process.c:1604 (set_aux_work_flags_wakeup_nob),
/// OTP-29.1.1: aux work pokes the scheduler (`erts_sched_poke` clears only the sleep
/// flags), so a waiting scheduler handles it inside scheduler_wait and keeps waiting; it
/// does not return to erts_schedule as `ssi_wake` (new work for its run queue) makes it.
pub(super) fn set_aux_work_flags_wakeup_tid(tid: usize, flags: u32) {
    ssi::set_aux_work_flags_wakeup_nob(&ssi::aligned_sched_sleep_info()[tid], flags);
}

fn set_aux_work_flags_tid(tid: usize, flags: u32) -> u32 {
    aux_work_flags_tid(tid).fetch_or(flags, Ordering::Relaxed)
}

fn unset_aux_work_flags_tid(tid: usize, flags: u32) {
    aux_work_flags_tid(tid).fetch_and(!flags, Ordering::Relaxed);
}

fn aux_work_flags_tid(tid: usize) -> &'static AtomicU32 {
    &ssi::aligned_sched_sleep_info()[tid].aux_work
}

/// Start the aux-work timer if there were requests before scheduler 1 created its wheel.
// Port of erts/emulator/beam/erl_process.c (erts_aux_work_timeout_late_init), OTP-29.1.1.
pub(super) fn erts_aux_work_timeout_late_init(esdp: &ErtsSchedulerData) {
    let tmo = aux_work_tmo::aux_work_tmo();
    tmo.initialized.store(true, Ordering::Release);
    if tmo.refc.load(Ordering::Acquire) != 0 {
        start_aux_work_timer(esdp);
    }
}

/// Set up the aux-work timer on the current scheduler's wheel, or let scheduler 1 do it.
// Port of erts/emulator/beam/erl_process.c (setup_aux_work_timer), OTP-29.1.1.
pub(crate) fn setup_aux_work_timer(esdp: Option<&ErtsSchedulerData>) {
    if let Some(esdp) = esdp.filter(|esdp| esdp.timer_wheel.get().is_some()) {
        start_aux_work_timer(esdp);
    } else {
        ssi::set_aux_work_flags_wakeup_nob(
            &ssi::aligned_sched_sleep_info()[1],
            ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO,
        );
    }
}

// Port of erts/emulator/beam/erl_process.c (start_aux_work_timer), OTP-29.1.1.
fn start_aux_work_timer(esdp: &ErtsSchedulerData) {
    let now = erl_time_sup::erts_get_monotonic_time(esdp) as i64;
    let pos = (now - 1).div_euclid(1_000_000) + 1001;
    esdp.timer_wheel
        .get()
        .expect("normal scheduler wheel")
        .set_timer(
            aux_work_tmo::aux_work_tmo().timer.node(),
            aux_work_raw::aux_work_timeout,
            std::ptr::from_ref(esdp).cast_mut().cast(),
            pos,
        );
}

/// `aux_work_timeout(vesdp)`: set the requested periodic aux work and rearm while requests
/// remain.
// Port of erts/emulator/beam/erl_process.c (aux_work_timeout), OTP-29.1.1.
pub(super) fn aux_work_timeout(esdp: &ErtsSchedulerData) {
    let tmo = aux_work_tmo::aux_work_tmo();
    for (type_, ssi) in tmo
        .types
        .iter()
        .zip(ssi::aligned_sched_sleep_info())
        .take(esdp.worker_count + 1)
    {
        let type_ = type_.load(Ordering::Acquire);
        if type_ != 0 {
            ssi::set_aux_work_flags_wakeup_nob(ssi, type_);
        }
    }
    let refc = tmo.refc.load(Ordering::Relaxed);
    debug_assert!(refc >= 1);
    if refc != 1
        || tmo
            .refc
            .compare_exchange(1, 0, Ordering::Release, Ordering::Relaxed)
            .is_err()
    {
        start_aux_work_timer(esdp);
    }
}

/// Create the permanent wheel of a normal scheduler.
// Port of erts/emulator/beam/time.c (erts_create_timer_wheel), OTP-29.1.1.
pub(super) fn erts_create_timer_wheel(esdp: &ErtsSchedulerData) -> &'static twheel::TimerWheel {
    let pos = erl_time_sup::erts_get_monotonic_time(esdp) as i64 / 1_000_000;
    Box::leak(Box::new(twheel::TimerWheel::new(pos)))
}

impl ErtsSchedulerData {
    /// Coalesce aux-work bits by target scheduler until this scheduler reaches the next
    /// wakeup deadline or waits for work.
    // Port of erts/emulator/beam/erl_process.c:1767 (schedule_aux_work_wakeup), OTP-29.1.1.
    pub(crate) fn schedule_aux_work_wakeup(&self, sched: usize, aux_work: u32) {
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
            delayed.job[jix as usize].set(arinsal_erts_process::DelayedAuxWorkWakeupJob {
                sched: sched as i32,
                aux_work,
            });
        }
        if delayed.next.get() == arinsal_erts_process::ERTS_DELAYED_WAKEUP_INFINITY {
            delayed.next.set(
                self.reductions
                    .load(Ordering::Relaxed)
                    .wrapping_add(arinsal_erts_process::ERTS_DELAYED_WAKEUP_REDUCTIONS),
            );
            ssi::set_aux_work_flags_wakeup_nob(
                self.ssi,
                arinsal_erts_process::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP,
            );
        }
    }

    /// Deliver pending aux-work bits once the reduction deadline is due or on entry to wait.
    // Port of erts/emulator/beam/erl_process.c:1738 (handle_delayed_aux_work_wakeup), OTP-29.1.1.
    fn handle_delayed_aux_work_wakeup(&self, aux_work: u32, waiting: bool) -> u32 {
        let delayed = &self.aux_work_data.delayed_wakeup;
        if !waiting && delayed.next.get() > self.reductions.load(Ordering::Relaxed) {
            return aux_work;
        }
        let flag = arinsal_erts_process::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP;
        ssi::unset_aux_work_flags_mb(self.ssi, flag);
        let max_jix = delayed.jix.replace(-1);
        let ssi = ssi::aligned_sched_sleep_info();
        for jix in 0..=max_jix {
            let arinsal_erts_process::DelayedAuxWorkWakeupJob { sched, aux_work } =
                delayed.job[jix as usize].get();
            let sched = sched as usize;
            debug_assert_eq!(delayed.sched2jix[sched].get(), jix);
            delayed.sched2jix[sched].set(-1);
            ssi::set_aux_work_flags_wakeup_nob(&ssi[sched], aux_work);
        }
        delayed
            .next
            .set(arinsal_erts_process::ERTS_DELAYED_WAKEUP_INFINITY);
        aux_work & !flag
    }
}

/// `erts_notify_canceled_timer(esdp, rsid)`: scheduler `rsid` (1..N) has canceled timers
/// queued on its timer service.
// Port of erts/emulator/beam/erl_process.c (erts_notify_canceled_timer), OTP-29.1.1.
#[inline]
pub(crate) fn erts_notify_canceled_timer(esdp: &ErtsSchedulerData, rsid: usize) {
    debug_assert!(rsid != 0);
    let flags = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
    if esdp.sched_type == SchedulerType::Normal {
        esdp.schedule_aux_work_wakeup(rsid, flags);
    } else {
        ssi::set_aux_work_flags_wakeup_relb(&ssi::aligned_sched_sleep_info()[rsid], flags);
    }
}

fn begin_halt(code: i32, timeout: Option<(u64, TimerCallback)>) {
    if !crate::drv::halt::begin(erts_no_schedulers()) {
        return;
    }
    // erts_halt: erts_start_timer_callback(tmo, erts_halt_flush_timeout_callback, NULL).
    if let Some((ms, callback)) = timeout {
        timer::erts_start_timer_callback(ms, callback, std::ptr::null_mut());
    }
    notify_reap_ports_relb();
    for kind in [DirtyKind::Cpu, DirtyKind::Io] {
        dirty_run_queue(kind).set_rq_flag(balance::FLG_HALTING);
    }
    crate::drv::halt::set_code(code);
    crate::natives::nif::erts_nif_notify_halt(dirty_nif_halt_info());
}

// Port of erts/emulator/beam/erl_nif.c:5587-5598 and 5634-5643 (indexing the dirty
// CPU and I/O scheduler data arrays), OTP-29.1.1.
fn dirty_nif_halt_info() -> impl Iterator<Item = &'static AtomicU32> {
    erts_dirty_cpu_schedulers()
        .iter()
        .chain(erts_dirty_io_schedulers().iter())
        .map(|esdp| &esdp.dirty_nif_halt_info)
}

// Port of erts/emulator/beam/erl_process.c:2524 (notify_reap_ports_relb), OTP-29.1.1.
fn notify_reap_ports_relb() {
    for ssi in &ssi::aligned_sched_sleep_info()[1..=erts_no_schedulers()] {
        ssi::set_aux_work_flags_wakeup_relb(ssi, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_REAP_PORTS);
    }
}

// Port of erts/emulator/beam/erl_process.c:2537 (handle_reap_ports), OTP-29.1.1.
fn handle_reap_ports(esdp: &ErtsSchedulerData, aux_work: u32) -> u32 {
    let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_REAP_PORTS;
    ssi::unset_aux_work_flags_mb(esdp.ssi, flag);
    esdp.runq().set_rq_flag(balance::FLG_HALTING);
    if crate::drv::halt::scheduler_reached_halt() {
        crate::port::port_tab_for_each(|handle| {
            let port = handle;
            if port.can_reap() {
                port.serialized(|| {
                    if port.registered_name_word()
                        != Some(arinsal_term::Term::atom(arinsal_term::atoms::HEART_PORT))
                        && port.set_halt()
                    {
                        crate::port::io::erts_deliver_port_exit(
                            handle,
                            handle.id(),
                            arinsal_term::Term::atom(arinsal_term::atoms::KILLED),
                            false,
                            true,
                        );
                    }
                });
            }
        });
        if crate::drv::halt::port_finished() {
            crate::erl_init::erts_flush_exit();
        }
    }
    aux_work & !flag
}

/// Work that only takes memory back: nothing in the node waits for the pass of `erts_schedule`
/// that handles it. Later operations are not among it, processes wait for some of them.
const BATCHED_AUX_WORK: u32 = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP
    | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD
    | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR
    | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM
    | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC
    | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS
    | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR
    | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FREE_PAGES;

impl ErtsSchedulerData {
    /// Whether this pass of `erts_schedule` handles `aux_work`. Beyond erts
    /// (docs/runtime/batched-aux-work.md): erts does at every pass, that is at every switch;
    /// here work that can be batched waits up to a time slice for more of its kind. A scheduler
    /// that runs out of processes handles it at once (`scheduler_wait`).
    #[inline(always)]
    pub(super) fn aux_work_is_due(&self, aux_work: u32) -> bool {
        aux_work != 0
            && (aux_work & !BATCHED_AUX_WORK != 0
                || self.reductions.load(Ordering::Relaxed) >= self.aux_work_data.batch_next.get())
    }

    /// `handle_aux_work(&esdp->aux_work_data, aux_work, 0)` of `erts_schedule`. What is left to
    /// do at once stays due at the next pass, as in erts; returns whether there is any.
    pub(super) fn handle_due_aux_work(&self, aux_work: u32) -> bool {
        let more = handle_aux_work(
            Some(self),
            &self.aux_work_data,
            &self.alcu_blockscan,
            aux_work,
            false,
        );
        let unfinished = more & !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP != 0;
        if !unfinished {
            self.aux_work_data.batch_next.set(
                self.reductions
                    .load(Ordering::Relaxed)
                    .wrapping_add(arinsal_erts_process::ERTS_AUX_WORK_BATCH_REDUCTIONS),
            );
        }
        unfinished
    }
}

/// Dispatch queued work in the OTP SSI flag order. Returns the work that can continue at
/// once; work waiting for thread progress keeps its SSI flag but is not returned, so the
/// caller sleeps until the progress wakeup its handler requested.
// Port of erts/emulator/beam/erl_process.c:2665 (handle_aux_work), OTP-29.1.1.
pub(super) fn handle_aux_work(
    esdp: Option<&ErtsSchedulerData>,
    aux_work_data: &ErtsAuxWorkData,
    alcu_blockscan: &crate::natives::erts_debug::ErtsAlcuBlockscanYieldData,
    orig_aux_work: u32,
    waiting: bool,
) -> u32 {
    // ERTS_MSACC_PUSH_AND_SET_STATE_M(ERTS_MSACC_STATE_AUX) and its POP (erl_process.c:2676, 2683, 2765).
    let _msacc = crate::msacc::erts_msacc_push_and_set_state(MsaccState::Aux);
    let tid = aux_work_data.sched_id;
    let ssi = aux_work_data.ssi;
    let later = aux_work_data.later_cell();
    thr_progress::haw_thr_prgr_current_reset(later);
    let mut aux_work = orig_aux_work;
    let mut ignore = 0u32;

    // HANDLE_AUX_WORK: keep flags in expected frequency order (erl_process.c:2705-2757).
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP;
    if aux_work & ignore != 0 {
        let esdp = esdp.expect("delayed wakeups are queued by a normal scheduler");
        aux_work = esdp.handle_delayed_aux_work_wakeup(aux_work, waiting);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD != 0 {
        aux_work = handle_allocator_dd(aux_work_data, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR != 0 {
        aux_work = handle_allocator_dd_thr_progress(aux_work_data, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    let fix_alloc = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM
        | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
    ignore |= fix_alloc;
    if aux_work & fix_alloc != 0 {
        aux_work = handle_fix_alloc(tid, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP != 0 {
        let current = thr_progress::haw_thr_prgr_current(later);
        match thr_progress::handle_thr_prgr_later_op(later, current, &ssi.aux_work) {
            thr_progress::LaterOpHandle::More => {}
            thr_progress::LaterOpHandle::Waiting | thr_progress::LaterOpHandle::Empty => {
                aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;
            }
        }
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS != 0 {
        aux_work = handle_canceled_timers(
            esdp.expect("normal scheduler canceled-timer work has scheduler data"),
            aux_work_data,
            aux_work,
        );
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR != 0 {
        aux_work = handle_canceled_timers_thr_prgr(
            esdp.expect("normal scheduler canceled-timer progress has scheduler data"),
            aux_work_data,
            aux_work,
        );
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    // Only normal schedulers own an async ready queue (`awdp->async_ready.queue` is NULL
    // on the aux and dirty threads, erl_process.c:8782/8844/8894).
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY != 0 {
        aux_work = handle_async_ready(aux_work_data, tid, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    // ASYNC_READY must be before ASYNC_READY_CLEAN.
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN != 0 {
        aux_work = handle_async_ready_clean(aux_work_data, tid, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR != 0 {
        aux_work = handle_misc_aux_work_thr_prgr(aux_work_data, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC != 0 {
        let (state, progress) = aux_work_raw::handle_misc_aux_work(aux_work_data);
        aux_work = misc_aux_work_clean(
            aux_work_data,
            aux_work & !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC,
            state,
            progress,
        );
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO != 0 {
        // Port of erl_process.c:2657 (handle_setup_aux_work_timer), OTP-29.1.1: only
        // scheduler 1 gets SET_TMO, and it has a timer wheel.
        ssi::unset_aux_work_flags_mb(ssi, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO);
        setup_aux_work_timer(esdp);
        aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO;
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK != 0 {
        aux_work = handle_mseg_cache_check(esdp, tid, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD != 0 {
        aux_work = handle_yield(esdp, aux_work_data, alcu_blockscan, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_REAP_PORTS;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_REAP_PORTS != 0 {
        let esdp = esdp.expect("port reaping is notified on normal schedulers");
        aux_work = handle_reap_ports(esdp, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    // Beyond erts: count the samples of the optimizing tier's ring.
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_TIER2;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_TIER2 != 0 {
        // erl_process.c:unset_aux_work_flags, OTP-29.1.1. This ring is scheduler-local.
        ssi.aux_work.fetch_and(
            !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_TIER2,
            Ordering::Relaxed,
        );
        let esdp = esdp.expect("sample rings belong to normal schedulers");
        crate::beamasm_integration::tier2::handle_tier2_aux_work(esdp);
        aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_TIER2;
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    // Beyond erts: give back the pages of free blocks.
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FREE_PAGES;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FREE_PAGES != 0 {
        ssi::unset_aux_work_flags_mb(ssi, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FREE_PAGES);
        handle_free_pages(esdp.expect("only schedulers ask for looks at their free blocks"));
        aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FREE_PAGES;
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    // ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED *need* to be the last flag checked
    // (erl_process.c:2750-2757).
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED != 0 {
        aux_work = handle_debug_wait_completed(aux_work_data, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    if waiting && aux_work == 0 {
        let current =
            thr_progress::raw::aux_work_later_ref(aux_work_data.later_cell()).current_thr_prgr();
        if thr_progress::haw_thr_prgr_current_check_progress(current) {
            ssi::erts_sched_poke(ssi);
        }
    }
    aux_work
}

/// Milliseconds between two steps of a look at the free blocks of a scheduler.
const FREE_PAGES_PAUSE: u64 = 1;
/// Milliseconds from the end of a look to the start of the next one: a free block that has
/// its pages given back was the same free block for at least that long.
const FREE_PAGES_AGE: u64 = 1000;

/// The periodic request for a look at the free blocks of the scheduler's allocators. It starts
/// the first look; the steps and the looks that follow are timed by the look itself.
// Beyond erts (docs/runtime/resident-memory.md).
fn handle_free_pages(esdp: &ErtsSchedulerData) {
    if !esdp.free_pages_look.get() {
        free_pages_look(esdp);
    }
}

/// Start a look and make its first step.
fn free_pages_look(esdp: &ErtsSchedulerData) {
    arinsal_alloc::typed::erts_alloc_begin_free_pages_look(esdp.aux_work_data.sched_id);
    free_pages_step(esdp);
}

/// One step of the look, and the timer for what follows: the next step, with processes running
/// in between, or the next look.
fn free_pages_step(esdp: &ErtsSchedulerData) {
    use arinsal_alloc::alloc_util::FreePagesLook;
    let look = arinsal_alloc::typed::erts_alloc_give_back_free_pages(esdp.aux_work_data.sched_id);
    esdp.free_pages_look.set(look != FreePagesLook::Done);
    let (pause, timeout): (_, fn(*mut std::ffi::c_void)) = match look {
        FreePagesLook::Unfinished => (FREE_PAGES_PAUSE, free_pages_step_timeout),
        FreePagesLook::Again => (FREE_PAGES_AGE, free_pages_look_timeout),
        FreePagesLook::Done => return,
    };
    super::timer::erts_start_timer_callback(pause, timeout, std::ptr::null_mut());
}

fn free_pages_step_timeout(_arg: *mut std::ffi::c_void) {
    erts_get_scheduler_data(free_pages_step).expect("timers expire on schedulers");
}

fn free_pages_look_timeout(_arg: *mut std::ffi::c_void) {
    erts_get_scheduler_data(free_pages_look).expect("timers expire on schedulers");
}

/// Signal that the current aux-work thread has more yielded aux work to run.
// Port of erts/emulator/beam/erl_process.c:2586-2591 (`erts_more_yield_aux_work`), OTP-29.1.1.
pub(crate) fn erts_more_yield_aux_work(aux_work_data: &ErtsAuxWorkData) {
    ssi::set_aux_work_flags_wakeup_nob(
        aux_work_data.ssi,
        ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD,
    );
}

/// Access the current aux-work thread's `ErtsAuxWorkData` and `yield.alcu_blockscan`.
// Port of erts/emulator/beam/erl_process.c:2594-2607 (`erts_get_aux_work_data`), OTP-29.1.1.
pub(crate) fn with_current_alcu_blockscan<R>(
    f: impl FnOnce(&ErtsAuxWorkData, &crate::natives::erts_debug::ErtsAlcuBlockscanYieldData) -> R,
) -> R {
    let mut f = Some(f);
    if let Some(res) = erts_get_scheduler_data(|esdp| {
        f.take().expect("callback runs once")(&esdp.aux_work_data, &esdp.alcu_blockscan)
    }) {
        return res;
    }
    let workers = erts_normal_schedulers().len();
    let entry = aux_work_raw::aux_work_data_for_tid(arinsal_alloc::thread_alloc_ix(), workers);
    f.take().expect("callback runs once")(&entry.data, &entry.alcu_blockscan)
}

// Port of erts/emulator/beam/erl_process.c:2610-2640 (`handle_yield`), OTP-29.1.1.
fn handle_yield(
    esdp: Option<&ErtsSchedulerData>,
    aux_work_data: &ErtsAuxWorkData,
    alcu_blockscan: &crate::natives::erts_debug::ErtsAlcuBlockscanYieldData,
    aux_work: u32,
) -> u32 {
    let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD;
    let mut yielded = esdp.is_some_and(crate::natives::erl_db::erts_handle_yielded_ets_all_request);
    yielded |= crate::natives::erts_debug::erts_handle_yielded_alcu_blockscan(
        esdp,
        aux_work_data,
        alcu_blockscan,
    );
    if yielded {
        aux_work
    } else {
        unset_aux_work_flags_tid(aux_work_data.sched_id, flag);
        aux_work & !flag
    }
}

/// Run the wait callback once the flags it waits for have cleared.
// Port of erts/emulator/beam/erl_process.c:2372-2398 (handle_debug_wait_completed), OTP-29.1.1.
fn handle_debug_wait_completed(aux_work_data: &ErtsAuxWorkData, aux_work: u32) -> u32 {
    let done = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED;
    let flags = aux_work_data.debug_wait_completed.borrow().flags;
    if aux_work & flags != 0 {
        return aux_work;
    }
    let saved_aux_work = aux_work_data.ssi.aux_work.load(Ordering::Acquire);
    if saved_aux_work & flags != 0 {
        return aux_work & !done;
    }
    let (callback, arg) = {
        let wait = aux_work_data.debug_wait_completed.borrow();
        (wait.callback.expect("debug wait callback"), wait.arg)
    };
    callback(arg);
    *aux_work_data.debug_wait_completed.borrow_mut() = DebugWaitCompleted::default();
    ssi::unset_aux_work_flags_mb(aux_work_data.ssi, done);
    aux_work & !done
}

/// Retry queue cleanup after `awdp->misc.thr_prgr` becomes reachable.
// Port of erts/emulator/beam/erl_process.c:1888-1905 (handle_misc_aux_work_thr_prgr), OTP-29.1.1.
fn handle_misc_aux_work_thr_prgr(aux_work_data: &ErtsAuxWorkData, aux_work: u32) -> u32 {
    let tid = aux_work_data.sched_id;
    let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
    let target = aux_work_data
        .misc_thr_prgr
        .get()
        .expect("misc aux work thread-progress flag has a target");
    let current = thr_progress::haw_thr_prgr_current(aux_work_data.later_cell());
    if !thr_progress::erts_thr_progress_has_reached_this(current, target) {
        return aux_work & !flag;
    }
    unset_aux_work_flags_tid(tid, flag);
    aux_work_data.misc_thr_prgr.set(None);
    let (state, progress) = aux_work_raw::misc_aux_work_clean(aux_work_data);
    misc_aux_work_clean(aux_work_data, aux_work & !flag, state, progress)
}

/// Applies the `misc_aux_work_clean` result to SSI flags and thread-progress wakeups.
// Port of erts/emulator/beam/erl_process.c:1845-1861 (misc_aux_work_clean), OTP-29.1.1.
fn misc_aux_work_clean(
    aux_work_data: &ErtsAuxWorkData,
    mut aux_work: u32,
    state: thr_queue::CleanState,
    thr_progress: u64,
) -> u32 {
    let tid = aux_work_data.sched_id;
    match state {
        thr_queue::CleanState::Clean => {}
        thr_queue::CleanState::Dirty => {
            set_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC);
            aux_work |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
        }
        thr_queue::CleanState::NeedThrProgress => {
            let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
            set_aux_work_flags_tid(tid, flag);
            aux_work_data.misc_thr_prgr.set(Some(thr_progress));
            aux_work_data.haw_thr_prgr_soft_wakeup(thr_progress);
        }
    }
    aux_work
}

// Port of erts/emulator/beam/erl_process.c:2000 (handle_async_ready), OTP-29.1.1.
fn handle_async_ready(aux_work_data: &ErtsAuxWorkData, tid: usize, mut aux_work: u32) -> u32 {
    ssi::unset_aux_work_flags_mb(
        aux_work_data.ssi,
        ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY,
    );
    if crate::drv::erts_check_async_ready(aux_work_data.async_ready_queue.get()) {
        if set_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY)
            & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN
            != 0
        {
            unset_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN);
            aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
        }
        return aux_work;
    }
    aux_work_data.async_ready_thr_prgr.set(None);
    set_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN);
    (aux_work & !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY)
        | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN
}

// Port of erts/emulator/beam/erl_process.c:2024 (handle_async_ready_clean), OTP-29.1.1.
fn handle_async_ready_clean(aux_work_data: &ErtsAuxWorkData, tid: usize, aux_work: u32) -> u32 {
    let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
    if let Some(target) = aux_work_data.async_ready_thr_prgr.get() {
        let current = thr_progress::haw_thr_prgr_current(aux_work_data.later_cell());
        if !thr_progress::erts_thr_progress_has_reached_this(current, target) {
            return aux_work & !flag;
        }
    }
    aux_work_data.async_ready_thr_prgr.set(None);
    match crate::drv::erts_async_ready_clean(aux_work_data.async_ready_queue.get()) {
        AsyncReadyClean::Clean => {
            unset_aux_work_flags_tid(tid, flag);
            aux_work & !flag
        }
        AsyncReadyClean::Dirty => aux_work,
        AsyncReadyClean::NeedThrProgress(target) => {
            aux_work_data.async_ready_thr_prgr.set(Some(target));
            aux_work_data.haw_thr_prgr_soft_wakeup(target);
            aux_work & !flag
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:2057 (handle_fix_alloc), OTP-29.1.1. erts clears the two
// flags first and passes the rest: 0, which frees every unused block, or the flags of other work,
// which free none for as long as there is other work.
fn handle_fix_alloc(tid: usize, mut aux_work: u32) -> u32 {
    let fix_alloc = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM
        | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
    ssi::unset_aux_work_flags_mb(&ssi::aligned_sched_sleep_info()[tid], fix_alloc);
    let res = arinsal_alloc::typed::erts_alloc_fix_alloc_shrink(tid, aux_work & fix_alloc);
    aux_work &= !fix_alloc;
    if res != 0 {
        set_aux_work_flags_tid(tid, res);
        aux_work |= res;
    }
    aux_work
}

// Port of erts/emulator/beam/erl_process.c (handle_mseg_cache_check), OTP-29.1.1.
fn handle_mseg_cache_check(esdp: Option<&ErtsSchedulerData>, tid: usize, aux_work: u32) -> u32 {
    let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK;
    ssi::unset_aux_work_flags_mb(&ssi::aligned_sched_sleep_info()[tid], flag);
    if arinsal_alloc::mseg::erts_mseg_cache_check() {
        if esdp.is_some() {
            start_mseg_cache_check_timer();
        } else {
            // The aux thread runs no processes that would wait.
            while arinsal_alloc::mseg::erts_mseg_cache_check_step() {}
        }
    }
    aux_work & !flag
}

/// Milliseconds between two steps of a check of the segment cache, in which processes run.
const MSEG_CACHE_CHECK_PAUSE: u64 = 1;

// Beyond erts (docs/runtime/segment-cache.md).
fn start_mseg_cache_check_timer() {
    super::timer::erts_start_timer_callback(
        MSEG_CACHE_CHECK_PAUSE,
        mseg_cache_check_timeout,
        std::ptr::null_mut(),
    );
}

fn mseg_cache_check_timeout(_arg: *mut std::ffi::c_void) {
    if arinsal_alloc::mseg::erts_mseg_cache_check_step() {
        start_mseg_cache_check_timer();
    }
}

// Port of erts/emulator/beam/erl_process.c:2200-2230 (handle_canceled_timers), OTP-29.1.1.
fn handle_canceled_timers(
    esdp: &ErtsSchedulerData,
    aux_work_data: &ErtsAuxWorkData,
    mut aux_work: u32,
) -> u32 {
    let tid = aux_work_data.sched_id;
    let canceled_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
    let thr_progress_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
    ssi::unset_aux_work_flags_mb(aux_work_data.ssi, canceled_flag);
    aux_work &= !canceled_flag;
    let work = timer::erts_handle_canceled_timers(esdp, aux_work_data.erts_thr_prgr_data());
    if work.more_work {
        let previous = set_aux_work_flags_tid(tid, canceled_flag);
        aux_work |= canceled_flag;
        if previous & thr_progress_flag != 0 {
            unset_aux_work_flags_tid(tid, thr_progress_flag);
            aux_work &= !thr_progress_flag;
        }
        return aux_work;
    }
    if work.need_thr_progress {
        let wakeup = work.earliest_thr_progress.unwrap_or_else(|| {
            thr_progress::erts_thr_progress_later(aux_work_data.erts_thr_prgr_data())
        });
        aux_work_data.cncld_tmrs_thr_prgr.set(Some(wakeup));
        set_aux_work_flags_tid(tid, thr_progress_flag);
        aux_work_data.haw_thr_prgr_soft_wakeup(wakeup);
    }
    aux_work
}

// Port of erts/emulator/beam/erl_process.c:2234-2270
// (handle_canceled_timers_thr_prgr), OTP-29.1.1.
fn handle_canceled_timers_thr_prgr(
    esdp: &ErtsSchedulerData,
    aux_work_data: &ErtsAuxWorkData,
    aux_work: u32,
) -> u32 {
    let tid = aux_work_data.sched_id;
    let canceled_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
    let thr_progress_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
    let target = aux_work_data
        .cncld_tmrs_thr_prgr
        .get()
        .expect("the canceled-timer progress flag has a target");
    let current = thr_progress::haw_thr_prgr_current(aux_work_data.later_cell());
    if !thr_progress::erts_thr_progress_has_reached_this(current, target) {
        return aux_work & !thr_progress_flag;
    }

    let work = timer::erts_handle_canceled_timers(esdp, aux_work_data.erts_thr_prgr_data());
    if work.more_work {
        set_aux_work_flags_tid(tid, canceled_flag);
        unset_aux_work_flags_tid(tid, thr_progress_flag);
        return (aux_work & !thr_progress_flag) | canceled_flag;
    }
    if work.need_thr_progress {
        let wakeup = work.earliest_thr_progress.unwrap_or_else(|| {
            thr_progress::erts_thr_progress_later(aux_work_data.erts_thr_prgr_data())
        });
        aux_work_data.cncld_tmrs_thr_prgr.set(Some(wakeup));
        aux_work_data.haw_thr_prgr_soft_wakeup(wakeup);
    } else {
        unset_aux_work_flags_tid(tid, thr_progress_flag);
        aux_work_data.cncld_tmrs_thr_prgr.set(None);
    }
    aux_work & !thr_progress_flag
}

// Port of erts/emulator/beam/erl_process.c:2101-2135 (handle_delayed_dealloc), OTP-29.1.1.
fn handle_allocator_dd(aux_work_data: &ErtsAuxWorkData, mut aux_work: u32) -> u32 {
    let alloc_data = &aux_work_data.alloc_data;
    debug_assert_eq!(aux_work_data.sched_id, alloc_data.alc_ix());
    let flags = &aux_work_data.ssi.aux_work;
    let dd_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
    let thr_progress_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
    ssi::unset_aux_work_flags_mb(aux_work_data.ssi, dd_flag);
    let status = arinsal_alloc::erts_alloc_handle_delayed_dealloc(alloc_data);
    if status.more_work {
        if flags.fetch_or(dd_flag, Ordering::Relaxed) & thr_progress_flag != 0 {
            flags.fetch_and(!thr_progress_flag, Ordering::Relaxed);
            aux_work &= !thr_progress_flag;
        }
        return aux_work;
    }
    if status.need_thr_progress {
        let wakeup = status.earliest_thr_progress.unwrap_or_else(|| {
            thr_progress::erts_thr_progress_later(aux_work_data.erts_thr_prgr_data())
        });
        aux_work_data.dd_thr_prgr.set(Some(wakeup));
        flags.fetch_or(thr_progress_flag, Ordering::Relaxed);
        aux_work_data.haw_thr_prgr_soft_wakeup(wakeup);
    }
    aux_work & !dd_flag
}

// Port of erts/emulator/beam/erl_process.c:2141-2182 (handle_delayed_dealloc_thr_prgr),
// OTP-29.1.1.
fn handle_allocator_dd_thr_progress(aux_work_data: &ErtsAuxWorkData, aux_work: u32) -> u32 {
    let alloc_data = &aux_work_data.alloc_data;
    debug_assert_eq!(aux_work_data.sched_id, alloc_data.alc_ix());
    let dd_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
    let thr_progress_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
    let target = aux_work_data
        .dd_thr_prgr
        .get()
        .expect("the delayed-dealloc progress flag has a target");
    let current = thr_progress::haw_thr_prgr_current(aux_work_data.later_cell());
    if !thr_progress::erts_thr_progress_has_reached_this(current, target) {
        return aux_work & !thr_progress_flag;
    }
    let flags = &aux_work_data.ssi.aux_work;
    let status = arinsal_alloc::erts_alloc_handle_delayed_dealloc(alloc_data);
    if status.more_work {
        flags.fetch_or(dd_flag, Ordering::Relaxed);
        flags.fetch_and(!thr_progress_flag, Ordering::Relaxed);
        return (aux_work & !thr_progress_flag) | dd_flag;
    }
    if status.need_thr_progress {
        let wakeup = status.earliest_thr_progress.unwrap_or_else(|| {
            thr_progress::erts_thr_progress_later(aux_work_data.erts_thr_prgr_data())
        });
        aux_work_data.dd_thr_prgr.set(Some(wakeup));
        aux_work_data.haw_thr_prgr_soft_wakeup(wakeup);
    } else {
        flags.fetch_and(!thr_progress_flag, Ordering::Relaxed);
    }
    aux_work & !thr_progress_flag
}

impl ProcRef {
    /// `erts_debug_wait_completed(c_p, flags)`: false when another wait is running, otherwise
    /// `c_p` is suspended and resumed once every thread finished the `ERTS_DEBUG_WAIT_COMPLETED_*`
    /// wait.
    // Port of erts/emulator/beam/erl_process.c:2499 (erts_debug_wait_completed), OTP-29.1.1.
    pub fn erts_debug_wait_completed(&self, _esdp: &ErtsSchedulerData, flags: u32) -> bool {
        let workers = erts_no_schedulers();
        // The extra count keeps the wait reserved across the two phases.
        if DEBUG_WAIT_COMPLETED_COUNT
            .compare_exchange(0, workers as u32 + 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        DEBUG_WAIT_COMPLETED_FLAGS.store(flags, Ordering::Relaxed);
        self.erts_suspend();
        let vproc = self.ptr().inc_refc().into_raw();
        // First flush later-ops on all scheduler threads.
        debug_wait_raw::schedule_init(workers, vproc);
        true
    }
}

/// Run `later_func(later_data)` on this normal scheduler once thread progress passed the
/// current point; `lop` is the caller's node, unused until then.
// Port of erts/emulator/beam/erl_process.c:2351 (erts_schedule_thr_prgr_later_op), OTP-29.1.1.
pub fn erts_schedule_thr_prgr_later_op(
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
) {
    let esdp = sched_data_key::erts_get_scheduler_data_ref()
        .expect("erts_schedule_thr_prgr_later_op on a normal scheduler");
    let later = enqueue_later_op(esdp, later_func, later_data, lop);
    esdp.aux_work_data.haw_thr_prgr_wakeup(later);
    // Beyond erts (docs/runtime/scheduler-duties.md), which reports progress at every pass.
    esdp.duties.await_progress(later);
}

// Port of erts/emulator/beam/erl_process.c:2324 (enqueue_later_op), OTP-29.1.1.
#[inline]
pub(super) fn enqueue_later_op(
    esdp: &ErtsSchedulerData,
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
) -> u64 {
    debug_assert!(!esdp.sched_type.is_dirty());
    esdp.aux_work_data
        .enqueue_later_op(later_func, later_data, lop)
}

/// Begin VM halt and publish the normal scheduler aux-work flags.
// Port of erts/emulator/beam/erl_process.c (`erts_halt`), OTP-29.1.1.
pub fn erts_halt(_esdp: &ErtsSchedulerData, code: i32, timeout: Option<(u64, TimerCallback)>) {
    begin_halt(code, timeout);
}

/// Request shared by `reply_msacc` across aux-work threads and unmanaged gather replies.
// Port of erts/emulator/beam/erl_msacc.c:214 (ErtsMSAccReq), OTP-29.1.1.
pub(crate) struct ErtsMsAccReq {
    pub(super) action: Option<MsAccAction>,
    pub(super) proc: ProcRef,
    pub(super) ref_ids: [u32; 3],
    pub(super) req_sched: usize,
    pub(super) refc: AtomicUsize,
}

const MSACC_STATES: [&str; 7] = [
    "aux", "check_io", "emulator", "gc", "other", "port", "sleep",
];

// Port of erts/emulator/beam/erl_msacc.c:168 (erts_msacc_gather_stats), OTP-29.1.1.
fn msacc_gather_stats_words(snapshot: &MsAccSnapshot, counter_values: &[i64; 7]) -> usize {
    use crate::erl_map::flatmap_words;
    use crate::utils::sint_words;
    let counter_words: usize = counter_values.iter().map(|&v| sint_words(v)).sum();
    flatmap_words(3) + sint_words(snapshot.id) + flatmap_words(7) + counter_words
}

// Port of erts/emulator/beam/erl_msacc.c:168 (erts_msacc_gather_stats), OTP-29.1.1.
fn erts_msacc_gather_stats<H: arinsal_term::HeapAlloc + ?Sized>(
    builder: &mut arinsal_term::TermBuilder<'_, H>,
    snapshot: &MsAccSnapshot,
    counter_values: &[i64; 7],
) -> arinsal_term::Term {
    let counter_pairs: [_; 7] = std::array::from_fn(|ix| {
        (
            crate::atom_cache::put(MSACC_STATES[ix]),
            builder.int_from_i64(counter_values[ix]),
        )
    });
    let counters = crate::erl_map::bld_flatmap(builder, counter_pairs);
    let id = builder.int_from_i64(snapshot.id);
    crate::erl_map::bld_flatmap(
        builder,
        [
            (crate::atom_cache::put("counters"), counters),
            (crate::atom_cache::put("id"), id),
            (
                crate::atom_cache::put("type"),
                crate::atom_cache::put(&snapshot.thread_type),
            ),
        ],
    )
}

/// Build one thread's msacc reply via `erts_alloc_message_heap` and queue it on the receiver.
// Port of erts/emulator/beam/erl_msacc.c:235 (send_reply), OTP-29.1.1.
pub(crate) fn send_msacc_reply(snapshot: Option<&MsAccSnapshot>, request: &ErtsMsAccReq) {
    const REF_WORDS: usize = 3; // ERTS_REF_THING_SIZE
    let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
    sched_data_key::with_scheduler_data(|esdp| {
        // `rp_locks = (req->req_sched == esdp->no ? ERTS_PROC_LOCK_MAIN : 0)`.
        let mut rp_locks = if esdp.is_some_and(|esdp| esdp.no() == request.req_sched) {
            ERTS_PROC_LOCK_MAIN
        } else {
            0
        };
        let rp = &request.proc;
        if let Some(snapshot) = snapshot {
            let counter_values: [i64; 7] = snapshot
                .counters
                .map(|value| value.min(i64::MAX as u64) as i64);
            let sz = REF_WORDS + 3 + msacc_gather_stats_words(snapshot, &counter_values);
            let (mut mp, mut hp) = crate::erts_alloc_message_heap(rp, &mut rp_locks, sz);
            let msg = hp.build(&mut mp, sz, |hp| {
                let reply_ref = arinsal_term::Term::local_ref(hp, request.ref_ids);
                let mut builder = arinsal_term::TermBuilder::new(hp);
                let map = erts_msacc_gather_stats(&mut builder, snapshot, &counter_values);
                builder.tuple2(reply_ref, map)
            });
            crate::erts_queue_message(rp, rp_locks, mp, msg, from, None);
            drop(hp);
        } else {
            let (mut mp, mut hp) = crate::erts_alloc_message_heap(rp, &mut rp_locks, REF_WORDS);
            let msg = hp.build(&mut mp, REF_WORDS, |hp| {
                arinsal_term::Term::local_ref(hp, request.ref_ids)
            });
            crate::erts_queue_message(rp, rp_locks, mp, msg, from, None);
            drop(hp);
        }
    });
}

// Port of erts/emulator/beam/erl_msacc.c:276 (reply_msacc), OTP-29.1.1.
pub(crate) fn reply_msacc(request: &ErtsMsAccReq) {
    if let Some(action) = request.action {
        crate::msacc::erts_msacc_apply_current_managed(action);
        send_msacc_reply(None, request);
    } else {
        let snapshot = crate::msacc::erts_msacc_gather_current_managed();
        send_msacc_reply(Some(&snapshot), request);
    }
}

// Port of erts/emulator/beam/erl_msacc.c:364-465 (erts_msacc_request), OTP-29.1.1.
fn start_msacc_request(
    p: &mut CP<'_>,
    esdp: &ErtsSchedulerData,
    action: Option<MsAccAction>,
) -> (arinsal_term::Term, usize) {
    // Port of erts/emulator/beam/erl_msacc.c:364 (erts_msacc_request), OTP-29.1.1.
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    let ref_ids = reference
        .local_ref_numbers()
        .expect("erts_make_ref returns an ordinary local reference");
    let managed = ssi::erts_no_aux_work_threads() as usize;
    let request = ErtsMsAccReq {
        action,
        proc: erts_current_proc_ref(esdp),
        ref_ids,
        req_sched: esdp.no(),
        refc: AtomicUsize::new(managed),
    };
    let threads = msacc_request_raw::request(request);
    (reference, threads)
}

/// Apply an msacc action on every managed and unmanaged thread and reply to `p` from each
/// managed thread.
///
/// Returns `None` for a double enable or double disable, as `THE_NON_VALUE`.
// Port of erts/emulator/beam/erl_msacc.c:342 (`erts_msacc_request`), OTP-29.1.1.
pub fn erts_msacc_request(
    p: &mut CP<'_>,
    esdp: &ErtsSchedulerData,
    action: MsAccAction,
) -> Option<(arinsal_term::Term, usize)> {
    // Port of erl_msacc.c:356-361: double enable/disable uses the requester's TSD,
    // not `erts_msacc_enabled`.
    let msacc = crate::msacc::erts_msacc_tsd();
    match action {
        MsAccAction::Enable if msacc => return None,
        MsAccAction::Disable if !msacc => return None,
        _ => {}
    }
    let (reference, threads) = start_msacc_request(p, esdp, Some(action));
    match action {
        MsAccAction::Enable => crate::msacc::erts_msacc_set_enabled(true),
        MsAccAction::Disable => crate::msacc::erts_msacc_set_enabled(false),
        MsAccAction::Reset => {}
    }
    Some((reference, threads))
}

/// Gather counters and send one reply from each managed and unmanaged thread.
// Port of erts/emulator/beam/erl_msacc.c:342 (`erts_msacc_request`, ERTS_MSACC_GATHER), OTP-29.1.1.
pub fn erts_msacc_gather(p: &mut CP<'_>, esdp: &ErtsSchedulerData) -> (arinsal_term::Term, usize) {
    start_msacc_request(p, esdp, None)
}

impl Scheduler {
    /// The halt state of every dirty CPU scheduler followed by every dirty I/O scheduler.
    // Port of erts/emulator/beam/erl_nif.c (erts_nif_wait_calls), OTP-29.1.1.
    pub(crate) fn dirty_nif_halt_info(&self) -> impl Iterator<Item = &'static AtomicU32> {
        dirty_nif_halt_info()
    }
}

/// Each auxiliary thread handles work for its allocator instance from the corresponding SSI.
// Port of erts/emulator/beam/erl_process.c:3177 (aux_thread), OTP-29.1.1.
pub(super) extern "C" fn aux_thread(vix: *mut c_void) -> *mut c_void {
    // `int ix = (int) (Sint) vix`.
    let tid = vix.addr();
    // Port of erl_process.c:3180,3207 (aux_thread: id = ix==0 ? 1 : …).
    let id = if tid == 0 {
        1
    } else {
        tid + 1 - erts_no_schedulers()
    };
    // Port of erl_process.c:3202 (aux_thread: `if (ix == 0)
    // erts_port_task_pre_alloc_init_thread()`).
    if tid == 0 {
        crate::drv::port_task::erts_port_task_pre_alloc_init_thread();
    }
    erts_msacc_init_thread("aux", id, true);
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    let aux_work_data = aux_work_raw::aux_work_data_for_tid(tid, erts_no_schedulers());
    arinsal_alloc::erts_alloc_register_delayed_dealloc_handler_thread(
        &aux_work_data.data.alloc_data,
        tid,
    );
    let ssi = aux_work_data.data.ssi;
    // Port of erl_process.c:3204 (aux_thread: ssi->event = erts_tse_fetch();
    // erts_tse_return(ssi->event)).
    ssi.set_event(erts_tse_fetch());
    erts_tse_return(ssi.event());
    let managed = ssi::raw::register_managed(ssi, None, true);
    if tid == 0 {
        let sched_poll = erts_sched_poll_enabled();
        let id = -1 - i32::from(sched_poll);
        ssi.set_poll_thread(erts_create_pollset_thread(id, sched_poll, Some(managed)));
    }

    // Port of erl_process.c:3186 (aux_thread: `thr_prgr_active = 1`, matching the active
    // state of a newly registered managed thread).
    let mut thr_prgr_active = true;
    // Port of erl_process.c:3232 (aux_thread: sched_prep_spin_wait before the loop and at
    // the end of each turn).
    ssi::sched_prep_spin_wait(ssi);
    loop {
        // Port of erl_process.c:3239 (aux_thread: handle_aux_work when ssi->aux_work is
        // set, including ERTS_SSI_AUX_WORK_MISC re-armed by misc_aux_work_clean DIRTY).
        let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
        if aux_work != 0 {
            if !thr_prgr_active {
                thr_prgr_active = true;
                thr_progress::erts_thr_progress_active(managed, true);
            }
            aux_work = handle_aux_work(
                None,
                &aux_work_data.data,
                &aux_work_data.alcu_blockscan,
                aux_work,
                true,
            );
            if aux_work != 0 {
                thr_progress::scheduler_progress(managed);
            }
        }
        // erl_process.c:3249,3298: sleep only with no runnable aux work, then re-arm either way.
        if aux_work != 0 {
            ssi::sched_prep_spin_wait(ssi);
            continue;
        }
        // Port of erl_process.c:3251 (aux_thread: `ix == 0 && ERTS_BREAK_REQUESTED`).
        if tid == 0 && erts_break_requested() {
            crate::natives::tty::erts_do_break_handling();
        }

        // Port of erl_process.c:3256 (aux_thread: erts_thr_progress_active(tpd, 0) before
        // either sleep).
        if thr_prgr_active {
            thr_prgr_active = false;
            thr_progress::erts_thr_progress_active(managed, false);
        }
        match ssi.poll_thread() {
            // Port of erl_process.c:3262-3275 (aux_thread, ERTS_POLL_USE_FALLBACK, ix == 0):
            // sleep in erts_check_io on the fallback pollset. No prepare/finalize_wait here:
            // erts_poll_wait does them around the blocking poll only (erl_poll.c:1955,2001),
            // so the events it returns are handled with a confirmed progress value.
            Some(psi) => {
                let flgs = ssi::sched_spin_wait(ssi, 0);
                if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    let flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING);
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        erts_check_io(psi, ERTS_POLL_INF_TIMEOUT, false);
                    }
                }
            }
            // Port of erl_process.c:3277-3297 (aux_thread: erts_thr_progress_prepare_wait,
            // sched_spin_wait(ssi, 0), sched_set_sleeptype(TSE_SLEEPING), erts_tse_wait,
            // erts_thr_progress_finalize_wait). A scheduler without a VM has no fallback
            // pollset and its first aux thread sleeps here too.
            None => {
                thr_progress::erts_thr_progress_prepare_wait(managed);
                let flgs = ssi::sched_spin_wait(ssi, 0);
                if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    let flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING);
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        crate::msacc::erts_msacc_set_state(MsaccState::Sleep);
                        while erts_tse_wait(ssi.event()) == libc::EINTR {}
                        crate::msacc::erts_msacc_set_state(MsaccState::Other);
                    }
                    erts_tse_return(ssi.event());
                }
                thr_progress::erts_thr_progress_finalize_wait(managed);
            }
        }
        ssi::sched_prep_spin_wait(ssi);
    }
}
