//! VM-independent process scheduling and ordered signal delivery.
//!
//! A VM process implements [`Task`]. Its heap and registers remain inside the
//! task; the scheduler only owns an opaque message envelope and typed signals.
//! Process-table lookups index lazily allocated pages and clone an epoch-protected
//! `Arc`; only slot allocation and reuse take a lock. A generation increment
//! prevents a recycled slot from resolving an old pid. Producers publish both
//! messages and signals through one MPSC head. Worker-local slabs batch events
//! by recipient; the receiver splices them into its inner queue.
//! Sends from one logical process must be serialized to preserve sender order.
//!
//! The real scheduler gives each worker a run queue (a Chase-Lev deque fed by a
//! queue for submissions from other threads) and steals from other run queues when idle.
//! The scheduler accounts for reductions. A task that leaves `ERTS_PSFLG_ACTIVE` set in its
//! state receives a fresh budget.
//!
//! Wake protocol: a process is QUEUED, RUNNING, WAITING, or EXITED. A sender
//! publishes its mailbox node before attempting WAITING -> QUEUED; only the
//! successful claimant enqueues it. A RUNNING receiver stores WAITING, probes
//! the mailbox, and claims WAITING -> QUEUED if input arrived. Mailbox publish
//! and probe, the WAITING store, and the sender's claim are SeqCst. Thus a
//! sender that misses WAITING must have published before the receiver's probe;
//! a receiver that misses the message leaves WAITING visible to the sender.
//!
//! Scheduling-statistics port: `erts/emulator/beam/erl_process.c`
//! (`erts_sched_stat`, `schedule`, and `erts_sched_stat_modify`), OTP-29.1.1.
//! The queue itself transfers message ownership with release/acquire ordering.
//!
//! Placement follows erts: a woken process joins the run queue it last ran on and only
//! that run queue's scheduler is woken, if it sleeps; a busy run queue wakes one more
//! scheduler through the wakeup-other check. A scheduler sleeps as erts' scheduler_wait
//! does: it publishes SLEEPING|WAITING in its sleep info (`ssi->flags`), spins, then commits
//! to a sleep on its thread event (or the scheduler pollset) and waits; `ssi_wake` clears the
//! flags and sets the event of a sleeper. An enqueue inserts under the run queue lock and wakes
//! after it unlocks; a scheduler publishes its flags under that lock after it found the queue
//! empty, so either it sees the work or the enqueuer sees the flags (erl_process.c add2runq,
//! scheduler_wait).
//!
//! ```
//! use arinsal_sched::{CP, Config, ErtsSchedulerData, Scheduler, Task};
//!
//! struct Echo {
//!     id: u64, // `p->common.id`, written by the process table.
//! }
//! impl Task for Echo {
//!     const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
//!     fn common_id_mut(&mut self) -> &mut u64 {
//!         &mut self.id
//!     }
//!     type Message = u64; // Replace with a VM heap-fragment envelope.
//!     type SchedulerData = ();
//!     fn run(
//!         c_p: &mut CP<'_, Self>,
//!         esdp: &ErtsSchedulerData<Self>,
//!         _budget: u32,
//!         _calls: &mut u32,
//!     ) {
//!         esdp.with_ctx(c_p, |_, ctx| {
//!             if let Some(event) = ctx.receive() {
//!                 let from = event.from();
//!                 if let arinsal_sched::Payload::Message(value) = event.into_value().payload {
//!                     let _ = ctx.send(from, value);
//!                 }
//!             }
//!             { let _ = ctx.clear_active_unless_queued(); }
//!         })
//!     }
//! }
//! let sched = crate::start_scheduler::<Echo>(Config::default());
//! let pid = sched.spawn(Echo { id: 0 }).unwrap();
//! sched.send(pid, pid, 42).unwrap();
//! ```
#[cfg(test)]
use arinsal_term_test_symbols as _;

mod aux_work_tmo;
mod balance;
mod debug_wait_raw;
pub mod erl_process_psd;
pub mod erl_time_sup;
mod mailbox;
mod misc_aux_work;
pub use misc_aux_work::{ErtsMiscAuxWorkArgument, ErtsMiscAuxWorkFunction};
mod msacc;
mod ports;
mod proc_ref;
mod process_lock;
pub use process_lock::{
    ERTS_P2P_FLG_ALLOW_OTHER_X, ERTS_P2P_FLG_TRY_LOCK, ERTS_PROC_LOCK_BTM, ERTS_PROC_LOCK_LINK,
    ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MSGQ, ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCK_TRACE,
    ERTS_PROC_LOCKS_ALL, ErtsProcLocks, Pid2ProcError, erts_pid2proc_opt,
};
mod ptab_slot;
pub mod raw;
mod run_queue;
mod sched_data_key;
/// Global scheduling statistics corresponding to `erts_sched_stat`.
pub mod sched_stat;
mod scheduler_proc_list;
mod sig_queue;
mod ssi;
mod sys_task_qs;
pub mod sys_time;
use arinsal_thr_progress as thr_progress;
mod thr_queue;
pub use thr_queue::{CleanState, ThrQueue};
mod timer;
pub mod twheel;
pub mod unique;

pub use mailbox::{InSignal, Incoming, psflg, pxsflg};
pub use msacc::{
    MsAccAction, MsAccSnapshot, MsAccStateGuard, erts_msacc_enabled, erts_msacc_init_thread,
    erts_msacc_push_and_set_state, erts_msacc_set_state,
};
pub use ports::{PortExecution, PortRunQueue, RunPort};
pub use ptab_slot::{Progress, ProgressSlot};
pub use sig_queue::{
    MessageQueueList, NextField, OwnedSignal, RECV_MARKER_TYPE_PRIO_Q_CONT,
    RECV_MARKER_TYPE_PRIO_Q_END, RECV_MARKER_TYPE_RECV, RECV_MARKER_TYPE_YIELD, RecvMarker,
    SigCont, SigContRef, SigContToken, SignalQueue, YieldAdjMsgQ,
};
pub use sys_task_qs::{ErtsProcSysTaskQs, HIGH_BIT, LOW_BIT, MAX_BIT, NORMAL_BIT};
pub use thr_progress::{
    ErtsThrPrgrLaterOp, ManagedThreadCallbacks, UnmanagedDelay, UnmanagedRegistration,
    erts_code_ix_finalize_wait, erts_thr_instruction_barrier, erts_thr_progress_active,
    erts_thr_progress_finalize_wait, erts_thr_progress_prepare_wait,
    erts_thr_progress_register_managed_thread, erts_thr_progress_register_unmanaged_thread,
    erts_thr_progress_unmanaged_delay, erts_thr_progress_update,
    outstanding_blocking_code_barriers,
};
use timer::BifTimerYieldCursor;
pub use timer::{BifTimerYieldState, PortTimerReceiver, TimeoutPos};

use arinsal_term::message::sigtag;
use arinsal_term::ptab::PtabIdRing;
pub use proc_ref::raw::ProcLockGuard;
use proc_ref::raw::{HeldMainLock, ProcLock};
pub use proc_ref::{CP, ProcRef, SignalProbe};
use proc_ref::{ErasedProcPtr, ProcPtr, TaskCell};
pub use sched_data_key::{
    ProcSchedData, SchedDataAddr, erts_get_scheduler_data, erts_get_scheduler_id,
    erts_proc_sched_data, erts_proc_sched_data_ref,
};
use scheduler_proc_list::{SchedulerProcList, SchedulerProcListEntry};
use ssi::{ERTS_SSI_FLG_SUSPENDED, ErtsSchedulerSleepInfo};
use std::any::Any;
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::fmt;
use std::rc::Rc;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence,
};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(test)]
pub(crate) mod timer_test_support {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    static LAST_PORT: AtomicUsize = AtomicUsize::new(0);
    static LAST_EPOCH: AtomicU64 = AtomicU64::new(0);

    pub(crate) fn reset_port_timeout() {
        LAST_PORT.store(0, Ordering::SeqCst);
        LAST_EPOCH.store(0, Ordering::SeqCst);
    }

    pub(crate) fn port_timeout() -> (usize, u64) {
        (
            LAST_PORT.load(Ordering::SeqCst),
            LAST_EPOCH.load(Ordering::SeqCst),
        )
    }

    #[unsafe(no_mangle)]
    pub extern "Rust" fn erts_port_timeout_proc(port: *mut (), epoch: u64, _tmr: u64) -> bool {
        LAST_PORT.store(port.addr(), Ordering::SeqCst);
        LAST_EPOCH.store(epoch, Ordering::SeqCst);
        // The test port never cancels its timer: the timeout always wins its word.
        true
    }
}
use timer::{
    BifTimerTree, CanceledTimerQueue, TimerPtr, TimerWalk, Wheel, with_scheduler_timer_service,
};

/// The scheduler pollset of `erl_check_io.c` (`ERTS_POLL_USE_SCHEDULER_POLLING`): frequently
/// re-enabled read descriptors are polled by the schedulers themselves.
pub trait SchedPoll: Send + Sync + 'static {
    /// `erts_check_io(ssi->psi, timeout)` on the scheduler pollset: handle ready descriptors
    /// (they schedule their port tasks), waiting up to `timeout` (`None` waits for an
    /// interrupt or an event).
    fn poll(&self, timeout: Option<Duration>);
    /// `erts_check_io_interrupt`.
    fn interrupt(&self, set: bool);
}

/// `sched_pollset` with `erts_port_task_outstanding_io_tasks`, the two globals
/// `prepare_for_sys_schedule` reads inline.
struct SchedPollset {
    poll: Box<dyn SchedPoll>,
    /// `erts_port_task_outstanding_io_tasks` (erl_port_task.c).
    outstanding_io_tasks: &'static AtomicUsize,
}

/// `ERTS_CONTEXT_REDS`.
const CONTEXT_REDS_SYS: u32 = 4000;

/// Convert elapsed dirty CPU scheduler time into reductions.
///
/// Port of erts/emulator/beam/erl_process.h (`erts_time2reds`), OTP-29.1.1.
pub fn erts_time2reds(elapsed: Duration) -> u64 {
    let microseconds = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    if microseconds == 0 {
        return 1;
    }
    microseconds.saturating_mul(u64::from((CONTEXT_REDS_SYS - 1) / 1000 + 1))
}

/// `erts_no_aux_work_threads`: one SSI per normal scheduler, plus the standard aux thread,
/// plus extra aux threads for dirty allocator instances. Default is one scheduler + aux.
// Port of erts/emulator/beam/erl_process.c:6218-6223 (`erts_no_aux_work_threads`), OTP-29.1.1.
static ERTS_NO_AUX_WORK_THREADS: AtomicU64 = AtomicU64::new(2);

/// `erts_no_aux_work_threads`.
// Port of erts/emulator/beam/erl_process.c (`erts_no_aux_work_threads`), OTP-29.1.1.
pub fn erts_no_aux_work_threads() -> u32 {
    ERTS_NO_AUX_WORK_THREADS.load(Ordering::Relaxed) as u32
}

/// `sched_pollset` (erl_check_io.c): set once when scheduler polling is enabled.
static SCHED_POLL: OnceLock<SchedPollset> = OnceLock::new();
/// `doing_sys_schedule`: one scheduler at a time owns the scheduler pollset.
static DOING_SYS_SCHEDULE: AtomicBool = AtomicBool::new(false);
/// `function_calls`: reductions since the last system-level check.
static FUNCTION_CALLS: AtomicU32 = AtomicU32::new(0);

/// `erts_check_io_interrupt(ssi->psi, 1)` on the scheduler pollset.
pub(crate) fn sched_poll_interrupt() {
    if let Some(set) = SCHED_POLL.get() {
        set.poll.interrupt(true);
    }
}

/// The fallback pollset (`flbk_pollset`, erl_check_io.c) the standard aux thread poll-sleeps
/// in (`ssi->psi = erts_create_pollset_thread(-2, tpd)`, `ERTS_POLL_USE_FALLBACK`); set once
/// by the VM's check_io before the schedulers start.
static AUX_POLL: OnceLock<Box<dyn SchedPoll>> = OnceLock::new();

/// `erts_check_io_interrupt(ssi->psi, 1)` of the standard aux thread: the fallback pollset.
pub(crate) fn aux_poll_interrupt() {
    if let Some(poll) = AUX_POLL.get() {
        poll.interrupt(true);
    }
}

/// Install the fallback pollset the standard aux thread polls while it sleeps.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io: flbk_pollset) and
// erl_process.c:3214-3222 (aux_thread: ssi->psi = erts_create_pollset_thread(-2, tpd)),
// OTP-29.1.1.
pub fn set_aux_poll(poll: Box<dyn SchedPoll>) {
    let _ = AUX_POLL.set(poll);
}

/// Install the scheduler pollset (`sched_pollset = erts_poll_create_pollset(...)`), with
/// `erts_port_task_outstanding_io_tasks` of the port task module.
pub fn set_sched_poll(poll: Box<dyn SchedPoll>, outstanding_io_tasks: &'static AtomicUsize) {
    let _ = SCHED_POLL.set(SchedPollset {
        poll,
        outstanding_io_tasks,
    });
}

/// `erts_sched_poll_enabled`: `sched_pollset != NULL`.
// Port of erts/emulator/sys/common/erl_check_io.h (erts_sched_poll_enabled), OTP-29.1.1.
#[inline(always)]
fn erts_sched_poll_enabled() -> Option<&'static SchedPollset> {
    SCHED_POLL.get()
}

/// Port of erts/emulator/beam/erl_process.c:3392-3405 (prepare_for_sys_schedule,
/// try_set_sys_scheduling) and erl_port_task.h (erts_port_task_have_outstanding_io_tasks),
/// OTP-29.1.1: claim the scheduler pollset unless an I/O task already waits for a scheduler.
#[inline(always)]
fn prepare_for_sys_schedule() -> Option<&'static SchedPollset> {
    let set = erts_sched_poll_enabled()?;
    let have_outstanding_io_tasks = || set.outstanding_io_tasks.load(Ordering::Acquire) != 0;
    while !have_outstanding_io_tasks()
        && DOING_SYS_SCHEDULE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        if !have_outstanding_io_tasks() {
            return Some(set);
        }
        clear_sys_scheduling();
    }
    None
}

fn clear_sys_scheduling() {
    FUNCTION_CALLS.store(0, Ordering::Release);
    DOING_SYS_SCHEDULE.store(false, Ordering::SeqCst);
}

/// The SSI flag positions from OTP-29.1.1, erl_process.h:299-316.
#[allow(dead_code)]
mod ssi_aux_work_flags {
    pub const ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP: u32 = 1 << 0;
    pub const ERTS_SSI_AUX_WORK_DD: u32 = 1 << 1;
    pub const ERTS_SSI_AUX_WORK_DD_THR_PRGR: u32 = 1 << 2;
    // The allocator (erl_alloc_util.c) produces and consumes the fix alloc bits itself.
    pub use arinsal_alloc::instances::{
        ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC, ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM,
    };
    pub const ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP: u32 = 1 << 5;
    pub const ERTS_SSI_AUX_WORK_CNCLD_TMRS: u32 = 1 << 6;
    pub const ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR: u32 = 1 << 7;
    pub const ERTS_SSI_AUX_WORK_ASYNC_READY: u32 = 1 << 8;
    pub const ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN: u32 = 1 << 9;
    pub const ERTS_SSI_AUX_WORK_MISC_THR_PRGR: u32 = 1 << 10;
    pub const ERTS_SSI_AUX_WORK_MISC: u32 = 1 << 11;
    pub const ERTS_SSI_AUX_WORK_SET_TMO: u32 = 1 << 12;
    pub const ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK: u32 = 1 << 13;
    pub const ERTS_SSI_AUX_WORK_YIELD: u32 = 1 << 14;
    pub const ERTS_SSI_AUX_WORK_REAP_PORTS: u32 = 1 << 15;
    pub const ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED: u32 = 1 << 16;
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

/// Queue one function and owned opaque argument on auxiliary thread `tid`.
///
/// TID 0 is the standard auxiliary thread; TIDs 1 and above are normal scheduler IDs.
// Port of erts/emulator/beam/erl_process.c:1940-1945 (erts_schedule_misc_aux_work), OTP-29.1.1.
pub fn erts_schedule_misc_aux_work(
    tid: usize,
    func: ErtsMiscAuxWorkFunction,
    arg: ErtsMiscAuxWorkArgument,
) {
    misc_aux_work::erts_schedule_misc_aux_work(tid, func, arg);
}

/// Per-thread auxiliary state. A normal scheduler stores this in its `esdp`; the standard
/// auxiliary thread has its own instance, like `aligned_aux_work_data[0]` in erts.
// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData), OTP-29.1.1.
struct ErtsAuxWorkData {
    sched_id: usize,
    ssi: Option<Arc<ErtsSchedulerSleepInfo>>,
    delayed_wakeup: DelayedAuxWorkWakeup,
    /// `current_thr_prgr`, `latest_wakeup`, and `later_op` of erl_process.h `ErtsAuxWorkData`.
    /// Mutated only by the owning scheduler thread, as `awdp` is in erts.
    later: UnsafeCell<thr_progress::AuxWorkLater>,
    dd_thr_prgr: Cell<Option<u64>>,
    /// `awdp->cncld_tmrs.thr_prgr`; present while CNCLD_TMRS_THR_PRGR is set.
    cncld_tmrs_thr_prgr: Cell<Option<u64>>,
    /// `awdp->misc.thr_prgr`; present while MISC_THR_PRGR is awaiting progress.
    misc_thr_prgr: Cell<Option<u64>>,
    /// `awdp->async_ready.thr_prgr`; present while async ready cleanup awaits progress.
    async_ready_thr_prgr: Cell<Option<u64>>,
    /// `awdp->debug.wait_completed`: the SSI flags still to clear and the callback to run then.
    debug_wait_completed: RefCell<DebugWaitCompleted>,
}

// Port of erts/emulator/beam/erl_process.h (ErtsDelayedAuxWorkWakeupJob), OTP-29.1.1.
#[derive(Clone, Copy)]
struct DelayedAuxWorkWakeupJob {
    sched: i32,
    aux_work: u32,
}

// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData.delayed_wakeup), OTP-29.1.1.
struct DelayedAuxWorkWakeup {
    next: Cell<u64>,
    sched2jix: Box<[Cell<i32>]>,
    jix: Cell<i32>,
    job: Box<[Cell<DelayedAuxWorkWakeupJob>]>,
}

const ERTS_DELAYED_WAKEUP_INFINITY: u64 = u64::MAX;
const ERTS_DELAYED_WAKEUP_REDUCTIONS: u64 = (CONTEXT_REDS_SYS / 2) as u64;

/// `awdp->debug.wait_completed.{flags,callback,arg}`.
// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData.debug.wait_completed), OTP-29.1.1.
struct DebugWaitCompleted {
    flags: u32,
    callback: Option<fn(*mut ())>,
    arg: *mut (),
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
    fn new(
        sched_id: usize,
        ssi: Option<Arc<ErtsSchedulerSleepInfo>>,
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

    // Port of erts/emulator/beam/erl_process.c:1767 (schedule_aux_work_wakeup), OTP-29.1.1.
    fn schedule_aux_work_wakeup<T: Task>(
        &self,
        esdp: &ErtsSchedulerData<T>,
        sched: usize,
        aux_work: u32,
    ) {
        let delayed = &self.delayed_wakeup;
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
                esdp.reductions()
                    .wrapping_add(ERTS_DELAYED_WAKEUP_REDUCTIONS),
            );
            ssi::set_aux_work_flags_wakeup_nob(
                self.ssi.as_deref().expect("normal scheduler sleep info"),
                ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP,
            );
        }
    }

    // Port of erts/emulator/beam/erl_process.c:1738 (handle_delayed_aux_work_wakeup), OTP-29.1.1.
    fn handle_delayed_aux_work_wakeup<T: Task>(
        &self,
        esdp: &ErtsSchedulerData<T>,
        aux_work: u32,
        waiting: bool,
    ) -> u32 {
        let delayed = &self.delayed_wakeup;
        if !waiting && delayed.next.get() > esdp.reductions() {
            return aux_work;
        }
        let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP;
        self.ssi
            .as_deref()
            .expect("normal scheduler sleep info")
            .aux_work
            .fetch_and(!flag, Ordering::SeqCst);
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

    fn later_mut(&self) -> &mut thr_progress::AuxWorkLater {
        // Owning scheduler thread only; erts mutates `awdp` through that pointer.
        thr_progress::raw::aux_work_later_mut(&self.later)
    }

    fn later_cell(&self) -> &UnsafeCell<thr_progress::AuxWorkLater> {
        &self.later
    }

    fn later_ref(&self) -> &thr_progress::AuxWorkLater {
        thr_progress::raw::aux_work_later_ref(&self.later)
    }
}

const QUEUED: u8 = 0;
/// `ERTS_PTMR_TIMEDOUT`: the receive timer fired; the receiver takes the timeout branch.
const PTMR_TIMEDOUT: u64 = u64::MAX;
const RUNNING: u8 = 1;
const WAITING: u8 = 2;
const EXITED: u8 = 3;

/// The `ERTS_PSFLG_*` bits that hold the scheduler's run state. `IN_RUNQ` and the `IN_PRQ_*` bits
/// are not part of it: they say which queue entries of the process exist, and outlive the
/// state (a process that ran from a proxy entry may wait while its own entry is still queued).
const RUN_STATE_MASK: u32 = psflg::ACTIVE | psflg::RUNNING | psflg::RUNNING_SYS | psflg::FREE;

/// `ERTS_PSFLG_RUNNING | ERTS_PSFLG_RUNNING_SYS | ERTS_PSFLG_DIRTY_RUNNING |
/// ERTS_PSFLG_DIRTY_RUNNING_SYS`: executing on some scheduler (erl_process.c `is_running`).
const ANY_RUNNING: u32 =
    psflg::RUNNING | psflg::RUNNING_SYS | psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS;

/// `ERTS_PSFLG_ACTIVE | ERTS_PSFLG_ACTIVE_SYS`: has Erlang work or system work (signals,
/// system tasks) to do on a normal scheduler (erl_process.c `is_active`).
const ANY_ACTIVE: u32 = psflg::ACTIVE | psflg::ACTIVE_SYS;

/// The state word bits of each run state but `QUEUED`: `RUNNING` is active and executing,
/// `WAITING` inactive, `EXITED` free. `QUEUED` is active and not running: queued, or kept
/// outside the run queues while suspended (check_enqueue_in_prio_queue).
// Port of erts/emulator/beam/erl_process.h:1231-1340 (ERTS_PSFLG_ACTIVE, ERTS_PSFLG_IN_RUNQ,
// ERTS_PSFLG_RUNNING, ERTS_PSFLG_FREE), OTP-29.1.1.
const fn run_state_bits(state: u8) -> u32 {
    match state {
        RUNNING => psflg::ACTIVE | psflg::RUNNING,
        EXITED => psflg::FREE,
        _ => 0,
    }
}

// `ERTS_PSFLG_RUNNING_SYS` is running and `ERTS_PSFLG_ACTIVE_SYS` active, as erts_schedule's
// `is_running` / `is_active` tests read them (erl_process.c:10070-10090), OTP-29.1.1.
const fn run_state_of(word: u32) -> u8 {
    if word & psflg::FREE != 0 {
        EXITED
    } else if word & (psflg::RUNNING | psflg::RUNNING_SYS) != 0 {
        RUNNING
    } else if word & ANY_ACTIVE != 0 {
        QUEUED
    } else {
        WAITING
    }
}

/// What `check_enqueue_in_prio_queue` decides for a process that becomes runnable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Enqueue {
    /// Already queued at the same or a higher priority: no new entry.
    Not,
    /// Enqueue the process struct itself (`IN_RUNQ` was clear).
    Real,
    /// The struct is already queued (at a lower priority): enqueue a proxy entry.
    Proxy,
}

/// Port of erts/emulator/beam/erl_process.c:6569 (check_enqueue_in_prio_queue), OTP-29.1.1:
/// update `word` for an entry at its actual priority (`aprio`, `ERTS_PSFLGS_GET_ACT_PRIO` of
/// the new word, 0..=3; the entry's priority is that of the returned word) unless the process
/// is already queued at the same or a higher priority. The `IN_PRQ_*` bit and `PRQ_PRIO` are
/// indexed by the priority itself, so low and normal have bits of their own although they
/// share the normal run queue (enqueue_process).
///
/// A suspended process without system work gets no entry (erl_process.c:6582-6590): it keeps
/// `ERTS_PSFLG_ACTIVE` outside every run queue until a resume, which comes as a signal and
/// so queues it with `ERTS_PSFLG_ACTIVE_SYS`.
fn check_enqueue(word: &mut u32) -> Enqueue {
    let prio = psflg::act_prio(*word);
    if *word & (psflg::SUSPENDED | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) == psflg::SUSPENDED
    {
        return Enqueue::Not;
    }
    let qbit = 1_u32 << prio;
    // The highest priority queue the process is in; a bit out of range when in none.
    let in_prq = ((*word & psflg::IN_PRQ_MASK) >> psflg::IN_PRQ_OFFSET) | (1 << 4);
    let max_qbit = in_prq.isolate_lowest_one();
    if qbit >= max_qbit {
        return Enqueue::Not;
    }
    *word |= qbit << psflg::IN_PRQ_OFFSET;
    if *word & psflg::IN_RUNQ != 0 {
        return Enqueue::Proxy;
    }
    *word = (*word & !psflg::PRQ_PRIO_MASK) | psflg::IN_RUNQ | (prio << psflg::PRQ_PRIO_OFFSET);
    Enqueue::Real
}

/// What a change of `p->state` decided: the run queue entry (`enqueue`, `None` for
/// `ERTS_ENQUEUE_NOT`), the state word the change replaced (erts `a`) and the one it stored
/// (`*statep = n`). The runnable-process profile reads both.
// Port of erts/emulator/beam/erl_process.c:6899-7158 (change_proc_schedule_state,
// active_sys_enqueue: the `enqueue` result, `a` and `*statep`), OTP-29.1.1.
#[derive(Clone, Copy)]
struct StateChange {
    enqueue: Option<Enqueue>,
    before: u32,
    after: u32,
    /// `a & fail_state` when `active_sys_enqueue` refused the change, else zero.
    failed: u32,
}

impl StateChange {
    fn new(enqueue: Enqueue, before: u32, after: u32) -> Self {
        Self {
            enqueue: (enqueue != Enqueue::Not).then_some(enqueue),
            before,
            after,
            failed: 0,
        }
    }

    /// The state `state` has a bit of `fail_state`: nothing was stored.
    fn refused(state: u32, failed: u32) -> Self {
        Self {
            failed,
            ..Self::unchanged(state)
        }
    }

    /// Nothing was stored: the word `state` was already as the change wants it.
    fn unchanged(state: u32) -> Self {
        Self::new(Enqueue::Not, state, state)
    }

    /// `*enq_prio_p`: the priority of the entry, the actual priority of the stored word
    /// (check_enqueue_in_prio_queue).
    fn enq_prio(&self) -> usize {
        psflg::act_prio(self.after) as usize
    }

    /// `change_proc_schedule_state`'s test for a process that became runnable: active and not
    /// suspended now, and it was neither active-and-unsuspended nor doing work before.
    fn activated(&self) -> bool {
        (self.after & (psflg::SUSPENDED | psflg::ACTIVE)) == psflg::ACTIVE
            && (self.before & (psflg::SUSPENDED | psflg::ACTIVE)) != psflg::ACTIVE
            && self.before & (psflg::ACTIVE_SYS | ANY_RUNNING) == 0
    }

    /// `active_sys_enqueue`'s test for a process it activated: a change was made, and the state
    /// replaced had no work in progress and was inactive or suspended.
    fn sys_activated(&self) -> bool {
        self.before != self.after
            && self.before & (psflg::ACTIVE_SYS | ANY_RUNNING) == 0
            && (self.before & psflg::ACTIVE == 0 || self.before & psflg::SUSPENDED != 0)
    }
}

/// A system task `schedule_process_sys_task` could not queue: `fail_state` is the `a & fail_state`
/// bits that refused it ([`psflg::FREE`] when the process does not exist), and the caller keeps
/// the task, as erts' callers do (`notify_sys_task_executed`, `dispatch_system_task`).
pub struct SysTaskRefused<S> {
    /// The refusing bits of the state word.
    pub fail_state: u32,
    /// The task, not queued.
    pub task: S,
}

/// What `active_sys_enqueue` returns: the state word it ended with (`n`) and, when the process
/// refused the change, the failing bits and the task it did not link.
struct SysEnqueued<S> {
    state: u32,
    refused: Option<(u32, Option<S>)>,
}

/// The run state view of the process state word. Every change is a read-modify-write of
/// the whole word, so the signal-queue bits set concurrently by senders are kept.
// Port of erts/emulator/beam/erl_process.c:6899 (change_proc_schedule_state: a cmpxchg
// loop over `p->state`), OTP-29.1.1.
struct RunStateWord<'a>(&'a AtomicU32);

impl RunStateWord<'_> {
    fn load(&self, order: Ordering) -> u8 {
        run_state_of(self.0.load(order))
    }

    /// The inactivation of ERTS_CONTINUE_EXIT_DONE: the process becomes `EXITED`. A real entry
    /// still queued (the process ran through a proxy) gets a reference of its own, which the
    /// dequeue that finds it free takes over ([`execute_process`]).
    // Port of erts/emulator/beam/erl_process.c:14715-14745 (erts_continue_exit_process:
    // erts_proc_inc_refc before the cmpxchg when ERTS_PSFLG_IN_RUNQ is set, erts_proc_dec_refc
    // when the entry left the run queue before the cmpxchg), OTP-29.1.1.
    fn exit_done<T: Task>(&self, process: ProcPtr<T>) {
        let mut refc_inced: Option<ProcRef<T>> = None;
        let mut a = self.0.load(Ordering::SeqCst);
        loop {
            let n = a & !RUN_STATE_MASK | run_state_bits(EXITED);
            if n & psflg::IN_RUNQ != 0 && refc_inced.is_none() {
                refc_inced = Some(process.inc_refc());
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => {
                    if n & psflg::IN_RUNQ != 0 {
                        // Held by the queued entry from here on.
                        std::mem::forget(refc_inced.take());
                    }
                    break;
                }
                Err(current) => a = current,
            }
        }
        // An entry dequeued between the first read and the cmpxchg: the reference goes.
        drop(refc_inced);
    }

    /// Port of erts/emulator/beam/erl_process.c:6899 (change_proc_schedule_state), OTP-29.1.1:
    /// apply `clear` then `set` to `p->state` and decide the run-queue entry. `resume_process`
    /// calls this with `clear = ERTS_PSFLG_SUSPENDED` and `set = 0`: an already-active process
    /// that is not executing is enqueued once the suspend bit drops.
    fn change_proc_schedule_state(&self, clear: u32, set: u32) -> StateChange {
        let mut a = self.0.load(Ordering::SeqCst);
        loop {
            if a & (psflg::FREE | psflg::ACTIVE) == psflg::FREE {
                return StateChange::unchanged(a);
            }
            let mut n = (a & !clear) | set;
            let mut enqueue = Enqueue::Not;
            if (n & (psflg::SUSPENDED | ANY_RUNNING | psflg::IN_RUNQ | psflg::ACTIVE))
                == psflg::ACTIVE
                || (n & (psflg::RUNNING | psflg::RUNNING_SYS | psflg::EXITING)) == psflg::EXITING
            {
                enqueue = check_enqueue(&mut n);
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return StateChange::new(enqueue, a, n),
                Err(current) => {
                    if enqueue == Enqueue::Not && n == current {
                        return StateChange::new(enqueue, current, n);
                    }
                    a = current;
                }
            }
        }
    }

    /// Set `ERTS_PSFLG_ACTIVE` (a message, a timeout, a resume) and decide whether the process
    /// needs an entry at `prio`: only an active process that is neither executing nor in a run
    /// queue does. `None` when no entry is to be made: already active, free, executing (the
    /// schedule-out sees `ACTIVE` and queues it) or already queued. The first read of the word
    /// decides, and the swap retries only while other bits change.
    // Port of erts/emulator/beam/erl_process.c:6899-7005 (change_proc_schedule_state with
    // set_state_flags = ERTS_PSFLG_ACTIVE, as schedule_process calls it), OTP-29.1.1.
    // A suspended process gets ACTIVE and no entry: check_enqueue_in_prio_queue decides it.
    fn wake(&self, known: Option<u32>) -> StateChange {
        // The state word the sender's own read-modify-write produced is the first guess;
        // an active receiver then needs no further access to the shared word.
        let mut a = match known {
            Some(word) => word,
            None => self.0.load(Ordering::SeqCst),
        };
        loop {
            if a & (psflg::FREE | psflg::ACTIVE) != 0 {
                // Free and not active is never scheduled; active needs nothing.
                return StateChange::unchanged(a);
            }
            let mut n = a | psflg::ACTIVE;
            let mut enqueue = Enqueue::Not;
            if n & (ANY_RUNNING | psflg::IN_RUNQ | psflg::ACTIVE) == psflg::ACTIVE {
                enqueue = check_enqueue(&mut n);
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return StateChange::new(enqueue, a, n),
                Err(current) => a = current,
            }
        }
    }

    /// Set `ERTS_PSFLG_ACTIVE_SYS` plus `enable` (`ERTS_PSFLG_ACTIVE` when messages came with
    /// the signals) for non-message signals to handle or a system task to run, elevate the
    /// actual priority to the task's `task_prio`, and decide whether the process needs an entry
    /// at `prio`: any process not executing does, unless already queued there. A state with a
    /// bit of `fail_state` is refused. A child its creator has not yet scheduled is enqueued
    /// like any other process; the scheduler that dequeues it waits for its main lock, which the
    /// creator holds until it calls `schedule_process`.
    // Port of erts/emulator/beam/erl_process.c:7028-7158 (active_sys_enqueue: the cmpxchg loop;
    // `erts_proc_sys_schedule` calls it with fail_state = ERTS_PSFLG_FREE and no task),
    // OTP-29.1.1.
    fn sys_schedule(
        &self,
        known: Option<u32>,
        enable: u32,
        fail_state: u32,
        task_prio: Option<u32>,
    ) -> StateChange {
        let enable = enable | psflg::ACTIVE_SYS;
        let mut a = match known {
            Some(word) => word,
            None => self.0.load(Ordering::SeqCst),
        };
        loop {
            if a & fail_state != 0 {
                return StateChange::refused(a, a & fail_state);
            }
            let mut n = a | enable;
            if let Some(task_prio) = task_prio
                && psflg::act_prio(a) > task_prio
            {
                // Elevate the priority for the system task.
                n = (n & !psflg::ACT_PRIO_MASK) | (task_prio << psflg::ACT_PRIO_OFFSET);
            }
            let mut enqueue = Enqueue::Not;
            if a & ANY_RUNNING == 0 {
                // check_enqueue_in_prio_queue: the entry goes to the actual priority of `n`.
                enqueue = check_enqueue(&mut n);
            }
            if n == a && enqueue == Enqueue::Not {
                return StateChange::unchanged(a);
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return StateChange::new(enqueue, a, n),
                Err(current) => a = current,
            }
        }
    }

    /// The state transition of a normal scheduler's schedule-out of the process it ran:
    /// `ERTS_PSFLG_RUNNING` / `ERTS_PSFLG_RUNNING_SYS` cleared, `ERTS_PSFLG_ACTIVE_SYS` set while
    /// signals or system tasks are left (`SIG_Q`, `NMSG_SIG_IN_Q`, `SYS_TASKS`) and cleared
    /// once none are, and an entry at `prio` decided for a process still active
    /// (`ACTIVE` or `ACTIVE_SYS`). Returns the new state word and the entry; a process with
    /// neither bit waits.
    // Port of erts/emulator/beam/erl_process.c:6695-6800 (schedule_out_process on a normal
    // scheduler: set_psflags / unset_psflags, the one place ERTS_PSFLG_ACTIVE_SYS is cleared,
    // check_enqueue_in_prio_queue), OTP-29.1.1.
    ///
    /// `unset` is erts' `unset_psflags` ([`schedule_out_unset_psflags`]), applied in the same
    /// change, so a normal scheduler that takes the entry finds the process no longer running.
    /// `a` is the caller's read of the word (erts `a = *statep`).
    #[inline(always)]
    fn schedule_out_process(&self, mut a: u32, unset: u32) -> (u32, Enqueue) {
        const SYS_WORK: u32 = psflg::SIG_Q | psflg::NMSG_SIG_IN_Q | psflg::SYS_TASKS;
        loop {
            debug_assert_eq!(run_state_of(a), RUNNING);
            let mut n = a;
            let mut enqueue = Enqueue::Not;
            if a & (psflg::ACTIVE_SYS | SYS_WORK) == psflg::ACTIVE_SYS {
                n &= !psflg::ACTIVE_SYS;
            }
            if a & SYS_WORK != 0 && a & (psflg::ACTIVE_SYS | psflg::FREE) == 0 {
                n |= psflg::ACTIVE_SYS;
            }
            n &= !unset;
            if n & (ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS) != 0 {
                enqueue = check_enqueue(&mut n);
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return (n, enqueue),
                Err(current) => a = current,
            }
        }
    }

    /// `ERTS_PSFLG_RUNNING_SYS` to `ERTS_PSFLG_RUNNING` once the schedule-in system work is
    /// done: `Ok` with the new word when the process has Erlang work (`ACTIVE`) or is exiting;
    /// `Err` with the word read when it has none and is to be scheduled out.
    // Port of erts/emulator/beam/erl_process.c:10377-10404 (erts_schedule: the cmpxchg loop
    // after execute_sys_tasks), OTP-29.1.1.
    fn running_sys_to_running(&self) -> Result<u32, u32> {
        let mut state = self.0.load(Ordering::SeqCst);
        loop {
            debug_assert_ne!(state & psflg::RUNNING_SYS, 0);
            if state & (psflg::SUSPENDED | psflg::ACTIVE) != psflg::ACTIVE
                && state & psflg::EXITING == 0
            {
                return Err(state);
            }
            let n = (state & !psflg::RUNNING_SYS) | psflg::RUNNING;
            match self
                .0
                .compare_exchange_weak(state, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Ok(n),
                Err(current) => state = current,
            }
        }
    }

    /// A running process with work for the dirty run queue of `kind` schedules out to it:
    /// `RUNNING` is cleared, the `DIRTY_*_PROC` bit set and the entry decided in one change.
    /// No `IN_PRQ` bit is set; a dirty run queue keeps its own in `xstate`
    /// ([`ProcShared::fin_dirty_enq_s_change`]).
    // Port of erts/emulator/beam/erl_process.c:6489-6529 (check_dirty_enqueue_in_prio_queue)
    // as schedule_out_process (erl_process.c:6695-6820) reaches it through
    // check_enqueue_in_prio_queue, OTP-29.1.1: the process struct takes the entry unless it is
    // already in a run queue (`IN_RUNQ`), then a proxy does.
    fn yield_running_dirty(
        &self,
        kind: DirtyKind,
        prio: usize,
        user_prio: usize,
        unset: u32,
        order: Ordering,
    ) -> Enqueue {
        // erl_process.c:6744-6763: `unset_psflags` goes in the same change.
        let mut decision = Enqueue::Not;
        let _ = self.0.fetch_update(order, load_order(order), |mut word| {
            debug_assert_eq!(run_state_of(word), RUNNING);
            word = (word & !unset) | kind.state_flag();
            // Port of erl_process.c:6512, OTP-29.1.1: the process struct can represent the
            // dirty entry only when the actual priority still matches the user priority.
            if word & psflg::IN_RUNQ != 0 || prio != user_prio {
                decision = Enqueue::Proxy;
            } else {
                word = (word & !psflg::PRQ_PRIO_MASK)
                    | psflg::IN_RUNQ
                    | ((prio as u32) << psflg::PRQ_PRIO_OFFSET);
                decision = Enqueue::Real;
            }
            Some(word)
        });
        decision
    }

    /// Dequeue an entry enqueued at priority `prio` and start running the process if it is
    /// runnable: `true` when it runs. A real entry clears `IN_RUNQ`; a proxy leaves it, as the
    /// process struct is still queued.
    // Port of erts/emulator/beam/erl_process.c:9990-10100 (erts_schedule execute_process:
    // psflg_band_mask clears the IN_PRQ bit of the queue and IN_RUNQ unless the entry is a
    // proxy), OTP-29.1.1.
    /// Also returns the state word the transition stored.
    fn claim(&self, proxy: bool, prio: usize) -> (bool, u32) {
        self.claim_masked(proxy, !(psflg::IN_PRQ_OFFSET_BIT << prio), false)
    }

    /// [`Self::claim`] for an entry of a dirty run queue: `psflg_band_mask` keeps every
    /// `IN_PRQ` bit (erl_process.c:10046-10052); the caller clears the `xstate` bit.
    fn claim_dirty(&self, proxy: bool) -> (bool, u32) {
        self.claim_masked(proxy, !0, true)
    }

    /// A normal scheduler does not run a process with dirty work: erts schedules it out to its
    /// dirty run queue (erl_process.c:10233 "Migrate to dirty scheduler"); here the process
    /// already has its dirty entry, so the normal entry is only consumed.
    /// Also returns the state word the transition stored.
    fn claim_masked(&self, proxy: bool, band_mask: u32, dirty_sched: bool) -> (bool, u32) {
        let mut runs = false;
        let mut new = 0;
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |mut word| {
                word &= band_mask;
                if !proxy {
                    word &= !psflg::IN_RUNQ;
                }
                // Port of erts/emulator/beam/erl_process.c:10070-10118 (erts_schedule:
                // `is_active`, `is_running`; a normal scheduler sets ERTS_PSFLG_RUNNING_SYS
                // when ERTS_PSFLG_ACTIVE_SYS is set, ERTS_PSFLG_RUNNING otherwise), OTP-29.1.1.
                let active = if dirty_sched {
                    ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS
                } else {
                    ANY_ACTIVE
                };
                // `is_suspended`: suspend does not affect active-sys.
                let suspended = word
                    & (psflg::SUSPENDED | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS)
                    == psflg::SUSPENDED;
                runs = word & active != 0
                    && !suspended
                    && word & (ANY_RUNNING | psflg::FREE) == 0
                    && (dirty_sched || word & psflg::DIRTY_WORK == 0);
                if runs {
                    if dirty_sched {
                        word |= psflg::RUNNING | psflg::DIRTY_RUNNING;
                    } else if word & psflg::ACTIVE_SYS != 0 {
                        word |= psflg::RUNNING_SYS;
                    } else {
                        word |= psflg::RUNNING;
                    }
                    // Port of erts/emulator/beam/erl_process.c (erts_dirty_process_main /
                    // fetch_sys_task): a dirty scheduler that takes a process with a system
                    // task executes it as DIRTY_RUNNING_SYS.
                    if dirty_sched && word & psflg::DIRTY_ACTIVE_SYS != 0 {
                        word = (word & !psflg::DIRTY_ACTIVE_SYS) | psflg::DIRTY_RUNNING_SYS;
                    }
                }
                new = word;
                Some(word)
            });
        (runs, new)
    }
}

/// `(non-message, message)` of one signal node: which notification its enqueue makes
/// (erts_proc_notify_new_sig or erts_proc_notify_new_message).
fn signal_kind<M: InSignal>(signal: &OwnedSignal<M>) -> (bool, bool) {
    let nonmsg = mailbox::non_message_signal(signal);
    (nonmsg, !nonmsg)
}

/// The load ordering that may accompany a store with `order`.
const fn load_order(order: Ordering) -> Ordering {
    match order {
        Ordering::SeqCst => Ordering::SeqCst,
        Ordering::AcqRel | Ordering::Acquire => Ordering::Acquire,
        _ => Ordering::Relaxed,
    }
}

const PID_LIMIT: u32 = 1 << 28;
/// `ERTS_RUNQ_BOUND_FLAG`: bit 0 of `p->run_queue`, set while the process is bound to the run
/// queue the rest of the word names.
// Port of erts/emulator/beam/erl_process.h:246 (ERTS_RUNQ_BOUND_FLAG), OTP-29.1.1.
const RUNQ_BOUND_FLAG: usize = 1;

/// `p->run_queue` of a process on run queue `rq`, bound to it when `bound`.
const fn runq_word(rq: usize, bound: bool) -> usize {
    (rq << 1) | bound as usize
}

/// The run queue and the bound flag of a `p->run_queue` word.
const fn runq_of(word: usize) -> (usize, bool) {
    (word >> 1, word & RUNQ_BOUND_FLAG != 0)
}

/// The sentinel pid for an absent sender: erts' `am_undefined` where a `Pid` is required.
///
/// Not a live process-table id. Identifier data `0` is the first pid erts hands out
/// (`<0.0.0>`), so the sentinel is the invalid element (`ERTS_PTAB_ID_DATA_MASK`), which
/// `erts_ptab_new_element` never returns.
// Port of erts/emulator/beam/erl_nif.c:963 (`from = c_p ? c_p->common.id : am_undefined`)
// and erl_ptab.h (`ERTS_PTAB_INVALID_DATA`), OTP-29.1.1.
// The invalid data is all ones, which the index permutation maps to itself under every layout.
pub const UNDEFINED_PID: Pid = Pid::from_pixdata(arinsal_term::ptab::PTAB_INVALID_DATA);

/// OTP 29.1.1's default microstate categories for this build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum MsaccState {
    /// Scheduler auxiliary work.
    Aux = 0,
    /// Polling and descriptor checks.
    CheckIo = 1,
    /// Erlang process execution.
    Emulator = 2,
    /// Garbage collection.
    Gc = 3,
    /// Scheduler work outside process execution.
    Other = 4,
    /// Port driver work.
    Port = 5,
    /// Scheduler sleeping.
    Sleep = 6,
}

pub const MSACC_STATE_COUNT: usize = 7;

/// Local pid: the tagged pid word (`Eterm`) erts passes everywhere. The word carries the
/// permuted table data (`pixdata`), so the table index is a mask of it and identity is a word
/// compare (erts/emulator/beam/erl_ptab.h, erts_ptab_pixdata2pix; erl_process.h,
/// erts_proc_lookup_raw). The unpermuted data is decoded only for printing and ordering.
///
/// Ordering follows the data, as erts compares internal pids
/// (erts/emulator/beam/utils.c:1768, erts_cmp_compound), OTP-29.1.1.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct Pid {
    id: arinsal_term::Term,
}

impl Ord for Pid {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.data().cmp(&other.data())
    }
}

impl PartialOrd for Pid {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Debug for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<0.{}.{}>", self.number(), self.serial())
    }
}

pub(crate) fn signal_buffer_slot(from: arinsal_term::Term) -> usize {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10284 (`erts_internal_hash(from)`),
    // OTP-29.1.1.
    arinsal_term::internal_hash(from) as usize
}

impl From<Pid> for arinsal_term::Term {
    #[inline]
    fn from(pid: Pid) -> Self {
        pid.id
    }
}

impl Pid {
    /// Pid from its number (at most 28 bits) and serial.
    pub fn new(number: u32, serial: u32) -> Self {
        debug_assert!(number <= arinsal_term::ptab::MAX_INTERNAL_PID_NUMBER);
        Self::from_data((u64::from(serial) << arinsal_term::ptab::PID_NUM_SIZE) | u64::from(number))
    }

    /// Pid from process-table data.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_make_id), OTP-29.1.1.
    #[inline]
    pub fn from_data(data: u64) -> Self {
        Self {
            id: arinsal_term::Term::pid_from_data(data),
        }
    }

    /// Process-table data.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_id2data), OTP-29.1.1.
    #[inline]
    pub fn data(self) -> u64 {
        arinsal_term::ptab::process_table_layout().pixdata2data(self.pixdata())
    }

    /// The permuted table data stored in the word (`internal_pid_data`).
    #[inline]
    pub const fn pixdata(self) -> u64 {
        self.id.word() >> 4
    }

    /// Pid from the permuted table data of its word (`make_internal_pid`).
    #[inline]
    pub const fn from_pixdata(pixdata: u64) -> Self {
        Self {
            id: arinsal_term::Term::pid_from_pixdata(pixdata),
        }
    }

    /// The tagged pid word (`common.id`).
    #[inline]
    pub const fn word(self) -> u64 {
        self.id.word()
    }

    /// Number printed as `N` in `<0.N.S>`.
    pub fn number(self) -> u32 {
        (self.data() & arinsal_term::ptab::MAX_INTERNAL_PID_NUMBER as u64) as u32
    }

    /// Serial printed as `S` in `<0.N.S>`.
    pub fn serial(self) -> u32 {
        (self.data() >> arinsal_term::ptab::PID_NUM_SIZE) as u32
    }

    /// Convert to the term crate's tagged local pid.
    #[inline]
    pub fn to_term(self) -> Option<arinsal_term::Term> {
        Some(self.id)
    }

    /// Whether this is the sentinel for an absent sender (`am_undefined` in erts'
    /// `enif_send` when `c_p == NULL`). A live pid, including `<0.0.0>`, is not absent.
    #[inline]
    pub const fn is_undefined(self) -> bool {
        self.id.word() == UNDEFINED_PID.id.word()
    }

    /// The local pid held in an `Eterm` slot that holds only internal pids, such as a local
    /// link's or monitor's `other.item` (erts uses the word as it is).
    #[inline]
    pub fn from_internal(term: arinsal_term::Term) -> Self {
        debug_assert!(term.is_pid(), "not an internal pid: {:#x}", term.word());
        Self { id: term }
    }

    /// A tagged local pid.
    #[inline]
    pub fn from_term(term: arinsal_term::Term) -> Option<Self> {
        term.is_pid().then_some(Self { id: term })
    }
}

/// Scheduler-facing priority; interpretation of Erlang process flags belongs to the VM.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Priority {
    Max,
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    fn index(self) -> usize {
        match self {
            Self::Max => 0,
            Self::High => 1,
            Self::Normal => 2,
            Self::Low => 3,
        }
    }

    fn from_index(index: u8) -> Self {
        match index {
            0 => Self::Max,
            1 => Self::High,
            2 => Self::Normal,
            _ => Self::Low,
        }
    }
}

/// An object shared by the origin and target halves of one monitor (erts' `ErtsMonitorData`). The
/// scheduler does not look inside it; the VM downcasts it. Identity, not content, decides equality.
#[derive(Clone)]
pub struct SharedPayload(pub std::sync::Arc<dyn std::any::Any + Send + Sync>);

impl fmt::Debug for SharedPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SharedPayload")
    }
}

impl PartialEq for SharedPayload {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedPayload {}

/// Control signals delivered in the same stream as messages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Signal<M: SignalMessage> {
    /// Link half queued as the signal itself, as `erts_proc_sig_send_link` does. The half
    /// the receiver keeps carries no option flags: `link/2` options (`priority`) apply to the
    /// linker's own half only (bif.c link_opt: `rlnk = erts_link_internal_create(.., c_p)`).
    Link,
    /// Apply trace flags ahead of the link signal that carries the same ordered update.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sig_enqueue_trace,
    // ERTS_SIG_Q_OP_TRACE_CHANGE_STATE), OTP-29.1.1.
    TraceChangeState(SharedPayload),
    /// Unlink request carrying its acknowledgement id.
    Unlink(u64),
    /// A remote process links the receiver: the payload is the proc half of the external link
    /// the distribution entry created, queued as the signal itself (erts queues `&ldp->proc`,
    /// dist.c DOP_LINK, erts_proc_sig_send_link). The VM downcasts the payload.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_LINK,
    // ERTS_LNK_TYPE_DIST_PROC), OTP-29.1.1.
    DistLink(SharedPayload),
    /// A remote process unlinks the receiver (`DOP_UNLINK_ID`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_unlink,
    // ERTS_SIG_Q_OP_UNLINK with ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
    DistUnlink(Box<DistUnlinkOp>),
    /// A remote process acknowledges the receiver's unlink (`DOP_UNLINK_ID_ACK`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_unlink_ack,
    // ERTS_SIG_Q_OP_UNLINK_ACK with ERTS_SIG_Q_TYPE_DIST_LINK), OTP-29.1.1.
    DistUnlinkAck(Box<DistUnlinkOp>),
    /// `is_process_alive` request: the receiver answers `{Ref, true}` to the sender once it
    /// handles the signal (`{Ref, false}` when it is exiting). The value is the reference id.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_IS_ALIVE), OTP-29.1.1.
    IsAlive(u64),
    /// `process_info/1,2` request for another process: the receiver answers `{Ref, Info}` to
    /// the sender. Boxed: the request is rare and would otherwise widen every queued event.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_PROCESS_INFO), OTP-29.1.1.
    ProcessInfo(Box<ProcessInfoRequest<M>>),
    /// `erts_internal:group_leader/3` request: the receiver sets its group leader and answers
    /// `{Ref, true}` to the sender.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_GROUP_LEADER), OTP-29.1.1.
    GroupLeader(Box<GroupLeaderRequest>),
    /// `erts_proc_sig_send_rpc_request`: the receiver runs `func(arg)` and answers
    /// `{Ref, Result}` to the sender when a reply was asked for.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_RPC), OTP-29.1.1.
    Rpc(Box<RpcRequest>),
    /// Acknowledgement for the link protocol's unlink operation.
    UnlinkAckSignal(u64),
    /// Monitor request carrying its target half as the signal node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor), OTP-29.1.1.
    Monitor { half: M::MonitorHalf },
    /// Opaque monitor request, used for NIF resources without a process monitor allocation.
    MonitorOpaque {
        reference: u64,
        shared: Box<SharedPayload>,
    },
    /// Suspend monitor activation: the suspender's `SuspendMonitor` (erl_proc_sig_queue.c
    /// handle_suspend, erl_process.c:9140). The target applies it and marks the monitor active.
    Suspend { shared: SharedPayload },
    /// Suspend monitor release: the suspender dropped its last suspend, or exited (erl_proc_sig_queue.c:6609).
    SuspendRelease { shared: SharedPayload },
    /// The suspendee of a suspend monitor exited: the suspender drops its half (erts
    /// monitor-down of an ERTS_MON_TYPE_SUSPEND monitor, erl_process.c:13809).
    SuspendDown { shared: SharedPayload },
    /// Internal resume: undo one suspend the process took on itself (erl_process.c:9402 erts_resume).
    SuspendResume,
    /// Internal suspend of the receiving process, taken from another process (erts_suspend on a
    /// process the caller does not run as). The receiver applies it to itself.
    SuspendInternal,
    /// Synchronous or tagged suspend reply request (erl_proc_sig_queue.c:3192
    /// erts_proc_sig_send_sync_suspend): queued behind the suspend, the target sends `{tag, reply}`
    /// to `requester` once it handled everything before it, patching the result to its state.
    /// Boxed: the request is rare and would otherwise widen every queued event.
    SyncSuspend(Box<SyncSuspendRequest<M>>),
    /// `Monitor` could not be published because the target exited first.
    MonitorNoproc(u64),
    /// Monitor half returned as `noproc` when the target was already gone.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
    MonitorDownHalf { half: M::MonitorHalf },
    /// Demonitor request carrying a VM reference.
    Demonitor(u64),
    /// A remote process demonitors the receiver (`DOP_DEMONITOR_P`): the reference of the
    /// target half in the receiver's monitor tree.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_demonitor,
    // ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR), OTP-29.1.1.
    DistDemonitor(u64),
    /// Demonitor request carrying its origin half, as erts queues the `ErtsMonitor` node.
    DemonitorOrigin(M::MonitorHalf),
    /// Exit signal (`exit/2`) carrying an opaque reason envelope.
    Exit(Box<M>),
    /// Exit signal of a link: removes the receiver's link to the sender.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4640 (ERTS_SIG_Q_OP_EXIT_LINKED), OTP-29.1.1.
    ExitLinked(Box<M>),
    /// Exit signal whose origin is a process on another node (`DOP_EXIT`, `DOP_EXIT2`, or the
    /// `noconnection` exit of a link whose connection went down).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_link_exit,
    // erts_proc_sig_send_dist_exit, erts_proc_sig_send_link_exit_noconnection), OTP-29.1.1.
    DistExit(Box<DistExitSignal<M>>),
    /// Port exit signal preserving the port term used as the signal origin.
    /// Boxed: the signal is rare and would otherwise widen every queued event.
    PortExit(Box<PortExitSignal<M>>),
    /// A port links the receiver: the receiver inserts its half of the link, keyed by the port
    /// id (`prt->common.id`). A port has no pid to send `Link` from.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_LINK with a port origin),
    // OTP-29.1.1.
    PortLink(arinsal_term::Term),
    /// A port drops its link to the receiver: the receiver removes its half.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK with a port origin),
    // OTP-29.1.1.
    PortUnlink(arinsal_term::Term),
    /// A port confirms an unlink operation, identified so a stale acknowledgement cannot remove
    /// a newer link to the same port (erts `ERTS_SIG_Q_OP_UNLINK_ACK`).
    PortUnlinkAck {
        port: arinsal_term::Term,
        unlink_id: u64,
    },
    /// Monitor DOWN signal carrying an opaque reason envelope.
    MonitorDown { reference: u64, reason: Box<M> },
    /// Monitor DOWN signal whose reason is an immediate term, carried by value.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:2836-2900 (erts_proc_sig_send_monitor_down),
    // OTP-29.1.1: an immediate reason travels in the signal itself, with no allocation.
    MonitorDownImmediate { reference: u64, reason: u64 },
    /// Monitor DOWN message the sender already built (a non-immediate reason, erl_proc_sig_queue.c:2836-2900).
    MonitorDownMsg { reference: u64, message: Box<M> },
    /// Ask a process to copy terms from a retiring literal area.
    /// Boxed: the request is rare and would otherwise widen every queued event.
    LiteralAreaCopy(Box<LiteralAreaCopyRequest<M>>),
    /// Execute the process-signal blocking callback on the target process.
    ProcSigBlock(i64),
    /// Reply to a distributed `spawn_request`: the receiver creates the link, adjusts the
    /// monitor and queues the reply message in one step, or, when exiting, answers with its
    /// exit reason. The VM keeps the reply data in the payload; it also queues the
    /// `noconnection` outcome of a request whose connection went down this way (erts: the
    /// monitor-down signal of the spawn-pending monitor).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3247 (erts_proc_sig_send_dist_spawn_reply,
    // ERTS_SIG_Q_OP_DIST_SPAWN_REPLY), OTP-29.1.1.
    DistSpawnReply(SharedPayload),
    /// `ERTS_SIG_Q_OP_FLUSH`: a non-message marker the process inserts in its own outer
    /// queue so `handle_incoming` stops once every signal that preceded it is handled.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3533-3538 (`ERTS_SIG_Q_OP_FLUSH`),
    // OTP-29.1.1.
    Flush,
}

/// The fields of [`Signal::DistExit`] (`ErtsExitSignalData` with an external `from`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DistExitSignal<M: SignalMessage> {
    /// `xsigd->from`.
    pub from: arinsal_term::raw::InlineExternalPid,
    /// `ERTS_SIG_Q_OP_EXIT_LINKED` rather than `ERTS_SIG_Q_OP_EXIT`.
    pub linked: bool,
    /// `ERTS_SIG_LNK_X_FLAG_CONNECTION_LOST` with `xsigd->u.link.connection_id`: set only on
    /// the `noconnection` exit of a link, which must not dissolve a link made over a newer
    /// connection.
    pub connection_lost: Option<u32>,
    /// `xsigd->reason`.
    pub reason: M,
}

/// The fields of [`Signal::DistUnlink`] and [`Signal::DistUnlinkAck`] (`ErtsSigDistUnlinkOp`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DistUnlinkOp {
    /// `nodename`: the node the operation arrived from.
    pub nodename: u32,
    /// `connection_id` of the connection it arrived on.
    pub connection_id: u32,
    /// `local`.
    pub local: Pid,
    /// `remote`.
    pub remote: arinsal_term::raw::InlineExternalPid,
    /// `id`.
    pub id: u64,
}

/// The fields of [`Signal::GroupLeader`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupLeaderRequest {
    /// The reply reference id.
    pub id: u64,
    /// The new group leader.
    pub leader: Pid,
}

/// The fields of [`Signal::Rpc`] (erts `ErtsProcSigRPC`). `id` is the reply reference, `None`
/// when the requester wants no reply (`requester = NIL`); `call` carries the `func` and `arg`
/// the receiver runs, which the VM downcasts.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:213 (ErtsProcSigRPC), OTP-29.1.1.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RpcRequest {
    /// The reply reference id.
    pub id: Option<u64>,
    /// `func` and `arg`.
    pub call: SharedPayload,
}

/// The fields of [`Signal::ProcessInfo`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessInfoRequest<M: SignalMessage> {
    /// The reply reference id.
    pub id: u64,
    /// The requested item or item list; `None` for `process_info/1`.
    pub items: Option<M>,
}

/// The fields of [`Signal::SyncSuspend`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncSuspendRequest<M: SignalMessage> {
    pub requester: Pid,
    pub tag: M,
    /// Atom index of the reply when the target is suspended.
    pub reply: u32,
    pub async_: bool,
}

/// The fields of [`Signal::PortExit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortExitSignal<M: SignalMessage> {
    pub port: M,
    pub reason: M,
}

/// The fields of [`Signal::LiteralAreaCopy`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiteralAreaCopyRequest<M: SignalMessage> {
    pub area_id: u64,
    pub request: M,
    pub how: LiteralCopyHow,
    pub requester: Pid,
    /// `ErtsCLAData.yield`, allocated only after a normal signal-handler yield.
    pub yield_data: Option<Box<YieldAdjMsgQ<Event<M>>>>,
}

/// Phase of a literal-area copy request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiteralCopyHow {
    /// Drain earlier signals and inspect process roots.
    Init,
    /// Check whether literal copying needs a collection.
    CheckGc,
    /// Collect and copy every remaining reference.
    NeedGc,
}

/// Ordered contents of a process mailbox.
pub enum Payload<M: SignalMessage> {
    Message(M),
    Signal(Signal<M>),
}

/// The value of one message or signal node. The sender (`Eterm from` of the erts signal or
/// message: a pid, a port id, `am_system` or `am_undefined`, erl_message.c erts_queue_message)
/// and the kind (`ErtsSignalCommon.tag`) are in the node header, not here.
pub struct Event<M: SignalMessage> {
    /// Opaque message or typed control signal.
    pub payload: Payload<M>,
}

impl<M: SignalMessage> Payload<M> {
    /// The tag word of the node that carries this value (`ERTS_PROC_SIG_MAKE_TAG`; a message
    /// tag for a message or timer). A priority message or a message sent through an alias is
    /// an `ERTS_SIG_Q_OP_ALTACT_MSG` signal (erl_proc_sig_queue.c, handle_altact_msg).
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_MSG,
    // ERTS_SIG_Q_OP_*), OTP-29.1.1.
    #[inline]
    pub fn tag(&self) -> usize {
        use arinsal_term::message::sigtag::{self, *};
        match self {
            Self::Message(message) if message.is_altact_msg() => {
                make_tag(OP_ALTACT_MSG, TYPE_UNDEFINED, 0)
            }
            Self::Message(_) => msg_tag(false),
            Self::Signal(signal) => {
                let (op, ty) = signal.op_type();
                sigtag::make_tag(op, ty, 0)
            }
        }
    }
}

impl<M: SignalMessage> Signal<M> {
    /// `(ERTS_SIG_Q_OP_*, ERTS_SIG_Q_TYPE_*)` of this signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_Q_OP_*, ERTS_SIG_Q_TYPE_*),
    // OTP-29.1.1. Signals with no erts counterpart (`Alias`, `Unalias`, `ProcSigBlock`) take the
    // closest operation.
    pub fn op_type(&self) -> (u32, u32) {
        use arinsal_term::message::sigtag::*;
        match self {
            Self::Link => (OP_LINK, TYPE_LNK_PROC),
            Self::PortLink(_) => (OP_LINK, TYPE_LNK_PORT),
            Self::DistLink(_) => (OP_LINK, TYPE_LNK_DIST_PROC),
            Self::TraceChangeState(_) => (OP_TRACE_CHANGE_STATE, TYPE_UNDEFINED),
            Self::Unlink(_) | Self::PortUnlink(_) => (OP_UNLINK, TYPE_UNDEFINED),
            Self::DistUnlink(_) => (OP_UNLINK, TYPE_DIST_LINK),
            Self::UnlinkAckSignal(_) | Self::PortUnlinkAck { .. } => {
                (OP_UNLINK_ACK, TYPE_UNDEFINED)
            }
            Self::DistUnlinkAck(_) => (OP_UNLINK_ACK, TYPE_DIST_LINK),
            Self::Rpc(_) | Self::ProcSigBlock(_) => (OP_RPC, TYPE_UNDEFINED),
            Self::IsAlive(_) => (OP_IS_ALIVE, TYPE_UNDEFINED),
            Self::ProcessInfo(_) => (OP_PROCESS_INFO, TYPE_UNDEFINED),
            Self::GroupLeader(_) => (OP_GROUP_LEADER, TYPE_UNDEFINED),
            Self::Monitor { .. } | Self::MonitorOpaque { .. } => (OP_MONITOR, TYPE_MON_PROC),
            Self::Suspend { .. } => (OP_MONITOR, TYPE_MON_SUSPEND),
            Self::SuspendRelease { .. } => (OP_DEMONITOR, TYPE_MON_SUSPEND),
            Self::Demonitor(_) | Self::DemonitorOrigin(_) => (OP_DEMONITOR, TYPE_MON_PROC),
            Self::DistDemonitor(_) => (OP_DEMONITOR, TYPE_DIST_PROC_DEMONITOR),
            Self::SuspendDown { .. } => (OP_MONITOR_DOWN, TYPE_MON_SUSPEND),
            Self::MonitorNoproc(_)
            | Self::MonitorDownHalf { .. }
            | Self::MonitorDown { .. }
            | Self::MonitorDownImmediate { .. }
            | Self::MonitorDownMsg { .. } => (OP_MONITOR_DOWN, TYPE_MON_PROC),
            Self::SuspendResume | Self::SuspendInternal | Self::SyncSuspend(_) => {
                (OP_SYNC_SUSPEND, TYPE_UNDEFINED)
            }
            Self::Exit(_) => (OP_EXIT, TYPE_UNDEFINED),
            Self::ExitLinked(_) | Self::PortExit(_) => (OP_EXIT_LINKED, TYPE_UNDEFINED),
            Self::DistExit(exit) => (
                if exit.linked { OP_EXIT_LINKED } else { OP_EXIT },
                TYPE_UNDEFINED,
            ),
            Self::LiteralAreaCopy(_) => (OP_ADJ_MSGQ, TYPE_CLA),
            Self::DistSpawnReply(_) => (OP_DIST_SPAWN_REPLY, TYPE_UNDEFINED),
            Self::Flush => (OP_FLUSH, TYPE_UNDEFINED),
        }
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming and
// erts_proc_sig_destroy switch on ERTS_PROC_SIG_OP(tag) and read the host structure).
impl<M: SignalMessage> arinsal_term::message::SignalHost for Event<M> {
    const STATE_WORD_DELTA: Option<isize> = M::STATE_WORD_DELTA;
    unsafe fn take_host(
        tag: usize,
        from: arinsal_term::Term,
        header: std::ptr::NonNull<u8>,
    ) -> Self {
        // SAFETY: the contract of `SignalHost::take_host`, passed on.
        let signal = unsafe { M::take_host(tag, from, header) };
        Event {
            payload: Payload::Signal(signal),
        }
    }
}

/// A message envelope as the signal queue sees it.
pub trait SignalMessage: Send + 'static {
    /// The concrete shared allocation used by process monitor halves.
    type MonitorData: arinsal_alloc::typed::FixAllocRefCount + Send + Sync + 'static;
    /// One specific origin or target monitor node, as carried by an erts monitor signal.
    type MonitorHalf: Send + 'static;
    /// `ErtsProcSysTask`: a system task, queued on `p->sys_task_qs` under `ERTS_PROC_LOCK_STATUS`.
    type SysTask: Send + 'static;
    /// `ErtsTracer`: the tracer a tracer reference (`ErtsTracerRef.tracer`) names.
    type Tracer: Clone + Send + 'static;
    /// The non-owning session pointer stored in `ErtsTracerRef.session`.
    type TraceSession: Clone + Send + Sync + 'static;
    /// An owning reference for a tracer-ref snapshot that outlives the tracee lock.
    type TraceSessionOwner: Clone + Send + Sync + 'static;
    /// [`SignalHost::STATE_WORD_DELTA`](arinsal_term::message::SignalHost::STATE_WORD_DELTA)
    /// of this message type's in-queues: [`state_word_delta`] of the one task type whose
    /// prefix holds `p->state` ([`Task::STATE_IN_PREFIX`]).
    const STATE_WORD_DELTA: Option<isize> = None;
    /// The reference stored in a monitor half (`ErtsMonitorData.ref`).
    fn monitor_reference(half: &Self::MonitorHalf) -> u64;
    /// Take an owning reference while the stored pointer is protected by `tracee`.
    fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner>;
    /// A priority message or a message sent through an alias: erts sends it as an
    /// `ERTS_SIG_Q_OP_ALTACT_MSG` non-message signal (erl_proc_sig_queue.c, handle_altact_msg),
    /// OTP-29.1.1.
    fn is_altact_msg(&self) -> bool {
        false
    }
    /// The queue node of a non-message signal sent by `from`. A signal may live in storage of
    /// its own, as erts queues a monitor's own node as the monitor signal
    /// (erl_proc_sig_queue.c, erts_proc_sig_send_monitor); the default allocates a node.
    fn signal_node(from: arinsal_term::Term, signal: Signal<Self>) -> OwnedSignal<Event<Self>>
    where
        Self: Sized,
    {
        plain_event_node(from, Payload::Signal(signal))
    }

    /// The signal of a node that is the header of its host structure: erts reads the host
    /// structure in place by `ERTS_PROC_SIG_OP(tag)` (erl_proc_sig_queue.c,
    /// erts_proc_sig_handle_incoming); the value layer makes the signal from it and gives the
    /// structure to it. A message type without host structures never queues such a node.
    ///
    /// # Safety
    ///
    /// `header` is a node written by `OwnedSignal::host_node` with this `tag` and `from`, not taken
    /// out before.
    unsafe fn take_host(
        _tag: usize,
        _from: arinsal_term::Term,
        _header: std::ptr::NonNull<u8>,
    ) -> Signal<Self>
    where
        Self: Sized,
    {
        unreachable!("this message type queues no host-overlaid signal nodes")
    }
}

/// The `ErtsTracerRef` list of a message's task type.
pub type ErtsTracerRefs<M> =
    Vec<ErtsTracerRef<<M as SignalMessage>::Tracer, <M as SignalMessage>::TraceSession>>;

/// An owning snapshot of a task's `ErtsTracerRef` list.
pub type ErtsTracerRefOwners<M> =
    Vec<ErtsTracerRef<<M as SignalMessage>::Tracer, <M as SignalMessage>::TraceSessionOwner>>;

/// The queue node of `payload` sent by `from` (`erts_alloc_message` for a message).
fn event_node<M: SignalMessage>(
    from: arinsal_term::Term,
    payload: Payload<M>,
) -> OwnedSignal<Event<M>> {
    match payload {
        Payload::Signal(signal) => M::signal_node(from, signal),
        payload => plain_event_node(from, payload),
    }
}

/// Give the message in `node` the tag its attributes (priority, alias) decide, after the sender
/// set them on the allocated node.
// Port of erts/emulator/beam/erl_message.c (erts_send_message: the message becomes an
// ERTS_SIG_Q_OP_ALTACT_MSG signal when it is sent through an alias or with priority),
// OTP-29.1.1.
pub fn event_node_set_tag<M: SignalMessage>(node: &mut OwnedSignal<Event<M>>) {
    let tag = node.payload.tag();
    node.set_tag(tag);
}

/// The ordinary node of `payload` sent by `from`, with an inline heap fragment of `words`
/// (`erts_alloc_message(sz, &hp)`).
pub fn plain_event_node_with_fragment<M: SignalMessage>(
    from: arinsal_term::Term,
    payload: Payload<M>,
    words: usize,
) -> OwnedSignal<Event<M>> {
    OwnedSignal::with_heap_fragment(payload.tag(), from, Event { payload }, words)
}

/// The ordinary (allocated, value-carrying) node of `payload` sent by `from`.
pub fn plain_event_node<M: SignalMessage>(
    from: arinsal_term::Term,
    payload: Payload<M>,
) -> OwnedSignal<Event<M>> {
    OwnedSignal::new(payload.tag(), from, Event { payload })
}

/// Zero-content monitor data for scheduler tests and marker message types.
pub struct EmptyMonitorData(std::sync::atomic::AtomicU32);

impl arinsal_alloc::typed::FixAllocRefCount for EmptyMonitorData {
    const ALLOCATION_TYPE: arinsal_alloc::typed::ErtsAlcType =
        arinsal_alloc::typed::ErtsAlcType::MONITOR;

    fn reference_count(&self) -> &std::sync::atomic::AtomicU32 {
        &self.0
    }
}

impl SignalMessage for () {
    type MonitorData = EmptyMonitorData;
    type Tracer = ();
    type TraceSession = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type TraceSessionOwner = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type MonitorHalf = ();
    type SysTask = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }

    fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
        Some(std::sync::Arc::clone(session))
    }
}
impl SignalMessage for u32 {
    type MonitorData = EmptyMonitorData;
    type Tracer = ();
    type TraceSession = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type TraceSessionOwner = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type MonitorHalf = ();
    type SysTask = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }

    fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
        Some(std::sync::Arc::clone(session))
    }
}
impl SignalMessage for u64 {
    type MonitorData = EmptyMonitorData;
    type Tracer = ();
    type TraceSession = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type TraceSessionOwner = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type MonitorHalf = ();
    type SysTask = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }

    fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
        Some(std::sync::Arc::clone(session))
    }
}
impl SignalMessage for usize {
    type MonitorData = EmptyMonitorData;
    type Tracer = ();
    type TraceSession = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type TraceSessionOwner = std::sync::Arc<dyn std::any::Any + Send + Sync>;
    type MonitorHalf = ();
    type SysTask = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }

    fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
        Some(std::sync::Arc::clone(session))
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_MSG: messages, including
// timer timeouts, versus non-message signals), OTP-29.1.1.
impl<M: SignalMessage> InSignal for Event<M> {
    fn tag(&self) -> usize {
        self.payload.tag()
    }
}

/// Dirty scheduler class a process is scheduled out to (`ERTS_PSFLG_DIRTY_CPU_PROC` /
/// `ERTS_PSFLG_DIRTY_IO_PROC` in `p->state`).
///
/// Port of erts/emulator/beam/erl_process.h (`ERTS_SCHED_DIRTY_CPU`, `ERTS_SCHED_DIRTY_IO`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirtyKind {
    /// Dirty CPU scheduler pool.
    Cpu,
    /// Dirty I/O scheduler pool.
    Io,
}

impl DirtyKind {
    /// `ERTS_PXSFLGS_IN_CPU_PRQ_MASK_OFFSET` / `ERTS_PXSFLGS_IN_IO_PRQ_MASK_OFFSET`
    /// (erl_process.h:1418-1419).
    fn xstate_prq_offset(self) -> u32 {
        match self {
            Self::Cpu => 0,
            Self::Io => 4,
        }
    }

    /// `ERTS_PSFLG_DIRTY_CPU_PROC` / `ERTS_PSFLG_DIRTY_IO_PROC`.
    fn state_flag(self) -> u32 {
        match self {
            Self::Cpu => psflg::DIRTY_CPU_PROC,
            Self::Io => psflg::DIRTY_IO_PROC,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Io => 1,
        }
    }
}

/// Type of the scheduler thread executing the caller.
///
/// Port of erts/emulator/beam/erl_process.h:290 (`ErtsSchedType`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerType {
    /// A normal scheduler, or a thread that is no scheduler at all.
    Normal,
    /// A dirty CPU scheduler.
    DirtyCpu,
    /// A dirty I/O scheduler.
    DirtyIo,
}

impl SchedulerType {
    /// Whether this is a dirty scheduler type.
    pub fn is_dirty(self) -> bool {
        self != Self::Normal
    }
}

impl From<DirtyKind> for SchedulerType {
    fn from(kind: DirtyKind) -> Self {
        match kind {
            DirtyKind::Cpu => Self::DirtyCpu,
            DirtyKind::Io => Self::DirtyIo,
        }
    }
}

/// Zero-based index of the normal scheduler running on the calling thread, like
/// `erts_get_scheduler_id() - 1` (`esdp->no - 1`); `None` on other threads.
pub fn current_normal_scheduler() -> Option<usize> {
    sched_data_key::with_head(|esdp| esdp.worker).flatten()
}

/// `erts_no_schedulers` as seen from a scheduler thread; `None` on other threads.
pub fn current_normal_scheduler_count() -> Option<usize> {
    sched_data_key::with_head(|_| unique::normal_scheduler_count() as usize)
}

/// `esdp->match_pseudo_process`: the pseudo process (heap, stack, variables) match
/// specifications run on, created on first use and kept by its scheduler. Its type belongs
/// to the ETS crate above this one, so the slot holds it type-erased.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.match_pseudo_process),
// OTP-29.1.1.
#[derive(Default)]
pub(crate) struct MatchPseudoProcess(Cell<Option<Box<dyn Any>>>);

/// The match pseudo process of the calling scheduler (`esdp->match_pseudo_process`), taken
/// out of its slot for one match run: `None` on a thread that is no scheduler (erts keeps that
/// thread's one under `match_pseudo_process_key`), `Some(None)` before the first run here.
// Port of erts/emulator/beam/erl_db_util.c:498 (get_match_pseudo_process), OTP-29.1.1.
pub fn erts_take_match_pseudo_process<P: Any>() -> Option<Option<Box<P>>> {
    sched_data_key::with_head(|esdp| {
        esdp.match_pseudo_process
            .0
            .take()
            .and_then(|mpsp| mpsp.downcast::<P>().ok())
    })
}

/// Put back the match pseudo process taken by [`erts_take_match_pseudo_process`]; gives it
/// back on a thread that is no scheduler.
pub fn erts_put_match_pseudo_process<P: Any>(mpsp: Box<P>) -> Result<(), Box<P>> {
    let mut mpsp = Some(mpsp);
    sched_data_key::with_head(|esdp| {
        esdp.match_pseudo_process
            .0
            .set(mpsp.take().map(|mpsp| mpsp as Box<dyn Any>));
    });
    mpsp.map_or(Ok(()), Err)
}

/// Scheduler type of the calling thread, `erts_get_scheduler_data()->type`; a thread that is
/// no scheduler reports [`SchedulerType::Normal`].
pub fn current_scheduler_type() -> SchedulerType {
    sched_data_key::with_head(|esdp| esdp.sched_type).unwrap_or(SchedulerType::Normal)
}

/// The binding state held across `fork()` by `erts_sched_bind_atfork_prepare`.
pub struct AtForkBinding {
    #[cfg(target_os = "linux")]
    unbind: bool,
    #[cfg(target_os = "linux")]
    _cpuinfo_lock: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

/// Prepare a fork by holding `cpuinfo_rwmtx` when the calling scheduler is CPU-bound.
// Port of erts/emulator/beam/erl_cpu_topology.c:812-819 (erts_sched_bind_atfork_prepare), OTP-29.1.1.
pub fn erts_sched_bind_atfork_prepare<T: Task>() -> AtForkBinding {
    #[cfg(target_os = "linux")]
    {
        let unbind = erts_get_scheduler_data::<T, _>(|esdp| {
            esdp.cpu_id.get().is_some_and(|cpu| cpu.is_some())
        })
        .unwrap_or(false);
        let lock = unbind.then(|| {
            CPUINFO_BIND_LOCK
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        AtForkBinding {
            unbind,
            _cpuinfo_lock: lock,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = std::marker::PhantomData::<T>;
        AtForkBinding {}
    }
}

/// Restore the forked child's scheduler thread to the affinity inherited at VM startup.
// Port of erts/emulator/beam/erl_cpu_topology.c:822-830 (erts_sched_bind_atfork_child), OTP-29.1.1.
pub fn erts_sched_bind_atfork_child(binding: &AtForkBinding) {
    #[cfg(target_os = "linux")]
    if binding.unbind
        && let Some(inherited) = CPUINFO_AFFINITY.get().and_then(Option::as_ref)
    {
        let _ = rustix::thread::sched_setaffinity(None, inherited);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = binding;
}

/// Release the parent side of the fork's CPU topology read lock.
// Port of erts/emulator/beam/erl_cpu_topology.c:833-839 (erts_sched_bind_atfork_parent), OTP-29.1.1.
pub fn erts_sched_bind_atfork_parent(binding: AtForkBinding) {
    drop(binding);
}

/// Run `f` on the pending signal slot of the normal scheduler running the caller: `local` when
/// the caller has it, else the calling thread's (`erts_get_scheduler_data()`, then
/// `is_normal_sched`). `None` off a normal scheduler, which holds no pending signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1081-1082 (proc_queue_signal: `esdp =
// erts_get_scheduler_data(); is_normal_sched = ...`), OTP-29.1.1.
#[inline(always)]
fn with_pending_slot<T: Task, R>(
    local: Option<&Local<T>>,
    f: impl FnOnce(&PendingSlot<T::Message>) -> R,
) -> Option<R> {
    match local {
        Some(local) => Some(f(&local.pending_signal)),
        None => sched_data_key::erts_get_scheduler_data::<T, _>(|esdp| {
            esdp.local.as_deref().map(|local| f(&local.pending_signal))
        })
        .flatten(),
    }
}

/// `esdp->pending_signal`: the held process monitor signal and its target's tagged id word.
/// `to` is [`Self::NO_TARGET`] exactly while `sig` is empty, so the check every send makes is
/// one load.
// Port of erts/emulator/beam/erl_process.h:729-735 (ErtsSchedulerData_.pending_signal: `sig`,
// `to`), OTP-29.1.1.
pub(crate) struct PendingSlot<M: SignalMessage> {
    sig: Cell<Option<OwnedSignal<Event<M>>>>,
    /// `Eterm to`.
    to: Cell<u64>,
}

impl<M: SignalMessage> Default for PendingSlot<M> {
    fn default() -> Self {
        Self {
            sig: Cell::new(None),
            to: Cell::new(Self::NO_TARGET),
        }
    }
}

impl<M: SignalMessage> PendingSlot<M> {
    /// `THE_NON_VALUE`: no pid word is zero.
    const NO_TARGET: u64 = 0;

    /// Take the held signal and its target (`sig = NULL; to = THE_NON_VALUE`).
    fn take(&self) -> Option<(Pid, OwnedSignal<Event<M>>)> {
        let to = self.to.replace(Self::NO_TARGET);
        if to == Self::NO_TARGET {
            return None;
        }
        self.sig.take().map(|sig| (Pid::from_pixdata(to >> 4), sig))
    }

    /// Take the held signal when it is for `to` (`esdp->pending_signal.to != receiver->common.id`).
    // Port of erts/emulator/beam/erl_message.c:469-476 (prepend_pending_sig_maybe), OTP-29.1.1.
    #[inline(always)]
    fn take_for(&self, to: u64) -> Option<OwnedSignal<Event<M>>> {
        if self.to.get() != to {
            return None;
        }
        self.to.set(Self::NO_TARGET);
        self.sig.take()
    }

    /// Hold `sig` for `to`, returning the signal it replaces with its target.
    fn replace(&self, to: Pid, sig: OwnedSignal<Event<M>>) -> Option<(Pid, OwnedSignal<Event<M>>)> {
        let previous = self.to.replace(to.word());
        let sig = self.sig.replace(Some(sig))?;
        Some((Pid::from_pixdata(previous >> 4), sig))
    }
}

/// A VM process or a benchmark dummy task.
pub trait Task: Send + 'static {
    /// Opaque message envelope owned by the receiving process.
    type Message: SignalMessage;
    /// Task-side part of one scheduler's data: `esdp->registers`, created with the scheduler
    /// data and reached through `esdp` ([`erts_sched_registers`]) by the slice and by the code
    /// it calls. Shared access only: whatever the task mutates in it is a `Cell` or behind
    /// its own raw module, so no exclusive borrow is held while the slice runs.
    type SchedulerData: Default + 'static;
    /// Offset from `c_p` of `p->common.id`, the tagged pid word: the `u64` field that
    /// [`Task::common_id_mut`] returns. The process table writes it once before the process
    /// is published and every lookup compares it (erl_ptab.h `ErtsPTabElementCommon.id`).
    const COMMON_ID_OFFSET: usize;
    /// `p->common.id`, the task's field at [`Task::COMMON_ID_OFFSET`].
    fn common_id_mut(&mut self) -> &mut u64;
    /// The process prefix holds `p->state` (`NativeAbi.state` at this offset from `c_p`).
    const STATE_IN_PREFIX: bool = false;
    /// Offset of `p->state` from `c_p` when [`Self::STATE_IN_PREFIX`].
    const STATE_WORD_OFFSET: usize = 0;
    /// The process's own probe into its struct, handed over once when the struct is
    /// initialized, before the process is published (erl_create_process fills `c_p`'s fields).
    // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
    fn set_signal_probe(&mut self, _probe: SignalProbe<Self::Message>) {}
    /// Offset from `c_p` of `p->psd` (an `AtomicPtr<ErtsPSD>` field of the task), when the
    /// task has process-specific data. Another thread reaches it there without the main lock,
    /// under the lock its slot needs ([`RunCtx::erts_psd`]).
    // Port of erts/emulator/beam/erl_process.h (`erts_atomic_t psd` in `struct process`),
    // OTP-29.1.1.
    const PSD_OFFSET: Option<usize> = None;
    /// Execute the process `c_p` cooperatively, consuming at most `budget` reductions
    /// (`p->fcalls = reds`), on the scheduler whose data is `esdp`, and store in `calls` the reductions the slice used
    /// (`REDS_IN - FCALLS` from `c_p->fcalls`, or the dirty scheduler's own count), which
    /// the scheduler passes on to `erts_schedule(esdp, p, calls)`.
    ///
    /// The slice ends with its outcome in `c_p->state`, as erts code leaves it for
    /// `schedule_out_process`: `ERTS_PSFLG_ACTIVE` still set yields, cleared (`wait`,
    /// beam_jit_wait_locked) waits, `ERTS_PSFLG_DIRTY_CPU_PROC` / `ERTS_PSFLG_DIRTY_IO_PROC`
    /// (erts_schedule_bif, erl_nif.c schedule_dirty_nif) or `ERTS_PSFLG_DIRTY_ACTIVE_SYS`
    /// continue on a dirty scheduler, `ERTS_PSFLG_FREE` ends the process. A receive timeout is
    /// set during the slice ([`erts_set_proc_timer_term`]).
    ///
    /// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule returns the process to
    /// run to process_main, which keeps `esdp` at hand), OTP-29.1.1.
    fn run(c_p: &mut CP<'_, Self>, esdp: &ErtsSchedulerData<Self>, budget: u32, calls: &mut u32)
    where
        Self: Sized;
    /// The scheduler loop of a normal scheduler (erts `process_main(esdp)`). The default is
    /// the loop of beam_emu.c; a task with generated code runs its generated loop, which calls
    /// [`erts_schedule_c_abi`] at every `schedule_next`.
    ///
    /// Port of erts/emulator/beam/erl_process.c (sched_thread_func: `process_main(esdp)`),
    /// OTP-29.1.1.
    fn process_main(esdp: &ErtsSchedulerData<Self>) -> !
    where
        Self: Sized,
    {
        process_main_emu(esdp)
    }
    /// The rest of `erts_schedule`'s schedule-in of the selected process `c_p`, after
    /// `p->scheduler_data = esdp`: trace_schedule_in of a traced process, the per-scheduler state the
    /// process runs with until its schedule-out, `p->fcalls = reds`, then on a normal
    /// scheduler the `ERTS_PSFLG_RUNNING_SYS` work (signal handling, system tasks) and the
    /// schedule-in GC check. Returns `false` for erts' `goto sched_out_proc`: the process does
    /// not execute, `erts_schedule` schedules it out with the `calls` reductions stored there.
    /// Either way `calls` gets the reductions the RUNNING_SYS work used (`context_reds -
    /// reds`); a process that runs has them counted at once (erl_process.c:10437-10447).
    /// A dirty scheduler ignores the result (erts_dirty_process_main runs its job).
    ///
    /// Port of erts/emulator/beam/erl_process.c:10232-10440 (erts_schedule), OTP-29.1.1.
    fn schedule_in(
        _c_p: &mut CP<'_, Self>,
        _esdp: &ErtsSchedulerData<Self>,
        _reds: u32,
        _calls: &mut u32,
    ) -> bool
    where
        Self: Sized,
    {
        true
    }
    /// `p->reds += actual_reds`: the reductions of the slice that was scheduled out, less
    /// `esdp->virtual_reds`.
    // Port of erts/emulator/beam/erl_process.c:9700 (erts_schedule: `p->reds +=
    // actual_reds`), OTP-29.1.1.
    fn add_reds(&mut self, _actual_reds: u64) {}
    /// `if (ERTS_IS_P_TRACED_FL(p, F_TRACE_CALLS | F_TRACE_SCHED_EXIT | F_TRACE_SCHED |
    /// F_TRACE_SCHED_PROCS)) trace_schedule_out(p, state)` of the process scheduled out.
    // Port of erts/emulator/beam/erl_process.c:9715-9718 (erts_schedule), OTP-29.1.1.
    fn trace_schedule_out(_c_p: &mut CP<'_, Self>, _esdp: &ErtsSchedulerData<Self>)
    where
        Self: Sized,
    {
    }
    /// `erts_system_profile_flags.runnable_procs`: whether the state changes that make a process
    /// runnable or inactive report to the system profiler. The enqueue paths read it once to
    /// decide whether to take `ERTS_PROC_LOCK_STATUS` around the change.
    // Port of erts/emulator/beam/erl_trace.c (erts_system_profile_flags), OTP-29.1.1.
    fn runnable_procs_profiled() -> bool {
        false
    }
    /// Offset from `c_p` of `p->current`, the pointer to the `ErtsCodeMFA` of the function the
    /// process is in, which another thread reads without the main lock
    /// ([`Task::profile_runnable_proc`]).
    // Port of erts/emulator/beam/erl_process.h (`const ErtsCodeMFA *current`), OTP-29.1.1.
    const CURRENT_OFFSET: Option<usize> = None;
    /// Offset from `c_p` of `p->i`, the word holding the process' code address.
    // Port of erts/emulator/beam/erl_process.h (`ErtsCodePtr i`), OTP-29.1.1.
    const CODE_I_OFFSET: Option<usize> = None;
    /// `profile_runnable_proc(p, status)`: a runnable-process profile event of the process `id`
    /// (`active` or `inactive`) to the system profiler. `current` and `i` are `p->current` and
    /// `p->i`, read without the main lock; `delay` is the thread progress delay that keeps the
    /// code they point into from being purged until the function has been read.
    // Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc), OTP-29.1.1.
    fn profile_runnable_proc(
        _id: Pid,
        _exiting: bool,
        _current: usize,
        _i: usize,
        _active: bool,
        _delay: UnmanagedDelay<'_>,
    ) {
    }
    /// Take one runtime-internal suspend on this task (`suspend_process(c_p, c_p)`:
    /// `p->rcount++`, `ERTS_PSFLG_SUSPENDED` set on the first).
    // Port of erts/emulator/beam/erl_process.c:7235 (suspend_process), OTP-29.1.1.
    fn suspend_internal(&mut self) {}
    /// Release one internal suspend of this task (`--p->rcount`): true when it was the last,
    /// so `resume_process` clears `ERTS_PSFLG_SUSPENDED` and enqueues the process.
    // Port of erts/emulator/beam/erl_process.c:7306 (resume_process), OTP-29.1.1.
    fn resume_internal_suspend(&mut self) -> bool {
        false
    }
    /// `copy_in_registers(c_p, reg)`: load the saved argument registers into this scheduler's
    /// register array (`esdp->registers`) before the slice runs.
    ///
    /// Port of erts/emulator/beam/beam_common.c:336 (copy_in_registers, called by process_main
    /// after erts_schedule returns), OTP-29.1.1.
    fn copy_in_registers(_c_p: &mut CP<'_, Self>, _reg: &Self::SchedulerData)
    where
        Self: Sized,
    {
    }
    /// `copy_out_registers(c_p, reg)`: save the `c_p->arity` live registers out of this
    /// dirty scheduler's register array when its dirty call switches out. A normal
    /// scheduler's switch-outs save their own registers (`context_switch_simplified`).
    ///
    /// Port of erts/emulator/beam/beam_common.c:306 (copy_out_registers, called by
    /// erts_dirty_process_main at `context_switch`), OTP-29.1.1.
    fn copy_out_registers(_c_p: &mut CP<'_, Self>, _reg: &Self::SchedulerData)
    where
        Self: Sized,
    {
    }
    /// `p->scheduler_data` (erl_process.h: `ErtsSchedulerData *scheduler_data` in Process),
    /// which [`erts_schedule`] sets when a normal scheduler selects the process and clears at
    /// its schedule-out; `None` for a task without the field.
    fn scheduler_data(&self) -> Option<&ProcSchedData<Self>>
    where
        Self: Sized,
    {
        None
    }
    /// `erts_whereis_name_to_id(NULL, name)` of a BIF timer's registered name receiver.
    // Port of erts/emulator/beam/register.c (erts_whereis_name_to_id), OTP-29.1.1.
    fn erts_whereis_name_to_id(_name: arinsal_term::Atom) -> Option<Pid> {
        None
    }
    /// Release task-owned runtime registrations after all workers have stopped.
    fn scheduler_shutdown(&mut self) {}
    /// `p->flags` (erl_process.h `F_*`, [`arinsal_term::pflags`]), read by the scheduler
    /// that holds the main lock.
    // Port of erts/emulator/beam/erl_process.h (`Process.flags`), OTP-29.1.1.
    fn p_flags(&self) -> u32 {
        0
    }
    /// Cumulative time spent collecting this task's heap.
    fn gc_nanoseconds(&self) -> u64 {
        0
    }
    /// Optional VM hook for a worker's transition between running and idle. It takes no process:
    /// erts builds the message in a temporary message and queues it globally without a process
    /// lock (erl_trace.c:1957, `profile_scheduler`).
    fn scheduler_profile_event(_scheduler_id: u32, _active: bool, _active_schedulers: u32) {}
    /// `erts_check_async_ready(awdp->async_ready.queue)` of normal scheduler `sched_id`
    /// (one-based): run up to `ERTS_MAX_ASYNC_READY_CALLS_IN_SEQ` finished driver async
    /// jobs; `true` when the queue may hold more.
    ///
    /// Port of erts/emulator/beam/erl_async.c:463 (erts_check_async_ready), OTP-29.1.1; the
    /// queue lives with the async threads, the scheduler only names it by its id.
    fn erts_check_async_ready(_sched_id: usize) -> bool {
        false
    }
    /// `erts_async_ready_clean(awdp->async_ready.queue, ..)` of normal scheduler `sched_id`.
    ///
    /// Port of erts/emulator/beam/erl_async.c:488 (erts_async_ready_clean), OTP-29.1.1.
    fn erts_async_ready_clean(_sched_id: usize) -> AsyncReadyClean {
        AsyncReadyClean::Clean
    }

    /// Resume the normal scheduler's ETS listing auxiliary work.
    fn erts_handle_yielded_ets_all_request(_esdp: &ErtsSchedulerData<Self>) -> bool
    where
        Self: Sized,
    {
        false
    }

    /// The atomic count in a normal scheduler's `u.ets_tables`.
    fn erts_ets_table_count(_data: &Self::SchedulerData) -> usize {
        0
    }

    /// Release the normal scheduler's ETS list after all scheduler threads suspend.
    fn erts_db_shutdown(_esdp: &ErtsSchedulerData<Self>)
    where
        Self: Sized,
    {
    }
    /// `erts_do_break_handling()`: the standard aux thread saw [`erts_break_requested`]
    /// with no aux work left; the task runs the break menu with thread progress blocked and
    /// then clears the request.
    ///
    /// Port of erts/emulator/sys/unix/sys.c:887 (erts_do_break_handling), OTP-29.1.1.
    fn erts_do_break_handling() {}
    /// Initialise the task once it is written into the process block it stays in and its
    /// `p->common.id` is set (erts_ptab_new_element writes the id before the init callback):
    /// the fields that point into the task itself.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element: `ptab_el->id`) and
    /// erl_process.c:12723-12727 (erl_create_process: `p->sig_qs.last = p->sig_qs.save =
    /// &p->sig_qs.first` in the allocated block), OTP-29.1.1.
    fn init_in_place(&mut self, _pid: Pid) {}
    /// Signals that landed after the task decided to exit, before it left the table.
    fn reap_signals(
        &mut self,
        _pid: Pid,
        _events: Vec<(arinsal_term::Term, Event<Self::Message>)>,
    ) {
    }
    /// Release what the exited task owns on the scheduler it exited on; only the process
    /// struct waits for the lookups that may still reach it.
    ///
    /// Port of erts/emulator/beam/erl_process.c (delete_process, called at the end of
    /// erts_continue_exit_process), OTP-29.1.1.
    fn delete_process(&mut self) {}
    /// A dirty job this task wants to execute on the current dirty scheduler of `kind`
    /// without holding its task cell, so its signals can be handled meanwhile.
    ///
    /// Port of erts/emulator/beam/erl_nif.c:468 and bif.c:5803 (`erts_call_dirty_nif` and
    /// `erts_call_dirty_bif` release the main process lock around the call), OTP-29.1.1.
    ///
    /// `esdp` is the dirty scheduler's [`Task::SchedulerData`], which holds its
    /// `dirty_shadow_process`.
    fn take_dirty_job(
        &mut self,
        _kind: DirtyKind,
        _esdp: &Self::SchedulerData,
    ) -> Option<DirtyJob> {
        None
    }
    /// Hand the result of a job from [`Task::take_dirty_job`] back to the task, with
    /// its task cell locked again.
    fn finish_dirty_job(&mut self, _result: Box<dyn std::any::Any>, _esdp: &Self::SchedulerData) {}
    /// The [`Task::SchedulerData`] of a dirty scheduler.
    ///
    /// Port of erts/emulator/beam/erl_process.c:6032 (init_scheduler_data: a dirty
    /// scheduler's data gets its `dirty_shadow_process`), OTP-29.1.1.
    fn dirty_scheduler_data() -> Self::SchedulerData {
        Self::SchedulerData::default()
    }
}

/// A dirty job executed without the task cell, on the dirty scheduler thread that took it;
/// see [`Task::take_dirty_job`].
pub type DirtyJob = Box<dyn FnOnce() -> Box<dyn std::any::Any>>;

/// Callback run on another process's task with a context acting as it; true when done.
pub type TargetHandler<'a, T> = dyn FnMut(&mut T, &mut RunCtx<'_, T>) -> bool + 'a;

/// Outcome of [`RunCtx::lock_dirty_process`], the first half of
/// `erts_internal:check_dirty_process_code/2`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirtyProcess {
    /// The pid identifies no live process.
    NoProc,
    /// The process is not in a dirty state.
    Normal,
    /// Another thread holds the process's main lock (`EBUSY`).
    Busy,
    /// The callback ran with the main lock held.
    Locked,
}

/// Outcome of [`RunCtx::handle_dirty_signals`], mirroring the results of
/// `erts_internal:dirty_process_handle_signals/1`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirtySignals {
    /// The pid identifies no live process.
    NoProc,
    /// The process is not in a dirty state; it handles its own signals.
    Normal,
    /// Nothing was queued.
    Idle,
    /// Another thread holds the task cell while the process is still dirty, or the
    /// callback ran out of reductions before handling every signal.
    More,
    /// The callback handled the queued signals.
    Handled,
}

/// Configuration of the scheduler threads.
pub struct Config {
    /// Number of worker threads; defaults to available parallelism minus two.
    pub workers: usize,
    /// Managed threads started by the VM in addition to the schedulers and aux thread.
    pub additional_managed_threads: usize,
    /// Unmanaged thread-progress registrations in addition to dirty schedulers.
    pub additional_unmanaged_threads: usize,
    /// Maximum live processes, bounded by the pid index representation.
    pub max_processes: u32,
    /// Reductions in a fresh scheduling quantum.
    pub reductions: u32,
    /// Dirty CPU scheduler threads (`+SDcpu`); erts defaults to one per scheduler.
    pub dirty_cpu_schedulers: usize,
    /// Dirty I/O scheduler threads (`+SDio`); erts defaults to ten.
    pub dirty_io_schedulers: usize,
    /// Compact load on as few run queues as possible (`+scl`); erts defaults to true.
    pub compact_load: bool,
    /// Utilization-driven run-queue balancing requested by `+sub`.
    pub utilization_balancing: bool,
    /// Busy-wait thresholds for normal, dirty CPU, and dirty I/O schedulers.
    pub busy_wait_thresholds: [Option<String>; 3],
    /// Wakeup thresholds for normal, dirty CPU, and dirty I/O schedulers.
    pub wakeup_thresholds: [Option<String>; 3],
    /// `+sfwi` forced wakeup interval.
    pub forced_wakeup_interval: Option<u64>,
    /// `+spp` port-parallelism scheduling hint.
    pub port_parallelism: Option<bool>,
    /// `+sbt` scheduler binding strategy.
    pub scheduler_bind_type: Option<String>,
    /// Suggested stack sizes in kilo words for normal, dirty CPU, and dirty I/O scheduler
    /// threads (`+sss`, `+sssdcpu`, `+sssdio`).
    pub sched_thread_stack_sizes: [usize; 3],
}

/// Default suggested stack sizes in kilo words of normal, dirty CPU, and dirty I/O scheduler
/// threads.
// Port of erts/emulator/beam/erl_init.c (ERTS_DEFAULT_SCHED_STACK_SIZE,
// ERTS_DEFAULT_DCPU_SCHED_STACK_SIZE, ERTS_DEFAULT_DIO_SCHED_STACK_SIZE), OTP-29.1.1.
pub const ERTS_DEFAULT_SCHED_STACK_SIZES: [usize; 3] = [128, 40, 40];

impl Default for Config {
    fn default() -> Self {
        let available = arinsal_alloc::cpuinfo::default_schedulers().0;
        Self {
            workers: available.max(1),
            additional_managed_threads: 0,
            additional_unmanaged_threads: 0,
            max_processes: 1_048_576,
            reductions: 4_000,
            dirty_cpu_schedulers: available.max(1),
            dirty_io_schedulers: 10,
            // Port of erts/emulator/beam/erl_init.c:803 (erts_sched_compact_load), OTP-29.1.1.
            compact_load: true,
            utilization_balancing: false,
            busy_wait_thresholds: [None, None, None],
            wakeup_thresholds: [None, None, None],
            forced_wakeup_interval: None,
            port_parallelism: None,
            scheduler_bind_type: None,
            sched_thread_stack_sizes: ERTS_DEFAULT_SCHED_STACK_SIZES,
        }
    }
}

/// Recoverable scheduler operation error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Capacity,
    NoProcess,
}

/// A control signal rejected by a target that is no longer accepting signals.
/// The caller keeps ownership of the signal and its monitor half on rejection.
pub struct SignalSendError<M: SignalMessage> {
    error: Error,
    signal: Signal<M>,
}

impl<M: SignalMessage> SignalSendError<M> {
    /// The scheduler error that rejected the signal.
    pub fn error(&self) -> Error {
        self.error
    }

    /// Recover the rejected signal and its owned payload.
    pub fn into_parts(self) -> (Error, Signal<M>) {
        (self.error, self.signal)
    }

    fn from_delivery(error: DeliveryError<M>) -> Self {
        let Event { payload, .. } = error.event;
        let Payload::Signal(signal) = payload else {
            unreachable!("a control-signal send returns a control signal");
        };
        Self {
            error: error.error,
            signal,
        }
    }
}

pub(crate) struct DeliveryError<M: SignalMessage> {
    error: Error,
    event: Event<M>,
}

impl<M: SignalMessage> DeliveryError<M> {
    fn from_node(error: Error, node: OwnedSignal<Event<M>>) -> Self {
        Self {
            error,
            event: node.into_value(),
        }
    }
}

impl<M: SignalMessage> From<DeliveryError<M>> for Error {
    fn from(error: DeliveryError<M>) -> Self {
        error.error
    }
}

impl<M: SignalMessage> From<SignalSendError<M>> for Error {
    fn from(error: SignalSendError<M>) -> Self {
        error.error
    }
}

impl<M: SignalMessage> fmt::Display for SignalSendError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl<M: SignalMessage> fmt::Debug for SignalSendError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignalSendError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

/// Why [`Scheduler::spawn_unscheduled_init`] created no process.
#[derive(Debug)]
pub enum SpawnInitError<E> {
    /// The process table refused the process.
    Table(Error),
    /// The caller's initialization failed; the process was freed.
    Init(E),
}

/// Outcome of [`Scheduler::try_send_on_heap`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnHeapSend {
    /// The main lock was not taken: the receiver is missing, not waiting, exiting,
    /// executing on a dirty scheduler, or the lock was already held.
    Unavailable,
    /// The lock was held, and the caller left the message on a heap fragment.
    Declined,
    /// The message was queued, or the receiver exited before the queue push.
    Queued,
    /// The receiver's state has `ERTS_PSFLG_OFF_HEAP_MSGQ`: no heap attempt was made, the
    /// caller builds a combined message (erts_alloc_message_heap_state).
    OffHeapMsgq,
}

/// Outcome of [`Scheduler::try_with_receiver_task`].
#[derive(Debug, Eq, PartialEq)]
pub enum OnHeapTask<R> {
    /// As [`OnHeapSend::Unavailable`].
    Unavailable,
    /// As [`OnHeapSend::OffHeapMsgq`].
    OffHeapMsgq,
    /// The body ran under the receiver's main lock.
    Done(R),
}

/// Outcome of attempting an erts-style sig-free task lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalFreeError {
    /// The pid is no longer in the process table.
    NoProcess,
    /// The task is running or has signals waiting to be handled.
    Busy,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

/// Base of the real-time scheduler clock: one per OS process, as erts has one
/// `time_sup` monotonic clock, so a running process computes wheel positions without
/// reaching its scheduler.
fn monotonic_base() -> Instant {
    erl_time_sup::monotonic_origin()
}

// Port of erts/emulator/beam/erl_hl_timer.c:670-679 (get_timeout_pos), OTP-29.1.1.
fn real_timeout_pos(base: Instant, ms: u64) -> u64 {
    // 64-bit nanoseconds (584 years) keep the tick conversion a single machine division, as
    // ERTS_MONOTONIC_TO_CLKTCKS is on ErtsMonotonicTime.
    let nanos = clock_nanos(base);
    if ms == 0 {
        return nanos / 1_000_000;
    }
    (nanos.saturating_sub(1) / 1_000_000)
        .saturating_add(ms)
        .saturating_add(1)
}

fn clock_nanos(base: Instant) -> u64 {
    let elapsed = base.elapsed();
    elapsed
        .as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(elapsed.subsec_nanos()))
}

/// Wheel position of a receive timeout of `ms` milliseconds on a real-time scheduler: one
/// monotonic clock read, the position [`erts_set_proc_timer_term`] takes.
///
/// Port of erts/emulator/beam/erl_hl_timer.c (erts_set_proc_timer_term: parse_timeout_pos
/// reads erts_get_monotonic_time once, get_timeout_pos turns it into the wheel position),
/// OTP-29.1.1.
pub fn receive_timeout_pos(ms: u64) -> u64 {
    real_timeout_pos(monotonic_base(), ms)
}

/// Current wheel position (milliseconds) of the real-time scheduler clock.
pub fn monotonic_now_ms() -> u64 {
    let elapsed = monotonic_base().elapsed();
    elapsed
        .as_secs()
        .saturating_mul(1000)
        .saturating_add(u64::from(elapsed.subsec_millis()))
}

struct RealClock(Instant);
impl RealClock {
    fn now_ms(&self) -> u64 {
        let elapsed = self.0.elapsed();
        elapsed
            .as_secs()
            .saturating_mul(1000)
            .saturating_add(u64::from(elapsed.subsec_millis()))
    }

    fn ns_until_pos(&self, pos: u64) -> u64 {
        let elapsed = u64::try_from(self.0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        pos.saturating_mul(1_000_000).saturating_sub(elapsed)
    }

    fn timeout_pos(&self, ms: u64) -> u64 {
        real_timeout_pos(self.0, ms)
    }
}

/// Lock-free view of whether signals wait in one process's outer signal queue, for code that
/// runs the process without its [`RunCtx`] (native receive). It does not keep the process
/// alive; a probe of an exited process reports nothing pending.
// Port of erts/emulator/beam/erl_process.h:1291 (ERTS_PSFLG_MSG_SIG_IN_Q), OTP-29.1.1.
/// A child inserted by `spawn_unscheduled_*` and not yet scheduled, with its main lock held
/// by the creator. The spawner keeps the process it created, as `erl_create_process` keeps its
/// `Process *`, so scheduling needs no process table lookup.
///
/// The child is in the process table, so signals may reach it before it is scheduled; they
/// enqueue it as any inactive process (`active_sys_enqueue`), and the scheduler that dequeues
/// it waits in `erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)` until the creator releases the lock in
/// [`RunCtx::schedule_spawned`] / [`Scheduler::schedule_spawned`]. Dropping the handle without
/// scheduling releases the lock and leaves the child inactive.
// Port of erts/emulator/beam/erl_process.c:12535 (erl_create_process: `alloc_process` returns
// the process with ERTS_PROC_LOCKS_ALL held by the creating thread) and :13121
// (`schedule_process` after the locks are released), OTP-29.1.1.
pub struct SpawnedProcess<M> {
    pid: Pid,
    /// `Process *p` of `erl_create_process`: no reference of its own. The process table's
    /// reference (`refc` 1 of `erts_ptab_new_element`) keeps the struct alive, and the child
    /// cannot exit before the creator releases its main lock.
    process: ErasedProcPtr,
    /// The child's main lock, held since before it entered the process table.
    main_lock: Option<HeldMainLock>,
    /// Releases `main_lock` on the typed process (`erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN)`).
    unlock_main: fn(&ErasedProcPtr, HeldMainLock),
    _message: std::marker::PhantomData<fn() -> M>,
}

fn unlock_spawned_main<T: Task>(process: &ErasedProcPtr, held: HeldMainLock) {
    let unlocked = process.with_typed(|process: &ProcRef<T>| drop(process.resume_main(held)));
    debug_assert!(
        unlocked.is_some(),
        "a spawned child unlocks as its own type"
    );
}

impl<M> SpawnedProcess<M> {
    fn new<T: Task<Message = M>>(process: ProcPtr<T>, main_lock: HeldMainLock) -> Self
    where
        M: SignalMessage,
    {
        Self {
            pid: process.pid(),
            process: ErasedProcPtr::of(process),
            main_lock: Some(main_lock),
            unlock_main: unlock_spawned_main::<T>,
            _message: std::marker::PhantomData,
        }
    }

    /// The child's pid.
    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// Run `f` on the not yet scheduled child's task under the main lock the creator holds;
    /// `None` when the task type is not `T`.
    pub fn with_task<T: Task<Message = M>, R>(&mut self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let main_lock = &mut self.main_lock;
        self.process.with_typed(|process: &ProcRef<T>| {
            let held = main_lock
                .take()
                .expect("the creator holds the child's main lock");
            let mut cell = process.resume_main(held);
            let result = f(cell.task_mut());
            *main_lock = Some(cell.keep_locked());
            result
        })
    }

    /// Change the tracer references of the not yet scheduled child and publish its summary
    /// word, under the locks the creator holds on it. erl_create_process writes
    /// `p->common.tracee` of the process it still holds with ERTS_PROC_LOCKS_ALL; looking the
    /// pid up with `erts_pid2proc_opt` would wait for the main lock the creator itself holds.
    /// `None` when the task type is not `T`.
    // Port of erts/emulator/beam/erl_process.c:12666-12719 (erl_create_process: new_tracer_ref,
    // erts_tracer_update on the new process) and erl_trace.c (erts_sum_all_trace_flags),
    // OTP-29.1.1.
    pub fn erts_change_tracee<T: Task<Message = M>, R>(
        &mut self,
        sensitive: u32,
        change: impl FnOnce(&mut ErtsTracerRefs<M>) -> R,
    ) -> Option<R>
    where
        M: SignalMessage,
    {
        self.process.with_typed(|process: &ProcRef<T>| {
            process_lock::change_tracee(&process.shared, sensitive, change)
        })
    }

    /// `ERTS_P_ALL_TRACE_FLAGS(p)` of the child the creator holds: read through its `Process *`,
    /// without a table lookup. `None` when the task type is not `T`.
    // Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS), OTP-29.1.1.
    pub fn erts_trace_flags<T: Task<Message = M>>(&self) -> Option<u32>
    where
        M: SignalMessage,
    {
        self.process
            .with_typed(|process: &ProcRef<T>| process.trace_flags.load(Ordering::Acquire))
    }

    /// The typed process with its main lock released: `erts_proc_unlock(p, locks)` before
    /// `schedule_process(p, state, 0)`.
    fn unlock<T: Task<Message = M>>(mut self) -> Option<ProcPtr<T>> {
        if let Some(held) = self.main_lock.take() {
            (self.unlock_main)(&self.process, held);
        }
        self.process.downcast::<T>()
    }
}

impl<M> Drop for SpawnedProcess<M> {
    fn drop(&mut self) {
        if let Some(held) = self.main_lock.take() {
            (self.unlock_main)(&self.process, held);
        }
    }
}

/// The receive timer of a process: erts `p->common.timer` and its owner bookkeeping.
///
/// The word is 0 (`ERTS_PTMR_NONE`), [`PTMR_TIMEDOUT`] or the `ErtsTimer *` of the receive
/// timer, which holds one of the timer's two references.
/// The scheduler sets it when the process waits with a timer, the timer moves it to
/// `TIMEDOUT` when it fires, and only the receiver clears it (`CANCEL_TIMER` in
/// `remove_message`, `timeout` and exit). A wake leaves it alone.
// Port of erts/emulator/beam/erl_hl_timer.c (set_proc_timer_common, proc_timeout_common,
// erts_cancel_proc_timer) and erl_hl_timer.h (ERTS_PTMR_*), OTP-29.1.1.
#[derive(Default)]
pub struct ReceiveTimer {
    word: AtomicU64,
}

impl ReceiveTimer {
    /// `ERTS_PTMR_IS_TIMED_OUT(c_p)`.
    #[inline(always)]
    pub fn timed_out(&self) -> bool {
        self.word.load(Ordering::Acquire) == PTMR_TIMEDOUT
    }

    /// `ERTS_PTMR_CLEAR(c_p)`: schedule-in of a timed-out receiver resets the word.
    // Port of erts/emulator/beam/erl_hl_timer.h (ERTS_PTMR_CLEAR), OTP-29.1.1.
    #[inline]
    pub fn clear(&self) {
        self.word.store(0, Ordering::Relaxed);
    }
}

/// `erts_cancel_proc_timer(c_p)`, run by the receiver on its scheduler: the timer word is
/// swapped to `ERTS_PTMR_NONE`, so a fire racing with it finds nothing to time out, and a wheel
/// timer leaves its wheel at once (`continue_cancel_ptimer`).
// Port of erts/emulator/beam/erl_hl_timer.c:2832-2846 (erts_cancel_proc_timer), OTP-29.1.1.
#[inline]
pub fn erts_cancel_proc_timer<T: Task>(timer: &ReceiveTimer) {
    if timer.word.load(Ordering::Relaxed) == 0 {
        return;
    }
    let old = timer.word.swap(0, Ordering::AcqRel);
    if !is_wheel_timer(old) {
        return;
    }
    erts_get_scheduler_data::<T, _>(|esdp| esdp.run_queue.continue_cancel_ptimer(esdp, old))
        .expect("the receiver cancels its timer on a scheduler thread");
}

#[inline(always)]
fn is_wheel_timer(word: u64) -> bool {
    word != 0 && word != PTMR_TIMEDOUT
}

impl<M: SignalMessage> SignalProbe<M> {
    /// The process's receive timer, read without a table lookup.
    pub fn receive_timer(&self) -> &ReceiveTimer {
        self.timer()
    }

    /// Whether the outer signal queue holds unfetched signals.
    pub fn has_pending(&self) -> bool {
        self.input().has_pending()
    }

    /// Whether the process is not exiting and has no signal waiting: the state word has none of
    /// `ERTS_PSFLG_EXITING | SIG_Q | MSG_SIG_IN_Q | NMSG_SIG_IN_Q`, read without a table lookup
    /// (`ERTS_PROC_HAS_INCOMING_SIGNALS(c_p)`).
    pub fn is_quiet(&self) -> bool {
        self.input().state().load(Ordering::Acquire)
            & (psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
            == 0
    }

    /// The process state word (`c_p->state`, [`psflg`]), read without a table lookup.
    pub fn proc_state(&self) -> &AtomicU32 {
        self.input().state()
    }

    /// `beam_jit_take_receive_lock`: take `ERTS_PROC_LOCKS_MSG_RECEIVE`; the wait or timeout
    /// the receive continues at releases it ([`Self::release_receive_lock`]).
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1188-1190, OTP-29.1.1.
    pub fn take_receive_lock(&self) {
        self.input().take_receive_lock();
    }

    /// Release the `ERTS_PROC_LOCKS_MSG_RECEIVE` the receive helper's final fetch
    /// ([`RunCtx::fetch_signals_receive`]) or [`Self::take_receive_lock`] kept.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1192-1256 (beam_jit_wait_locked,
    // beam_jit_wait_timeout, beam_jit_timeout_locked unlock), OTP-29.1.1.
    pub fn release_receive_lock(&self) {
        self.input().release_receive_lock();
    }

    /// The process's state flags ([`proc_flags`]), read without a table lookup.
    pub fn proc_flags(&self) -> &AtomicU32 {
        self.flags()
    }

    /// `ERTS_P_ALL_TRACE_FLAGS(c_p)`: the trace flags summary word, read without a lock.
    // Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS), OTP-29.1.1.
    pub fn erts_trace_flags(&self) -> u32 {
        self.shared().trace_flags.load(Ordering::Acquire)
    }

    /// `c_p->common.tracee.first_ref`, read by the process itself under ERTS_PROC_LOCK_TRACE
    /// (erts reads it under the main lock its slice holds; writers hold every lock).
    // Port of erts/emulator/beam/erl_trace.c (get_tracer_ref on `&c_p->common`), OTP-29.1.1.
    pub fn erts_tracee(&self) -> ProcLockGuard<'_, ErtsTracerRefs<M>> {
        self.shared().lock_trace()
    }

    /// Change the tracer references of the process itself, which holds its main lock, and
    /// publish the summary word (`erts_change_proc_trace_session_flags` on `c_p`). For code that
    /// has the process but not its `RunCtx`.
    // Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
    // erts_sum_all_trace_flags), OTP-29.1.1.
    pub fn erts_change_tracee<R>(
        &self,
        sensitive: u32,
        change: impl FnOnce(&mut ErtsTracerRefs<M>) -> R,
    ) -> R {
        process_lock::change_tracee(self.shared(), sensitive, change)
    }

    /// Record whether the receiver's middle signal queue holds unhandled signals
    /// (`ERTS_PSFLG_SIG_Q`).
    pub fn set_sig_q(&self, unhandled: bool) {
        self.input().set_sig_q(unhandled);
    }

    /// Queue a message from the process to itself straight into its own outer signal queue.
    // Port of erts/emulator/beam/erl_message.c:532 (erts_queue_proc_message with
    // sender == receiver) and :698 (erts_send_message), OTP-29.1.1: the sender holds the
    // receiver, so there is no process-table lookup, and a running receiver is not scheduled.
    pub fn send_self(&self, pid: Pid, msg: M) -> Result<(), Error> {
        self.send_self_node(pid, plain_event_node(pid.into(), Payload::Message(msg)))
    }

    /// [`Self::send_self`] of a message node the sender allocated.
    pub fn send_self_node(&self, pid: Pid, signal: OwnedSignal<Event<M>>) -> Result<(), Error> {
        self.shared().set_maybe_self_sigs();
        self.input()
            .push_routed_node(self.progress(), || signal_buffer_slot(pid.into()), signal)
            .map_err(|_| Error::NoProcess)?;
        Ok(())
    }

    /// `ERTS_PXSFLG_MAYBE_SELF_SIGS`.
    pub fn maybe_self_sigs(&self) -> bool {
        self.shared().maybe_self_sigs()
    }

    /// `ERTS_PROC_HAS_INCOMING_SIGNALS`: SIG_Q or SIG_IN_Q.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:396-400, OTP-29.1.1.
    pub fn has_incoming_signals(&self) -> bool {
        self.input().state().load(Ordering::Acquire) & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0
    }

    /// [`RunCtx::fetch_signals`] for a caller without the run context (a collection):
    /// `erts_proc_sig_fetch` of the outer queue onto `msgq` or `into` (the middle queue).
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:1997 (erts_proc_sig_fetch), OTP-29.1.1.
    pub fn fetch_signals<S: Task<Message = M>>(
        &self,
        scheduler: &Scheduler<S>,
        into: &mut SigCont<'_, Event<M>>,
        msgq: &mut MessageQueueList<Event<M>>,
        recv_traced: bool,
    ) {
        let fetched = self.input().take_all(into, msgq, recv_traced);
        if let Some(args) = fetched.later_op {
            scheduler.schedule_later_op_args(args);
        }
        erts_schedule_sched_sig_notify::<S>(|| self.process::<S>().pid(), fetched.notify);
    }

    /// The receive helper's fetch with the scheduler data it was called with
    /// (`erts_get_scheduler_data()`), without a run context: `erts_proc_sig_queue_lock` and
    /// `erts_proc_sig_fetch` into an empty middle queue `into`. `true` when nothing is queued
    /// anywhere: the msgq lock stays held (`ERTS_PROC_LOCKS_MSG_RECEIVE`) for the wait
    /// instruction ([`Self::release_receive_lock`]). `recv_traced` maps the trace flags word
    /// (`ERTS_TRACE_FLAGS(c_p)`) to `ERTS_MSG_RECV_TRACED(c_p)`; the word is read only when
    /// the fetch decides where the in-queue goes. The second result is whether the in-queue
    /// was spliced onto the message queue (`erts_chk_sys_mon_long_msgq_on` follows there).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7767-7795 (erts_proc_sig_receive_helper)
    // and :1370-1379 (erts_proc_sig_fetch__: ERTS_MSG_RECV_TRACED, erts_chk_sys_mon_long_msgq_on
    // on the splice), OTP-29.1.1.
    ///
    /// The later op that releases flushed sender buffers is scheduled on the calling
    /// scheduler, found as erts finds it there (`erts_get_scheduler_data()` in
    /// erts_schedule_thr_prgr_later_op): the fetch itself needs no scheduler data.
    #[inline(always)]
    pub fn fetch_signals_receive<S: Task<Message = M>>(
        &self,
        into: &mut SigCont<'_, Event<M>>,
        msgq: &mut MessageQueueList<Event<M>>,
        recv_traced: impl FnOnce(u32) -> bool,
    ) -> (bool, bool) {
        let (fetched, locked) = self.input().take_all_or_keep_locked(into, msgq, || {
            recv_traced(self.shared().trace_flags.load(Ordering::Acquire))
        });
        if let Some(args) = fetched.later_op {
            sched_data_key::erts_get_scheduler_data::<S, _>(|esdp| {
                esdp.schedule_later_op_args(args)
            })
            .expect("the receive helper runs on a scheduler");
        }
        erts_schedule_sched_sig_notify::<S>(|| self.process::<S>().pid(), fetched.notify);
        (locked, fetched.spliced)
    }

    /// Move the whole outer queue, through `splice`, to the end of a queue when it holds only
    /// messages that `accept` takes; otherwise leave it for the scheduler. Returns the number
    /// of signals moved.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1332 (erts_proc_sig_fetch__), OTP-29.1.1.
    pub fn fetch_messages_if<S: Task<Message = M>>(
        &self,
        scheduler: &Scheduler<S>,
        accept: impl Fn(&M) -> bool,
        into: impl FnOnce(&mut SignalQueue<Event<M>>),
    ) -> usize {
        let (count, fetched) = self.input().take_all_if(
            |event| matches!(&event.payload, Payload::Message(message) if accept(message)),
            into,
        );
        if let Some(args) = fetched.later_op {
            scheduler.schedule_later_op_args(args);
        }
        erts_schedule_sched_sig_notify::<S>(|| self.process::<S>().pid(), fetched.notify);
        count
    }
}

impl<M: SignalMessage> std::fmt::Debug for SignalProbe<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalProbe").finish_non_exhaustive()
    }
}

/// Process-local words `erts_continue_exit_process` tests before taking a global table lock.
///
/// Low 16 bits are "this process has the resource" (`p->reg`, `F_USING_DB`, `p->bif_timers`,
/// …). High 16 bits are "exit has finished that resource", so a late registration
/// can see the process is already gone and roll back. Port of erl_process.c:14301 (`bif_timers`),
/// 14362 (`F_USING_DB`), 14424 (`p->common.u.alive.reg`), 14215 (code-permission xstate) and
/// OTP-29.1.1. Trace flags are not here: exit reads `ERTS_P_ALL_TRACE_FLAGS` (erl_ptab.h).
pub mod proc_flags {
    use std::sync::atomic::{AtomicU32, Ordering};

    pub const USING_DB: u32 = 1 << 0;
    pub const BIF_TIMERS: u32 = 1 << 1;
    pub const PORTS: u32 = 1 << 2;
    pub const DDLL: u32 = 1 << 3;
    pub const CODE_PERM: u32 = 1 << 4;
    pub const SYS_MON: u32 = 1 << 5;
    pub const NODE_MON: u32 = 1 << 6;
    pub const REG: u32 = 1 << 7;
    pub const OWNED_TIMERS: u32 = 1 << 11;
    pub const ALL: u32 = (1 << 12) - 1;
    const DONE_SHIFT: u32 = 16;

    /// Bits whose global tables exit must still visit.
    ///
    /// Port of the NULL / flag tests in `erts_continue_exit_process` (erl_process.c:14290-14430):
    /// a zero word skips the table. Unused bits are published as done so a registration that
    /// arrives during exit rolls itself back instead of leaking into the table.
    pub fn resources_to_clean(flags: &AtomicU32) -> u32 {
        let current = flags.load(Ordering::Acquire) & ALL;
        let unused = ALL & !current;
        if unused != 0 {
            flags.fetch_or(unused << DONE_SHIFT, Ordering::AcqRel);
        }
        flags.load(Ordering::Acquire) & ALL
    }

    /// Exit has already finished `bit` and will not look again.
    pub fn finished(flags: &AtomicU32, bit: u32) -> bool {
        flags.load(Ordering::Acquire) & (bit << DONE_SHIFT) != 0
    }

    /// Record that this process now has `bit`. False means exit already finished it.
    pub fn publish(flags: &AtomicU32, bit: u32) -> bool {
        let done = bit << DONE_SHIFT;
        let current = flags.load(Ordering::Acquire);
        if current & bit != 0 {
            return current & done == 0;
        }
        flags.fetch_or(bit, Ordering::AcqRel) & done == 0
    }
}

/// Everything of a process the scheduler and a running task's context reach without the task
/// cell. Port of erts/emulator/beam/erl_process.h (`struct process`: the scheduling fields
/// next to the pointer the emulator passes around as `c_p`), OTP-29.1.1.
/// `ErtsTracerRef`: the trace flags and tracer of one trace session on a process.
// Port of erts/emulator/beam/erl_ptab.h (ErtsTracerRef), OTP-29.1.1.
#[derive(Clone)]
pub struct ErtsTracerRef<Tr, Session = std::sync::Arc<dyn std::any::Any + Send + Sync>> {
    /// `ref->session`: the trace session object.
    pub session: Session,
    /// `ref->flags`.
    pub flags: u64,
    /// `ref->tracer`.
    pub tracer: Tr,
}

/// `p->sys_task_qs`: the queue set, allocated with the first task and freed with the last.
/// The task `fetch_sys_task` unlinked with its priority, and the mask of the queues left.
pub type FetchedSysTask<M> = (Option<(Priority, <M as SignalMessage>::SysTask)>, u8);

pub(crate) type ProcSysTaskQs<M> = Option<Box<ErtsProcSysTaskQs<<M as SignalMessage>::SysTask>>>;

/// The shared scheduler fields of a process.
// Port of erts/emulator/beam/erl_process.h (struct process), OTP-29.1.1.
pub struct ProcShared<M: SignalMessage> {
    /// Creation order of this incarnation, so a reused pid is distinguishable.
    /// Port of erts/emulator/beam/erl_ptab.c:530 (`u.alive.started_interval`), OTP-29.1.1.
    started_interval: u64,
    /// `p->static_flags` (erl_process.h `ERTS_STC_FLG_*`): set by erl_create_process before the
    /// process is published and never written again, so another process reads it after a
    /// table lookup without the process lock (erl_bif_info.c `erts_internal:is_system_process/1`).
    static_flags: u8,
    /// `Process.next/prev`, `schedule_count` and `ERTS_PSFLG_IN_RUNQ`: the run queue links.
    rq_link: run_queue::RqLink,
    /// `p->run_queue`: the index of the process's run queue in the upper bits,
    /// [`RUNQ_BOUND_FLAG`] when it is bound to it.
    run_queue: AtomicUsize,
    /// `ERTS_PSD_SCHED_ID`: last normal scheduler that selected this process for sched stats.
    sched_stat_scheduler_id: AtomicUsize,
    /// See [`proc_flags`]. Read on exit without the process cell lock.
    exit_flags: AtomicU32,
    /// `p->common.trace_flags` (`ERTS_P_ALL_TRACE_FLAGS`): the trace flags of every session on
    /// the process summed, written under ERTS_PROC_LOCKS_ALL and read by anyone without a lock
    /// (`ERTS_TRACE_FLAGS(p)`). Port of erts/emulator/beam/erl_ptab.h
    /// (`ErtsPTabElementCommon.trace_flags`), OTP-29.1.1.
    trace_flags: AtomicU32,
    /// `p->common.tracee.first_ref`: the tracer references of the process, one per trace
    /// session. erts writes them under ERTS_PROC_LOCKS_ALL and reads them under any one
    /// process lock; here they are under ERTS_PROC_LOCK_TRACE alone, last in lock order.
    // Port of erts/emulator/beam/erl_ptab.h (`ErtsTracee.first_ref`), OTP-29.1.1.
    tracee: ProcLock<ErtsTracerRefs<M>>,
    /// ERTS_PROC_LOCK_STATUS: the lock of the PSD slots erts guards with it
    /// (`ERTS_PSD_ETS_OWNED_TABLES`, `ERTS_PSD_SCHED_ID`, erl_process.h:913-950), taken by
    /// another process without the main lock (erl_db.c save_owned_table/delete_owned_table).
    ///
    /// Its data is `p->sys_task_qs` (erl_process.h: "ErtsProcSysTaskQs *sys_task_qs", locked by
    /// `ERTS_PROC_LOCK_STATUS`): `active_sys_enqueue` links a task into it, `fetch_sys_task`
    /// unlinks one, `None` while no task is queued.
    // Port of erts/emulator/beam/erl_process_lock.h (ERTS_PROC_LOCK_STATUS), OTP-29.1.1.
    status: ProcLock<ProcSysTaskQs<M>>,
    /// `begin_exit` removed the pid from the process table (erts deletes the ptab element at
    /// ERTS_CONTINUE_EXIT_FREE while the process keeps running its exit).
    ptab_deleted: AtomicBool,
    /// `p->common.u.alive.reg->name`, or [`u32::MAX`] when the process has no name.
    /// Port of erts/emulator/beam/erl_process.h (`common.u.alive.reg`), OTP-29.1.1.
    reg_atom: AtomicU32,
    /// `p->common.timer`: the receive timer.
    pub(crate) rtimer: ReceiveTimer,
    // Port of erts `Process.sig_inq`; shared with the task so receive can fetch in place.
    input: Incoming<Event<M>>,
    /// `p->xstate`: the `ERTS_PXSFLG_IN_CPU_PRQ_*` / `ERTS_PXSFLG_IN_IO_PRQ_*` bits, the
    /// priority queues of the dirty run queues the process has an entry in.
    /// Port of erts/emulator/beam/erl_process.h:1390-1425, OTP-29.1.1.
    xstate: AtomicU32,
}

/// The full allocation of an Erlang process, addressed as `Process *c_p` in erts.
// Port of erts/emulator/beam/erl_process.h (struct process), OTP-29.1.1.
#[repr(C)]
pub struct Process<T: Task> {
    /// The process main lock: embedded in the process, as erts' `p->lock`, with no allocation.
    /// The task it guards is the first member of the process struct, so the task's native
    /// prefix (`c_p`) and the process struct have the same address, and every field below is
    /// at a fixed offset from `c_p` (erts reads `c_p->state` at `offsetof(Process, state)`).
    cell: ProcLock<TaskCell<T>>,
    shared: ProcShared<T::Message>,
    /// `p->bif_timers` and `p->paused_bif_timers`, under `ERTS_PROC_LOCK_BTM`.
    btm: ProcLock<ProcBtm<T>>,
}

impl<T: Task> Process<T> {
    /// Offset of the state word (`p->state`) from the start of the process struct, which is
    /// the start of the task.
    // Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
    // OTP-29.1.1.
    const STATE_OFFSET: usize = std::mem::offset_of!(Process<T>, shared)
        + std::mem::offset_of!(ProcShared<T::Message>, input)
        + Incoming::<Event<T::Message>>::STATE_OFFSET;
    /// Offset of the task from the start of the process struct: zero.
    const TASK_OFFSET: usize = std::mem::offset_of!(Process<T>, cell)
        + ProcLock::<TaskCell<T>>::DATA_OFFSET
        + TaskCell::<T>::TASK_OFFSET;

    /// `p->common.id`: the tagged pid word in the task prefix.
    #[inline(always)]
    fn id(&self) -> u64 {
        proc_ref::raw::common_id(self)
    }

    /// The process identifier decoded from `p->common.id`.
    #[inline(always)]
    pub fn pid(&self) -> Pid {
        Pid::from_pixdata(self.id() >> 4)
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)`: the task cell.
    #[inline(always)]
    pub(crate) fn lock_main(&self) -> ProcLockGuard<'_, TaskCell<T>> {
        self.cell.lock(
            self.shared.input.proc_lock(),
            process_lock::ERTS_PROC_LOCK_MAIN,
        )
    }

    /// `erts_proc_trylock(p, ERTS_PROC_LOCK_MAIN)`.
    #[inline(always)]
    pub(crate) fn try_lock_main(&self) -> Option<ProcLockGuard<'_, TaskCell<T>>> {
        self.cell.try_lock(
            self.shared.input.proc_lock(),
            process_lock::ERTS_PROC_LOCK_MAIN,
        )
    }

    /// The guard of the main lock `held` keeps.
    #[inline(always)]
    pub(crate) fn resume_main(&self, held: HeldMainLock) -> ProcLockGuard<'_, TaskCell<T>> {
        self.cell.resume_locked(
            self.shared.input.proc_lock(),
            process_lock::ERTS_PROC_LOCK_MAIN,
            held,
        )
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_BTM)`: `p->bif_timers` and `p->paused_bif_timers`.
    #[inline(always)]
    pub(crate) fn lock_btm(&self) -> ProcLockGuard<'_, ProcBtm<T>> {
        self.btm.lock(
            self.shared.input.proc_lock(),
            process_lock::ERTS_PROC_LOCK_BTM,
        )
    }

    /// After the task sits in this block, `Incoming::state` is `c_p->state` in the prefix:
    /// the initial word goes there.
    fn bind_prefix_state(&mut self) {
        debug_assert_eq!(
            T::STATE_IN_PREFIX,
            <Event<T::Message> as arinsal_term::message::SignalHost>::STATE_WORD_DELTA.is_some()
        );
        self.shared.input.publish_initial_state();
    }
}

/// Offset of the process state word (`p->state`, [`psflg`]) from the task of process type `T`,
/// which is where generated code's `c_p` points (`offsetof(Process, state)` in erts).
pub const fn process_state_offset<T: Task>() -> usize {
    assert!(Process::<T>::TASK_OFFSET == 0);
    if T::STATE_IN_PREFIX {
        T::STATE_WORD_OFFSET
    } else {
        Process::<T>::STATE_OFFSET
    }
}

/// Offset from the in-queue's own `state` field to the prefix `p->state` word in the process
/// struct of task type `T`, whose prefix holds it: the value of
/// [`SignalMessage::STATE_WORD_DELTA`] for `T::Message`.
pub const fn state_word_delta<T: Task>() -> isize {
    assert!(T::STATE_IN_PREFIX);
    T::STATE_WORD_OFFSET as isize - Process::<T>::STATE_OFFSET as isize
}

impl<T: Task> std::ops::Deref for Process<T> {
    type Target = ProcShared<T::Message>;
    #[inline(always)]
    fn deref(&self) -> &ProcShared<T::Message> {
        &self.shared
    }
}

impl<M: SignalMessage> ProcShared<M> {
    /// `erts_proc_lock(p, ERTS_PROC_LOCK_STATUS)`: `p->sys_task_qs` and the STATUS PSD slots.
    #[inline(always)]
    pub(crate) fn lock_status(&self) -> ProcLockGuard<'_, ProcSysTaskQs<M>> {
        self.status
            .lock(self.input.proc_lock(), process_lock::ERTS_PROC_LOCK_STATUS)
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_TRACE)`: `p->common.tracee`.
    #[inline(always)]
    pub(crate) fn lock_trace(&self) -> ProcLockGuard<'_, ErtsTracerRefs<M>> {
        self.tracee
            .lock(self.input.proc_lock(), process_lock::ERTS_PROC_LOCK_TRACE)
    }

    /// `erts_get_runq_proc(p, &bound)`: the process's run queue and whether it is bound.
    // Port of erts/emulator/beam/erl_process.h (erts_get_runq_proc), OTP-29.1.1.
    #[inline]
    fn get_runq_proc(&self) -> (usize, bool) {
        runq_of(self.run_queue.load(Ordering::Relaxed))
    }

    /// `erts_init_runq_proc(p, rq, bnd)`: the run queue of a process not yet scheduled.
    // Port of erts/emulator/beam/erl_process.h (erts_init_runq_proc), OTP-29.1.1.
    fn init_runq_proc(&self, rq: usize, bound: bool) {
        self.run_queue
            .store(runq_word(rq, bound), Ordering::Relaxed);
    }

    /// `erts_set_runq_proc(p, rq, &bound)`: move the process to `rq`, bound to it when `bound`;
    /// the previous run queue and whether the process was bound to it.
    // Port of erts/emulator/beam/erl_process.h (erts_set_runq_proc), OTP-29.1.1.
    fn set_runq_proc(&self, rq: usize, bound: bool) -> (usize, bool) {
        runq_of(self.run_queue.swap(runq_word(rq, bound), Ordering::Relaxed))
    }

    /// `erts_try_change_runq_proc(p, rq)`: move an unbound process to `rq`; `false` when the
    /// process is bound.
    // Port of erts/emulator/beam/erl_process.h (erts_try_change_runq_proc), OTP-29.1.1.
    #[inline]
    fn try_change_runq_proc(&self, rq: usize) -> bool {
        let new = runq_word(rq, false);
        let mut old = self.run_queue.load(Ordering::Relaxed);
        loop {
            if old & RUNQ_BOUND_FLAG != 0 {
                return false;
            }
            match self
                .run_queue
                .compare_exchange(old, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(actual) => old = actual,
            }
        }
    }

    /// `erts_bind_runq_proc(p, bind)`: bind the process to, or unbind it from, the run queue it
    /// is on; the run queue it was bound to, if any.
    // Port of erts/emulator/beam/erl_process.h (erts_bind_runq_proc), OTP-29.1.1.
    fn bind_runq_proc(&self, bind: bool) -> Option<usize> {
        let old = if bind {
            self.run_queue.fetch_or(RUNQ_BOUND_FLAG, Ordering::Relaxed)
        } else {
            self.run_queue
                .fetch_and(!RUNQ_BOUND_FLAG, Ordering::Relaxed)
        };
        let (rq, bound) = runq_of(old);
        bound.then_some(rq)
    }

    /// `erts_proc_runq_is_bound(p)`.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_runq_is_bound), OTP-29.1.1.
    #[inline]
    fn proc_runq_is_bound(&self) -> bool {
        self.run_queue.load(Ordering::Relaxed) & RUNQ_BOUND_FLAG != 0
    }

    /// `process_flag(scheduler, Id)` on the process itself: bind it to the one-based scheduler
    /// `scheduler_id` (`erts_set_runq_proc`), or unbind it when zero (`erts_bind_runq_proc(p,
    /// 0)`). Returns the one-based scheduler it was bound to (zero when none) and whether to
    /// yield: bound to another run queue than `curr`, the one it runs on.
    // Port of erts/emulator/beam/bif.c:2068-2100 (process_flag_2, am_scheduler), OTP-29.1.1.
    fn bind_scheduler(&self, scheduler_id: usize, curr: Option<usize>) -> (usize, bool) {
        let (old, new) = match scheduler_id.checked_sub(1) {
            None => (self.bind_runq_proc(false), None),
            Some(new) => {
                let (old, bound) = self.set_runq_proc(new, true);
                (bound.then_some(old), Some(new))
            }
        };
        let old_value = old.map_or(0, |rq| rq + 1);
        (old_value, new.is_some_and(|new| Some(new) != curr))
    }

    /// Claim priority queue `queue` of the dirty run queue of `kind` for a new entry; `false`
    /// when the process already has one there. A process struct reserved for the entry
    /// (`IN_RUNQ` set by the caller's state change) is released again then.
    // Port of erts/emulator/beam/erl_process.c:6532-6565 (fin_dirty_enq_s_change),
    // OTP-29.1.1. The reference count erts drops for a free process belongs to its own
    // refcounting of queued structs; a `ProcRef` entry holds its own reference.
    fn fin_dirty_enq_s_change(&self, pstruct_reserved: bool, prio: usize, kind: DirtyKind) -> bool {
        let qbit = 1_u32 << (prio as u32 + kind.xstate_prq_offset());
        if self.xstate.fetch_or(qbit, Ordering::SeqCst) & qbit != 0 {
            if pstruct_reserved {
                let state = self
                    .input
                    .state()
                    .fetch_and(!psflg::IN_RUNQ, Ordering::Relaxed);
                debug_assert!(state & psflg::IN_RUNQ != 0);
            }
            return false;
        }
        true
    }

    /// The entry enqueued at priority `prio` left the dirty run queue of `kind`.
    // Port of erts/emulator/beam/erl_process.c:4288 (clear_proc_dirty_queue_bit), OTP-29.1.1.
    fn clear_dirty_queue_bit(&self, prio: usize, kind: DirtyKind) {
        let qbit = 1_u32 << (prio as u32 + kind.xstate_prq_offset());
        let old = self.xstate.fetch_and(!qbit, Ordering::SeqCst);
        debug_assert!(old & qbit != 0);
    }

    /// `ERTS_PXSFLG_MAYBE_SELF_SIGS`: this process may have signals outstanding to itself.
    // Port of erts/emulator/beam/erl_process.h:1404-1406, OTP-29.1.1.
    fn set_maybe_self_sigs(&self) {
        self.xstate
            .fetch_or(pxsflg::MAYBE_SELF_SIGS, Ordering::Relaxed);
    }

    /// Clear `ERTS_PXSFLG_MAYBE_SELF_SIGS` once no signals remain in the outer or middle queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7114-7122, OTP-29.1.1.
    fn clear_maybe_self_sigs(&self) {
        self.xstate
            .fetch_and(!pxsflg::MAYBE_SELF_SIGS, Ordering::Relaxed);
    }

    /// Whether `ERTS_PXSFLG_MAYBE_SELF_SIGS` is set.
    fn maybe_self_sigs(&self) -> bool {
        self.xstate.load(Ordering::Relaxed) & pxsflg::MAYBE_SELF_SIGS != 0
    }

    /// The scheduling bits of the process state word (`p->state`).
    fn run_state(&self) -> RunStateWord<'_> {
        RunStateWord(self.input.state())
    }
    /// Actual priority (`ERTS_PSFLGS_GET_ACT_PRIO(state)`): the user priority, elevated by
    /// pending system tasks.
    fn priority(&self) -> Priority {
        Priority::from_index(psflg::act_prio(self.input.state().load(Ordering::Acquire)) as u8)
    }

    /// User priority (`ERTS_PSFLGS_GET_USR_PRIO(state)`).
    fn user_priority(&self) -> Priority {
        Priority::from_index(psflg::usr_prio(self.input.state().load(Ordering::Acquire)) as u8)
    }

    /// `fetch_sys_task(c_p, state, &qmask, &prio)`: unlink the next system task under
    /// `ERTS_PROC_LOCK_STATUS`, unless the process has exclusively higher priority user work,
    /// and recompute the actual priority and `ERTS_PSFLG_SYS_TASKS` from what is left.
    /// `state` is the caller's last read of the state word; `delayed_qmask` is the `qmask` of
    /// `ERTS_PSD_DELAYED_GC_TASK_QS`, which only the process itself (main lock) reads. Returns
    /// the task with its priority, and the mask of the queues that still hold tasks.
    // Port of erts/emulator/beam/erl_process.c:10646-10786 (fetch_sys_task), OTP-29.1.1.
    pub(crate) fn fetch_sys_task(&self, state: u32, delayed_qmask: u8) -> FetchedSysTask<M> {
        let mut slot = self.lock_status();
        let mut qmask = 0;
        let mut found = None;
        if let Some(queues) = slot.as_mut() {
            qmask = queues.qmask();
            if state & (psflg::DIRTY_WORK | psflg::ACTIVE | psflg::EXITING | psflg::SUSPENDED)
                == psflg::ACTIVE
            {
                // No sys tasks if we got exclusively higher prio user work to do; ignoring
                // dirty work.
                let blocked = match psflg::usr_prio(state) {
                    0 => qmask & MAX_BIT == 0,
                    1 => qmask & (MAX_BIT | HIGH_BIT) == 0,
                    _ => false,
                };
                if blocked {
                    return (None, qmask);
                }
            }
            found = queues.fetch();
            let Some((prio, _)) = &found else {
                unreachable!("a queue set holds a task while its qmask is set");
            };
            qmask = queues.qmask();
            if qmask & (1 << prio) != 0 {
                // The queue still holds tasks: nothing to update.
                return (
                    found.map(|(prio, task)| (Priority::from_index(prio as u8), task)),
                    qmask,
                );
            }
        }
        // `update_state:` the actual priority follows the highest priority task left, queued or
        // delayed.
        let mut qmask2 = qmask;
        if state & psflg::DELAYED_SYS != 0 {
            qmask2 |= delayed_qmask;
        }
        let st_prio = ErtsProcSysTaskQs::<M::SysTask>::highest_priority(qmask2).unwrap_or(3) as u32;
        if qmask == 0 {
            // `unused_qs`: the queue set is freed with its last task.
            *slot = None;
        }
        let mut a = state;
        loop {
            let prio = psflg::usr_prio(a).min(st_prio);
            let mut n = (a & !psflg::ACT_PRIO_MASK) | (prio << psflg::ACT_PRIO_OFFSET);
            if qmask == 0 {
                n &= !psflg::SYS_TASKS;
            }
            if a == n {
                break;
            }
            match self
                .input
                .state()
                .compare_exchange(a, n, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(current) => a = current,
            }
        }
        (
            found.map(|(prio, task)| (Priority::from_index(prio as u8), task)),
            qmask,
        )
    }

    /// Keep an exiting process at the priority of its signal-management task.
    // Port of erts/emulator/beam/erl_process.c (exit_permanent_prio_elevation), OTP-29.1.1.
    fn exit_permanent_sys_task_prio(&self, state: u32, priority: Priority) {
        let task_priority = priority.index() as u32;
        let mut a = state;
        loop {
            debug_assert_ne!(a & psflg::EXITING, 0);
            if task_priority >= psflg::usr_prio(a) {
                return;
            }
            let n = (a & !(psflg::USR_PRIO_MASK | psflg::ACT_PRIO_MASK))
                | (task_priority << psflg::USR_PRIO_OFFSET)
                | (task_priority << psflg::ACT_PRIO_OFFSET);
            match self
                .input
                .state()
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(current) => a = current,
            }
        }
    }

    /// Set the user priority; the actual priority follows it unless system tasks keep it
    /// elevated. It takes effect when the process is next queued. `delayed_qmask` is the `qmask`
    /// of `ERTS_PSD_DELAYED_GC_TASK_QS`, which the process itself (main lock) reads.
    // Port of erts/emulator/beam/erl_process.c:9456-9545 (erts_set_process_priority),
    // OTP-29.1.1.
    fn set_user_priority(&self, nprio: Priority, delayed_qmask: u8) {
        let nprio = nprio.index() as u32;
        let mut a = self.input.state().load(Ordering::Relaxed);
        if psflg::usr_prio(a) == nprio {
            return;
        }
        let mut status = (a & psflg::ACTIVE_SYS != 0).then(|| self.lock_status());
        loop {
            let aprio = if a & (psflg::ACTIVE_SYS | psflg::DELAYED_SYS) == 0 {
                nprio
            } else {
                let status = status.get_or_insert_with(|| self.lock_status());
                let mut qmask = 0;
                if a & psflg::SYS_TASKS != 0 {
                    qmask |= status.as_ref().map_or(0, |queues| queues.qmask());
                }
                if a & psflg::DELAYED_SYS != 0 {
                    qmask |= delayed_qmask;
                }
                ErtsProcSysTaskQs::<M::SysTask>::highest_priority(qmask)
                    .map_or(nprio, |prio| nprio.min(prio as u32))
            };
            let n = (a & !(psflg::USR_PRIO_MASK | psflg::ACT_PRIO_MASK))
                | (nprio << psflg::USR_PRIO_OFFSET)
                | (aprio << psflg::ACT_PRIO_OFFSET);
            match self
                .input
                .state()
                .compare_exchange(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(current) => a = current,
            }
        }
    }
}

/// Process table: erts' `ErtsPTab` slots plus its free identifier ring.
///
/// Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element,
/// erts_ptab_delete_element, erts_ptab_test_next_id), OTP-29.1.1.
struct ProcessReservation<'a> {
    _shared: arinsal_term::FrequentReadGuard<'a, ()>,
    data: u64,
    pid: Pid,
    pix: usize,
    started_interval: u64,
}

struct ProcessTable<T: Task> {
    ids: PtabIdRing,
    /// `erts_proc.tab`: the base of the process pointer array. `ids` owns the backing
    /// allocation for the lifetime of this table.
    process_slots: usize,
    /// `ptab->list.data.rwmtx`: test_next_id excludes concurrent inserts and removals.
    /// Port of erts/emulator/beam/erl_ptab.c (erts_ptab_init_table:
    /// `ERTS_RWMTX_TYPE_EXTREMELY_FREQUENT_READ`), OTP-29.1.1: inserts and removals take it
    /// as readers, each on its own reader-group line.
    lock: arinsal_term::FrequentReadRwLock<()>,
    /// `ptab->list.data.interval`: read into each new element's `started_interval` and
    /// stepped only when a later interval is needed.
    interval: AtomicU64,
    /// `ptab->r.o.pix_mask`.
    pix_mask: usize,
    /// The thread progress that releases the table's references (erts_ptab_delete_element
    /// schedules the release as a later operation).
    progress: Arc<thr_progress::ThrProgress>,
    /// One shared ordered list of invocation markers and deleted elements.
    list_deleted: parking_lot::Mutex<PtabListLog<Pid>>,
    /// `ptab->list.data.deleted.end != NULL`: a table-list BIF owns a marker in the list.
    /// Changed only under the write lock, so a remover holding it shared reads it without
    /// taking the list's mutex.
    list_active: AtomicBool,
    _process: std::marker::PhantomData<ProcRef<T>>,
}

/// An element removed while a table-list BIF is scanning table chunks.
#[derive(Clone, Copy, Debug)]
pub struct PtabListDeleted<T: Copy> {
    /// Table index occupied by the deleted process.
    pub index: u32,
    /// Deleted identifier.
    pub id: T,
    /// Table interval when this incarnation was inserted.
    pub started_interval: u64,
    /// Table interval when it was deleted.
    pub deleted_interval: u64,
}

#[derive(Clone, Copy)]
enum PtabListEntry<T: Copy> {
    Invocation { interval: u64 },
    Deleted(PtabListDeleted<T>),
}

struct PtabListNode<T: Copy> {
    prev: Option<usize>,
    next: Option<usize>,
    entry: PtabListEntry<T>,
}

/// Shared invocation and deletion list used by process and port table-list BIFs.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabListBifData list nodes), OTP-29.1.1.
pub struct PtabListLog<T: Copy> {
    nodes: Vec<Option<PtabListNode<T>>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    active_markers: usize,
}

impl<T: Copy> Default for PtabListLog<T> {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            active_markers: 0,
        }
    }
}

impl<T: Copy> PtabListLog<T> {
    // Port of erts/emulator/beam/erl_ptab.c (ptab_list_deleted_el list append), OTP-29.1.1.
    fn allocate(&mut self, entry: PtabListEntry<T>) -> usize {
        let node = PtabListNode {
            prev: self.tail,
            next: None,
            entry,
        };
        let index = self.free.pop().unwrap_or_else(|| {
            self.nodes.push(None);
            self.nodes.len() - 1
        });
        self.nodes[index] = Some(node);
        if let Some(tail) = self.tail {
            self.nodes[tail].as_mut().unwrap().next = Some(index);
        } else {
            self.head = Some(index);
        }
        self.tail = Some(index);
        index
    }

    /// Append the invocation marker that brackets one table-list scan.
    // Port of erts/emulator/beam/erl_ptab.c:746-951 (erts_ptab_list / INITIALIZING), OTP-29.1.1.
    pub fn begin(&mut self, interval: u64) -> usize {
        self.active_markers += 1;
        self.allocate(PtabListEntry::Invocation { interval })
    }

    /// Whether a listing invocation still owns a marker in the shared list.
    pub fn has_invocations(&self) -> bool {
        self.active_markers != 0
    }

    /// Remove an invocation marker when its trapping BIF is abandoned.
    // Port of erts/emulator/beam/erl_ptab.c:780-875 (cleanup_ptab_list_bif_data), OTP-29.1.1.
    pub fn cancel(&mut self, marker: usize) {
        if self.nodes.get(marker).is_some_and(Option::is_some)
            && matches!(
                self.nodes[marker].as_ref().unwrap().entry,
                PtabListEntry::Invocation { .. }
            )
        {
            self.unlink(marker);
            let _ = self.prune_before_first_marker();
        }
    }

    /// Append a deletion record when at least one invocation marker is active.
    // Port of erts/emulator/beam/erl_ptab.c:675 (erts_ptab_delete_element), OTP-29.1.1.
    pub fn record(&mut self, deleted: PtabListDeleted<T>) {
        if self.has_invocations() {
            self.allocate(PtabListEntry::Deleted(deleted));
        }
    }

    /// Inspect at most ten deletion records per reduction and move/remove the invocation marker.
    // Port of erts/emulator/beam/erl_ptab.c:1068-1184 (INSPECTING_DELETED), OTP-29.1.1.
    pub fn inspect(
        &mut self,
        marker: usize,
        invocation_interval: u64,
        chunk_intervals: &[u64],
        max_reds: u32,
        mut append_id: impl FnMut(T),
    ) -> (u32, bool) {
        const DELETED_PER_RED: u32 = 10;
        debug_assert!(matches!(
            self.nodes[marker].as_ref().unwrap().entry,
            PtabListEntry::Invocation { interval } if interval == invocation_interval
        ));
        let marker_was_head = self.head == Some(marker);
        let mut cursor = self.nodes[marker].as_ref().and_then(|node| node.next);
        self.detach(marker);
        let mut free_deleted = marker_was_head
            && cursor.is_some_and(|index| {
                matches!(
                    self.nodes[index].as_ref().unwrap().entry,
                    PtabListEntry::Deleted(_)
                )
            });
        let mut inspected = 0_usize;
        let mut freed = 0_u32;
        while let Some(index) = cursor {
            let (entry, next) = {
                let node = self.nodes[index].as_ref().unwrap();
                (node.entry, node.next)
            };
            if (inspected as u32 / DELETED_PER_RED).saturating_add(freed) >= max_reds {
                break;
            }
            cursor = next;
            match entry {
                PtabListEntry::Invocation { .. } => free_deleted = false,
                PtabListEntry::Deleted(deleted) => {
                    let chunk = deleted.index as usize / 1000;
                    if deleted.started_interval < invocation_interval
                        && chunk_intervals
                            .get(chunk)
                            .is_some_and(|interval| deleted.deleted_interval < *interval)
                    {
                        append_id(deleted.id);
                    }
                    inspected += 1;
                    if free_deleted {
                        self.unlink(index);
                        freed += 1;
                    }
                    if inspected.is_multiple_of(DELETED_PER_RED as usize)
                        && (inspected as u32 / DELETED_PER_RED).saturating_add(freed) >= max_reds
                    {
                        break;
                    }
                }
            }
        }
        let done = cursor.is_none();
        if done {
            self.free_detached(marker);
        } else if let Some(next) = cursor {
            self.insert_before(next, marker);
        }
        (inspected as u32 / DELETED_PER_RED + freed, done)
    }

    fn unlink(&mut self, index: usize) {
        let entry = self.nodes[index].as_ref().unwrap().entry;
        self.detach(index);
        self.free_detached_entry(index, entry);
    }

    fn free_detached(&mut self, index: usize) {
        let entry = self.nodes[index].as_ref().unwrap().entry;
        self.free_detached_entry(index, entry);
    }

    fn free_detached_entry(&mut self, index: usize, entry: PtabListEntry<T>) {
        self.nodes[index] = None;
        if matches!(entry, PtabListEntry::Invocation { .. }) {
            self.active_markers -= 1;
        }
        self.free.push(index);
    }

    fn detach(&mut self, index: usize) {
        let node = self.nodes[index].as_ref().unwrap();
        let prev = node.prev;
        let next = node.next;
        if let Some(prev) = prev {
            self.nodes[prev].as_mut().unwrap().next = next;
        } else {
            self.head = next;
        }
        if let Some(next) = next {
            self.nodes[next].as_mut().unwrap().prev = prev;
        } else {
            self.tail = prev;
        }
    }

    fn insert_before(&mut self, next: usize, index: usize) {
        let prev = self.nodes[next].as_ref().unwrap().prev;
        let node = self.nodes[index].as_mut().unwrap();
        node.prev = prev;
        node.next = Some(next);
        if let Some(prev) = prev {
            self.nodes[prev].as_mut().unwrap().next = Some(index);
        } else {
            self.head = Some(index);
        }
        self.nodes[next].as_mut().unwrap().prev = Some(index);
    }

    fn prune_before_first_marker(&mut self) -> u32 {
        let mut cursor = self.head;
        let mut freed = 0;
        while let Some(index) = cursor {
            let node = self.nodes[index].as_ref().unwrap();
            if matches!(node.entry, PtabListEntry::Invocation { .. }) {
                break;
            }
            if matches!(node.entry, PtabListEntry::Deleted(_)) {
                freed += 1;
            }
            cursor = node.next;
            self.unlink(index);
        }
        freed
    }
}

impl<T: Task> ProcessTable<T> {
    fn new(capacity: u32, progress: Arc<thr_progress::ThrProgress>) -> Self {
        let ids = PtabIdRing::new_process_table(capacity);
        // erts_ptab_init_table fills in `erts_proc.r.o`, the one layout every pid word
        // (`erts_ptab_make_id`) and `internal_pid_index` use: install it before any pid exists.
        // Port of erts/emulator/beam/erl_ptab.c:383 (erts_ptab_init_table), OTP-29.1.1.
        arinsal_term::ptab::set_process_table_layout(ids.layout());
        let process_slots = ids
            .process_slot(0)
            .expect("process table has at least one slot")
            .as_ptr() as usize;
        Self {
            pix_mask: ids.layout().max() as usize - 1,
            process_slots,
            ids,
            lock: arinsal_term::FrequentReadRwLock::new(()),
            interval: AtomicU64::new(0),
            progress,
            list_deleted: parking_lot::Mutex::new(PtabListLog::default()),
            list_active: AtomicBool::new(false),
            _process: std::marker::PhantomData,
        }
    }

    fn slot(&self, pix: u32) -> Option<&AtomicPtr<()>> {
        self.ids.process_slot(pix)
    }

    fn slot_occupied(&self, pix: u32) -> bool {
        self.slot(pix)
            .is_some_and(|slot| !slot.load(Ordering::Acquire).is_null())
    }

    /// Table index of a pid, the order `erlang:processes/0` reports.
    /// `internal_pid_index`: the mask of the word's payload.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pixdata2pix), OTP-29.1.1.
    #[inline]
    fn index(&self, pid: Pid) -> u32 {
        (pid.pixdata() as usize & self.pix_mask) as u32
    }

    fn insert(
        &self,
        progress: &Progress,
        task: T,
        priority: Priority,
        bound_worker: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcPtr<T>, HeldMainLock), Error> {
        self.insert_try_init(
            progress,
            || Ok(task),
            |_, _| Ok::<(), std::convert::Infallible>(()),
            priority,
            bound_worker,
            static_flags,
        )
        .map_err(|error| match error {
            SpawnInitError::Table(error) => error,
            SpawnInitError::Init(never) => match never {},
        })
    }

    /// Allocate a process struct with the task `make` builds, let `init` set the task up in
    /// place, then publish it in the table.
    ///
    /// Port of erts/emulator/beam/erl_process.c (erl_create_process: alloc_process takes the
    /// struct and its table entry, then the fields are initialized in place) and erl_ptab.c
    /// (erts_ptab_new_element), OTP-29.1.1. A failing `init` gives the identifier back.
    #[inline(always)]
    fn insert_try_init<E>(
        &self,
        progress: &Progress,
        make: impl FnOnce() -> Result<T, E>,
        init: impl FnOnce(Pid, &mut T) -> Result<(), E>,
        priority: Priority,
        bound_worker: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcPtr<T>, HeldMainLock), SpawnInitError<E>> {
        self.insert_with_cell_init(
            progress,
            |pid, cell| {
                cell.init_with(pid, make)?;
                init(pid, cell.task_mut())
            },
            priority,
            bound_worker,
            None,
            static_flags,
        )
    }

    /// Allocate the process block, prepare fallible task inputs, then construct the task value
    /// directly in its final cell before the optional fallible in-place initialization.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process/alloc_process), OTP-29.1.1.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)] // The ErlSpawnOpts fields erl_create_process reads.
    fn insert_try_prepare_init<P, E>(
        &self,
        progress: &Progress,
        prepare: impl FnOnce() -> Result<P, E>,
        build: impl FnOnce(P, &mut std::mem::MaybeUninit<T>) -> &mut T,
        init: impl FnOnce(Pid, &mut T) -> Result<(), E>,
        priority: Priority,
        bound_worker: Option<usize>,
        alloc_ix: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcPtr<T>, HeldMainLock), SpawnInitError<E>> {
        self.insert_with_cell_init(
            progress,
            |pid, cell| {
                let prepared = prepare()?;
                cell.init_in_place(pid, |slot| build(prepared, slot));
                init(pid, cell.task_mut())
            },
            priority,
            bound_worker,
            alloc_ix,
            static_flags,
        )
    }

    #[inline(always)]
    fn insert_with_cell_init<E>(
        &self,
        progress: &Progress,
        init: impl FnOnce(Pid, &mut TaskCell<T>) -> Result<(), E>,
        priority: Priority,
        bound_worker: Option<usize>,
        alloc_ix: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcPtr<T>, HeldMainLock), SpawnInitError<E>> {
        // Port of erts/emulator/beam/erl_process.c (alloc_process), OTP-29.1.1: allocate the
        // Process block before erts_ptab_new_element takes the table lock.
        let Some((process, initialized, context)) = ProcRef::new_with(
            alloc_ix,
            || {
                // Port of erts/emulator/beam/erl_ptab.c:500 (erts_ptab_new_element), OTP-29.1.1.
                let shared = self.lock.read();
                self.ids.reserve().map(|data| ProcessReservation {
                    _shared: shared,
                    data,
                    pid: Pid::from_data(data),
                    pix: self.ids.layout().data2pix(data) as usize,
                    started_interval: self.interval.load(Ordering::Relaxed),
                })
            },
            |context| Process {
                btm: ProcLock::new(ProcBtm {
                    tree: BifTimerTree::default(),
                    paused: None,
                }),
                shared: ProcShared {
                    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element:
                    // erts_current_interval_nob), OTP-29.1.1.
                    started_interval: context.started_interval,
                    static_flags,
                    rq_link: run_queue::RqLink::default(),
                    // erl_process.c (alloc_process: erts_init_runq_proc(p, rq, bound)).
                    run_queue: AtomicUsize::new(
                        bound_worker.map_or(runq_word(0, false), |rq| runq_word(rq, true)),
                    ),
                    sched_stat_scheduler_id: AtomicUsize::new(0),
                    exit_flags: AtomicU32::new(0),
                    trace_flags: AtomicU32::new(0),
                    tracee: ProcLock::new(Vec::new()),
                    status: ProcLock::new(None),
                    ptab_deleted: AtomicBool::new(false),
                    reg_atom: AtomicU32::new(u32::MAX),
                    rtimer: ReceiveTimer::default(),
                    input: Incoming::with_state(
                        psflg::initial(priority.index() as u32),
                        context.pid.data(),
                    ),
                    xstate: AtomicU32::new(0),
                },
                cell: ProcLock::new(TaskCell::uninit()),
            },
            |process, context| {
                // alloc_process: the task is written straight into the allocated struct.
                let cell = process.cell.get_mut();
                let result = init(context.pid, cell);
                if result.is_ok() {
                    process.bind_prefix_state();
                    let probe = SignalProbe::of(process, progress);
                    process.cell.get_mut().task_mut().set_signal_probe(probe);
                }
                result
            },
        ) else {
            return Err(SpawnInitError::Table(Error::Capacity));
        };
        if let Err(error) = initialized {
            drop(process);
            self.ids.release(context.data);
            return Err(SpawnInitError::Init(error));
        }
        // Port of erts/emulator/beam/erl_process.c:12535 (alloc_process: "All proc locks are
        // locked by this thread" before the process is published), OTP-29.1.1: the creator
        // holds the main lock until erl_create_process schedules the process.
        let main_lock = process.lock_main().keep_locked();
        // The table's reference is the `refc` 1 `alloc_process` set (erl_ptab.c
        // erts_ptab_new_element); the creator keeps `Process *` without a reference.
        let child = ProcPtr::of(&process);
        self.ids
            .process_slot_store(context.pix as u32, process.into_raw(), Ordering::Release);
        drop(context);
        Ok((child, main_lock))
    }

    /// Run `f` on the process in slot `pix`. Thread progress keeps it alive: a managed thread
    /// passes no progress point meanwhile, and another thread delays progress.
    ///
    /// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw and the
    /// erts_thr_progress_unmanaged_delay of erts_proc_lookup_inc_refc), OTP-29.1.1.
    fn with_slot<R>(&self, pix: u32, f: impl FnOnce(&ProcRef<T>) -> R) -> Option<R> {
        let mut result = None;
        let mut f = Some(f);
        self.with_slot_range(pix, pix.saturating_add(1), |process| {
            result = Some(f.take().expect("one slot callback is called once")(process));
        });
        result
    }

    /// Scan one range while delaying thread progress once for the whole chunk.
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    // Out of line: inlined next to a `managed` branch, LLVM hoists the thread-local address of
    // `is_managed_thread_of` above the branch and a managed caller still pays the lookup.
    #[inline(never)]
    fn with_slot_range(&self, first: u32, limit: u32, mut f: impl FnMut(&ProcRef<T>)) {
        self.with_slot_range_inner(first, limit, false, None, &mut f);
    }

    /// Scan slots until the range ends or `max` occupied slots have been visited, returning
    /// the first slot after the scan. The single thread-progress scope matches the process-table
    /// scan in `erts_ptab_processes_next`.
    // Port of erts/emulator/beam/erl_ptab.c:1515 (erts_ptab_processes_next), OTP-29.1.1.
    #[inline(never)]
    fn with_slot_range_limit(
        &self,
        first: u32,
        limit: u32,
        max: usize,
        mut f: impl FnMut(&ProcRef<T>),
    ) -> u32 {
        self.with_slot_range_inner(first, limit, false, Some(max), &mut f)
    }

    /// Scan while the caller holds the table write lock, which prevents slot removal.
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    #[inline(never)]
    fn with_slot_range_ptab_locked(&self, first: u32, limit: u32, mut f: impl FnMut(&ProcRef<T>)) {
        self.with_slot_range_inner(first, limit, true, None, &mut f);
    }

    #[inline(never)]
    fn with_slot_range_inner(
        &self,
        first: u32,
        limit: u32,
        ptab_locked: bool,
        max: Option<usize>,
        f: &mut impl FnMut(&ProcRef<T>),
    ) -> u32 {
        let delay = (!ptab_locked).then(|| thr_progress::unmanaged_delay(&self.progress));
        let limit = limit.min(self.ids.process_slot_count());
        let mut pix = first.min(limit);
        let mut visited = 0;
        while pix < limit && max.is_none_or(|max| visited < max) {
            let raw = self
                .slot(pix)
                .expect("process-table slot is in range")
                .load(Ordering::Acquire);
            if !raw.is_null() {
                let _lookup = (!ptab_locked).then(thr_progress::LookupScope::enter);
                // SAFETY: `raw` remains table-owned during the delay, and a later operation
                // cannot release it until thread progress has passed this chunk, or until the
                // caller releases the process-table write lock for a ptab list scan.
                unsafe { ProcRef::with_borrowed(raw, &mut *f) };
                visited += 1;
            }
            pix += 1;
        }
        if let Some(delay) = delay {
            thr_progress::unmanaged_continue(&self.progress, delay);
        }
        pix
    }

    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_list / ptab_list_bif_engine), OTP-29.1.1.
    fn begin_ptab_list_chunk(
        &self,
        limit: u32,
        track_deletions: bool,
        reserve_ids: impl FnOnce(usize),
        mut append_pid: impl FnMut(Pid),
    ) -> (Option<usize>, u64, usize) {
        let _exclusive = self.lock.write();
        let count = self.ids.count();
        let interval = if track_deletions {
            self.interval.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
        } else {
            self.interval.load(Ordering::Acquire)
        };
        let marker = if track_deletions {
            let mut log = self.list_deleted.lock();
            let marker = log.begin(interval);
            self.list_active
                .store(log.has_invocations(), Ordering::Release);
            Some(marker)
        } else {
            None
        };
        reserve_ids(count);
        self.with_slot_range_ptab_locked(0, limit, |process| {
            if !track_deletions || process.started_interval < interval {
                append_pid(process.pid());
            }
        });
        (marker, interval, count)
    }

    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    fn scan_ptab_list_chunk(
        &self,
        first: u32,
        limit: u32,
        invocation_interval: u64,
        append_pid: &mut impl FnMut(Pid),
    ) -> u64 {
        let _exclusive = self.lock.write();
        let chunk_interval = self.interval.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        self.with_slot_range_ptab_locked(first, limit, |process| {
            if process.started_interval < invocation_interval {
                append_pid(process.pid());
            }
        });
        chunk_interval
    }

    fn inspect_ptab_list_deleted(
        &self,
        marker: usize,
        invocation_interval: u64,
        chunk_intervals: &[u64],
        max_reds: u32,
        append_pid: impl FnMut(Pid),
    ) -> (u32, bool) {
        let _exclusive = self.lock.write();
        let mut log = self.list_deleted.lock();
        let result = log.inspect(
            marker,
            invocation_interval,
            chunk_intervals,
            max_reds,
            append_pid,
        );
        self.list_active
            .store(log.has_invocations(), Ordering::Release);
        result
    }

    /// Drops the marker of an abandoned listing.
    // Port of erts/emulator/beam/erl_ptab.c:780-875 (cleanup_ptab_list_bif_data), OTP-29.1.1:
    // the write lock is held while the list changes.
    fn cancel_ptab_list(&self, marker: usize) {
        let _exclusive = self.lock.write();
        let mut log = self.list_deleted.lock();
        log.cancel(marker);
        self.list_active
            .store(log.has_invocations(), Ordering::Release);
    }

    fn load_slot(&self, pix: u32) -> Option<ProcRef<T>> {
        if pix >= self.ids.process_slot_count() {
            return None;
        }
        self.with_slot(pix, ProcRef::clone)
    }

    fn lookup(&self, pid: Pid) -> Option<ProcRef<T>> {
        self.load_slot(self.index(pid))
            .filter(|process| process.pid() == pid)
    }

    /// Run `f` on a live process without touching its reference count.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: thread
    // progress keeps the process struct alive during the lookup.
    fn with_live<R>(&self, pid: Pid, f: impl FnOnce(&ProcRef<T>) -> R) -> Option<R> {
        self.with_slot(self.index(pid), |process| {
            (process.pid() == pid).then(|| f(process))
        })
        .flatten()
    }

    /// [`ProcessTable::with_live`] for a caller that is a managed thread of this scheduler (a
    /// process running on a normal scheduler): it passes no progress point during `f`, so
    /// the lookup delays nothing and reads no thread-local, as `erts_proc_lookup_raw` does.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
    fn with_live_managed<R>(&self, pid: Pid, f: impl FnOnce(&ProcRef<T>) -> R) -> Option<R> {
        debug_assert!(
            thr_progress::is_managed_thread_of(&self.progress),
            "a managed lookup runs on a managed thread"
        );
        self.with_live_managed_word(pid.word(), f)
    }

    /// [`ProcessTable::with_live_managed`] by the tagged pid word: `internal_pid_index` is the
    /// mask of the payload (`erts_ptab_id2pix`) and the element's `common.id` is compared with
    /// the word, as `erts_proc_lookup_raw` does.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
    fn with_live_managed_word<R>(&self, word: u64, f: impl FnOnce(&ProcRef<T>) -> R) -> Option<R> {
        let pix = ((word >> 4) as usize) & self.pix_mask;
        ProcRef::with_slot_managed(self.process_slots, pix, word, f)
    }

    fn remove(&self, pid: Pid) {
        // Port of erts/emulator/beam/erl_ptab.c:675 (erts_ptab_delete_element), OTP-29.1.1.
        let shared = self.lock.read();
        let log_active = self.list_active.load(Ordering::Acquire);
        if log_active {
            drop(shared);
            let _exclusive = self.lock.write();
            self.remove_locked(pid, true);
        } else {
            self.remove_locked(pid, false);
        }
    }

    fn remove_locked(&self, pid: Pid, log_active: bool) {
        let pix = self.index(pid);
        let removed = log_active
            .then(|| self.load_slot(self.index(pid)))
            .flatten();
        // `erts_atomic_set_relb(&ptab->r.o.tab[pix], ERTS_AINT_NULL)`: a plain release store.
        self.ids
            .process_slot_store(pix, std::ptr::null_mut(), Ordering::Release);
        if let Some(process) = removed {
            // save_deleted_element: the deletion is stamped with the current interval
            // (erts_current_interval_nob); only the list BIF steps it, never a delete.
            let entry = PtabListDeleted {
                index: self.index(pid),
                id: pid,
                started_interval: process.started_interval,
                deleted_interval: self.interval.load(Ordering::Acquire),
            };
            self.list_deleted.lock().record(entry);
        }
        self.ids.release(pid.data());
        // The process table has no `release_element` (erl_process.c:765 erts_ptab_init_table
        // with NULL): the slot's reference is the process's own, which stays with the exiting
        // process through every later exit phase, yields and suspends included, and is
        // released at ERTS_CONTINUE_EXIT_DONE (RunCtx::erts_proc_exit_free).
        // `release_all` runs after every scheduler has suspended, during runtime halt. erts
        // leaves queued later ops for process exit to reclaim; it does not run them at halt.
    }

    /// Detach every process at VM shutdown so the references they hold to shared runtime
    /// objects are released (the runtime owns the scheduler, the table owns the processes).
    fn release_all(&self) {
        let mut next = 0;
        loop {
            let (pids, after) = self.pids_in_range(next, u32::MAX, 4096);
            if pids.is_empty() {
                break;
            }
            for pid in pids {
                // A process still held by a blocked worker keeps its cell; it is only detached.
                if let Some(process) = self.load_slot(self.index(pid)) {
                    if let Some(mut cell) = process.try_lock_main() {
                        cell.task_mut().scheduler_shutdown();
                    }
                    // The element is deleted here: a worker still running this process must
                    // not delete it again when its exit reaches ERTS_CONTINUE_EXIT_FREE.
                    process.ptab_deleted.store(true, Ordering::Relaxed);
                }
                self.remove(pid);
            }
            next = after;
        }
    }

    fn live_count(&self) -> usize {
        (0..self.ids.process_slot_count())
            .filter(|&pix| {
                self.ids
                    .process_slot_load(pix, Ordering::Acquire)
                    .is_some_and(|slot| !slot.is_null())
            })
            .count()
    }

    /// Live pids in slots `first..limit`, at most `max`, and the slot after the last
    /// one inspected.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:1515 (erts_ptab_processes_next scan loop), OTP-29.1.1.
    fn pids_in_range(&self, first: u32, limit: u32, max: usize) -> (Vec<Pid>, u32) {
        let mut pids = Vec::new();
        let limit = limit.min(self.ids.process_slot_count());
        let scan_end = self.with_slot_range_limit(first, limit, max, |process| {
            pids.push(process.pid());
        });
        (pids, scan_end)
    }

    fn scheduler_shutdown(&self) {
        for pix in 0..self.ids.layout().max() {
            if let Some(process) = self.load_slot(pix) {
                process.lock_main().task_mut().scheduler_shutdown();
            }
        }
    }

    fn test_next_id(&self, set: bool, next: u64) -> u64 {
        // Port of erts/emulator/beam/erl_ptab.c:1356 (erts_ptab_test_next_id), OTP-29.1.1.
        let _exclusive = self.lock.write();
        self.ids
            .test_next_id(set, next, |pix| self.slot_occupied(pix))
    }
}

struct Scheduled<T: Task> {
    /// The process (`Process *`); an entry of a normal run queue holds no reference.
    process: ProcPtr<T>,
    /// The reference the entry owns: a dirty run queue entry's (erl_process.c:6846/6886
    /// erts_proc_inc_refc for a dirty queue only), a proxy's (make_proxy_proc), or the one
    /// erts_continue_exit_process took for a free process still queued. Dropped where erts
    /// calls erts_proc_dec_refc / free_proxy_proc.
    count: Option<ProcRef<T>>,
    /// Which entry the process gets: its own (`Real`), a duplicate (`Proxy`) or none (`Not`,
    /// the process is already queued at the same or a higher priority).
    kind: Enqueue,
    /// The priority queue the entry is in or goes to.
    queue: usize,
    /// The priority the entry is counted at in the run queue lengths: `prio` of
    /// `enqueue_process`, read back as the entry's `ERTS_PSFLGS_GET_PRQ_PRIO` by
    /// `dequeue_process` (erl_process.c:3951-4030), OTP-29.1.1. Unlike `queue` it tells low
    /// from normal.
    prio: u8,
    /// Port of erts/emulator/beam/erl_process.h (`Process.schedule_count`), OTP-29.1.1:
    /// times the entry reaches the head of the normal queue before it runs.
    schedule_count: u8,
}

impl<T: Task> Scheduled<T> {
    /// An entry of `kind` enqueued at priority `prio`.
    // Port of erts/emulator/beam/erl_process.c:3957 (enqueue_process: `schedule_count`
    // from the enqueue priority), OTP-29.1.1.
    fn at_prio(process: &ProcRef<T>, kind: Enqueue, prio: usize) -> Self {
        let schedule_count = if prio == balance::PRIORITY_LOW {
            balance::RESCHEDULE_LOW
        } else {
            1
        };
        Self {
            process: ProcPtr::of(process),
            count: None,
            kind,
            queue: queue_index(prio),
            prio: prio as u8,
            schedule_count,
        }
    }

    /// Run queue priority queue of this entry: low priority processes share the normal
    /// queue (erl_process.c:3961, enqueue_process).
    fn queue(&self) -> usize {
        self.queue
    }
}

/// Port of erts/emulator/beam/erl_process.c:3961 (enqueue_process), OTP-29.1.1: the low
/// priority level has no queue of its own.
fn queue_index(priority: usize) -> usize {
    priority.min(balance::PRIORITY_NORMAL)
}

/// `esdp->timer_service` with `esdp->timer_wheel`: owned by its scheduler; other threads reach
/// it only through misc aux work (bif_timer_access_request) and its canceled-timer queue.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsHLTimerService), OTP-29.1.1.
pub(crate) struct TimerService<T: Task> {
    /// `srv->canceled_queue`: the owner's intrusive, thread-progress gated timer queue.
    canceled_queue: CanceledTimerQueue,
    wheel: UnsafeCell<Wheel<T>>,
}

struct LocalInit {
    worker_id: usize,
    check_time_reds: u32,
    /// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.last_monotonic_time),
    /// OTP-29.1.1: the time of this scheduler's latest clock read.
    last_monotonic_ms: u64,
    profile_active: bool,
}

impl LocalInit {
    /// Runs on the scheduler thread; `now` is its first clock read.
    fn into_local<T: Task>(self) -> Local<T> {
        Local {
            worker_id: self.worker_id,
            check_time_reds: Cell::new(self.check_time_reds),
            last_monotonic_ms: Cell::new(self.last_monotonic_ms),
            suspend_counted: Cell::new(false),
            current_online: Cell::new(true),
            profile_active: Cell::new(self.profile_active),
            wakeup_other: Cell::new(0),
            wakeup_other_reds: Cell::new(0),
            timer_walk: TimerWalk::new(),
            pending_signal: PendingSlot::default(),
            _task: std::marker::PhantomData,
        }
    }
}
pub use thr_progress::{
    debug_print_state as thread_progress_debug_print_state, thread_progress_wait,
};

/// The receiver is not executing, so its heap stays put for the caller that holds
/// the main lock. `RUNNING` owns the cell for the whole slice. `EXITED` is gone.
/// A dirty job sets `ERTS_PSFLG_DIRTY_RUNNING`. `QUEUED` and `WAITING` are stable: collection
/// fetches the outer queue before it scans (erl_gc.c:987).
/// Port of erts/emulator/beam/erl_message.c:621 (`erts_try_alloc_message_on_heap`
/// try-locks the main lock and rejects a volatile heap), OTP-29.1.1.
/// The receiver's `ERTS_PSFLG_OFF_HEAP_MSGQ`, read from the process the send already found
/// (`erts_atomic32_read_nob(&receiver->state)` in erts_send_message).
fn receiver_off_heap_msgq<T: Task>(process: &Process<T>) -> bool {
    process.input.state().load(Ordering::Relaxed) & psflg::OFF_HEAP_MSGQ != 0
}

/// `ERTS_PSFLGS_VOLATILE_HEAP` in the receiver's state: it is exiting, or a dirty scheduler
/// runs it or one of its system tasks, so its heap may be inconsistent whatever the main lock.
/// A sender tests it before and after `erts_proc_trylock(pp, ERTS_PROC_LOCK_MAIN)`; the main
/// lock itself excludes a scheduler running the process (it holds the lock for the slice).
// Port of erts/emulator/beam/erl_message.c:622-660 (erts_try_alloc_message_on_heap) and
// erl_process.h:1352 (ERTS_PSFLGS_VOLATILE_HEAP), OTP-29.1.1.
fn receiver_volatile_heap<T: Task>(process: &Process<T>) -> bool {
    process.input.state().load(Ordering::Acquire) & psflg::VOLATILE_HEAP != 0
}

struct Inner<T: Task> {
    /// `aux_work_tmo->timer`.
    aux_work_tmo_timer: timer::AuxWorkTmoTimer,
    config: Config,
    table: ProcessTable<T>,
    /// Process queues of each normal run queue (`rq->procs`); the owner dequeues from its own,
    /// other schedulers enqueue to it and steal from it.
    run_queues: Arc<[run_queue::ProcQueues<T>]>,
    /// `canceled_queue` of each scheduler's timer service (`ERTS_SCHEDULER_IX(i)->timer_service`).
    /// `ERTS_SCHEDULER_IX(i)`: stable `ErtsSchedulerData *` slots used by timer cancellation.
    scheduler_data: Vec<AtomicPtr<ErtsSchedulerData<T>>>,
    clock: RealClock,
    /// Requested and applied CPU ids for normal scheduler threads.
    cpu_bind_targets: RwLock<Vec<Option<usize>>>,
    cpu_bind_actual: RwLock<Vec<Option<usize>>>,
    stopped: AtomicBool,
    /// Schedulers suspended for good after the runtime stopped, and the condition the owner
    /// waits on until all of them are (`schdlr_sspnd.mtx` / `schdlr_sspnd.cnd`).
    // Port of erts/emulator/beam/erl_process.c (schdlr_sspnd: mtx, cnd and the suspended
    // scheduler counts suspend_scheduler maintains), OTP-29.1.1.
    stop_suspended: (Mutex<usize>, Condvar),
    halt_started: AtomicBool,
    halt_requested: AtomicBool,
    active_schedulers: AtomicUsize,
    worker_stats: Vec<WorkerCounters>,
    /// `aligned_aux_work_data`: standard aux thread first, then the dirty allocator owners.
    /// Each publishes its state during `aux_thread`; normal schedulers reach theirs via `esdp`.
    aux_thread_awd: Box<[AtomicPtr<ErtsAuxWorkData>]>,
    /// `debug_wait_completed_count`: threads still to finish `erts_debug_wait_completed`, plus
    /// one while a waiter is registered (zero when idle).
    debug_wait_completed_count: AtomicU32,
    /// `debug_wait_completed_flags`: the `ERTS_DEBUG_WAIT_COMPLETED_*` of the running wait.
    debug_wait_completed_flags: AtomicU32,
    /// One cache-aligned SSI per scheduler; it owns the scheduler's ERTS aux-work word.
    // Port of erts/emulator/beam/erl_process.c:6231 (aligned scheduler sleep info), OTP-29.1.1.
    ssi: &'static [Arc<ErtsSchedulerSleepInfo>],
    online_schedulers: AtomicUsize,
    next_queue: AtomicUsize,
    scheduling_blocked: AtomicBool,
    /// Full multi-scheduling block; `block_normal` leaves dirty schedulers eligible.
    // Port of erts/emulator/beam/erl_process.c (`schdlr_sspnd.msb.ongoing`), OTP-29.1.1.
    multi_scheduling_blocked: AtomicBool,
    /// Owns the block lists and the scheduler transition counts under one mutex.
    // Port of erts/emulator/beam/erl_process.c (`schdlr_sspnd`), OTP-29.1.1.
    scheduler_suspend: Mutex<SchedulerSuspend>,
    started_at: Instant,
    /// Port of erts/emulator/beam/erl_process.c:342 (`no_waiting_scheds`), OTP-29.1.1.
    waiting_schedulers: AtomicUsize,
    /// erts thread progress (erl_thr_progress.c) of the normal scheduler threads.
    progress: Arc<thr_progress::ThrProgress>,
    /// `progress` as the domain handle the signal buffer pointer is read and freed through.
    progress_domain: Progress,
    /// Dirty CPU and dirty I/O pools, indexed by [`DirtyKind::index`].
    dirty: [DirtyPool<T>; 2],
    /// `schdlr_sspnd.last_msb_dirty_type` as a [`SchedulerType`] discriminant: the dirty type
    /// that executed last under blocked multi-scheduling. Only the scheduler holding
    /// `ERTS_SSI_FLG_MSB_EXEC` touches it, and the ssi hand-over orders the accesses, as in erts
    /// (no `schdlr_sspnd.mtx` in msb_scheduler_type_switch).
    // Port of erts/emulator/beam/erl_process.c:208 (schdlr_sspnd.last_msb_dirty_type), OTP-29.1.1.
    last_msb_dirty_type: AtomicU8,
    /// The `erts_dirty_process_signal_handler` processes and their notification message.
    dirty_signal_handlers: OnceLock<DirtySignalHandlers<T::Message>>,
    /// Run queue balancing statistics and migration paths.
    balance: Arc<balance::Balance<T>>,
}

/// What an idle scheduler stole from a victim run queue.
enum Stolen<T: Task> {
    /// A process to run now.
    Process(Scheduled<T>),
    /// A port, now queued on the stealing run queue.
    Port,
}

/// Stack-backed equivalent of ERTS DECLARE_EQUEUE for contended victim indices.
// Port of erts/emulator/beam/global.h (DECLARE_EQUEUE, EQUEUE_PUT, EQUEUE_GET) and
// erl_process.c (try_steal_task), OTP-29.1.1.
struct ContendedRunQueues {
    inline: [usize; 16],
    front: usize,
    len: usize,
    overflow: Option<VecDeque<usize>>,
}

impl ContendedRunQueues {
    fn new() -> Self {
        Self {
            inline: [0; 16],
            front: 0,
            len: 0,
            overflow: None,
        }
    }

    fn push_back(&mut self, run_queue: usize) {
        if let Some(overflow) = &mut self.overflow {
            overflow.push_back(run_queue);
        } else if self.len < self.inline.len() {
            let tail = (self.front + self.len) % self.inline.len();
            self.inline[tail] = run_queue;
            self.len += 1;
        } else {
            let mut overflow = VecDeque::with_capacity(self.inline.len() * 2);
            for offset in 0..self.len {
                overflow.push_back(self.inline[(self.front + offset) % self.inline.len()]);
            }
            overflow.push_back(run_queue);
            self.len = 0;
            self.overflow = Some(overflow);
        }
    }

    fn pop_front(&mut self) -> Option<usize> {
        if let Some(overflow) = &mut self.overflow {
            return overflow.pop_front();
        }
        if self.len == 0 {
            return None;
        }
        let run_queue = self.inline[self.front];
        self.front = (self.front + 1) % self.inline.len();
        self.len -= 1;
        Some(run_queue)
    }
}

/// Normal, high and max priority dirty signal handler processes.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:84-86
/// (`erts_dirty_process_signal_handler`, `_high`, `_max`), OTP-29.1.1.
struct DirtySignalHandlers<M> {
    normal: Pid,
    high: Pid,
    max: Pid,
    /// Builds the message telling a handler which process needs its signals handled.
    message: Box<dyn Fn(Pid) -> Option<M> + Send + Sync>,
}

const SCHDLR_SSPND_CHNG_NMSB: u32 = 1 << 0;
const SCHDLR_SSPND_CHNG_MSB: u32 = 1 << 1;
const SCHDLR_SSPND_CHNG_ONLN: u32 = 1 << 2;
const SCHDLR_SSPND_CHNG_DCPU_ONLN: u32 = 1 << 3;

/// Result of a scheduler suspend request, matching `ErtsSchedSuspendResult`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulerSuspendResult {
    /// The change completed while at least one multi-scheduling block remains.
    DoneMschedBlocked,
    /// The change completed while only normal schedulers remain blocked.
    DoneNmschedBlocked,
    /// The caller must yield and return after a full block completes.
    YieldDoneMschedBlocked,
    /// The caller must yield and return after a normal-scheduler block completes.
    YieldDoneNmschedBlocked,
    /// The change completed with multi-scheduling enabled.
    Done,
    /// The caller must restart the BIF after scheduler state changes.
    YieldRestart,
    /// The caller must yield and return `enabled`.
    YieldDone,
    /// The process is no longer live.
    Invalid,
}

#[derive(Clone, Copy, Default)]
struct SchedulerTypeCounts {
    normal: usize,
    dirty_cpu: usize,
    dirty_io: usize,
}

impl SchedulerTypeCounts {
    fn get_mut(&mut self, kind: SchedulerType) -> &mut usize {
        match kind {
            SchedulerType::Normal => &mut self.normal,
            SchedulerType::DirtyCpu => &mut self.dirty_cpu,
            SchedulerType::DirtyIo => &mut self.dirty_io,
        }
    }
}

#[derive(Default)]
struct MultiSchedulingBlock {
    ongoing: bool,
    blockers: SchedulerProcList,
    change_queue: SchedulerProcList,
}

/// Scheduler suspend counts and process lists protected by `schdlr_sspnd.mtx`.
// Port of erts/emulator/beam/erl_process.c (`schdlr_sspnd`), OTP-29.1.1.
struct SchedulerSuspend {
    online: SchedulerTypeCounts,
    current_online: SchedulerTypeCounts,
    active: SchedulerTypeCounts,
    changing: u32,
    normal_block: MultiSchedulingBlock,
    full_block: MultiSchedulingBlock,
}

impl SchedulerSuspend {
    fn new(workers: usize, dirty_cpu: usize, dirty_cpu_online: usize, dirty_io: usize) -> Self {
        let mut changing = 0;
        if dirty_cpu_online != dirty_cpu {
            changing |= SCHDLR_SSPND_CHNG_DCPU_ONLN;
        }
        Self {
            online: SchedulerTypeCounts {
                normal: workers,
                dirty_cpu: dirty_cpu_online,
                dirty_io,
            },
            current_online: SchedulerTypeCounts {
                normal: workers,
                dirty_cpu,
                dirty_io,
            },
            active: SchedulerTypeCounts {
                normal: workers,
                dirty_cpu,
                dirty_io,
            },
            changing,
            normal_block: MultiSchedulingBlock::default(),
            full_block: MultiSchedulingBlock::default(),
        }
    }

    fn blocker_state(&self) -> &'static str {
        if !self.full_block.blockers.is_empty() {
            "blocked"
        } else if !self.normal_block.blockers.is_empty() {
            "blocked_normal"
        } else {
            "enabled"
        }
    }

    fn change_result(&self) -> SchedulerSuspendResult {
        if self.full_block.ongoing {
            SchedulerSuspendResult::DoneMschedBlocked
        } else if self.normal_block.ongoing {
            SchedulerSuspendResult::DoneNmschedBlocked
        } else {
            SchedulerSuspendResult::Done
        }
    }
}

/// One dirty scheduler pool: a single run queue shared by all of its threads.
///
/// Port of erts/emulator/beam/erl_process.c:6050 (`ERTS_DIRTY_CPU_RUNQ`,
/// `ERTS_DIRTY_IO_RUNQ`), OTP-29.1.1: the process part is the same `ErtsRunQueue.procs` as a
/// normal run queue's (intrusive priority lists, `rq->len`, `procs.prio_info[].len`), filled by
/// the same `enqueue_process` and emptied by the same `dequeue_process`.
struct DirtyPool<T: Task> {
    /// `rq->procs` of the dirty run queue.
    procs: run_queue::ProcQueues<T>,
    queue: Mutex<DirtyQueue>,
    /// Requested online prefix from `schdlr_sspnd.online`.
    online: AtomicUsize,
    /// Active schedulers of this shared dirty run queue (`dirty_count.*.active`).
    active: AtomicUsize,
    threads: Vec<DirtyThread>,
}

struct DirtyQueue {
    /// Sleeping dirty schedulers of this pool, the most recent last.
    /// Port of erts/emulator/beam/erl_process.c (`ErtsRunQueue.sleepers`), OTP-29.1.1.
    /// A thread looks at `procs` while it holds this lock and only then joins the sleepers,
    /// and an enqueuer takes this lock after its entry is linked, so no wake-up is lost.
    sleepers: VecDeque<usize>,
}

/// Active ns and run queue length per dirty pool (CPU, then I/O).
struct DirtyThread {
    /// `esdp->ssi` of this dirty scheduler: its flags (`ERTS_SSI_FLG_SUSPENDED` included) and
    /// the event it sleeps on.
    // Port of erts/emulator/beam/erl_process.c:6160 (erts_init_scheduling: the dirty
    // `aligned_dirty_cpu_sched_sleep_info` / `aligned_dirty_io_sched_sleep_info`), OTP-29.1.1.
    ssi: ErtsSchedulerSleepInfo,
    /// This scheduler's contributions to `schdlr_sspnd.active` and `curr_online`.
    // Port of erts/emulator/beam/erl_process.c (`suspend_scheduler`), OTP-29.1.1.
    suspend_counted: AtomicBool,
    current_online: AtomicBool,
    wall_time: Arc<DirtySchedulerWallTime>,
}

impl<T: Task> DirtyPool<T> {
    /// Wake the scheduler that went to sleep last, which is the one most likely still
    /// spinning; nothing when all are busy.
    // Port of erts/emulator/beam/erl_process.c (wake_dirty_scheduler: `sleepers.list->next`
    // is the most recently inserted sleeper), OTP-29.1.1.
    fn wake_one(&self, queue: &mut DirtyQueue) {
        let online = self.online.load(Ordering::Acquire);
        let Some(position) = queue.sleepers.iter().rposition(|&index| index < online) else {
            return;
        };
        if let Some(index) = queue.sleepers.remove(position) {
            self.wake_thread(index);
        }
    }

    /// Wake every dirty scheduler of the pool so it re-checks its conditions.
    fn wake_all(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.sleepers.clear();
        drop(queue);
        for index in 0..self.threads.len() {
            self.wake_thread(index);
        }
    }

    /// Resume and wake one dirty scheduler at the end of a full multi-scheduling block.
    // Port of erts/emulator/beam/erl_process.c (`dcpu_sched_ix_resume_wake`,
    // `dio_sched_ix_resume_wake`), OTP-29.1.1.
    fn scheduler_ix_resume_wake(&self, index: usize) {
        ssi::sched_resume_wake(&self.threads[index].ssi);
    }

    /// Suspend and wake one dirty scheduler when full multi-scheduling begins.
    // Port of erts/emulator/beam/erl_process.c (`dcpu_sched_ix_suspend_wake`,
    // `dio_sched_ix_suspend_wake`), OTP-29.1.1.
    fn scheduler_ix_suspend_wake(&self, index: usize) {
        let ssi = &self.threads[index].ssi;
        ssi.flags.fetch_or(ERTS_SSI_FLG_SUSPENDED, Ordering::AcqRel);
        ssi::ssi_wake(ssi, || {});
    }

    /// Wake a dirty scheduler: a dirty scheduler never sleeps in the pollset.
    // Port of erts/emulator/beam/erl_process.c (`dcpu_sched_ix_wake`: `ssi_wake`), OTP-29.1.1.
    fn wake_thread(&self, index: usize) {
        ssi::ssi_wake(&self.threads[index].ssi, || {});
    }

    fn new(threads: usize, online: usize) -> Self {
        Self {
            procs: run_queue::ProcQueues::new(None),
            queue: Mutex::new(DirtyQueue {
                sleepers: VecDeque::new(),
            }),
            online: AtomicUsize::new(online),
            active: AtomicUsize::new(0),
            threads: (0..threads)
                .map(|index| DirtyThread {
                    ssi: ErtsSchedulerSleepInfo::new(
                        if index >= online {
                            ERTS_SSI_FLG_SUSPENDED
                        } else {
                            0
                        },
                        || {},
                    ),
                    suspend_counted: AtomicBool::new(false),
                    // erts initializes curr_online to the scheduler total; each thread applies
                    // its requested online state at its first suspend boundary.
                    current_online: AtomicBool::new(true),
                    wall_time: Arc::new(DirtySchedulerWallTime::new()),
                })
                .collect(),
        }
    }
}

/// The `rq->procs` counters of one normal run queue. Only the scheduler owning the run queue
/// writes them (erts: plain `++`/`+=` under its run-queue lock); readers sum them.
#[repr(align(64))]
struct WorkerCounters {
    context_switches: AtomicU64,
    /// `esdp->reductions`: each process slice's `reds` (its actual reductions, at least
    /// ERTS_PROC_MIN_CONTEXT_SWITCH_REDS_COST) and the port task reductions.
    scheduler_reductions: AtomicU64,
    /// `rq->procs.reductions`, excluding port tasks as in `erts_get_total_reductions`.
    reductions: AtomicU64,
}

/// `counter += n` by the one thread that writes `counter`: a load and a store, not a
/// read-modify-write.
// Port of erts/emulator/beam/erl_process.h:529 (ERTS_PROC_REDUCTIONS_EXECUTED:
// `(RQ)->procs.reductions += (AREDS)`) and erl_process.c:10176 (`rq->procs.context_switches++`),
// OTP-29.1.1.
#[inline(always)]
fn owner_add(counter: &AtomicU64, n: u64) {
    counter.store(
        counter.load(Ordering::Relaxed).wrapping_add(n),
        Ordering::Relaxed,
    );
}

#[derive(Clone, Default)]
struct SchedulerAccountingSnapshot {
    active_ns: u64,
    total_ns: u64,
}

/// One normal scheduler's `sched_wall_time` fields.
#[derive(Clone, Copy, Default)]
struct SchedWallTime {
    enabled: bool,
    start: Option<Instant>,
    working_total_ns: u64,
    working_start: Option<Instant>,
}

enum SchedulerWallTimeData {
    Normal(Cell<SchedWallTime>),
    Dirty(Arc<DirtySchedulerWallTime>),
}

/// Wall-time counters copied by a scheduler's `reply_sched_wall_time` callback.
#[derive(Clone, Copy, Debug, Default)]
pub struct SchedulerWallTimeSnapshot {
    /// One-based normal scheduler id.
    pub scheduler: u32,
    /// Time spent working, in nanoseconds.
    pub working_ns: u64,
    /// Total time since this scheduler enabled wall time, in nanoseconds.
    pub total_ns: u64,
}

impl SchedWallTime {
    fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        if enabled {
            let now = Instant::now();
            *self = Self {
                enabled: true,
                start: Some(now),
                working_total_ns: 0,
                working_start: Some(now),
            };
        } else {
            self.enabled = false;
        }
    }

    fn change_working(&mut self, working: bool) {
        if !self.enabled || self.working_start.is_some() == working {
            return;
        }
        if working {
            self.working_start = Some(Instant::now());
        } else if let Some(started) = self.working_start.take() {
            self.working_total_ns = self
                .working_total_ns
                .saturating_add(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
        }
    }

    fn snapshot(self) -> SchedulerAccountingSnapshot {
        let Some(start) = self.start.filter(|_| self.enabled) else {
            return SchedulerAccountingSnapshot::default();
        };
        let now = Instant::now();
        let active_ns = self.working_start.map_or(self.working_total_ns, |started| {
            self.working_total_ns
                .saturating_add(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX))
        });
        SchedulerAccountingSnapshot {
            active_ns,
            total_ns: u64::try_from(now.duration_since(start).as_nanos()).unwrap_or(u64::MAX),
        }
    }
}

/// Dirty scheduler wall time, read remotely using the `sched_wall_time.u.mod` seqlock.
// Port of erts/emulator/beam/erl_process.c (dirty_sched_wall_time_change / read_dirty_sched_wall_time), OTP-29.1.1.
struct DirtySchedulerWallTime {
    mod_seq: AtomicU32,
    start_ns: u64,
    working_total_ns: AtomicU64,
    working_start_ns: AtomicU64,
}

const SCHED_WTIME_IDLE: u64 = u64::MAX;

impl DirtySchedulerWallTime {
    fn new() -> Self {
        Self {
            mod_seq: AtomicU32::new(0),
            start_ns: 0,
            working_total_ns: AtomicU64::new(0),
            working_start_ns: AtomicU64::new(SCHED_WTIME_IDLE),
        }
    }

    fn change_working(&self, now_ns: u64, working: bool) {
        let mut mod_seq = self.mod_seq.load(Ordering::Relaxed);
        debug_assert_eq!(mod_seq & 1, 0);
        mod_seq = mod_seq.wrapping_add(1);
        self.mod_seq.store(mod_seq, Ordering::Relaxed);
        fence(Ordering::Release);
        let started = self.working_start_ns.load(Ordering::Relaxed);
        if working {
            debug_assert_eq!(started, SCHED_WTIME_IDLE);
            self.working_start_ns.store(now_ns, Ordering::Relaxed);
        } else {
            debug_assert_ne!(started, SCHED_WTIME_IDLE);
            self.working_total_ns.store(
                self.working_total_ns
                    .load(Ordering::Relaxed)
                    .saturating_add(now_ns.saturating_sub(started)),
                Ordering::Relaxed,
            );
            self.working_start_ns
                .store(SCHED_WTIME_IDLE, Ordering::Relaxed);
        }
        fence(Ordering::Release);
        self.mod_seq
            .store(mod_seq.wrapping_add(1), Ordering::Relaxed);
    }

    fn snapshot(&self, now_ns: u64) -> SchedulerAccountingSnapshot {
        loop {
            let mod_1 = self.mod_seq.load(Ordering::Acquire);
            if mod_1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let total = self.working_total_ns.load(Ordering::Relaxed);
            let working_start = self.working_start_ns.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.mod_seq.load(Ordering::Relaxed) != mod_1 {
                continue;
            }
            let total_ns = now_ns.saturating_sub(self.start_ns);
            let working_ns = if working_start == SCHED_WTIME_IDLE || total_ns < working_start {
                total
            } else {
                total.saturating_add(now_ns.saturating_sub(working_start))
            };
            return SchedulerAccountingSnapshot {
                active_ns: working_ns.min(total_ns),
                total_ns,
            };
        }
    }
}

/// The `Process *vproc` of `erts_debug_wait_completed`: the suspended caller and the runtime
/// its aux-work functions run in (erts reads the latter from file statics). Allocated once;
/// whichever thread brings `debug_wait_completed_count` to zero takes it back, resumes the
/// caller and frees it, as `erts_resume` + `erts_proc_dec_refc` do.
struct DebugWaitProc<T: Task> {
    inner: Arc<Inner<T>>,
    proc: SuspendedProcess<T>,
}

/// `struct debug_lop`: the later-op node and the `proc` it carries.
struct DebugWaitLaterOp {
    later_op: ErtsThrPrgrLaterOp,
    proc: *mut (),
}

/// Run once thread progress passed every scheduler's flushed later-ops: set up the waits on all
/// aux-work threads.
// Port of erts/emulator/beam/erl_process.c:2460-2477 (later_thr_debug_wait_completed), OTP-29.1.1.
fn later_thr_debug_wait_completed<T: Task>(data: *mut ()) {
    let lop = debug_wait_raw::take_later_op(data);
    let inner = debug_wait_raw::proc_inner::<T>(lop.proc);
    if inner
        .debug_wait_completed_count
        .fetch_sub(1, Ordering::SeqCst)
        == 2
    {
        let threads = ssi::aligned_sched_sleep_info().len();
        inner
            .debug_wait_completed_count
            .store(threads as u32, Ordering::Relaxed);
        // All scheduler threads as well as all aux threads.
        inner.erts_schedule_multi_misc_aux_work_fn(
            false,
            0,
            threads - 1,
            setup_thr_debug_wait_completed::<T>,
            debug_wait_raw::DebugWaitArg(lop.proc),
        );
    }
}

/// `thr_debug_wait_completed`: the thread that brings the count to zero resumes the caller.
// Port of erts/emulator/beam/erl_process.c:2403-2410 (thr_debug_wait_completed), OTP-29.1.1.
fn thr_debug_wait_completed<T: Task>(vproc: *mut ()) {
    let inner = debug_wait_raw::proc_inner::<T>(vproc);
    if inner
        .debug_wait_completed_count
        .fetch_sub(1, Ordering::SeqCst)
        == 1
    {
        drop(inner);
        debug_wait_raw::take_proc::<T>(vproc).proc.erts_resume();
    }
}

/// `init_thr_debug_wait_completed`, run as misc aux work on every normal scheduler.
// Port of erts/emulator/beam/erl_process.c:2479-2496, OTP-29.1.1.
fn init_thr_debug_wait_completed<T: Task>(arg: ErtsMiscAuxWorkArgument) {
    let vproc = misc_aux_work::take_boxed_arg::<debug_wait_raw::DebugWaitArg>(arg).0;
    let inner = debug_wait_raw::proc_inner::<T>(vproc);
    if inner.debug_wait_completed_flags.load(Ordering::Relaxed)
        == debug_wait_flags::ERTS_DEBUG_WAIT_COMPLETED_AUX_WORK
    {
        if inner
            .debug_wait_completed_count
            .fetch_sub(1, Ordering::SeqCst)
            == 2
        {
            inner.debug_wait_completed_count.store(0, Ordering::Relaxed);
            drop(inner);
            debug_wait_raw::take_proc::<T>(vproc).proc.erts_resume();
        }
    } else {
        let lop = Box::into_raw(Box::new(DebugWaitLaterOp {
            later_op: ErtsThrPrgrLaterOp::new(),
            proc: vproc,
        }));
        let scheduled = erts_schedule_thr_prgr_later_op_current::<T>(
            later_thr_debug_wait_completed::<T>,
            lop.cast(),
            debug_wait_raw::later_op_node(lop),
        );
        debug_assert!(scheduled, "debug wait init runs on a normal scheduler");
    }
}

/// `setup_thr_debug_wait_completed`, run as misc aux work on every aux-work thread.
// Port of erts/emulator/beam/erl_process.c:2412-2457, OTP-29.1.1.
fn setup_thr_debug_wait_completed<T: Task>(arg: ErtsMiscAuxWorkArgument) {
    let vproc = misc_aux_work::take_boxed_arg::<debug_wait_raw::DebugWaitArg>(arg).0;
    let inner = debug_wait_raw::proc_inner::<T>(vproc);
    let setup = |aux_work_data: &ErtsAuxWorkData| {
        let tid = aux_work_data.sched_id;
        let flags = inner.debug_wait_completed_flags.load(Ordering::Relaxed);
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
            if (1..=inner.config.workers).contains(&tid) {
                aux_work_flags |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
            }
        }
        inner.set_aux_work_flags_wakeup_tid(tid, aux_work_flags);
        *aux_work_data.debug_wait_completed.borrow_mut() = DebugWaitCompleted {
            flags: wait_flags,
            callback: Some(thr_debug_wait_completed::<T>),
            arg: vproc,
        };
    };
    // A normal scheduler finds its data in `esdp`, an aux thread through its allocator index.
    if erts_get_scheduler_data::<T, _>(|esdp| setup(&esdp.aux_work_data)).is_none() {
        let tid = arinsal_alloc::thread_alloc_ix();
        let index = if tid == 0 {
            0
        } else {
            tid - inner.config.workers
        };
        debug_wait_raw::with_aux_thread_awd(&inner.aux_thread_awd[index], setup);
    }
}

impl<T: Task> Inner<T> {
    /// Update scheduler visibility while `schdlr_sspnd.mtx` serializes the block lists.
    // Port of erts/emulator/beam/erl_process.c:8559-8648 (`erts_block_multi_scheduling`), OTP-29.1.1.
    fn apply_multi_scheduling_state(&self, full: bool, normal: bool) {
        let blocked = full || normal;
        let previous_full = self.multi_scheduling_blocked.swap(full, Ordering::AcqRel);
        let previous_blocked = self.scheduling_blocked.swap(blocked, Ordering::AcqRel);
        let n = self.ssi.len();
        if blocked && !previous_blocked {
            // erl_process.c:8559-8566: change_no_used_runqs(1), suspend_run_queue of every
            // run queue but the first.
            self.balance.change_no_used_runqs(1);
            for ix in 1..n {
                self.suspend_run_queue(ix);
            }
        }
        if previous_blocked && !blocked {
            // erl_process.c:8620-8632: "Resume all online run queues".
            let online = self.online_schedulers.load(Ordering::Acquire);
            self.balance.change_no_used_runqs(online);
            for ix in 1..online {
                self.resume_run_queue(ix);
            }
            for ix in online..n {
                self.suspend_run_queue(ix);
            }
        }
        if previous_full && !full {
            // erl_process.c:8634-8642: resume_run_queue of run queue 0 (its msb-exec
            // flag), then the dirty schedulers.
            self.resume_run_queue(0);
            let cpu = &self.dirty[DirtyKind::Cpu.index()];
            for index in 0..cpu.online.load(Ordering::Acquire) {
                cpu.scheduler_ix_resume_wake(index);
            }
            let io = &self.dirty[DirtyKind::Io.index()];
            for index in 0..io.threads.len() {
                io.scheduler_ix_resume_wake(index);
            }
        }
    }

    /// Finish an active/online count change at the scheduler's suspend boundary.
    // Port of erts/emulator/beam/erl_process.c (`suspend_scheduler`), OTP-29.1.1.
    fn scheduler_suspend_transition(
        &self,
        kind: SchedulerType,
        active: Option<bool>,
        current_online: Option<bool>,
    ) {
        let resume = {
            let mut state = self.scheduler_suspend.lock().unwrap();
            if let Some(active) = active {
                let count = state.active.get_mut(kind);
                if active {
                    *count += 1;
                } else {
                    assert!(*count > 0, "scheduler active count underflow");
                    *count -= 1;
                }
            }
            if let Some(current_online) = current_online {
                let count = state.current_online.get_mut(kind);
                if current_online {
                    *count += 1;
                } else {
                    assert!(*count > 0, "scheduler online count underflow");
                    *count -= 1;
                }
            }
            self.finish_scheduler_changes(&mut state)
        };
        self.resume_scheduler_processes(resume);
    }

    /// Account a dirty scheduler when it crosses the active or online boundary.
    // Port of erts/emulator/beam/erl_process.c (`suspend_scheduler`), OTP-29.1.1.
    fn dirty_scheduler_transition(&self, kind: DirtyKind, index: usize, active: bool) {
        let pool = &self.dirty[kind.index()];
        let thread = &pool.threads[index];
        let suspended = !active;
        let suspending = suspended;
        let was_suspended = thread.suspend_counted.swap(suspended, Ordering::AcqRel);
        let active = (was_suspended != suspended).then_some(active);
        let online = index < pool.online.load(Ordering::Acquire);
        let was_online = thread.current_online.swap(online, Ordering::AcqRel);
        let current_online = (was_online != online).then_some(online);
        if active.is_some() || current_online.is_some() || suspending {
            self.scheduler_suspend_transition(SchedulerType::from(kind), active, current_online);
        }
    }

    /// Account a normal scheduler when it crosses an online or suspend boundary.
    // Port of erts/emulator/beam/erl_process.c (`suspend_scheduler`), OTP-29.1.1.
    fn normal_scheduler_transition(&self, local: &Local<T>, index: usize, active: bool) {
        let suspended = !active;
        let suspending = suspended;
        let was_suspended = local.suspend_counted.replace(suspended);
        let active = (was_suspended != suspended).then_some(active);
        let online = index < self.online_schedulers.load(Ordering::Acquire);
        let was_online = local.current_online.replace(online);
        let current_online = (was_online != online).then_some(online);
        if active.is_some() || current_online.is_some() || suspending {
            self.scheduler_suspend_transition(SchedulerType::Normal, active, current_online);
        }
    }

    /// Complete changes after the last scheduler required by them reaches its suspend boundary.
    // Port of erts/emulator/beam/erl_process.c (`suspend_scheduler`), OTP-29.1.1.
    fn finish_scheduler_changes(&self, state: &mut SchedulerSuspend) -> SchedulerProcList {
        let mut resume = SchedulerProcList::default();
        if state.changing & SCHDLR_SSPND_CHNG_NMSB != 0
            && state.normal_block.ongoing
            && state.active.normal == 1
        {
            state.changing &= !SCHDLR_SSPND_CHNG_NMSB;
            let mut pending = std::mem::take(&mut state.normal_block.change_queue);
            for entry in pending.iter() {
                state.normal_block.blockers.push_last(entry);
            }
            resume.append(&mut pending);
        }
        if state.changing & SCHDLR_SSPND_CHNG_MSB != 0
            && state.full_block.ongoing
            && state.active.normal == 1
            && state.active.dirty_cpu == 0
            && state.active.dirty_io == 0
        {
            state.changing &= !SCHDLR_SSPND_CHNG_MSB;
            // erl_process.c:7908-7912: begin switching between the scheduler types executing.
            self.run_queues[0].info.set_rq_flag(balance::FLG_MSB_EXEC);
            self.ssi[0]
                .flags
                .fetch_or(ssi::ERTS_SSI_FLG_MSB_EXEC, Ordering::Relaxed);
            let mut pending = std::mem::take(&mut state.full_block.change_queue);
            for entry in pending.iter() {
                state.full_block.blockers.push_last(entry);
            }
            resume.append(&mut pending);
        }
        if state.changing & SCHDLR_SSPND_CHNG_ONLN != 0
            && state.online.normal == state.current_online.normal
        {
            state.changing &= !SCHDLR_SSPND_CHNG_ONLN;
        }
        if state.changing & SCHDLR_SSPND_CHNG_DCPU_ONLN != 0
            && state.online.dirty_cpu == state.current_online.dirty_cpu
        {
            state.changing &= !SCHDLR_SSPND_CHNG_DCPU_ONLN;
        }
        if state.changing & SCHDLR_SSPND_CHNG_MSB != 0
            && !state.full_block.ongoing
            && state.online.normal == state.active.normal
            && state.online.dirty_cpu == state.active.dirty_cpu
            && state.online.dirty_io == state.active.dirty_io
        {
            state.changing &= !SCHDLR_SSPND_CHNG_MSB;
        }
        if state.changing & SCHDLR_SSPND_CHNG_NMSB != 0
            && !state.normal_block.ongoing
            && state.online.normal == state.active.normal
        {
            state.changing &= !SCHDLR_SSPND_CHNG_NMSB;
        }
        resume
    }

    /// `schdlr_sspnd_resume_procs`: release one internal suspend and enqueue each process.
    // Port of erts/emulator/beam/erl_process.c:7498 (`schdlr_sspnd_resume_procs`) and
    // :7306 (`resume_process`: `--p->rcount`, then `change_proc_schedule_state` clearing
    // `ERTS_PSFLG_SUSPENDED` and `add2runq`), OTP-29.1.1.
    fn resume_scheduler_processes(&self, mut processes: SchedulerProcList) {
        while let Some(entry) = processes.pop_first() {
            let Some(process) = self.table.lookup(entry.pid) else {
                continue;
            };
            self.resume_process(&process);
        }
    }

    /// `erts_resume(p, 0)`: release one suspend of `process` (`--p->rcount` under its lock)
    /// and, when it was the last, clear `ERTS_PSFLG_SUSPENDED` and enqueue it if it is active
    /// and not executing. A process still running when resumed is enqueued by its own
    /// schedule-out, which finds it active and no longer suspended.
    // Port of erts/emulator/beam/erl_process.c:9402 (erts_resume) and :7306 (resume_process:
    // `--p->rcount`, change_proc_schedule_state(p, ERTS_PSFLG_SUSPENDED, 0, ...), add2runq),
    // OTP-29.1.1. The rcount lives under the main lock (ledger "Process locks": STATUS data).
    fn resume_process(&self, process: &ProcRef<T>) {
        let resumed = {
            let mut cell = process.lock_main();
            cell.task_mut().resume_internal_suspend()
        };
        if resumed {
            let change = self.change_proc_schedule_state(process, psflg::SUSPENDED, 0, false);
            self.add2runq(process, change.enqueue, change.enq_prio());
        }
    }

    /// Put the entry `schedule_out` decided for a process with dirty work on the dirty run
    /// queue of `kind`.
    // Port of erts/emulator/beam/erl_process.c:6631-6660 (select_enqueue_run_queue for
    // ERTS_ENQUEUE_DIRTY_*_QUEUE, with fin_dirty_enq_s_change) and erl_process.c:6845-6865
    // (schedule_out_process: enqueue_process on that run queue, smp_notify_inc_runq),
    // OTP-29.1.1.
    fn enqueue_dirty(&self, item: Scheduled<T>, kind: DirtyKind) {
        if item.kind == Enqueue::Not
            || !item.process.fin_dirty_enq_s_change(
                item.kind == Enqueue::Real,
                usize::from(item.prio),
                kind,
            )
        {
            return;
        }
        let pool = &self.dirty[kind.index()];
        pool.procs.push(item);
        // smp_notify_inc_runq -> wake_dirty_scheduler: wake one sleeper of the dirty run
        // queue. Under blocked multi-scheduling no dirty scheduler sleeps there; the running
        // scheduler 1 hands over in msb_scheduler_type_switch.
        let mut queue = pool.queue.lock().unwrap();
        pool.wake_one(&mut queue);
    }

    /// `msb_runq_prio_bits`: the highest-priority work of normal run queue 0 and of the two
    /// dirty run queues as one bit each (`ERTS_MSB_NONE_PRIO_BIT` when empty). A halting
    /// emulator only runs port jobs on the normal scheduler, so it always selects it.
    // Port of erts/emulator/beam/erl_process.c:7558 (msb_runq_prio_bits), OTP-29.1.1.
    fn msb_runq_prio_bits(&self) -> (u32, u32, u32) {
        if self.balance.rqs[0].flags.load(Ordering::Acquire) & balance::FLG_HALTING != 0 {
            return (MSB_HIGH_BIT, ERTS_MSB_NONE_PRIO_BIT, ERTS_MSB_NONE_PRIO_BIT);
        }
        let rq_flags = |rq: &run_queue::ProcQueues<T>| rq.info.flags.load(Ordering::Acquire);
        (
            msb_runq_prio_bit(rq_flags(&self.run_queues[0])),
            msb_runq_prio_bit(rq_flags(&self.dirty[DirtyKind::Cpu.index()].procs)),
            msb_runq_prio_bit(rq_flags(&self.dirty[DirtyKind::Io.index()].procs)),
        )
    }

    /// `have_dirty_work`: both dirty run queues hold work (erts tests
    /// `!(ERTS_EMPTY_RUNQ(cpu) || ERTS_EMPTY_RUNQ(io))`).
    // Port of erts/emulator/beam/erl_process.c:7521 (have_dirty_work), OTP-29.1.1.
    fn have_dirty_work(&self) -> bool {
        let empty = |kind: DirtyKind| {
            self.dirty[kind.index()]
                .procs
                .info
                .flags
                .load(Ordering::Acquire)
                & (balance::RUNQ_QMASK | balance::FLG_MISC_OP)
                == 0
        };
        !(empty(DirtyKind::Cpu) || empty(DirtyKind::Io))
    }

    /// The ssi of scheduler 1 of `sched_type` (`exec_rq->scheduler->ssi`).
    fn msb_exec_ssi(&self, sched_type: SchedulerType) -> &ErtsSchedulerSleepInfo {
        match sched_type {
            SchedulerType::Normal => &self.ssi[0],
            SchedulerType::DirtyCpu => &self.dirty[DirtyKind::Cpu.index()].threads[0].ssi,
            SchedulerType::DirtyIo => &self.dirty[DirtyKind::Io.index()].threads[0].ssi,
        }
    }

    /// While multi-scheduling is blocked, decide whether scheduler 1 of `sched_type` (which
    /// holds `ERTS_SSI_FLG_MSB_EXEC`) hands execution to scheduler 1 of another type: a normal
    /// scheduler hands over when dirty work of at least its priority is queued, a dirty
    /// scheduler always hands back to the normal one (which must check I/O). On a hand-over
    /// this scheduler's ssi goes from MSB_EXEC to SUSPENDED, the target's from SUSPENDED to
    /// MSB_EXEC, and the target is woken. Returns whether this scheduler must suspend.
    // Port of erts/emulator/beam/erl_process.c:7580 (msb_scheduler_type_switch), OTP-29.1.1.
    fn msb_scheduler_type_switch(&self, sched_type: SchedulerType) -> bool {
        let (nrml_prio, dcpu_prio, dio_prio) = self.msb_runq_prio_bits();
        let mut exec_type = SchedulerType::Normal;
        if sched_type == SchedulerType::Normal {
            if (dcpu_prio == ERTS_MSB_NONE_PRIO_BIT) & (dio_prio == ERTS_MSB_NONE_PRIO_BIT) {
                // No dirty work exists; continue on the normal scheduler.
                return false;
            }
            if dcpu_prio < nrml_prio {
                exec_type = SchedulerType::DirtyCpu;
                if dio_prio < dcpu_prio {
                    exec_type = SchedulerType::DirtyIo;
                }
            } else if dio_prio < nrml_prio {
                exec_type = SchedulerType::DirtyIo;
            }
            // Alternate between dirty types and normal execution on equal priorities.
            if exec_type == SchedulerType::Normal {
                if dcpu_prio == nrml_prio {
                    exec_type = SchedulerType::DirtyCpu;
                } else if dio_prio == nrml_prio {
                    exec_type = SchedulerType::DirtyIo;
                } else {
                    // Normal work has higher priority than dirty work.
                    return false;
                }
            }
            if dio_prio == dcpu_prio {
                exec_type = if self.last_msb_dirty_type.load(Ordering::Relaxed)
                    == SchedulerType::DirtyIo as u8
                {
                    SchedulerType::DirtyCpu
                } else {
                    SchedulerType::DirtyIo
                };
            }
        }
        debug_assert_ne!(sched_type, exec_type);
        if exec_type != SchedulerType::Normal {
            self.last_msb_dirty_type
                .store(exec_type as u8, Ordering::Relaxed);
        } else if (nrml_prio == ERTS_MSB_NONE_PRIO_BIT)
            & ((dcpu_prio != ERTS_MSB_NONE_PRIO_BIT) | (dio_prio != ERTS_MSB_NONE_PRIO_BIT))
        {
            // Dirty work but an empty normal run queue: the normal scheduler must only check
            // I/O and come back here, so it is tricked into believing it has work to do.
            self.run_queues[0].info.set_rq_flag(balance::FLG_MISC_OP);
        }
        // Suspend this scheduler and wake scheduler 1 of the other type.
        let dbg_val = ssi::ssi_flags_read_bset(
            self.msb_exec_ssi(sched_type),
            ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC,
            ERTS_SSI_FLG_SUSPENDED,
        );
        debug_assert!(dbg_val & ssi::ERTS_SSI_FLG_MSB_EXEC != 0);
        let exec_ssi = self.msb_exec_ssi(exec_type);
        let dbg_val = ssi::ssi_flags_read_bset(
            exec_ssi,
            ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC,
            ssi::ERTS_SSI_FLG_MSB_EXEC,
        );
        debug_assert!(dbg_val & ERTS_SSI_FLG_SUSPENDED != 0);
        // wake_scheduler(exec_rq): ssi_wake of the run queue's scheduler.
        match exec_type {
            SchedulerType::Normal => self.wake_scheduler(0),
            _ => ssi::ssi_wake(exec_ssi, || {}),
        }
        true
    }

    /// Port of erts/emulator/beam/erl_process.h:1367 (`ERTS_PROC_IN_DIRTY_STATE`), OTP-29.1.1:
    /// queued on or executing on a dirty scheduler, and not running a system task or on a
    /// normal scheduler; a dirty scheduler's claim sets `RUNNING` too, which
    /// `ERTS_PSFLG_DIRTY_RUNNING` overrides.
    fn in_dirty_state(process: &Process<T>) -> bool {
        Self::in_dirty_state_word(process.input.state().load(Ordering::SeqCst))
    }

    /// `ERTS_PROC_IN_DIRTY_STATE(state)` of a state word the caller already read.
    fn in_dirty_state_word(state: u32) -> bool {
        let dirty_running = state & psflg::DIRTY_RUNNING != 0;
        (state & psflg::DIRTY_WORK != 0 || dirty_running)
            && state & (psflg::DIRTY_RUNNING_SYS | psflg::RUNNING_SYS) == 0
            && (state & psflg::RUNNING == 0 || dirty_running)
    }

    /// Port of erts/emulator/beam/erl_process.h:1378 (`ERTS_PROC_NEED_DIRTY_SIG_HANDLING`),
    /// OTP-29.1.1: unhandled signals and a dirty state.
    fn need_dirty_sig_handling(state: u32) -> bool {
        state & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0 && Self::in_dirty_state_word(state)
    }

    /// Ask a dirty signal handler to handle the signals of `process`, which is in a dirty
    /// state. `priority` overrides the process's user priority.
    ///
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:979 (notify_dirty_signal_handler) and
    /// erl_proc_sig_queue.c:1039 (erts_ensure_dirty_proc_signals_handled), OTP-29.1.1.
    fn notify_dirty_signal_handler(&self, process: &Process<T>, priority: Option<Priority>) {
        let Some(handlers) = self.dirty_signal_handlers.get() else {
            return;
        };
        let priority = priority.unwrap_or_else(|| process.user_priority());
        let handler = match priority {
            Priority::Max => handlers.max,
            Priority::High => handlers.high,
            Priority::Normal | Priority::Low => handlers.normal,
        };
        if let Some(message) = (handlers.message)(process.pid()) {
            let _ = self.erts_queue_message(
                handler,
                event_node(process.pid().into(), Payload::Message(message)),
                None,
            );
        }
    }

    fn dirty_run_queue_lengths(&self) -> [u64; 2] {
        let mut lengths = [0; 2];
        for (index, pool) in self.dirty.iter().enumerate() {
            lengths[index] = pool.procs.total_len().max(0) as u64;
        }
        lengths
    }

    /// Reads the dirty scheduler counters from the requester's scheduler, as
    /// `reply_sched_wall_time` does for its one aggregate reply.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time and
    // read_dirty_sched_wall_time), OTP-29.1.1.
    fn dirty_scheduler_wall_time_snapshots(
        &self,
        include_dirty_io: bool,
    ) -> Vec<SchedulerWallTimeSnapshot> {
        let now_ns = u64::try_from(self.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let mut scheduler = self.config.workers + 1;
        let mut snapshots = Vec::new();
        for (pool_ix, pool) in self.dirty.iter().enumerate() {
            if pool_ix == 1 && !include_dirty_io {
                break;
            }
            for thread in &pool.threads {
                let snapshot = thread.wall_time.snapshot(now_ns);
                snapshots.push(SchedulerWallTimeSnapshot {
                    scheduler: u32::try_from(scheduler).unwrap_or(u32::MAX),
                    working_ns: snapshot.active_ns,
                    total_ns: snapshot.total_ns,
                });
                scheduler += 1;
            }
        }
        snapshots
    }

    /// Port of erts/emulator/beam/erl_process.c:1604 (set_aux_work_flags_wakeup_nob),
    /// OTP-29.1.1: aux work pokes the scheduler (`erts_sched_poke` clears only the sleep
    /// flags), so a waiting scheduler handles it inside scheduler_wait and keeps waiting; it
    /// does not return to erts_schedule as `ssi_wake` (new work for its run queue) makes it.
    fn set_aux_work_flags_wakeup_tid(&self, tid: usize, flags: u32) {
        ssi::set_aux_work_flags_wakeup_nob(&ssi::aligned_sched_sleep_info()[tid], flags);
    }

    fn set_aux_work_flags_tid(&self, tid: usize, flags: u32) -> u32 {
        self.aux_work_flags_tid(tid)
            .fetch_or(flags, Ordering::Release)
    }

    fn unset_aux_work_flags_tid(&self, tid: usize, flags: u32) {
        self.aux_work_flags_tid(tid)
            .fetch_and(!flags, Ordering::AcqRel);
    }

    fn aux_work_flags_tid(&self, tid: usize) -> &AtomicU32 {
        &ssi::aligned_sched_sleep_info()[tid].aux_work
    }

    /// Queue one callback for `tid` and poke its SSI after the queue publication.
    // Port of erts/emulator/beam/erl_process.c:1922-1944, OTP-29.1.1.
    fn erts_schedule_misc_aux_work<F>(&self, tid: usize, callback: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let (func, arg) = misc_aux_work::callback(callback);
        misc_aux_work::erts_schedule_misc_aux_work(tid, func, arg);
    }

    /// Schedule the same operation on each scheduler, as `erts_schedule_multi_misc_aux_work`.
    // Port of erts/emulator/beam/erl_process.c:1948-1987, OTP-29.1.1.
    fn erts_schedule_multi_misc_aux_work(&self, work: Arc<dyn Fn(usize) + Send + Sync + 'static>) {
        for worker in 0..self.config.workers {
            let work = Arc::clone(&work);
            self.erts_schedule_misc_aux_work(worker + 1, move || {
                let worker = erts_get_scheduler_data::<T, _>(|esdp| esdp.worker)
                    .flatten()
                    .expect("multi misc aux work runs on a normal scheduler");
                work(worker);
            });
        }
    }

    /// Port of erts/emulator/beam/erl_process.c:1948 (`erts_schedule_multi_misc_aux_work`),
    /// OTP-29.1.1: tids `min_tid..=max_tid`, skipping this thread when `ignore_self`.
    fn erts_schedule_multi_misc_aux_work_tids(
        &self,
        ignore_self: bool,
        min_tid: usize,
        max_tid: usize,
        work: Arc<dyn Fn() + Send + Sync + 'static>,
    ) {
        self.erts_schedule_multi_misc_aux_work_fn(
            ignore_self,
            min_tid,
            max_tid,
            misc_aux_work::run_shared_callback,
            work,
        );
    }

    /// `erts_schedule_multi_misc_aux_work(ignore_self, min_tid, max_tid, func, arg)`: the one
    /// loop; each queue entry owns its own copy of `arg`.
    // Port of erts/emulator/beam/erl_process.c:1948-1987, OTP-29.1.1.
    fn erts_schedule_multi_misc_aux_work_fn<A: Clone + Send + 'static>(
        &self,
        ignore_self: bool,
        min_tid: usize,
        max_tid: usize,
        func: ErtsMiscAuxWorkFunction,
        arg: A,
    ) {
        let self_tid = if ignore_self {
            self.current_worker()
                .map(|worker| worker + 1)
                .unwrap_or(usize::MAX)
        } else {
            usize::MAX
        };
        for tid in min_tid..=max_tid {
            if tid == self_tid {
                continue;
            }
            misc_aux_work::erts_schedule_misc_aux_work(
                tid,
                func,
                misc_aux_work::boxed_arg(arg.clone()),
            );
        }
    }

    /// `erts_notify_canceled_timer(esdp, rsid)`: scheduler `rsid` (1..N) has canceled timers
    /// queued on its timer service.
    // Port of erts/emulator/beam/erl_process.c (erts_notify_canceled_timer), OTP-29.1.1.
    #[inline]
    fn erts_notify_canceled_timer(&self, esdp: &ErtsSchedulerData<T>, rsid: usize) {
        debug_assert!(rsid != 0);
        let flags = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
        if esdp.sched_type == SchedulerType::Normal {
            esdp.aux_work_data
                .schedule_aux_work_wakeup(esdp, rsid, flags);
        } else {
            ssi::set_aux_work_flags_wakeup_relb(&ssi::aligned_sched_sleep_info()[rsid], flags);
        }
    }

    /// `queue_canceled_timer(esdp, rsched_id, tmr)`: link into the owning scheduler's service.
    // Port of erts/emulator/beam/erl_hl_timer.c:1769-1775, OTP-29.1.1.
    fn queue_canceled_timer(
        &self,
        esdp: &ErtsSchedulerData<T>,
        rsched_id: usize,
        timer: TimerPtr<T>,
    ) {
        let source_scheduler_no = esdp.worker.expect("timer cancellation runs on a scheduler") + 1;
        if timer::queue_canceled_timer(
            &self.scheduler_data[rsched_id - 1],
            source_scheduler_no,
            rsched_id,
            timer,
        ) {
            self.erts_notify_canceled_timer(esdp, rsched_id);
        }
    }

    fn begin_halt(
        &self,
        code: i32,
        timeout: Option<(u64, TimerCallback)>,
        actions: HaltActions,
    ) -> bool {
        if self
            .halt_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let HaltActions {
            start,
            reap,
            complete,
        } = actions;
        let state = HaltProgress(Arc::new(HaltState {
            progress: AtomicI32::new(self.config.workers as i32),
            code,
            reap: Mutex::new(Some(reap)),
            complete: Mutex::new(Some(complete)),
        }));
        // erts_halt: erts_start_timer_callback(tmo, erts_halt_flush_timeout_callback, NULL).
        if let Some((ms, callback)) = timeout {
            self.erts_start_timer_callback(ms, callback, 0);
        }
        self.halt_requested.store(true, Ordering::Release);
        start();
        for pool in &self.dirty {
            pool.wake_all();
        }
        // Port of erts/emulator/beam/erl_process.c:2540 (handle_reap_ports: `ERTS_RUNQ_FLGS_SET(
        // awdp->esdp->run_queue, ERTS_RUNQ_FLG_HALTING)`), OTP-29.1.1.
        let rqs = Arc::clone(&self.balance.rqs);
        self.erts_schedule_multi_misc_aux_work(Arc::new(move |worker| {
            rqs[worker].set_rq_flag(balance::FLG_HALTING);
            state.scheduler_reached_halt();
        }));
        true
    }

    /// Dispatch queued work in the OTP SSI flag order. Returns the work that can continue at
    /// once; work waiting for thread progress keeps its SSI flag but is not returned, so the
    /// caller sleeps until the progress wakeup its handler requested.
    // Port of erts/emulator/beam/erl_process.c:2665 (handle_aux_work), OTP-29.1.1.
    #[must_use]
    fn handle_aux_work(
        &self,
        esdp: Option<&ErtsSchedulerData<T>>,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        orig_aux_work: u32,
        waiting: bool,
    ) -> u32 {
        // ERTS_MSACC_PUSH_AND_SET_STATE_M(ERTS_MSACC_STATE_AUX) and its POP (erl_process.c:2676, 2683, 2765).
        let _msacc = crate::msacc::erts_msacc_push_and_set_state(MsaccState::Aux);
        let tid = aux_work_data.sched_id;
        let ssi = aux_work_data.ssi.as_deref().expect("aux work sleep info");
        let later = aux_work_data.later_cell();
        thr_progress::haw_thr_prgr_current_reset(later);
        let mut aux_work = orig_aux_work;
        let mut ignore = 0u32;

        // HANDLE_AUX_WORK: keep flags in expected frequency order (erl_process.c:2705-2757).
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP;
        if aux_work & ignore != 0 {
            let esdp = esdp.expect("delayed wakeups are queued by a normal scheduler");
            aux_work = aux_work_data.handle_delayed_aux_work_wakeup(esdp, aux_work, waiting);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD != 0 {
            aux_work = self.handle_allocator_dd(aux_work_data, managed, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR != 0 {
            aux_work = self.handle_allocator_dd_thr_progress(aux_work_data, managed, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        let fix_alloc = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM
            | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
        ignore |= fix_alloc;
        if aux_work & fix_alloc != 0 {
            aux_work = self.handle_fix_alloc(tid, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP != 0 {
            let current = thr_progress::haw_thr_prgr_current(later);
            match thr_progress::handle_thr_prgr_later_op(later, current, &ssi.aux_work) {
                thr_progress::LaterOpHandle::More => {}
                thr_progress::LaterOpHandle::Waiting => {
                    aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;
                }
                thr_progress::LaterOpHandle::Empty => {
                    self.unset_aux_work_flags_tid(
                        tid,
                        ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP,
                    );
                    aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;
                }
            }
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
        // Only normal schedulers own a timer service (erts sets CNCLD_TMRS on rsid >= 1).
        if tid != 0 && aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS != 0 {
            aux_work = self.handle_canceled_timers(
                esdp.expect("normal scheduler canceled-timer work has scheduler data"),
                aux_work_data,
                managed,
                aux_work,
            );
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
        if tid != 0 && aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR != 0 {
            aux_work = self.handle_canceled_timers_thr_prgr(
                esdp.expect("normal scheduler canceled-timer progress has scheduler data"),
                aux_work_data,
                managed,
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
            aux_work = self.handle_async_ready(aux_work_data, tid, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        // ASYNC_READY must be before ASYNC_READY_CLEAN.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN != 0 {
            aux_work = self.handle_async_ready_clean(aux_work_data, managed, tid, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR != 0 {
            aux_work = self.handle_misc_aux_work_thr_prgr(aux_work_data, managed, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC != 0 {
            misc_aux_work::with_queues(|queues| {
                self.unset_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC);
                while let Some(work) = queues.pop(tid) {
                    (work.func)(work.arg);
                }
                let state = queues.clean(tid);
                aux_work = self.misc_aux_work_clean(
                    aux_work_data,
                    managed,
                    aux_work & !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC,
                    state,
                    queues.need_thr_progress(tid),
                );
            });
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO != 0 {
            // Port of erl_process.c:2657 (handle_setup_aux_work_timer), OTP-29.1.1: only
            // scheduler 1 gets SET_TMO, and it has a timer wheel.
            self.unset_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO);
            self.start_aux_work_timer();
            aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO;
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        // `handle_mseg_cache_check` belongs to the allocator mseg-cache task.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK;
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD != 0 {
            aux_work = self.handle_yield(esdp, tid, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        // `handle_reap_ports` belongs to the port-reaper task.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_REAP_PORTS;
        // ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED *need* to be the last flag checked
        // (erl_process.c:2750-2757).
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED != 0 {
            aux_work = self.handle_debug_wait_completed(aux_work_data, aux_work);
            if aux_work & !ignore == 0 {
                return aux_work;
            }
        }
        if waiting && aux_work == 0 {
            let current = aux_work_data.later_ref().current_thr_prgr();
            if thr_progress::haw_thr_prgr_current_check_progress(current) {
                ssi::erts_sched_poke(ssi, || ssi.erts_check_io_interrupt());
            }
        }
        aux_work
    }

    /// Run the wait callback once the flags it waits for have cleared.
    // Port of erts/emulator/beam/erl_process.c:2372-2398 (handle_debug_wait_completed), OTP-29.1.1.
    // Port of erts/emulator/beam/erl_process.c (handle_yield), OTP-29.1.1.
    fn handle_yield(&self, esdp: Option<&ErtsSchedulerData<T>>, tid: usize, aux_work: u32) -> u32 {
        let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD;
        if esdp.is_some_and(T::erts_handle_yielded_ets_all_request) {
            aux_work
        } else {
            self.unset_aux_work_flags_tid(tid, flag);
            aux_work & !flag
        }
    }

    fn handle_debug_wait_completed(&self, aux_work_data: &ErtsAuxWorkData, aux_work: u32) -> u32 {
        let tid = aux_work_data.sched_id;
        let done = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED;
        let flags = aux_work_data.debug_wait_completed.borrow().flags;
        if aux_work & flags != 0 {
            return aux_work;
        }
        let saved_aux_work = self.aux_work_flags_tid(tid).load(Ordering::Acquire);
        if saved_aux_work & flags != 0 {
            return aux_work & !done;
        }
        let (callback, arg) = {
            let mut wait = aux_work_data.debug_wait_completed.borrow_mut();
            wait.flags = 0;
            (wait.callback.take(), wait.arg)
        };
        if let Some(callback) = callback {
            callback(arg);
        }
        self.aux_work_flags_tid(tid)
            .fetch_and(!done, Ordering::SeqCst);
        aux_work & !done
    }

    /// Claim the single global wait, as the cmpxchg on `debug_wait_completed_count`.
    // Port of erts/emulator/beam/erl_process.c:2499-2509 (erts_debug_wait_completed), OTP-29.1.1.
    fn reserve_debug_wait_completed(&self, flags: u32) -> bool {
        // +1 to mark as busy.
        let count = self.config.workers as u32 + 1;
        if self
            .debug_wait_completed_count
            .compare_exchange(0, count, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        self.debug_wait_completed_flags
            .store(flags, Ordering::Relaxed);
        true
    }

    /// Suspend the caller and flush later-ops on every scheduler, then wait for `flags`.
    // Port of erts/emulator/beam/erl_process.c:2499-2522 (erts_debug_wait_completed), OTP-29.1.1.
    fn erts_debug_wait_completed(
        self: &Arc<Self>,
        flags: u32,
        suspend: impl FnOnce() -> SuspendedProcess<T>,
    ) -> bool {
        if !self.reserve_debug_wait_completed(flags) {
            return false;
        }
        let vproc = debug_wait_raw::new_proc(DebugWaitProc {
            inner: Arc::clone(self),
            proc: suspend(),
        });
        // First flush later-ops on all scheduler threads.
        self.erts_schedule_multi_misc_aux_work_fn(
            false,
            1,
            self.config.workers,
            init_thr_debug_wait_completed::<T>,
            debug_wait_raw::DebugWaitArg(vproc),
        );
        true
    }

    /// Retry queue cleanup after `awdp->misc.thr_prgr` becomes reachable.
    // Port of erts/emulator/beam/erl_process.c:1888-1905 (handle_misc_aux_work_thr_prgr), OTP-29.1.1.
    fn handle_misc_aux_work_thr_prgr(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        mut aux_work: u32,
    ) -> u32 {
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
        self.unset_aux_work_flags_tid(tid, flag);
        aux_work_data.misc_thr_prgr.set(None);
        misc_aux_work::with_queues(|queues| {
            let state = queues.clean(tid);
            aux_work = self.misc_aux_work_clean(
                aux_work_data,
                managed,
                aux_work & !flag,
                state,
                queues.need_thr_progress(tid),
            );
        });
        aux_work
    }

    /// Applies the `misc_aux_work_clean` result to SSI flags and thread-progress wakeups.
    // Port of erts/emulator/beam/erl_process.c:1845-1861 (misc_aux_work_clean), OTP-29.1.1.
    fn misc_aux_work_clean(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        mut aux_work: u32,
        state: thr_queue::CleanState,
        thr_progress: u64,
    ) -> u32 {
        let tid = aux_work_data.sched_id;
        match state {
            thr_queue::CleanState::Clean => {}
            thr_queue::CleanState::Dirty => {
                self.set_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC);
                aux_work |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
            }
            thr_queue::CleanState::NeedThrProgress => {
                let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
                self.set_aux_work_flags_tid(tid, flag);
                aux_work_data.misc_thr_prgr.set(Some(thr_progress));
                thr_progress::haw_thr_prgr_soft_wakeup(
                    aux_work_data.later_mut(),
                    managed,
                    thr_progress,
                );
            }
        }
        aux_work
    }

    // Port of erts/emulator/beam/erl_process.c:2000 (handle_async_ready), OTP-29.1.1.
    fn handle_async_ready(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        tid: usize,
        mut aux_work: u32,
    ) -> u32 {
        let flags = self.aux_work_flags_tid(tid);
        flags.fetch_and(
            !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY,
            Ordering::SeqCst,
        );
        if T::erts_check_async_ready(tid) {
            if flags.fetch_or(
                ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY,
                Ordering::AcqRel,
            ) & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN
                != 0
            {
                self.unset_aux_work_flags_tid(
                    tid,
                    ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN,
                );
                aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
            }
            return aux_work;
        }
        aux_work_data.async_ready_thr_prgr.set(None);
        flags.fetch_or(
            ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN,
            Ordering::AcqRel,
        );
        (aux_work & !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY)
            | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN
    }

    // Port of erts/emulator/beam/erl_process.c:2024 (handle_async_ready_clean), OTP-29.1.1.
    fn handle_async_ready_clean(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        tid: usize,
        aux_work: u32,
    ) -> u32 {
        let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
        if let Some(target) = aux_work_data.async_ready_thr_prgr.get() {
            let current = thr_progress::haw_thr_prgr_current(aux_work_data.later_cell());
            if !thr_progress::erts_thr_progress_has_reached_this(current, target) {
                return aux_work & !flag;
            }
        }
        aux_work_data.async_ready_thr_prgr.set(None);
        match T::erts_async_ready_clean(tid) {
            AsyncReadyClean::Clean => {
                self.unset_aux_work_flags_tid(tid, flag);
                aux_work & !flag
            }
            AsyncReadyClean::Dirty => aux_work,
            AsyncReadyClean::NeedThrProgress(target) => {
                aux_work_data.async_ready_thr_prgr.set(Some(target));
                thr_progress::haw_thr_prgr_soft_wakeup(aux_work_data.later_mut(), managed, target);
                aux_work & !flag
            }
        }
    }

    // Port of erts/emulator/beam/erl_process.c:2057 (handle_fix_alloc), OTP-29.1.1.
    fn handle_fix_alloc(&self, tid: usize, mut aux_work: u32) -> u32 {
        let fix_alloc = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM
            | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
        self.unset_aux_work_flags_tid(tid, fix_alloc);
        aux_work &= !fix_alloc;
        let res = arinsal_alloc::typed::erts_alloc_fix_alloc_shrink(tid, aux_work);
        if res != 0 {
            self.aux_work_flags_tid(tid)
                .fetch_or(res, Ordering::Release);
            aux_work |= res;
        }
        aux_work
    }

    /// Arms `aux_work_tmo`, the one wheel timer of the aux work timeout, one second ahead on
    /// the calling scheduler's wheel.
    // Port of erts/emulator/beam/erl_process.c:2776 (start_aux_work_timer), OTP-29.1.1.
    fn start_aux_work_timer(&self) {
        let pos = self.clock.timeout_pos(1000);
        let worker = self
            .current_worker()
            .expect("the aux work timer is set on a normal scheduler");
        self.with_owner_timer_service(worker, |service| {
            with_scheduler_timer_service(service, |wheel| {
                self.aux_work_tmo_timer.set(wheel.timer_wheel(), self, pos);
            })
        })
        .expect("the current scheduler owns its timer service");
    }

    /// The aux work timer expired: set each thread's requested flags, then run again, on the
    /// wheel being bumped, unless nobody asks any more.
    // Port of erts/emulator/beam/erl_process.c:2851 (aux_work_timeout), OTP-29.1.1.
    fn aux_work_timeout(&self, wheel: &mut twheel::TimerWheel) {
        for (tid, type_) in aux_work_tmo::aux_work_timeout_types(self.ssi.len()) {
            self.set_aux_work_flags_wakeup_tid(tid, type_);
        }
        if aux_work_tmo::aux_work_timeout_rearm() {
            let pos = self.clock.timeout_pos(1000);
            self.aux_work_tmo_timer.set(wheel, self, pos);
        }
    }

    /// `setup_aux_work_timer(esdp)`: on a scheduler without a timer wheel (a dirty one)
    /// scheduler 1 is asked to start the timer through `ERTS_SSI_AUX_WORK_SET_TMO`.
    // Port of erts/emulator/beam/erl_process.c:2882 (setup_aux_work_timer), OTP-29.1.1.
    fn setup_aux_work_timer(&self, esdp: &ErtsSchedulerData<T>) {
        match esdp.worker.filter(|_| esdp.timer_wheel.is_some()) {
            Some(_) => self.start_aux_work_timer(),
            None => {
                self.set_aux_work_flags_wakeup_tid(1, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO)
            }
        }
    }

    // Port of erts/emulator/beam/erl_process.c:2200-2230 (handle_canceled_timers) and
    // erl_hl_timer.c:1753-1766 (erts_handle_canceled_timers), OTP-29.1.1.
    fn handle_canceled_timers(
        &self,
        esdp: &ErtsSchedulerData<T>,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        mut aux_work: u32,
    ) -> u32 {
        const CANCELED_TIMER_LIMIT: usize = 100;
        let tid = aux_work_data.sched_id;
        let canceled_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
        let thr_progress_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
        self.unset_aux_work_flags_tid(tid, canceled_flag);
        aux_work &= !canceled_flag;
        let service = esdp
            .timer_wheel
            .as_ref()
            .expect("normal scheduler canceled-timer work has a timer service");
        let work = timer::handle_canceled_queue::<T>(
            &service.canceled_queue,
            service,
            &self.progress,
            managed,
            true,
            CANCELED_TIMER_LIMIT,
            |timer| with_scheduler_timer_service(service, |wheel| wheel.cleanup_canceled(timer)),
        );
        if work.more_work {
            let previous = self.set_aux_work_flags_tid(tid, canceled_flag);
            aux_work |= canceled_flag;
            if previous & thr_progress_flag != 0 {
                self.unset_aux_work_flags_tid(tid, thr_progress_flag);
                aux_work &= !thr_progress_flag;
            }
            return aux_work;
        }
        if work.need_thr_progress {
            let wakeup = work
                .earliest_thr_progress
                .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
            aux_work_data.cncld_tmrs_thr_prgr.set(Some(wakeup));
            self.set_aux_work_flags_tid(tid, thr_progress_flag);
            thr_progress::haw_thr_prgr_soft_wakeup(aux_work_data.later_mut(), managed, wakeup);
        }
        aux_work
    }

    // Port of erts/emulator/beam/erl_process.c:2234-2270
    // (handle_canceled_timers_thr_prgr), OTP-29.1.1.
    fn handle_canceled_timers_thr_prgr(
        &self,
        esdp: &ErtsSchedulerData<T>,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        aux_work: u32,
    ) -> u32 {
        const CANCELED_TIMER_LIMIT: usize = 100;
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

        let service = esdp
            .timer_wheel
            .as_ref()
            .expect("normal scheduler canceled-timer progress has a timer service");
        let work = timer::handle_canceled_queue::<T>(
            &service.canceled_queue,
            service,
            &self.progress,
            managed,
            true,
            CANCELED_TIMER_LIMIT,
            |timer| with_scheduler_timer_service(service, |wheel| wheel.cleanup_canceled(timer)),
        );
        if work.more_work {
            self.set_aux_work_flags_tid(tid, canceled_flag);
            self.unset_aux_work_flags_tid(tid, thr_progress_flag);
            return (aux_work & !thr_progress_flag) | canceled_flag;
        }
        if work.need_thr_progress {
            let wakeup = work
                .earliest_thr_progress
                .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
            aux_work_data.cncld_tmrs_thr_prgr.set(Some(wakeup));
            thr_progress::haw_thr_prgr_soft_wakeup(aux_work_data.later_mut(), managed, wakeup);
        } else {
            self.unset_aux_work_flags_tid(tid, thr_progress_flag);
            aux_work_data.cncld_tmrs_thr_prgr.set(None);
        }
        aux_work & !thr_progress_flag
    }

    // Port of erts/emulator/beam/erl_process.c:2101-2135 (handle_delayed_dealloc), OTP-29.1.1.
    fn handle_allocator_dd(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        mut aux_work: u32,
    ) -> u32 {
        let tid = aux_work_data.sched_id;
        let flags = self.aux_work_flags_tid(tid);
        let dd_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
        let thr_progress_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
        flags.fetch_and(!dd_flag, Ordering::SeqCst);
        let status = arinsal_alloc::typed::handle_owner_work(tid);
        if status.more_work {
            if flags.fetch_or(dd_flag, Ordering::Relaxed) & thr_progress_flag != 0 {
                flags.fetch_and(!thr_progress_flag, Ordering::Relaxed);
                aux_work &= !thr_progress_flag;
            }
            return aux_work;
        }
        if status.need_thr_progress {
            let wakeup = status
                .earliest_thr_progress
                .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
            aux_work_data.dd_thr_prgr.set(Some(wakeup));
            flags.fetch_or(thr_progress_flag, Ordering::Relaxed);
            thr_progress::haw_thr_prgr_soft_wakeup(aux_work_data.later_mut(), managed, wakeup);
        }
        aux_work & !dd_flag
    }

    // Port of erts/emulator/beam/erl_process.c:2141-2182 (handle_delayed_dealloc_thr_prgr),
    // OTP-29.1.1.
    fn handle_allocator_dd_thr_progress(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        aux_work: u32,
    ) -> u32 {
        let tid = aux_work_data.sched_id;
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
        let flags = self.aux_work_flags_tid(tid);
        let status = arinsal_alloc::typed::handle_owner_work(tid);
        if status.more_work {
            flags.fetch_or(dd_flag, Ordering::Relaxed);
            flags.fetch_and(!thr_progress_flag, Ordering::Relaxed);
            return (aux_work & !thr_progress_flag) | dd_flag;
        }
        if status.need_thr_progress {
            let wakeup = status
                .earliest_thr_progress
                .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
            aux_work_data.dd_thr_prgr.set(Some(wakeup));
            thr_progress::haw_thr_prgr_soft_wakeup(aux_work_data.later_mut(), managed, wakeup);
        } else {
            flags.fetch_and(!thr_progress_flag, Ordering::Relaxed);
        }
        aux_work & !thr_progress_flag
    }

    fn wake_waiting(&self, pid: Pid) -> bool {
        let Some(process) = self.table.lookup(pid) else {
            return false;
        };
        self.schedule_process(&process, None)
    }

    /// `profile_runnable_proc(p, status)` of `process`: reads `p->current` and `p->i` without
    /// the main lock, as the callers hold at most `ERTS_PROC_LOCK_STATUS`.
    // Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc), OTP-29.1.1.
    fn profile_runnable_proc(&self, process: &Process<T>, active: bool) {
        let delay = UnmanagedDelay::new(&self.progress);
        let exiting = process.input.state().load(Ordering::Relaxed) & psflg::EXITING != 0;
        let (current, i) = proc_ref::raw::code_location(process);
        T::profile_runnable_proc(process.pid(), exiting, current, i, active, delay);
    }

    /// `change_proc_schedule_state(p, clear, set, ...)`: the state change, with the runnable
    /// process profile of a process it made runnable sent under `ERTS_PROC_LOCK_STATUS`, which
    /// keeps the events of one process in order. `status_locked`: the caller holds it.
    // Port of erts/emulator/beam/erl_process.c:6899-7005 (change_proc_schedule_state:
    // `lock_status = prof_runnable_procs && !(locks & ERTS_PROC_LOCK_STATUS)`), OTP-29.1.1.
    #[inline]
    fn change_proc_schedule_state(
        &self,
        process: &Process<T>,
        clear: u32,
        set: u32,
        status_locked: bool,
    ) -> StateChange {
        let profiled = T::runnable_procs_profiled();
        let _status = (profiled && !status_locked).then(|| process.lock_status());
        let change = process.run_state().change_proc_schedule_state(clear, set);
        if profiled && change.activated() {
            self.profile_runnable_proc(process, true);
        }
        change
    }

    /// `schedule_process(p, in_state, locks)`: `change_proc_schedule_state(p, 0,
    /// ERTS_PSFLG_ACTIVE, ...)` starting from `in_state` (the word the caller read, `None`
    /// when it read none), then `add2runq` of the entry it decided at the priority it decided.
    /// Whether an entry was made.
    // Port of erts/emulator/beam/erl_process.c:7006-7024 (schedule_process,
    // erts_schedule_process), OTP-29.1.1. Out of line as erts_schedule_process is; the
    // state change and add2runq are inline in it.
    #[inline(never)]
    fn schedule_process(&self, process: &ProcRef<T>, in_state: Option<u32>) -> bool {
        let profiled = T::runnable_procs_profiled();
        let status = profiled.then(|| process.lock_status());
        let change = process.run_state().wake(in_state);
        if profiled && change.activated() {
            self.profile_runnable_proc(process, true);
        }
        drop(status);
        let queued = change.enqueue.is_some();
        self.add2runq(process, change.enqueue, change.enq_prio());
        queued
    }

    /// Run queue a process with a normal-queue entry joins: its own run queue
    /// (`p->run_queue`), unless it is unbound and the migration paths tell that run queue to
    /// emigrate; the paths also carry the evacuation of offline run queues and of the run
    /// queues a multi-scheduling block suspends (change_no_used_runqs).
    // Port of erts/emulator/beam/erl_process.c:6631-6684 (select_enqueue_run_queue, the
    // ERTS_ENQUEUE_NORMAL_QUEUE case: erts_get_runq_proc, erts_check_emigration_need,
    // erts_try_change_runq_proc), OTP-29.1.1.
    #[inline]
    fn select_enqueue_run_queue(&self, process: &Process<T>, enq_prio: usize) -> usize {
        let (runq, bound) = process.get_runq_proc();
        if bound {
            return runq;
        }
        match self.balance.check_emigration_need(runq, enq_prio) {
            Some(new_runq) if process.try_change_runq_proc(new_runq) => new_runq,
            Some(_) => process.get_runq_proc().0,
            None => runq,
        }
    }

    /// Normal scheduler running on the current thread, if any: `esdp->no - 1` of
    /// `erts_get_scheduler_data()` when that scheduler belongs to this runtime.
    // Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data), OTP-29.1.1.
    fn current_worker(&self) -> Option<usize> {
        erts_get_scheduler_data::<T, _>(|esdp| {
            esdp.worker
                .filter(|_| std::ptr::eq(Arc::as_ptr(&esdp.run_queue), self))
        })
        .flatten()
    }

    /// The process is queued: the entry is the one that will run it, or a duplicate of it
    /// (a proxy entry) that an earlier dequeue may already have retired.
    fn is_current_entry(item: &Scheduled<T>) -> bool {
        item.process.run_state().load(Ordering::Acquire) == QUEUED
    }

    /// Port of erts/emulator/beam/erl_process.c:4115 (immigrate), OTP-29.1.1: for each
    /// priority this run queue immigrates, move one process of that priority from the
    /// source run queue when check_immigration_need says so.
    fn immigrate(&self, local: &Local<T>) {
        let id = local.worker_id;
        let flags = self.balance.path_flags(id);
        for prio in 0..balance::PRIO_LEVELS {
            if flags & balance::flg_immigrate(prio) == 0 {
                continue;
            }
            let Some(from) = self.balance.check_immigration_need(id, prio) else {
                continue;
            };
            if from == id || from >= self.run_queues.len() {
                continue;
            }
            if prio == balance::PORT_PRIO_LEVEL {
                self.move_port(from, id);
                continue;
            }
            // Low and normal share the queue; erts takes the first entry of the wanted level
            // that is not bound to its own run queue (erts_try_change_runq_proc).
            let mut taken = self.run_queues[from].take(queue_index(prio), 1, |process| {
                process.priority().index() == prio && !process.proc_runq_is_bound()
            });
            let Some(item) = taken.pop() else {
                continue;
            };
            if Self::is_current_entry(&item) {
                item.process.try_change_runq_proc(id);
            }
            self.run_queues[id].push(item);
        }
    }

    /// The run queue a port joins: its own run queue unless the migration paths tell it
    /// to emigrate. Updates `prt->run_queue`.
    ///
    /// Port of erts/emulator/beam/erl_port_task.c:1580-1592 (erts_port_task_schedule) and
    /// erl_port_task.c:1886-1906 (erts_port_task_execute re-enqueue), OTP-29.1.1.
    fn port_enqueue_run_queue(&self, port: &dyn RunPort) -> usize {
        let runq = port.run_queue().get();
        match self
            .balance
            .check_emigration_need(runq, balance::PORT_PRIO_LEVEL)
        {
            Some(xrunq) => {
                port.run_queue().set(xrunq);
                xrunq
            }
            None => runq,
        }
    }

    /// Put a port with scheduled tasks on its run queue and notify the run queue's
    /// scheduler.
    ///
    /// Port of erts/emulator/beam/erl_port_task.c:1576-1598 (erts_port_task_schedule:
    /// enqueue port on run-queue), OTP-29.1.1.
    fn enqueue_port(&self, port: Arc<dyn RunPort>) {
        let source = port.run_queue().get().min(self.run_queues.len() - 1);
        let mut source_rq = self.run_queues[source].lock();
        let runq = self.port_enqueue_run_queue(&*port);
        if runq == source {
            source_rq.enqueue_port(port);
            drop(source_rq);
        } else {
            drop(source_rq);
            self.run_queues[runq].enqueue_port(port);
        }
        self.wake_scheduler(runq);
    }

    /// Queue a one-shot operation on the current run queue, redirected during evacuation.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule_misc_op), OTP-29.1.1.
    fn erts_schedule_misc_op(&self, callback: run_queue::raw::MiscCallback, arg: usize) {
        let op = run_queue::raw::MiscOp::new(callback, arg);
        let current = self.current_worker().unwrap_or(0);
        let runq = self
            .balance
            .misc_evac_run_queue(current)
            .unwrap_or(current)
            .min(self.run_queues.len() - 1);
        self.run_queues[runq].schedule_misc_op(op);
        self.wake_scheduler(runq);
    }

    /// Execute the first port of this scheduler's run queue, if any.
    ///
    /// Port of erts/emulator/beam/erl_port_task.c:1677 (erts_port_task_execute: pop_port,
    /// re-enqueue and ERTS_PORT_REDUCTIONS_EXECUTED), OTP-29.1.1.
    fn execute_port(&self, local: &Local<T>) -> bool {
        let id = local.worker_id;
        let Some(port) = self.run_queues[id].pop_port() else {
            return false;
        };
        local.set_msacc_state(MsaccState::Port);
        let PortExecution { active, reds } = port.execute(id);
        local.set_msacc_state(MsaccState::Other);
        if active {
            let mut source_rq = self.run_queues[id].lock();
            let runq = self.port_enqueue_run_queue(&*port);
            if runq != id {
                drop(source_rq);
                self.run_queues[runq].enqueue_port(port);
                // Emigrate port; no need to notify ourselves about an increase in our own
                // run queue.
                self.wake_scheduler(runq);
            } else {
                source_rq.enqueue_port(port);
            }
        }
        let reds = reds.max(0);
        // Port of erts/emulator/beam/erl_port_task.c:1917 (`scheduler->reductions += reds`).
        owner_add(&self.worker_stats[id].scheduler_reductions, reds as u64);
        self.balance.rqs[id].reductions_executed(balance::PORT_PRIO_LEVEL, i64::from(reds));
        local.reductions_executed(reds as u64);
        true
    }

    /// Move the first port of run queue `from` to run queue `to`.
    ///
    /// Port of erts/emulator/beam/erl_process.c:4160-4174 (immigrate),
    /// erl_process.c:4603-4614 (try_steal_task_from_victim) and erl_process.c:4351-4372
    /// (evacuate_run_queue) port parts, OTP-29.1.1.
    fn move_port(&self, from: usize, to: usize) -> bool {
        let mut source = self.run_queues[from].lock();
        let Some(port) = source.pop_port() else {
            return false;
        };
        port.run_queue().set(to);
        drop(source);
        self.run_queues[to].enqueue_port(port);
        true
    }

    /// Port of erts/emulator/beam/erl_process.c:4640 (try_steal_task), OTP-29.1.1: an
    /// active run queue that ran out of work steals from the inactive run queues first and
    /// then from the other active ones, starting after its own index.
    fn try_steal_task(&self, local: &Local<T>) -> Option<Stolen<T>> {
        let id = local.worker_id;
        let (active, used) = self.balance.no_runqs();
        let used = used
            .min(self.online_schedulers.load(Ordering::Acquire))
            .clamp(1, self.run_queues.len());
        let active = active.min(used);
        // Port of erts/emulator/beam/erl_process.c:4658, OTP-29.1.1: no victim when every
        // run queue is out of work.
        if self.balance.no_empty_run_queues() >= used as i32 {
            return None;
        }
        if id >= active {
            return None;
        }
        // Victims skipped because their scheduler was in schedule() (erts: trylock EBUSY).
        let mut contended = ContendedRunQueues::new();
        if active < used {
            let no = used - active;
            let stop = active + id % no;
            let mut vix = stop;
            loop {
                if let Some(found) = self.try_steal_task_from_victim(local, vix, &mut contended) {
                    return Some(found);
                }
                vix += 1;
                if vix >= used {
                    vix = active;
                }
                if vix == stop {
                    break;
                }
            }
        }
        let mut vix = id;
        loop {
            vix += 1;
            if vix >= active {
                vix = 0;
            }
            if vix == id {
                break;
            }
            if let Some(found) = self.try_steal_task_from_victim(local, vix, &mut contended) {
                return Some(found);
            }
        }
        // Finally retry the victims that were contended, while some run queue has work.
        while self.balance.no_empty_run_queues() < used as i32 {
            let Some(vix) = contended.pop_front() else {
                break;
            };
            if let Some(found) = self.try_steal_task_from_victim(local, vix, &mut contended) {
                return Some(found);
            }
        }
        None
    }

    /// Port of erts/emulator/beam/erl_process.c:4468 (try_steal_task_from_victim),
    /// OTP-29.1.1: steal half of the highest priority queue of the victim, at least one
    /// and at most 100 processes, run the first and queue the rest here. A victim without
    /// processes gives up its first runnable port instead.
    fn try_steal_task_from_victim(
        &self,
        local: &Local<T>,
        vix: usize,
        contended: &mut ContendedRunQueues,
    ) -> Option<Stolen<T>> {
        let id = local.worker_id;
        let rq = &self.balance.rqs[vix];
        // Port of erts/emulator/beam/erl_process.c:4623 (check_possible_steal_victim),
        // OTP-29.1.1: a victim without work is not tried; one that is in schedule() (trylock
        // EBUSY) is put on the contended list for a retry at the end of try_steal_task.
        let has_work = rq.has_runnable_work();
        if !has_work {
            return None;
        }
        let Some(mut victim) = self.run_queues[vix].try_lock() else {
            contended.push_back(vix);
            return None;
        };
        for queue in 0..PROC_QUEUES {
            let mut len = rq.len(queue);
            if queue == balance::PRIORITY_NORMAL {
                len += rq.len(balance::PRIORITY_LOW);
            }
            if len <= 0 && self.run_queues[vix].qmask() & (1 << queue) == 0 {
                continue;
            }
            let max = (len.max(0) as usize).div_ceil(2).clamp(1, 100);
            // Bound processes stay (erts_try_change_runq_proc refuses them).
            let mut chain = victim.take_chain(queue, max, |process| !process.proc_runq_is_bound());
            if chain.is_empty() {
                continue;
            }
            drop(victim);
            let first = chain.pop_first().expect("stolen run-queue process");
            // Port of erts/emulator/beam/erl_process.c:4541-4560 (try_steal_task_from_victim:
            // `erts_try_change_runq_proc(proc, rq)` for every stolen process, the one it runs
            // included), OTP-29.1.1.
            first.process.try_change_runq_proc(id);
            chain.visit_all(|process| {
                if process.run_state().load(Ordering::Acquire) == QUEUED {
                    process.try_change_runq_proc(id);
                }
            });
            if !chain.is_empty() {
                // One lock of the thief's queue for the whole chain (erts_runq_lock(rq) after the
                // victim is unlocked).
                self.run_queues[id].lock().append_chain(chain);
            }
            return Some(Stolen::Process(first));
        }
        // Port of erts/emulator/beam/erl_process.c:4603-4614 (check for a runnable port to
        // steal), OTP-29.1.1.
        if rq.len(balance::PORT_PRIO_LEVEL) > 0
            && let Some(port) = victim.pop_port()
        {
            port.run_queue().set(id);
            drop(victim);
            self.run_queues[id].enqueue_port(port);
            return Some(Stolen::Port);
        }
        drop(victim);
        None
    }

    /// Run queue of the creator of a new process: the creating scheduler's own
    /// (`esdp->run_queue`). A thread that is not a scheduler has no run queue of its own and
    /// spreads new processes across the online run queues.
    // Port of erts/emulator/beam/erl_process.c:12525-12531 (erl_create_process), OTP-29.1.1.
    fn creator_run_queue(&self, local: Option<&Local<T>>) -> usize {
        if let Some(local) = local {
            return local.worker_id;
        }
        let online = self.online_schedulers.load(Ordering::Relaxed).max(1);
        self.current_worker()
            .unwrap_or_else(|| self.next_queue.fetch_add(1, Ordering::Relaxed))
            % online
    }

    // Port of erts/emulator/beam/erl_process.c:5476-5510 (change_no_used_runqs), OTP-29.1.1.
    fn evacuate_offline_local(&self, local: &Local<T>, sbp: &mut Vec<Scheduled<T>>) {
        // Port of erts/emulator/beam/erl_process.c:4305 (evacuate_run_queue), OTP-29.1.1: each
        // entry goes to the run queue the migration path of its priority names
        // (`mp->prio[prio].runq`, `qix % used` from change_no_used_runqs).
        let worker = local.worker_id;
        // Port of erts/emulator/beam/erl_process.c:4351-4372 (evacuate scheduled ports),
        // OTP-29.1.1.
        if let Some(target) = self
            .balance
            .evacuation_run_queue(worker, balance::PORT_PRIO_LEVEL)
        {
            let mut evacuated = false;
            while self.move_port(worker, target) {
                evacuated = true;
            }
            if evacuated {
                self.wake_scheduler(target);
            }
        }
        let moved = self.run_queues[worker].drain();
        for item in moved {
            let target = self
                .balance
                .evacuation_run_queue(worker, usize::from(item.prio))
                .unwrap_or(worker);
            // erl_process.c:4436-4444 (evacuate_run_queue: `if
            // (!erts_try_change_runq_proc(proc, to_rq))`, "Bound processes get stuck here"):
            // a bound process stays with this scheduler, on the stuck list `sbp`.
            if Self::is_current_entry(&item) && !item.process.try_change_runq_proc(target) {
                sbp.push(item);
                continue;
            }
            self.run_queues[target].push(item);
            self.wake_scheduler(target);
        }
    }

    /// `rq->len` of each normal run queue: the process entries and ports it holds.
    ///
    /// Port of erts/emulator/beam/erl_process.c:9240 (run_queues_len_aux), OTP-29.1.1.
    fn run_queue_lengths(&self) -> Vec<u64> {
        self.normal_run_queue_counts(false)
    }

    fn normal_run_queue_counts(&self, include_active: bool) -> Vec<u64> {
        self.balance
            .rqs
            .iter()
            .map(|rq| {
                let len = rq.total_len().max(0) as u64;
                len + u64::from(include_active && rq.is_executing())
            })
            .collect()
    }

    /// Read `rq->len` directly, adding `ERTS_RUNQ_FLG_EXEC` or dirty active counts when asked.
    // Port of erts/emulator/beam/erl_process.c:9240-9300 (run_queues_len_aux / erts_run_queues_len), OTP-29.1.1.
    fn erts_run_queues_len(&self, include_active: bool, include_dirty_io: bool) -> Vec<u64> {
        let mut lengths = self.normal_run_queue_counts(include_active);
        let dirty_pools = if include_dirty_io { 2 } else { 1 };
        for pool in self.dirty.iter().take(dirty_pools) {
            let len = pool.procs.total_len().max(0) as u64;
            lengths.push(
                len + if include_active {
                    pool.active.load(Ordering::Relaxed) as u64
                } else {
                    0
                },
            );
        }
        lengths
    }

    fn scheduler_stats(&self, current_reductions: u64) -> SchedulerStats {
        let dirty_run_queue_lengths = self.dirty_run_queue_lengths();
        let context_switches = self
            .worker_stats
            .iter()
            .map(|worker| worker.context_switches.load(Ordering::Relaxed))
            .sum();
        let reductions = self
            .worker_stats
            .iter()
            .map(|worker| worker.scheduler_reductions.load(Ordering::Relaxed))
            .sum::<u64>()
            .saturating_add(current_reductions);
        SchedulerStats {
            run_queue_lengths: self.run_queue_lengths(),
            active_tasks: self.normal_run_queue_counts(true),
            context_switches,
            reductions,
            active_schedulers: self.active_schedulers.load(Ordering::Relaxed) as u64,
            elapsed_ns: u64::try_from(self.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX),
            dirty_run_queue_lengths,
        }
    }

    /// Read the counters used by the constant time `statistics/1` selectors.
    // Port of erts/emulator/beam/erl_process.c:erts_get_total_context_switches,
    // erts_get_total_reductions, and run_queues_len_aux, OTP-29.1.1.
    fn statistics_counters(&self) -> (u64, u64, u64) {
        let reductions = self
            .worker_stats
            .iter()
            .map(|worker| worker.reductions.load(Ordering::Relaxed))
            .sum();
        let context_switches = self
            .worker_stats
            .iter()
            .map(|worker| worker.context_switches.load(Ordering::Relaxed))
            .sum();
        let run_queue = self.erts_run_queues_len(false, false).into_iter().sum();
        (run_queue, reductions, context_switches)
    }

    fn exact_total_reductions(&self) -> u64 {
        thr_progress::block(&self.progress);
        let total = self
            .worker_stats
            .iter()
            .map(|worker| worker.reductions.load(Ordering::Relaxed))
            .sum();
        thr_progress::unblock(&self.progress);
        total
    }

    /// Port of erts/emulator/beam/erl_process.c:3729 (wake_scheduler), OTP-29.1.1:
    /// `ssi_wake(rq->scheduler->ssi)`; it signals the event only for a scheduler that sleeps.
    fn wake_scheduler(&self, worker: usize) {
        ssi::ssi_wake(&self.ssi[worker], sched_poll_interrupt);
    }

    /// Mark run queue `ix` suspended: `ERTS_SSI_FLG_SUSPENDED` on its scheduler, then
    /// `ERTS_RUNQ_FLG_SUSPENDED`, then the wake that sends the scheduler to `suspend_scheduler`.
    // Port of erts/emulator/beam/erl_process.c:4213 (suspend_run_queue), OTP-29.1.1.
    fn suspend_run_queue(&self, ix: usize) {
        self.ssi[ix]
            .flags
            .fetch_or(ERTS_SSI_FLG_SUSPENDED, Ordering::SeqCst);
        self.balance.rqs[ix]
            .flags
            .fetch_or(balance::FLG_SUSPENDED, Ordering::SeqCst);
        self.wake_scheduler(ix);
    }

    /// Clear `ERTS_RUNQ_FLG_SUSPENDED`/`ERTS_RUNQ_FLG_MSB_EXEC` (and the out-of-work flags) of run queue `ix` under its
    /// lock, reset its balance statistics when it was suspended, then clear the scheduler's
    /// `ERTS_SSI_FLG_SUSPENDED` and wake it (`nrml_sched_ix_resume_wake`).
    // Port of erts/emulator/beam/erl_process.c:4224 (resume_run_queue) and :7348
    // (nrml_sched_ix_resume_wake), OTP-29.1.1.
    fn resume_run_queue(&self, ix: usize) {
        let rq = self.run_queues[ix].lock();
        let flags = &self.balance.rqs[ix].flags;
        let oflgs = flags.fetch_and(
            !(balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC),
            Ordering::SeqCst,
        );
        flags.fetch_or(
            balance::FLG_OUT_OF_WORK | balance::FLG_HALFTIME_OUT_OF_WORK,
            Ordering::SeqCst,
        );
        if oflgs & (balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC) != 0 {
            self.balance.rqs[ix].reset_statistics();
        }
        drop(rq);
        ssi::sched_resume_wake(&self.ssi[ix]);
    }

    /// Port of erts/emulator/beam/erl_process.c:3879 (wake_scheduler_on_empty_runq) and
    /// erl_process.c:3859 (chk_wake_sched), OTP-29.1.1: wake one sleeping scheduler of an
    /// online run queue other than `current`, searching downwards from `current`.
    fn wake_scheduler_on_empty_runq(&self, current: usize) {
        if self.scheduling_blocked.load(Ordering::Acquire) {
            return;
        }
        let (active, used) = self.balance.no_runqs();
        let used = used
            .min(self.online_schedulers.load(Ordering::Acquire))
            .clamp(1, self.ssi.len());
        let active = active.min(used) as isize;
        let mut index = current as isize;
        let mut stop = index;
        if index >= active {
            index = active;
            stop = active;
        }
        // Try to wake a scheduler on an active run queue.
        loop {
            index -= 1;
            if index < 0 {
                if active == stop {
                    break;
                }
                index = active - 1;
            }
            if index == stop {
                break;
            }
            if self.chk_wake_sched(current, index as usize, false) {
                return;
            }
        }
        if (active as usize) < used {
            // Try to activate a new run queue and wake its scheduler.
            self.chk_wake_sched(current, active as usize, true);
        }
    }

    /// Port of erts/emulator/beam/erl_process.c:3858 (chk_wake_sched), OTP-29.1.1.
    fn chk_wake_sched(&self, current: usize, ix: usize, activate: bool) -> bool {
        if current == ix {
            return false;
        }
        let flags = self.balance.rqs[ix].flags.load(Ordering::Acquire);
        let suspended = flags & balance::FLG_SUSPENDED != 0;
        if activate && !suspended && self.balance.try_inc_no_active_runqs(ix + 1) {
            self.balance.rqs[ix]
                .flags
                .fetch_and(!balance::FLG_INACTIVE, Ordering::AcqRel);
        }
        // A run queue whose scheduler declared itself out of work counts as woken even when
        // that scheduler is still spinning: `ssi_wake` only acts on a sleeping one.
        if !suspended && flags & balance::FLG_NONEMPTY == 0 {
            self.wake_scheduler(ix);
            return true;
        }
        false
    }

    /// One pass of the run queue supervisor over `no_rqs` run queues: a forced wake-up of an
    /// empty-run-queue scheduler for every run queue that still has work, so it steals; this
    /// covers a scheduler stuck in a call that never yields.
    // Port of erts/emulator/beam/erl_process.c:5782-5790 (runq_supervisor), OTP-29.1.1.
    fn runq_supervise(&self, no_rqs: usize) {
        for ix in 0..no_rqs.min(self.ssi.len()) {
            if self.balance.rqs[ix].info.flags.load(Ordering::Relaxed) & balance::FLG_NONEMPTY != 0
            {
                let rq = self.run_queues[ix].lock();
                let len = self.run_queues[ix].info.total_len();
                drop(rq);
                if len != 0 {
                    self.wake_scheduler_on_empty_runq(ix);
                }
            }
        }
    }

    /// A stop suspends every normal scheduler and the aux thread: ERTS_SSI_FLG_SUSPENDED is
    /// set before the wake, so one that publishes its sleep flags after the wake gets the flag
    /// back from sched_prep_spin_wait ("go suspend instead") and does not sleep.
    // Port of erts/emulator/beam/erl_process.c:3707 (dcpu_sched_ix_suspend_wake:
    // erts_atomic32_read_bor_nob(&ssi->flags, ERTS_SSI_FLG_SUSPENDED), ssi_wake), OTP-29.1.1.
    fn wake_stopped_threads(&self) {
        for ssi in ssi::aligned_sched_sleep_info() {
            ssi.flags.fetch_or(ERTS_SSI_FLG_SUSPENDED, Ordering::SeqCst);
            ssi::ssi_wake(ssi, || ssi.erts_check_io_interrupt());
        }
    }

    // Port of erts/emulator/beam/erl_process.c:3858 (wake_all_schedulers: ssi_wake of
    // every scheduler), OTP-29.1.1.
    fn wake_all_workers(&self) {
        for worker in 0..self.ssi.len() {
            self.wake_scheduler(worker);
        }
    }

    fn destroy_paused_bif_timers(&self, pid: Pid) {
        // Port of erts/emulator/beam/erl_hl_timer.c:2988 (erts_destroy_paused_bif_timers).
        let _ = self.table.with_live(pid, |process| {
            process.lock_btm().paused.take();
        });
    }

    /// Pause (`erts_pause_bif_timers`) or resume (`erts_resume_paused_bif_timers`) the BIF
    /// timers aimed at `pid`. The pause cancels each timer through the receiver's own tree
    /// under its BTM lock, whichever scheduler's wheel holds it, and keeps its message and time
    /// left in the receiver's paused list; nested pauses only count.
    // Port of erts/emulator/beam/erl_hl_timer.c:2874 (erts_pause_bif_timers) and :2949
    // (erts_resume_paused_bif_timers), OTP-29.1.1.
    fn broadcast_target_timers(&self, esdp: &ErtsSchedulerData<T>, pid: Pid, pause: bool) {
        let Some(process) = self.table.lookup(pid) else {
            return;
        };
        if !pause {
            self.resume_bif_timers(esdp, &process);
            return;
        }
        // Exit has to destroy the paused list (erts_destroy_paused_bif_timers).
        proc_flags::publish(&process.exit_flags, proc_flags::BIF_TIMERS);
        let mut btm = process.lock_btm();
        if let Some(paused) = btm.paused.as_mut() {
            paused.count += 1;
            return;
        }
        let taken = btm
            .tree
            .pause_all(self.time_left_now_ms(esdp.local.as_deref()));
        let mut list = Vec::with_capacity(taken.len());
        for timer in taken {
            list.push((timer.remaining, timer.message));
            // access_btm after a won cancel: the owner removes the timer from its service at
            // once (`sid == esdp->no`), any other scheduler's timer goes on its owner's
            // canceled-timer queue (queue_canceled_timer).
            if esdp.worker == Some(timer.sid - 1) {
                let service = esdp
                    .timer_wheel
                    .as_ref()
                    .expect("the current scheduler owns a timer service");
                with_scheduler_timer_service(service, |wheel| wheel.cleanup_canceled(timer.timer));
            } else {
                self.queue_canceled_timer(esdp, timer.sid, timer.timer);
            }
        }
        btm.paused = Some(PausedBifTimers { count: 1, list });
    }

    /// The last resume re-arms the held timers with the time they had left, each with a fresh
    /// identity, on the resuming scheduler's wheel.
    fn resume_bif_timers(&self, esdp: &ErtsSchedulerData<T>, process: &Process<T>) {
        let list = {
            let mut btm = process.lock_btm();
            let Some(held) = btm.paused.as_mut() else {
                return;
            };
            held.count -= 1;
            if held.count > 0 {
                return;
            }
            btm.paused.take().map(|held| held.list).unwrap_or_default()
        };
        // create_paused_bif_timer on erts_proc_sched_data(c_p): the resuming process's
        // scheduler.
        // erts_resume_paused_bif_timers makes a new reference for each re-created timer: the
        // reference the timer was started with no longer reaches it.
        let Some(receiver) = process.pid().to_term() else {
            return;
        };
        for (remaining, message) in list {
            let pos = self.relative_bif_timeout(esdp.local.as_deref(), remaining);
            self.setup_bif_timer(esdp, receiver, pos, message, self.btm_refn(esdp));
        }
    }

    /// `esdp->timer_wheel` of the calling thread when it is scheduler `worker` of this
    /// runtime.
    // Port of erts/emulator/beam/erl_hl_timer.c (the owner reaches its wheel through
    // `erts_get_scheduler_data()->timer_wheel`), OTP-29.1.1.
    fn with_owner_timer_service<R>(
        &self,
        worker: usize,
        f: impl FnOnce(&TimerService<T>) -> R,
    ) -> Option<R> {
        erts_get_scheduler_data::<T, _>(|esdp| {
            if esdp.worker != Some(worker) || !std::ptr::eq(Arc::as_ptr(&esdp.run_queue), self) {
                return None;
            }
            esdp.timer_wheel.as_ref().map(f)
        })
        .flatten()
    }

    /// `erts_queue_proc_message`: the held monitor for this receiver goes first
    /// (`prepend_pending_sig_maybe`), then the message is appended to the receiver's outer
    /// queue or a sender buffer (`queue_messages`) and the receiver is notified
    /// (`erts_proc_notify_new_message`). `Err(NoProcess)`: the receiver exited, the message is
    /// dropped.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message,
    // prepend_pending_sig_maybe, queue_messages), OTP-29.1.1.
    fn erts_queue_proc_message(
        &self,
        process: &ProcRef<T>,
        signal: OwnedSignal<Event<T::Message>>,
        local: Option<&Local<T>>,
    ) -> Result<(), Error> {
        // erl_message.c:536 (`sender == receiver`): the sender's id is the receiver's.
        let to = process.id();
        let from = signal.from();
        if from.word() == to {
            process.set_maybe_self_sigs();
        }
        send_pending_signal_to(self, local, to);
        // A priority (altact) message is a non-message signal (ERTS_SIG_Q_OP_ALTACT_MSG).
        let kind = signal_kind(&signal);
        match process.input.push_routed_node(
            &self.progress_domain,
            || signal_buffer_slot(from),
            signal,
        ) {
            Ok(state) => {
                self.wake_after_publish(process, Some(state), kind);
                Ok(())
            }
            Err(_) => Err(Error::NoProcess),
        }
    }

    /// `erts_send_message` / `erts_queue_message` by receiver pid: the receiver is found
    /// without a reference count (`erts_proc_lookup_raw`) and the message node is queued by
    /// [`Self::erts_queue_proc_message`]. `Err(NoProcess)`: no live receiver; the message is
    /// dropped, as erts drops a message to a dead pid.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message, erts_queue_message),
    // OTP-29.1.1: a managed thread (a normal scheduler, `local` is Some, or the aux thread)
    // reads the slot alone; any other thread delays thread progress for the lookup.
    fn erts_queue_message(
        &self,
        to: Pid,
        signal: OwnedSignal<Event<T::Message>>,
        local: Option<&Local<T>>,
    ) -> Result<(), Error> {
        let managed = local.is_some() || thr_progress::is_managed_thread_of(&self.progress);
        let mut signal = Some(signal);
        let queue = |process: &ProcRef<T>| {
            let signal = signal.take().expect("message is queued once");
            self.erts_queue_proc_message(process, signal, local)
        };
        let queued = if managed {
            self.table.with_live_managed(to, queue)
        } else {
            self.table.with_live(to, queue)
        };
        queued.unwrap_or(Err(Error::NoProcess))
    }

    /// `queue_messages` of a chain of messages from one sender: one enqueue, then one
    /// `erts_proc_notify_new_message`.
    // Port of erts/emulator/beam/erl_message.c (queue_messages with `first..last`), OTP-29.1.1.
    fn erts_queue_proc_messages(
        &self,
        process: &ProcRef<T>,
        events: &mut Vec<OwnedSignal<Event<T::Message>>>,
    ) -> Result<(), Error> {
        if process.run_state().load(Ordering::Acquire) == EXITED {
            return Err(Error::NoProcess);
        }
        let count = events.len();
        let nmsgs = events
            .iter()
            .filter(|event| mailbox::non_message_signal(event))
            .count();
        let kind = (nmsgs != 0, nmsgs != count);
        if process
            .input
            .push_block_routed(&self.progress_domain, events, |event| {
                signal_buffer_slot(event.from())
            })
            .is_err()
        {
            return Err(Error::NoProcess);
        }
        self.wake_after_publish(process, None, kind);
        Ok(())
    }

    #[inline]
    fn wake_after_publish(
        &self,
        process: &ProcRef<T>,
        state: Option<u32>,
        (nonmsg, msgs): (bool, bool),
    ) {
        // Port of erts/emulator/beam/erl_proc_sig_queue.h:2063-2088 (erts_proc_notify_new_sig /
        // erts_proc_notify_new_message), OTP-29.1.1: schedule a process that is not active,
        // then, from the state that came back, ask a dirty signal handler for a process in a
        // dirty state. erts_proc_notify_new_sig tests the word the enqueue returned;
        // erts_proc_notify_new_message reads the word again after the enqueue released the
        // msgq lock, or after a buffer insert waited for the receiver to release it
        // (erts_proc_lock_wait_until_released), so a receiver that cleared
        // ERTS_PSFLG_ACTIVE under that lock is seen inactive.
        let state = match state {
            Some(state) if nonmsg => state,
            _ => process.input.state().load(Ordering::SeqCst),
        };
        let mut dirty_state = state;
        if nonmsg {
            // Non-message signals schedule the process for system work (ERTS_PSFLG_ACTIVE_SYS,
            // plus ERTS_PSFLG_ACTIVE when messages came along).
            let enable = if msgs { psflg::ACTIVE } else { 0 };
            if state & (psflg::EXITING | psflg::ACTIVE_SYS) == 0 || !state & enable != 0 {
                // `state = erts_proc_sys_schedule(rp, state, enable_flag)`
                dirty_state = self
                    .active_sys_enqueue(process, None, enable, Some(state), psflg::FREE)
                    .state;
            }
        } else if state & psflg::ACTIVE == 0 {
            // `erts_proc_notify_new_message`: `schedule_process` only for an inactive process.
            // The receive timer stays set: the receiver cancels it when it matches a message.
            self.schedule_process(process, Some(state));
        }
        if Self::need_dirty_sig_handling(dirty_state) {
            self.notify_dirty_signal_handler(process, None);
        }
    }

    /// `active_sys_enqueue(p, sys_task, task_prio, enable_flags, state, &fail_state)`: mark the
    /// process as having system work, link `sys_task` into its `sys_task_qs` under
    /// `ERTS_PROC_LOCK_STATUS` and hand the run queue entry the change decided to `add2runq`.
    /// `sys_task` is the task with its priority; the actual priority is elevated to it.
    // Port of erts/emulator/beam/erl_process.c:7028-7158 (active_sys_enqueue), OTP-29.1.1.
    fn active_sys_enqueue(
        &self,
        process: &ProcRef<T>,
        sys_task: Option<(Priority, <T::Message as SignalMessage>::SysTask)>,
        enable_flags: u32,
        state: Option<u32>,
        fail_state: u32,
    ) -> SysEnqueued<<T::Message as SignalMessage>::SysTask> {
        let runnable_procs = T::runnable_procs_profiled();
        // When runnable_procs is enabled, we need to take the status lock to prevent trace
        // messages from being sent in the wrong order. The lock must be held over the call to
        // add2runq. Otherwise, we only need to take it when we're enqueuing a task and can
        // safely release it before add2runq.
        let mut status = (sys_task.is_some() || runnable_procs).then(|| process.lock_status());
        let task_prio = sys_task.as_ref().map(|(prio, _)| prio.index() as u32);
        let change = process
            .run_state()
            .sys_schedule(state, enable_flags, fail_state, task_prio);
        if change.failed != 0 {
            return SysEnqueued {
                state: change.after,
                refused: Some((change.failed, sys_task.map(|(_, task)| task))),
            };
        }
        if runnable_procs && change.sys_activated() {
            // We activated a previously inactive process.
            self.profile_runnable_proc(process, true);
        }
        if let Some((prio, task)) = sys_task {
            status
                .as_mut()
                .expect("the status lock is held to link a task")
                .get_or_insert_with(Default::default)
                .enqueue(prio.index(), task);
        }
        if !runnable_procs {
            status = None;
        }
        let enq_prio = psflg::act_prio(change.after) as usize;
        self.add2runq(process, change.enqueue, enq_prio);
        drop(status);
        SysEnqueued {
            state: change.after,
            refused: None,
        }
    }

    /// `schedule_process_sys_task(p, prio, st, &fail_state)`: queue `task` on `process` unless its
    /// state has a bit of `fail_state`.
    // Port of erts/emulator/beam/erl_process.c:7221 (schedule_process_sys_task), OTP-29.1.1.
    fn schedule_process_sys_task(
        &self,
        process: &ProcRef<T>,
        prio: Priority,
        task: <T::Message as SignalMessage>::SysTask,
        fail_state: u32,
    ) -> Result<(), SysTaskRefused<<T::Message as SignalMessage>::SysTask>> {
        let state = process.input.state().load(Ordering::Acquire);
        if state & fail_state != 0 {
            return Err(SysTaskRefused {
                fail_state: state & fail_state,
                task,
            });
        }
        let queued = self.active_sys_enqueue(
            process,
            Some((prio, task)),
            psflg::SYS_TASKS,
            Some(state),
            fail_state,
        );
        match queued.refused {
            None => Ok(()),
            Some((fail_state, task)) => Err(SysTaskRefused {
                fail_state,
                task: task.expect("a refused system task is handed back"),
            }),
        }
    }

    /// `schedule_process_sys_task(erts_proc_lookup_raw(to), ...)`: the receiver is found like
    /// `erts_queue_message` finds it; no process refuses with [`psflg::FREE`].
    // Port of erts/emulator/beam/erl_process.c:11425-11460 (request_system_task) and
    // erl_message.c (erts_proc_lookup_raw by a managed or an unmanaged thread), OTP-29.1.1.
    fn erts_schedule_process_sys_task(
        &self,
        to: Pid,
        prio: Priority,
        task: <T::Message as SignalMessage>::SysTask,
        fail_state: u32,
        local: Option<&Local<T>>,
    ) -> Result<(), SysTaskRefused<<T::Message as SignalMessage>::SysTask>> {
        let managed = local.is_some() || thr_progress::is_managed_thread_of(&self.progress);
        let mut task = Some(task);
        let mut schedule = |process: &ProcRef<T>| {
            let task = task.take().expect("task is queued once");
            self.schedule_process_sys_task(process, prio, task, fail_state)
        };
        let queued = if managed {
            self.table.with_live_managed(to, &mut schedule)
        } else {
            self.table.with_live(to, &mut schedule)
        };
        queued.unwrap_or_else(|| {
            Err(SysTaskRefused {
                fail_state: psflg::FREE,
                task: task
                    .take()
                    .expect("task is returned when no process exists"),
            })
        })
    }

    /// `add2runq(enqueue, prio, proc, state)`: the entry a state change decided joins the run
    /// queue `select_enqueue_run_queue` picks, under that run queue's lock
    /// (`enqueue_process`), then `smp_notify_inc_runq` wakes its scheduler if it sleeps.
    // Port of erts/emulator/beam/erl_process.c:6868 (add2runq), OTP-29.1.1.
    #[inline]
    fn add2runq(&self, process: &ProcRef<T>, enqueue: Option<Enqueue>, prio: usize) {
        let Some(kind) = enqueue else {
            return;
        };
        let runq = self.select_enqueue_run_queue(process, prio);
        self.run_queues[runq].push(Scheduled::at_prio(process, kind, prio));
        self.wake_scheduler(runq);
    }

    /// `erts_cancel_proc_timer` on behalf of the receiver itself (its exit).
    // Port of erts/emulator/beam/erl_hl_timer.c:2832-2846 (erts_cancel_proc_timer), OTP-29.1.1.
    fn cancel_proc_timer(&self, esdp: &ErtsSchedulerData<T>, process: &Process<T>) {
        let old = process.rtimer.word.swap(0, Ordering::AcqRel);
        if is_wheel_timer(old) {
            self.continue_cancel_ptimer(esdp, old);
        }
    }

    /// The receiver swapped its receive timer `tmr` out of `c_p->common.timer`; its reference
    /// goes with the timer to the owner, the scheduler in `roflgs & ERTS_TMR_ROFLG_SID_MASK`.
    // Port of erts/emulator/beam/erl_hl_timer.c:1778 (continue_cancel_ptimer), OTP-29.1.1:
    // the owner cleans the timer up at once (cleanup_sched_local_canceled_timer); any other
    // thread queues it on the owner's canceled-timer queue (queue_canceled_timer).
    fn continue_cancel_ptimer(&self, esdp: &ErtsSchedulerData<T>, tmr: u64) {
        let timer = TimerPtr::<T>::from_word(tmr);
        let sid = timer.sid();
        if esdp.worker == Some(sid - 1) {
            let service = esdp
                .timer_wheel
                .as_ref()
                .expect("the current scheduler owns a timer service");
            with_scheduler_timer_service(service, |wheel| wheel.cleanup_canceled(timer));
        } else {
            self.queue_canceled_timer(esdp, sid, timer);
        }
    }

    /// The receive timer `expected` fired: mark the process timed out, and schedule it if it
    /// waits. A running or runnable process sees the mark when it next waits or is scheduled
    /// in.
    // Port of erts/emulator/beam/erl_hl_timer.c:692-706 (proc_timeout_common), OTP-29.1.1:
    // take MSG_RECEIVE around the state read so wait cannot clear ACTIVE between the timeout
    // check and the timeout callback's wake decision.
    fn proc_timeout(&self, process: &ProcRef<T>, tmr: u64) -> bool {
        // SeqCst pairs with the schedule-out that stores WAITING and then reads the word, as
        // erts serializes the two on the MSG_RECEIVE lock: one of them schedules the process.
        if process
            .rtimer
            .word
            .compare_exchange(tmr, PTMR_TIMEDOUT, Ordering::SeqCst, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        process.shared.input.take_receive_lock();
        let state = process.shared.input.state().load(Ordering::Acquire);
        process.shared.input.release_receive_lock();
        if state & (psflg::ACTIVE | psflg::EXITING) == 0 {
            self.schedule_process(process, Some(state));
        }
        true
    }

    /// The scheduler's monotonic time for this pass.
    ///
    /// Port of erts/emulator/beam/erl_process.c (schedule: check_activities_to_run) and
    /// erl_time_sup.c (erts_get_monotonic_time), OTP-29.1.1: the clock is read once check_time_reds
    /// reaches ERTS_CHECK_TIME_REDS, the read resets check_time_reds and is kept in
    /// last_monotonic_time, and every other consumer in the pass uses that cached time.
    fn scheduler_time(&self, local: &Local<T>, force: bool) -> u64 {
        if force || local.check_time_reds.get() >= CONTEXT_REDS_SYS {
            local.last_monotonic_ms.set(self.clock.now_ms());
            local.check_time_reds.set(0);
        }
        local.last_monotonic_ms.get()
    }

    // Port of erts/emulator/beam/erl_time_sup.c (erts_get_monotonic_time, update_last_mtime),
    // OTP-29.1.1. The wheel consumes milliseconds and timeout parsing retains the fraction.
    fn timer_monotonic_time(&self, local: Option<&Local<T>>) -> u64 {
        let nanos = clock_nanos(self.clock.0);
        if let Some(local) = local {
            local.last_monotonic_ms.set(nanos / 1_000_000);
            local.check_time_reds.set(0);
        }
        nanos
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (get_time_left), OTP-29.1.1.
    fn time_left_now_ms(&self, local: Option<&Local<T>>) -> u64 {
        self.timer_monotonic_time(local).div_ceil(1_000_000)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (get_timeout_pos), OTP-29.1.1.
    fn relative_bif_timeout(&self, local: Option<&Local<T>>, ms: u64) -> TimeoutPos {
        TimeoutPos {
            pos: self.time_left_now_ms(local).saturating_add(ms),
            hlt: ms >= twheel::TIMER_WHEEL_MSEC as u64,
            short_time: ms < timer::BIF_TIMER_SHORT_TIME as u64,
        }
    }

    /// The timers of this scheduler at this pass: `erts_bump_timers` once the cached monotonic
    /// time has reached the next timeout time, each timeout run as the wheel hands it over.
    /// `before_bump` runs first (`erts_runq_unlock`).
    // Port of erts/emulator/beam/erl_process.c:9803-9814 (schedule: one clock read per
    // ERTS_CHECK_TIME_REDS reductions, erts_bump_timers only when the cached monotonic time
    // has reached erts_next_timeout_time, with the run queue unlocked) and time.c:784
    // (erts_bump_timers), OTP-29.1.1.
    fn poll_timers_with(
        &self,
        service: &TimerService<T>,
        local: &Local<T>,
        force: bool,
        before_bump: &mut dyn FnMut(),
    ) {
        let now = self.scheduler_time(local, force);
        if now < with_scheduler_timer_service(service, |wheel| wheel.next_timeout_time()) {
            return;
        }
        before_bump();
        self.bump_timers(service, local, now);
    }

    // Port of erts/emulator/beam/time.c (erts_bump_timers), OTP-29.1.1.
    fn bump_timers(&self, service: &TimerService<T>, local: &Local<T>, now: u64) {
        with_scheduler_timer_service(service, |wheel| {
            wheel.bump_timers(now, &mut |tmr, message, tw, data| {
                let proc_handle_taken = local
                    .timer_walk
                    .enter(tw, data, || self.fire_timer(tmr, message, Some(local)));
                if proc_handle_taken {
                    data.release_ptimer_handle(tmr.to_word());
                }
            });
        });
    }

    fn poll_timers(&self, service: &TimerService<T>, local: &Local<T>, force: bool) {
        self.poll_timers_with(service, local, force, &mut || {});
    }

    /// The timeout of `tmr` by its `roflgs`; `message` is a BIF timer's `btm.message`.
    /// Returns `true` when a receive or port timeout won `common.timer`: the handle's
    /// reference is then the timeout's to drop (`tw_proc_timeout`, `tw_port_timeout`).
    // Port of erts/emulator/beam/erl_hl_timer.c (hlt_timeout, bif_timer_timeout,
    // tw_proc_timeout, tw_port_timeout, tw_callback_timeout), OTP-29.1.1: a BIF timer's
    // receiver is `head.receiver.proc` or `erts_whereis_name_to_id(head.receiver.name)`,
    // and its message is queued from `am_clock_service`.
    fn fire_timer(
        &self,
        tmr: TimerPtr<T>,
        message: Option<T::Message>,
        local: Option<&Local<T>>,
    ) -> bool {
        if tmr.is_bif_timer() {
            let message = message.expect("a timed-out BIF timer holds its message");
            let node = event_node(
                arinsal_term::Term::atom(arinsal_term::atoms::CLOCK_SERVICE),
                Payload::Message(message),
            );
            match tmr.receiver_name() {
                Some(name) => {
                    if let Some(pid) = T::erts_whereis_name_to_id(name) {
                        let _ = self.erts_queue_message(pid, node, local);
                    }
                }
                None => {
                    tmr.with_receiver_proc(|process| {
                        let _ = self.erts_queue_proc_message(process, node, local);
                    });
                }
            }
            return false;
        }
        if tmr.is_proc_timer() {
            return tmr
                .with_receiver_proc(|process| self.proc_timeout(process, tmr.to_word()))
                .unwrap_or(false);
        }
        if tmr.is_port_timer() {
            return tmr.port_timeout();
        }
        tmr.run_callback();
        false
    }

    fn start_timer(&self, pid: Pid, ms: u64, message: T::Message) -> Result<u64, Error> {
        erts_get_scheduler_data::<T, _>(|esdp| {
            assert!(std::ptr::eq(Arc::as_ptr(&esdp.run_queue), self));
            setup_bif_timer_self(esdp, pid, ms, message)
        })
        .expect("a BIF timer is set on the calling scheduler")
    }

    /// `erts_start_timer_callback(tmo, callback, arg)`: a callback timer on the calling
    /// scheduler's wheel, or scheduler 1's when the caller is no normal scheduler. No handle
    /// is returned, and a zero timeout is a timer too: the callback runs from the next bump.
    // Port of erts/emulator/beam/erl_hl_timer.c:2718 (erts_start_timer_callback) and :2679
    // (start_callback_timer), OTP-29.1.1.
    fn erts_start_timer_callback(&self, ms: u64, callback: TimerCallback, arg: usize) {
        let timeout_pos = self.clock.timeout_pos(ms);
        if self.current_worker().is_some() {
            self.start_callback_timer(timeout_pos, callback, arg);
        } else {
            misc_aux_work::erts_schedule_misc_aux_work(
                1,
                scheduled_start_callback_timer::<T>,
                misc_aux_work::boxed_arg(StartCallbackTimerRequest {
                    timeout_pos,
                    callback,
                    arg,
                }),
            );
        }
    }

    /// `erts_set_port_timer`: the timer goes on the wheel of the scheduler running the port.
    // Port of erts/emulator/beam/erl_hl_timer.c:3031 (erts_set_port_timer ->
    // create_tw_timer / create_hl_timer with erts_get_scheduler_data()), OTP-29.1.1.
    /// Returns the `ErtsTimer *` word for `prt->common.timer`; its reference is the handle's.
    fn start_port_timer(&self, ms: u64, receiver: PortTimerReceiver) -> u64 {
        debug_assert!(
            ms > 0,
            "a zero port timeout creates no timer (erts_set_port_timer)"
        );
        let worker = self
            .current_worker()
            .expect("a port timer is set by the scheduler executing the port");
        let deadline = self.clock.timeout_pos(ms);
        self.with_owner_timer_service(worker, |service| {
            with_scheduler_timer_service(service, |wheel| wheel.insert_port(deadline, receiver))
        })
        .expect("the current scheduler owns its timer service")
    }

    /// A callback timer on `esdp->timer_wheel` of the calling scheduler.
    // Port of erts/emulator/beam/erl_hl_timer.c:2679 (start_callback_timer), OTP-29.1.1.
    fn start_callback_timer(&self, timeout_pos: u64, callback: TimerCallback, arg: usize) {
        let worker = self
            .current_worker()
            .expect("a timer is created on a normal scheduler");
        // A timeout creating a timer reaches the wheel being bumped through the walk.
        let created_in_walk = erts_get_scheduler_data::<T, _>(|esdp| {
            let local = esdp.local.as_deref()?;
            if esdp.worker != Some(worker) || !std::ptr::eq(Arc::as_ptr(&esdp.run_queue), self) {
                return None;
            }
            local.timer_walk.with(|tw, data| {
                data.insert_callback_on(tw, timeout_pos, callback, arg);
            })
        })
        .flatten()
        .is_some();
        if !created_in_walk {
            self.with_owner_timer_service(worker, |service| {
                with_scheduler_timer_service(service, |wheel| {
                    wheel.insert_callback(timeout_pos, callback, arg);
                })
            })
            .expect("the current scheduler owns its timer service");
        }
    }

    /// `erts_sched_make_ref_in_buffer(esdp, hp)`: a new reference of the calling scheduler,
    /// as the `refn` of a BIF timer it creates.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer,
    // erts_resume_paused_bif_timers: "Lifted from setup_bif_timer"), OTP-29.1.1.
    fn btm_refn(&self, esdp: &ErtsSchedulerData<T>) -> u64 {
        unique::ordinary_ref_key(esdp.erts_sched_make_ref_in_array())
    }

    /// `setup_bif_timer`: the timer of reference `refn` is created on this scheduler, then
    /// linked into the receiving process' tree. `false` when a pid receiver does not exist:
    /// the timer is destroyed again.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer), OTP-29.1.1.
    fn setup_bif_timer(
        &self,
        esdp: &ErtsSchedulerData<T>,
        rcvr: arinsal_term::Term,
        position: TimeoutPos,
        message: T::Message,
        refn: u64,
    ) -> bool {
        let service = esdp
            .timer_wheel
            .as_ref()
            .expect("normal scheduler timer service");
        let pid = Pid::from_term(rcvr);
        let name = rcvr.as_atom();
        debug_assert!(pid.is_some() || name.is_some());
        with_scheduler_timer_service(service, |wheel| {
            let timer = wheel.insert_bif_timer(position, name, refn, message);
            let Some(pid) = pid else {
                return true;
            };
            let linked = self
                .table
                .with_live_managed(pid, |process| {
                    let receiver = process.clone();
                    let mut btm = process.lock_btm();
                    if !proc_flags::publish(&process.exit_flags, proc_flags::BIF_TIMERS)
                        || process.input.state().load(Ordering::Acquire) & psflg::EXITING != 0
                    {
                        return None;
                    }
                    if let Some(paused) = btm.paused.as_mut() {
                        Wheel::create_paused_bif_timer(timer, paused, || {
                            self.time_left_now_ms(esdp.local.as_deref())
                        });
                        Some(false)
                    } else {
                        Wheel::link_bif_target(timer, receiver, &mut btm.tree);
                        Some(true)
                    }
                })
                .flatten();
            if linked != Some(true) {
                wheel.discard_unlinked_bif_timer(timer);
            }
            linked.is_some()
        })
    }

    /// `access_btm` of `srv->btm_tree`'s timer `refn` (`btm_rbt_lookup`).
    // Port of erts/emulator/beam/erl_hl_timer.c (access_sched_local_btm), OTP-29.1.1.
    fn access_sched_local_btm(
        &self,
        esdp: &ErtsSchedulerData<T>,
        refn: u64,
        cancel: bool,
    ) -> Option<u64> {
        let service = esdp
            .timer_wheel
            .as_ref()
            .expect("normal scheduler timer service");
        with_scheduler_timer_service(service, |wheel| {
            wheel.access_btm(refn, cancel, || {
                self.time_left_now_ms(esdp.local.as_deref())
            })
        })
    }
}

/// `ErtsStartCallbackTimerRequest`: the timeout position is taken by the requester.
// Port of erts/emulator/beam/erl_hl_timer.c:2693 (ErtsStartCallbackTimerRequest), OTP-29.1.1.
struct StartCallbackTimerRequest {
    timeout_pos: u64,
    callback: TimerCallback,
    arg: usize,
}

/// `scheduled_start_callback_timer(req)`: scheduler 1 creates the requested callback timer on
/// its own service.
// Port of erts/emulator/beam/erl_hl_timer.c:2700 (scheduled_start_callback_timer), OTP-29.1.1.
fn scheduled_start_callback_timer<T: Task>(arg: misc_aux_work::Argument) {
    let request = misc_aux_work::take_boxed_arg::<StartCallbackTimerRequest>(arg);
    erts_get_scheduler_data::<T, _>(|esdp| {
        esdp.run_queue
            .start_callback_timer(request.timeout_pos, request.callback, request.arg);
    })
    .expect("a callback timer request runs on scheduler 1");
}

/// The `ErtsSchedulerData` fields of a normal scheduler that only its own thread touches.
/// erts reads them through the `esdp` pointer from anywhere on that thread, nested or not
/// (erts_schedule, check_activities_to_run, the signal sends of a BIF): each field is its own
/// cell, borrowed only inside one leaf method, so no reentry can find it borrowed.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_), OTP-29.1.1.
struct Local<T: Task> {
    worker_id: usize,
    check_time_reds: Cell<u32>,
    /// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.last_monotonic_time),
    /// OTP-29.1.1: the time of this scheduler's latest clock read.
    last_monotonic_ms: Cell<u64>,
    /// This scheduler's membership in `schdlr_sspnd.active`.
    // Port of erts/emulator/beam/erl_process.c (`suspend_scheduler`), OTP-29.1.1.
    suspend_counted: Cell<bool>,
    /// This scheduler's membership in `schdlr_sspnd.curr_online`.
    // Port of erts/emulator/beam/erl_process.c (`suspend_scheduler`), OTP-29.1.1.
    current_online: Cell<bool>,
    profile_active: Cell<bool>,
    /// Port of erts/emulator/beam/erl_process.h:501-502 (`wakeup_other`,
    /// `wakeup_other_reds`), OTP-29.1.1.
    wakeup_other: Cell<i64>,
    wakeup_other_reds: Cell<i64>,
    /// The wheel this scheduler's `erts_bump_timers` is walking.
    timer_walk: TimerWalk<T>,
    /// `esdp->pending_signal`; only a normal scheduler holds one (`is_normal_sched`).
    pending_signal: PendingSlot<T::Message>,
    _task: std::marker::PhantomData<T>,
}
impl<T: Task> Local<T> {
    #[inline(always)]
    fn set_msacc_state(&self, state: MsaccState) {
        crate::msacc::erts_msacc_set_state(state);
    }

    /// `check_time_reds` and `wakeup_other_reds` count the reductions this scheduler executed.
    fn reductions_executed(&self, reds: u64) {
        self.check_time_reds.set(
            self.check_time_reds
                .get()
                .saturating_add(u32::try_from(reds).unwrap_or(u32::MAX)),
        );
        self.wakeup_other_reds
            .set(self.wakeup_other_reds.get() + reds as i64);
    }
}

/// `ERTS_MSB_NONE_PRIO_BIT` (`PORT_BIT`): no work in the run queue.
// Port of erts/emulator/beam/erl_process.c:7527 (ERTS_MSB_NONE_PRIO_BIT), OTP-29.1.1.
const ERTS_MSB_NONE_PRIO_BIT: u32 = balance::PORT_BIT;
/// `HIGH_BIT` of the run-queue flags.
const MSB_HIGH_BIT: u32 = 1 << 1;
/// `NORMAL_BIT` of the run-queue flags.
const MSB_NORMAL_BIT: u32 = 1 << balance::PRIORITY_NORMAL;
/// `LOW_BIT` of the run-queue flags.
const MSB_LOW_BIT: u32 = 1 << balance::PRIORITY_LOW;

/// `msb_runq_prio_bit`: the bit of the highest-priority work in run-queue flags `flgs`, ports
/// rated as high, misc ops and low as normal; `ERTS_MSB_NONE_PRIO_BIT` when there is none.
// Port of erts/emulator/beam/erl_process.c:7530 (msb_runq_prio_bit), OTP-29.1.1.
fn msb_runq_prio_bit(flgs: u32) -> u32 {
    let mut pbit = flgs & balance::PROC_QMASK;
    if flgs & balance::PORT_BIT != 0 {
        pbit |= MSB_HIGH_BIT;
    }
    if flgs & balance::FLG_MISC_OP != 0 {
        pbit |= MSB_NORMAL_BIT;
    }
    if flgs & MSB_LOW_BIT != 0 {
        pbit |= MSB_NORMAL_BIT;
    }
    if pbit == 0 {
        ERTS_MSB_NONE_PRIO_BIT
    } else {
        // `pbit &= -pbit`: the least significant bit set.
        pbit.isolate_lowest_one()
    }
}

/// Process priority queues of a run queue: max, high and normal (shared with low).
const PROC_QUEUES: usize = balance::PRIORITY_NORMAL + 1;

/// Select the least significant non-empty process-priority bit.
// Port of erts/emulator/beam/erl_process.c:9988-10020 (erts_schedule pick_next_process), OTP-29.1.1.
#[inline(always)]
fn first_process_queue(queue_mask: u32) -> Option<(usize, u32)> {
    let queue_mask = queue_mask & ((1 << PROC_QUEUES) - 1);
    if queue_mask == 0 {
        return None;
    }
    let queue_bit = queue_mask.isolate_lowest_one();
    Some((queue_bit.trailing_zeros() as usize, queue_bit))
}

#[cfg(test)]
mod process_queue_mask_tests {
    use super::first_process_queue;

    #[test]
    fn selects_the_highest_nonempty_priority_and_ignores_nonprocess_bits() {
        assert!(
            first_process_queue(0b110)
                .is_some_and(|(priority, bit)| { priority == 1 && bit == 0b010 })
        );
        assert!(
            first_process_queue(0b100)
                .is_some_and(|(priority, bit)| { priority == 2 && bit == 0b100 })
        );
        assert!(first_process_queue(0b1000).is_none());
        assert!(first_process_queue(0).is_none());
    }
}

/// Context passed to one invocation of `Task::run`.
/// `void (*callback)(void *)` of `erts_start_timer_callback`: called with its `arg` on the
/// scheduler thread whose wheel the timer expires on.
pub type TimerCallback = fn(usize);

type HaltReap = Arc<dyn Fn(HaltProgress) + Send + Sync + 'static>;
type HaltStart = Box<dyn FnOnce() + Send + 'static>;
type HaltComplete = Box<dyn FnOnce(i32) + Send + 'static>;

struct HaltActions {
    start: HaltStart,
    reap: HaltReap,
    complete: HaltComplete,
}

struct HaltState {
    progress: AtomicI32,
    code: i32,
    reap: Mutex<Option<HaltReap>>,
    complete: Mutex<Option<HaltComplete>>,
}

/// Shared progress for an orderly runtime halt.
///
/// Port of erts/emulator/beam/erl_process.c:15228-15279 (`erts_halt_progress`), OTP-29.1.1.
#[derive(Clone)]
pub struct HaltProgress(Arc<HaltState>);

impl HaltProgress {
    /// Account for a live port before sending its `killed` exit signal.
    pub fn port_started(&self) {
        self.0.progress.fetch_add(1, Ordering::AcqRel);
    }

    /// Account for a port that completed its exit callback and driver stop.
    pub fn port_finished(&self) {
        if self.0.progress.fetch_sub(1, Ordering::AcqRel) == 1 {
            let complete = self.0.complete.lock().unwrap().take();
            if let Some(complete) = complete {
                complete(self.0.code);
            }
        }
    }

    fn scheduler_reached_halt(&self) {
        if self.0.progress.fetch_sub(1, Ordering::AcqRel) == 1 {
            // The sentinel keeps the halt alive while the last scheduler enumerates ports.
            self.0.progress.store(1, Ordering::Release);
            if let Some(reap) = self.0.reap.lock().unwrap().take() {
                reap(self.clone());
            }
            self.port_finished();
        }
    }
}

/// The `Process *` an erts structure stores for a process that suspended itself and is
/// resumed by whoever takes the pointer back: `mdp->u.target.other.ptr` of a pending-spawn
/// monitor (erts/emulator/beam/dist.c:758 erts_dist_pend_spawn_exit_parent_wait), OTP-29.1.1.
/// It outlives the process-table entry of an exiting process, as `c_p` does in erts after
/// ERTS_CONTINUE_EXIT_FREE. Dropping it only forgets the pointer (`other.ptr = NULL`); the one
/// resume that matches the suspend is [`SuspendedProcess::erts_resume`].
pub struct SuspendedProcess<T: Task> {
    process: ProcRef<T>,
    inner: std::sync::Weak<Inner<T>>,
}

impl<T: Task> SuspendedProcess<T> {
    /// `erts_resume(proc, 0)` on the stored pointer.
    // Port of erts/emulator/beam/erl_process.c:9402 (erts_resume), OTP-29.1.1.
    pub fn erts_resume(self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.resume_process(&self.process);
        }
    }
}

impl<T: Task> fmt::Debug for SuspendedProcess<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuspendedProcess")
            .field("pid", &self.process.pid())
            .finish()
    }
}

/// The running process `c_p` and its scheduler's data `esdp`, as the two arguments erts
/// passes; no state of its own. Callers not yet converted to `(c_p, esdp)` reach the
/// scheduler through it.
pub struct RunCtx<'a, T: Task> {
    /// The running process: the pointer erts passes around as `c_p`.
    proc: &'a Process<T>,
    /// The data of the scheduler thread running the slice (`esdp`).
    esdp: &'a ErtsSchedulerData<T>,
}

/// One scheduler's data (`esdp`). The scheduler thread's start function builds it, and
/// `process_main` / `erts_dirty_process_main` hand it to every [`erts_schedule`] call for the
/// thread's lifetime.
// Port of erts/emulator/beam/erl_process.h:687 (struct ErtsSchedulerData_), OTP-29.1.1, in
// its field order where Arinsal has the field, except that the fields code without the task
// type reads (`sched_data_key::Head`) come first.
#[repr(C)]
pub struct ErtsSchedulerData<T: Task> {
    /// `no - 1` of a normal scheduler; `None` on a dirty scheduler.
    worker: Option<usize>,
    /// `type`.
    sched_type: SchedulerType,
    /// `thr_id`, `unique`, `ref`.
    ref_unique: unique::SchedRefUnique,
    /// `match_pseudo_process`.
    match_pseudo_process: MatchPseudoProcess,
    /// `erts_no_schedulers`.
    worker_count: usize,
    /// `virtual_reds`: part of the consumed budget that is not work. `erts_schedule` reads it
    /// at schedule-out and resets it.
    virtual_reds: Cell<u32>,
    /// `rand_state`, advanced only by this scheduler when `erts_sched_local_random` runs.
    // Port of erts/emulator/beam/erl_process.h:738 (ErtsSchedulerData.rand_state), OTP-29.1.1.
    rand_state: Cell<u64>,
    /// Per-scheduler auxiliary work state (`esdp->aux_work_data`).
    aux_work_data: ErtsAuxWorkData,
    /// `sched_wall_time` of this scheduler.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.sched_wall_time), OTP-29.1.1.
    sched_wall_time: SchedulerWallTimeData,
    /// `timer_wheel` owned by this normal scheduler; `None` on a dirty scheduler. Its raw
    /// access is confined to `timer::raw`, and timeout callbacks re-enter through the wheel
    /// pointer supplied by `erts_bump_timers`.
    timer_wheel: Option<TimerService<T>>,
    /// `next_tmo_ref`, `timer_service` and `aux_work_data` of a normal
    /// scheduler: its local state, which this thread's signal sends also reach
    /// (`erts_get_scheduler_data()`). `None` on a dirty scheduler.
    local: Option<Rc<Local<T>>>,
    /// `thr_progress_data`: a normal scheduler is a managed thread.
    thr_progress_data: Option<thr_progress::ManagedThread>,
    /// `current_process` of a dirty scheduler: the job [`erts_schedule`] picked, kept until
    /// the next call schedules it out.
    current_process: RefCell<Option<ProcPtr<T>>>,
    /// `sched_get_busy_wait_params(esdp)->tse`: the spin count `scheduler_wait` spins before
    /// it sleeps.
    ssi_spin_count: u32,
    /// `sched_get_busy_wait_params(esdp)->aux_work`: the spin count of a later round of the
    /// same wait.
    ssi_aux_work_spin_count: u32,
    /// `dirty_no`: pool and index of a dirty scheduler.
    dirty_no: Option<(DirtyKind, usize)>,
    /// `erts_proc.tab` and `erts_proc.pix_mask`, copied to each scheduler for raw pid lookup.
    process_slots: usize,
    process_pix_mask: usize,
    /// `run_queue`, with the schedulers' shared state it points into.
    run_queue: Arc<Inner<T>>,
    /// `registers`: the scheduler's register block, allocated with the scheduler data
    /// (init_scheduler_data) and read by the slice through `esdp`.
    registers: T::SchedulerData,
    /// `cpu_id`: the CPU binding erts_sched_check_cpu_bind applied (`Some(None)` unbound),
    /// `None` before the first check.
    #[cfg(target_os = "linux")]
    cpu_id: Cell<Option<Option<usize>>>,
}

/// `esdp->registers`: the register block of the scheduler whose data is `esdp`.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.registers) and erl_process.c
// (init_scheduler_data: `esdp->registers = ...`), OTP-29.1.1.
#[inline(always)]
pub fn erts_sched_registers<T: Task>(esdp: &ErtsSchedulerData<T>) -> &T::SchedulerData {
    &esdp.registers
}

/// Schedule-in of one slice: the accounting caches `process_main` refreshes at every
/// context switch (`ERTS_MSACC_UPDATE_CACHE`).
// Port of erts/emulator/beam/jit/x86/process_main.cpp (schedule_next: msacc cache) and
// erl_process.c (erts_schedule: `esdp->virtual_reds = 0` once read), OTP-29.1.1.
fn schedule_in_accounting<T: Task>(esdp: &ErtsSchedulerData<T>) {
    esdp.virtual_reds.set(0);
}

impl<T: Task> ErtsSchedulerData<T> {
    /// Reductions executed by this scheduler, as read by `select_delete_on_loop_ended`.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.reductions), OTP-29.1.1.
    pub fn reductions(&self) -> u64 {
        self.worker.map_or(0, |worker| {
            self.run_queue.worker_stats[worker]
                .scheduler_reductions
                .load(Ordering::Relaxed)
        })
    }

    /// Initialize `esdp->rand_state` after the scheduler data reaches its final stack address.
    // Port of erts/emulator/beam/erl_process.c:6083 (init_scheduler_data), OTP-29.1.1.
    #[inline]
    fn initialize_random_state(&self) {
        let address = std::ptr::from_ref(self) as usize as u64;
        self.rand_state
            .set(address.wrapping_add(address.wrapping_shl(32)));
    }

    /// `esdp->thr_id` and `esdp->unique++` for `unique_integer_bif`.
    // Port of erts/emulator/beam/erl_bif_unique.c (unique_integer_bif), OTP-29.1.1.
    #[inline(always)]
    pub fn next_unique_integer(&self, positive: bool) -> i128 {
        self.ref_unique.bump_unique(positive)
    }

    /// `erts_proc_lookup_raw` followed by the state read in `is_process_alive_1`.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
    #[inline(always)]
    pub fn is_quiet_word(&self, word: u64) -> Option<bool> {
        let check = |process: &ProcRef<T>| {
            process.input.state().load(Ordering::Acquire)
                & (psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
                == 0
        };
        if self.worker.is_some() {
            let pix = ((word >> 4) as usize) & self.process_pix_mask;
            ProcRef::with_slot_managed(self.process_slots, pix, word, check)
        } else {
            let pid = Pid::from_pixdata(word >> 4);
            self.run_queue.table.with_live(pid, check)
        }
    }

    /// `esdp->virtual_reds`: the reductions of the running slice that were given up without
    /// being the process's own work.
    // Port of erts/emulator/beam/erl_process.h:707 (`ErtsSchedulerData_.virtual_reds`),
    // OTP-29.1.1.
    #[inline]
    pub fn virtual_reds(&self) -> u32 {
        self.virtual_reds.get()
    }
    /// `esdp->virtual_reds += reds`, as ERTS_VBUMP_REDS / ERTS_VBUMP_ALL_REDS write it from a
    /// BIF through `erts_proc_sched_data(p)`.
    // Port of erts/emulator/beam/bif.h:85-112 (ERTS_VBUMP_*), OTP-29.1.1.
    #[inline]
    pub fn add_virtual_reds(&self, reds: u32) {
        self.virtual_reds
            .set(self.virtual_reds.get().saturating_add(reds));
    }
    /// `esdp->no`: 1-based id of a normal scheduler; 0 on a dirty scheduler.
    // Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData_.no`), OTP-29.1.1.
    #[inline]
    pub fn no(&self) -> usize {
        self.worker.map(|worker| worker + 1).unwrap_or(0)
    }

    /// Worker running this scheduler data, or `None` on a dirty scheduler.
    pub fn worker_id(&self) -> Option<usize> {
        self.worker
    }

    /// Number of normal scheduler workers in this runtime.
    // Port of erts/emulator/beam/erl_process.h (`erts_no_schedulers`), OTP-29.1.1.
    pub fn scheduler_count(&self) -> usize {
        self.worker_count
    }

    /// Set `ERTS_SSI_AUX_WORK_YIELD` for work that must resume on this scheduler.
    // Port of erts/emulator/beam/erl_process.c (erts_more_yield_aux_work), OTP-29.1.1.
    pub fn erts_more_yield_aux_work(&self) {
        self.run_queue
            .set_aux_work_flags_tid(self.no(), ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD);
    }

    /// Identity of this normal scheduler, or zero on a dirty scheduler.
    // Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData.no`), OTP-29.1.1.
    #[inline(always)]
    pub fn scheduler_key(&self) -> u64 {
        if self.sched_type != SchedulerType::Normal {
            return 0;
        }
        self.worker.map_or(0, |worker| worker as u64 + 1)
    }

    /// Type of this scheduler.
    // Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData_.type`), OTP-29.1.1.
    pub fn scheduler_type(&self) -> SchedulerType {
        self.sched_type
    }

    pub(crate) fn schedule_later_op_args(&self, args: thr_progress::raw::LaterOpArgs) {
        enqueue_later_op_args(args, Some(&self.run_queue));
    }

    /// Next ordinary-reference words from `esdp->ref` (`esdp->ref++`, no lock).
    // Port of erts/emulator/beam/erl_bif_unique.h (`erts_sched_make_ref_in_array`), OTP-29.1.1.
    #[inline]
    pub fn erts_sched_make_ref_in_array(&self) -> [u32; 3] {
        self.ref_unique.erts_sched_make_ref_in_array()
    }

    /// Run `f` on the task of `c_p` and a [`RunCtx`] over `c_p` and `esdp`.
    #[inline(always)]
    pub fn with_ctx<R>(
        &self,
        c_p: &mut CP<'_, T>,
        f: impl FnOnce(&mut T, &mut RunCtx<'_, T>) -> R,
    ) -> R {
        let mut ctx = RunCtx {
            proc: c_p.process(),
            esdp: self,
        };
        f(c_p.task(), &mut ctx)
    }

    /// `c_p` plus `esdp`, as `erts_proc_sched_data(c_p)` plus the `Process *` already in hand.
    /// `probe` is that pointer: the process's own `sig_inq` / state / xstate, not a lookup of
    /// `esdp->current_process`.
    // Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data), OTP-29.1.1.
    #[inline(always)]
    pub fn with_c_p<'a, R>(
        &'a self,
        probe: &'a SignalProbe<T::Message>,
        c_p: &mut T,
        f: impl FnOnce(&mut T, &mut RunCtx<'a, T>) -> R,
    ) -> R {
        let mut ctx = RunCtx {
            proc: probe.process(),
            esdp: self,
        };
        f(c_p, &mut ctx)
    }
}

/// `erts_sched_local_random(additional_seed)` for the calling scheduler, or the global
/// no-scheduler counter when the caller has no scheduler data.
// Port of erts/emulator/beam/erl_process.h:3054 (erts_sched_local_random), OTP-29.1.1.
#[inline]
pub fn erts_sched_local_random(additional_seed: u64) -> u32 {
    sched_data_key::with_head(|esdp| {
        let state = esdp.rand_state.get();
        esdp.rand_state.set(state.wrapping_add(1));
        state
    })
    .map_or_else(
        || arinsal_term::erts_sched_local_random_no_scheduler(additional_seed),
        |state| erts_sched_local_random_hash_64_to_32_shift(state.wrapping_add(additional_seed)),
    )
}

// Port of erts/emulator/beam/erl_process.h:3038
// (erts_sched_local_random_hash_64_to_32_shift), OTP-29.1.1.
#[inline]
fn erts_sched_local_random_hash_64_to_32_shift(mut key: u64) -> u32 {
    key = (!key).wrapping_add(key << 18);
    key ^= key >> 31;
    key = key.wrapping_add(key << 2).wrapping_add(key << 4);
    key ^= key >> 11;
    key = key.wrapping_add(key << 6);
    key ^= key >> 22;
    key as u32
}

impl<'a, T: Task> RunCtx<'a, T> {
    /// The scheduler data (`esdp`) of the slice, for callers converted to the erts functions
    /// that take it.
    #[inline(always)]
    pub fn esdp(&self) -> &'a ErtsSchedulerData<T> {
        self.esdp
    }
}

impl<T: Task> RunCtx<'_, T> {
    /// Run `f` on the [`RunCtx`] of `esdp->current_process` and `esdp`, for callers that
    /// reach the scheduler through `erts_proc_sched_data(c_p)` and are not yet converted to
    /// `(c_p, esdp)`; `None` when the scheduler runs no process.
    pub fn with_current<R>(
        esdp: &ErtsSchedulerData<T>,
        f: impl FnOnce(&mut RunCtx<'_, T>) -> R,
    ) -> Option<R> {
        erts_get_current_process(esdp, |process| {
            let mut ctx = RunCtx {
                proc: process,
                esdp,
            };
            f(&mut ctx)
        })
    }
}

impl<T: Task> RunCtx<'_, T> {
    /// Pid of the running task.
    pub fn pid(&self) -> Pid {
        self.proc.pid()
    }
    /// See [`Process::exit_flags`].
    pub fn exit_flags(&self) -> &AtomicU32 {
        self.proc.exit_flags()
    }
    /// See [`Process::static_flags`].
    pub fn static_flags(&self) -> u8 {
        self.proc.static_flags()
    }
    /// See [`Process::proc_state`].
    pub fn proc_state(&self) -> &AtomicU32 {
        self.proc.proc_state()
    }
    /// Return the scheduler worker currently running this process.
    pub fn worker_id(&self) -> Option<usize> {
        self.esdp.worker_id()
    }
    /// See [`Process::receive_timer`].
    pub fn receive_timer(&self) -> &ReceiveTimer {
        self.proc.receive_timer()
    }
    /// See [`Process::erts_suspend`].
    pub fn erts_suspend(&mut self, task: &mut T) -> SuspendedProcess<T> {
        self.proc.erts_suspend(self.esdp, task)
    }
    /// `erts_debug_wait_completed(c_p, flags)`: false when another wait is running, otherwise
    /// `c_p` is suspended and resumed once every thread finished the `ERTS_DEBUG_WAIT_COMPLETED_*`
    /// wait.
    // Port of erts/emulator/beam/erl_process.c:2499 (erts_debug_wait_completed), OTP-29.1.1.
    pub fn erts_debug_wait_completed(&mut self, task: &mut T, flags: u32) -> bool {
        let esdp = self.esdp;
        let proc = self.proc;
        esdp.run_queue
            .erts_debug_wait_completed(flags, || proc.erts_suspend(esdp, task))
    }
    /// See [`Process::begin_exit`].
    pub fn begin_exit(&mut self) {
        self.proc.begin_exit(self.esdp);
    }
    /// See [`Process::erts_proc_exit_free`].
    pub fn erts_proc_exit_free(&mut self, task: &mut T) {
        self.proc.erts_proc_exit_free(self.esdp, task);
    }
}

impl<T: Task> Process<T> {
    /// Process-local exit words (`p->flags`, `p->reg`, `p->bif_timers`, trace flags).
    // Port of erts/emulator/beam/erl_process.h (Process.flags), OTP-29.1.1.
    pub fn exit_flags(&self) -> &AtomicU32 {
        &self.exit_flags
    }
    /// `c_p->static_flags` (erl_process.h `ERTS_STC_FLG_*`), fixed at creation.
    pub fn static_flags(&self) -> u8 {
        self.static_flags
    }
    /// The process state word (`c_p->state`, [`psflg`]).
    pub fn proc_state(&self) -> &AtomicU32 {
        self.input.state()
    }
    /// `c_p->common.timer`: the receive timer of the running process.
    // Port of erts/emulator/beam/erl_process.h (`Process.common.timer`), OTP-29.1.1.
    pub fn receive_timer(&self) -> &ReceiveTimer {
        &self.rtimer
    }
    /// `erts_suspend(c_p, ERTS_PROC_LOCK_MAIN, NULL)` of the running process `task`:
    /// `p->rcount++` and `ERTS_PSFLG_SUSPENDED` in its own state word. Returns the pointer the
    /// caller stores for whoever resumes it ([`SuspendedProcess::erts_resume`]). A suspended
    /// process is not enqueued again until that resume, even while it stays active
    /// (check_enqueue_in_prio_queue).
    // Port of erts/emulator/beam/erl_process.c:9369 (erts_suspend) and :7235 (suspend_process
    // with `c_p == p`), OTP-29.1.1.
    pub fn erts_suspend(&self, esdp: &ErtsSchedulerData<T>, task: &mut T) -> SuspendedProcess<T> {
        task.suspend_internal();
        let current = esdp
            .current_process
            .borrow()
            .expect("erts_suspend suspends the current process");
        debug_assert!(std::ptr::eq::<Process<T>>(&**current, self));
        SuspendedProcess {
            process: current.inc_refc(),
            inner: Arc::downgrade(&esdp.run_queue),
        }
    }
    /// Delete this pid from the process table and reject further mailbox publishes: a
    /// publisher that resolved the slot before the delete fails under the msgq lock, so every
    /// signal that did land is in the in-queue the exit handling fetches next. The identifier
    /// may be reused immediately, so the slice epilogue must not delete the slot again.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14438-14466
    /// (`erts_ptab_delete_element`, then ERTS_PSFLG_FREE under the msgq lock, at
    /// `ERTS_CONTINUE_EXIT_FREE`) and :14532-14537 (the buffer flush of
    /// ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER), OTP-29.1.1.
    ///
    /// The run state stays `RUNNING`: as in erts, the process keeps executing its exit after
    /// the ptab delete and may still wait (ERTS_CONTINUE_EXIT_DIST_PEND_SPAWN_MONITORS). The
    /// FREE bit of the state word is set by the slice epilogue (`exit_cleanup`).
    pub fn begin_exit(&self, esdp: &ErtsSchedulerData<T>) {
        // Only the process itself deletes its element, under its main lock: the flag is
        // read and written by that one thread at a time, so no read-modify-write is needed.
        if !self.ptab_deleted.load(Ordering::Relaxed) {
            self.ptab_deleted.store(true, Ordering::Relaxed);
            erts_ptab_delete_element(esdp, self.pid());
            if let Some(args) = self.input.close_free() {
                esdp.schedule_later_op_args(args);
            }
        }
    }
    /// The end of the running process's exit, from erts_continue_exit_process: the ptab delete
    /// of ERTS_CONTINUE_EXIT_FREE (when `begin_exit` has not done it), FREE without ACTIVE in
    /// `p->state` (the inactivation of ERTS_CONTINUE_EXIT_DONE), then `delete_process`, whose
    /// signal queue cleanup closes the in-queue and reaps what it still holds. The schedule-out
    /// reads FREE from the state word; nothing is returned to it.
    // Port of erts/emulator/beam/erl_process.c:14406-14470 (ERTS_CONTINUE_EXIT_FREE:
    // erts_ptab_delete_element, `p->state |= ERTS_PSFLG_FREE`), 14700-14760
    // (ERTS_CONTINUE_EXIT_DONE: inactivate) and 14777 (delete_process), OTP-29.1.1.
    pub fn erts_proc_exit_free(&self, esdp: &ErtsSchedulerData<T>, task: &mut T) {
        self.begin_exit(esdp);
        let current = esdp
            .current_process
            .borrow()
            .expect("erts_continue_exit_process runs the current process");
        debug_assert!(std::ptr::eq::<Process<T>>(&**current, self));
        self.run_state().exit_done(current);
        // Close the in-queue under the msgq lock and reap what it still holds; a later
        // enqueue fails and the sender sees the process gone.
        let mut remaining = SignalQueue::default();
        let (count, later_op) = self.input.close_into(&mut remaining);
        if let Some(args) = later_op {
            esdp.schedule_later_op_args(args);
        }
        if count > 0 {
            let events = std::iter::from_fn(|| {
                remaining.pop_front_signal().map(|node| {
                    let from = node.from();
                    (from, node.into_value())
                })
            })
            .collect();
            task.reap_signals(self.pid(), events);
        }
        // Port of erts/emulator/beam/erl_process.c:14762-14766 (ERTS_CONTINUE_EXIT_DONE:
        // erts_schedule_thr_prgr_later_cleanup_op(erts_proc_dec_refc, &p->common, ...)),
        // OTP-29.1.1: the reference the process table held until begin_exit is released
        // only after thread progress, so a lookup that loaded the slot before the delete, and
        // this scheduler while it schedules the process out, may still use the process.
        let block = current.into_raw();
        erts_schedule_thr_prgr_later_cleanup_op(
            esdp,
            proc_ref::raw::release_process::<T>,
            block,
            proc_ref::raw::later_op_node::<T>(block),
            ProcRef::<T>::element_size(),
        );
        task.delete_process();
    }
}

impl<T: Task> RunCtx<'_, T> {
    /// Cancel pending BIF timers aimed at a terminating process.
    pub fn cancel_target_timers(
        &mut self,
        pid: Pid,
        reds: &mut isize,
        yield_state: &mut Option<BifTimerYieldState>,
    ) -> bool {
        erts_cancel_bif_timers(self.esdp, pid, reds, yield_state)
    }
    /// Release the main lock of a child returned by `Scheduler::spawn_unscheduled_*` and
    /// schedule it on this scheduler's run queue (no table lookup). A worker-local child runs
    /// before this worker parks.
    pub fn schedule_spawned(&mut self, spawned: SpawnedProcess<T::Message>) -> Result<(), Error> {
        erts_schedule_spawned(self.esdp, spawned)
    }
    /// Number of scheduler workers available to this runtime.
    pub fn scheduler_count(&self) -> usize {
        self.esdp.scheduler_count()
    }
    /// One-based id of the worker executing this process turn.
    pub fn scheduler_id(&self) -> Option<usize> {
        self.esdp.scheduler_id()
    }
    /// Identity of the normal scheduler thread running this slice, zero on a dirty
    /// scheduler. A task caches what it derived from the scheduler (its `esdp`) under this key
    /// and redoes it only when the process moves to another scheduler.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData: the per-scheduler values
    // process_main reads once per scheduler, not once per process switch), OTP-29.1.1.
    #[inline(always)]
    pub fn scheduler_key(&self) -> u64 {
        self.esdp.scheduler_key()
    }
    /// Type of the scheduler executing this process turn.
    pub fn scheduler_type(&self) -> SchedulerType {
        self.esdp.scheduler_type()
    }
    /// Publish messages and signals this turn has buffered so far. A long dirty job
    /// calls this so its sends do not wait for the job to return.
    pub fn flush_pending(&mut self) {
        erts_proc_sig_send_pending(self.esdp);
    }
    /// See [`Process::has_pending_input`].
    pub fn has_pending_input(&self) -> bool {
        self.proc.has_pending_input()
    }
    /// See [`Process::force_parallel_signal_buffers`].
    pub fn force_parallel_signal_buffers(&mut self) -> bool {
        self.proc.force_parallel_signal_buffers()
    }
    /// See [`Process::dirty_running`].
    pub fn dirty_running(&self) -> bool {
        self.proc.dirty_running()
    }
    /// See [`Process::dirty_queued`].
    pub fn dirty_queued(&self) -> bool {
        self.proc.dirty_queued()
    }
}

impl<T: Task> Process<T> {
    /// Whether events wait in this process's shared input queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_fetch__), OTP-29.1.1.
    pub fn has_pending_input(&self) -> bool {
        self.input.has_pending()
    }
    /// Force installation of parallel sender buffers for runtime regression tests.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10700-10718, OTP-29.1.1.
    pub fn force_parallel_signal_buffers(&self) -> bool {
        self.input.force_buffers_enabled()
    }
    /// Whether the process is executing on a dirty scheduler.
    ///
    /// Port of erts/emulator/beam/erl_process.h (`ERTS_PSFLG_DIRTY_RUNNING`), OTP-29.1.1.
    pub fn dirty_running(&self) -> bool {
        self.input.state().load(Ordering::SeqCst) & psflg::DIRTY_RUNNING != 0
    }
    /// Whether a dirty signal handler acts for a process queued for a dirty scheduler and not
    /// executing. Port of erts/emulator/beam/erl_process.h (`ERTS_PSFLG_DIRTY_ACTIVE_SYS`).
    pub fn dirty_queued(&self) -> bool {
        let state = self.input.state().load(Ordering::SeqCst);
        state & psflg::DIRTY_WORK != 0 && state & psflg::DIRTY_RUNNING == 0
    }
}

impl<T: Task> RunCtx<'_, T> {
    /// Handle the queued signals of process `pid` while it is in a dirty state, with its
    /// task cell locked and a context acting as that process. `reds` is what the caller has
    /// left (`ERTS_BIF_REDS_LEFT`): the target context's budget.
    ///
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
    /// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1.
    pub fn handle_dirty_signals(
        &mut self,
        pid: Pid,
        handle: &mut TargetHandler<'_, T>,
    ) -> DirtySignals {
        erts_internal_dirty_process_handle_signals_1(self.esdp, pid, handle)
    }
    /// Run `handle` on the dirty executing process `pid` with its main lock try-locked.
    ///
    /// Port of erts/emulator/beam/beam_bif_load.c:634 (erts_internal_check_dirty_process_code_2:
    /// `erts_proc_lookup`, `ERTS_PROC_IN_DIRTY_STATE`, `erts_proc_trylock(rp, MAIN) == EBUSY`),
    /// OTP-29.1.1.
    pub fn lock_dirty_process(
        &mut self,
        pid: Pid,
        handle: &mut TargetHandler<'_, T>,
    ) -> DirtyProcess {
        let inner = &*self.esdp.run_queue;
        let Some(process) = inner.table.lookup(pid) else {
            return DirtyProcess::NoProc;
        };
        if process.run_state().load(Ordering::SeqCst) == EXITED {
            return DirtyProcess::NoProc;
        }
        if !Inner::in_dirty_state(&process) {
            return DirtyProcess::Normal;
        }
        let Some(mut cell) = process.try_lock_main() else {
            return DirtyProcess::Busy;
        };
        run_as_target(self.esdp, &process, &mut cell, pid, handle);
        DirtyProcess::Locked
    }
    /// Run one copy of `work` on every scheduler at its next scheduling point.
    pub fn erts_schedule_multi_misc_aux_work(
        &mut self,
        work: impl Fn(usize) + Send + Sync + 'static,
    ) {
        erts_schedule_multi_misc_aux_work(self.esdp, work);
    }
    /// Port of erts/emulator/beam/erl_process.c:1948 (`erts_schedule_multi_misc_aux_work`),
    /// OTP-29.1.1.
    pub fn erts_schedule_multi_misc_aux_work_tids(
        &mut self,
        ignore_self: bool,
        min_tid: usize,
        max_tid: usize,
        work: impl Fn() + Send + Sync + 'static,
    ) {
        erts_schedule_multi_misc_aux_work_tids(self.esdp, ignore_self, min_tid, max_tid, work);
    }

    /// Stop scheduling processes, reap ports, and complete after every port has exited.
    ///
    /// Port of erts/emulator/beam/erl_process.c:15228-15279 (`erts_halt`), OTP-29.1.1.
    pub fn begin_halt(
        &mut self,
        code: i32,
        timeout: Option<(u64, TimerCallback)>,
        reap: impl Fn(HaltProgress) + Send + Sync + 'static,
        complete: impl FnOnce(i32) + Send + 'static,
    ) -> bool {
        erts_halt(self.esdp, code, timeout, || {}, reap, complete)
    }

    /// Start halt and run `start` only when this call wins the halt race.
    ///
    /// Port of erts/emulator/beam/erl_process.c:15239-15253, OTP-29.1.1.
    pub fn begin_halt_with_start(
        &mut self,
        code: i32,
        timeout: Option<(u64, TimerCallback)>,
        start: impl FnOnce() + Send + 'static,
        reap: impl Fn(HaltProgress) + Send + Sync + 'static,
        complete: impl FnOnce(i32) + Send + 'static,
    ) -> bool {
        erts_halt(self.esdp, code, timeout, start, reap, complete)
    }

    /// Parse a BIF timer timeout into its position.
    // Port of erts/emulator/beam/erl_hl_timer.c (parse_timeout_pos), OTP-29.1.1.
    pub fn parse_bif_timer_timeout(&self, time: i64, absolute: bool) -> Option<TimeoutPos> {
        erts_parse_bif_timer_timeout(self.esdp, time, absolute)
    }

    /// `setup_bif_timer` to `rcvr` (a pid or a registered name) at the position computed by
    /// `parse_bif_timer_timeout`, as the timer of reference `refn`.
    pub fn setup_bif_timer(
        &mut self,
        rcvr: arinsal_term::Term,
        timeout_pos: TimeoutPos,
        message: T::Message,
        refn: u64,
    ) {
        erts_schedule_timer(self.esdp, rcvr, timeout_pos, message, refn);
    }

    /// `access_sched_local_btm`'s `access_btm` of a timer on this scheduler: the time left,
    /// `None` when no timer of `refn` is active.
    pub fn access_sched_local_btm(&self, refn: u64, cancel: bool) -> Option<u64> {
        erts_access_sched_local_btm(self.esdp, refn, cancel)
    }

    /// Access another scheduler's timer through this process's own BIF-timer tree. `None`
    /// when the timer is not aimed at this process.
    // Port of erts/emulator/beam/erl_hl_timer.c (try_access_sched_remote_btm), OTP-29.1.1.
    pub fn try_access_sched_remote_btm(&self, refn: u64, cancel: bool) -> Option<Option<u64>> {
        self.proc
            .try_access_sched_remote_btm(self.esdp, refn, cancel)
    }

    /// `erts_get_ref_numbers_thr_id(trefn)` when it names a normal scheduler
    /// (`1 <= sid <= erts_no_schedulers`), with whether it is this one (`esdp->no`).
    // Port of erts/emulator/beam/erl_hl_timer.c (access_bif_timer), OTP-29.1.1.
    pub fn bif_timer_sid(&self, refn: u64) -> Option<(usize, bool)> {
        let sid = (refn >> 48) as usize;
        (1..=self.esdp.worker_count)
            .contains(&sid)
            .then(|| (sid, self.esdp.worker == Some(sid - 1)))
    }
    /// Change the process scheduler binding and return its previous scheduler id.
    /// Scheduler ids are one-based; zero clears the binding.
    pub fn bind_scheduler(&mut self, scheduler_id: usize) -> (usize, bool) {
        self.proc.bind_scheduler(self.esdp, scheduler_id)
    }
    /// Record that `reds` of the consumed budget are virtual: they end the slice but are not
    /// work, so no scheduler counter sees them.
    // Port of erts/emulator/beam/erl_process.c:9678 (`reds = actual_reds = calls -
    // esdp->virtual_reds`), OTP-29.1.1.
    #[inline]
    pub fn add_virtual_reds(&mut self, reds: u32) {
        self.esdp.add_virtual_reds(reds);
    }
    /// Scheduler-wide reductions committed before this process turn.
    pub fn total_reductions(&self) -> u64 {
        erts_get_total_reductions(self.esdp)
    }
    /// Read exact reductions while all other managed schedulers are paused at a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        erts_get_exact_total_reductions(self.esdp)
    }
    /// Read run-queue lengths, with optional active scheduler counts, directly from the
    /// scheduler and dirty run-queue counters.
    // Port of erts/emulator/beam/erl_process.c:9240-9300 (erts_run_queues_len), OTP-29.1.1.
    pub fn erts_run_queues_len(&self, include_active: bool, include_dirty_io: bool) -> Vec<u64> {
        self.esdp
            .erts_run_queues_len(include_active, include_dirty_io)
    }
    /// Read cheap scheduler counters without taking a scheduler-local snapshot.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        self.esdp.statistics_counters()
    }
    /// Change the current scheduler worker's microstate category.
    pub fn set_msacc_state(&mut self, state: MsaccState) {
        crate::msacc::erts_msacc_set_state(state);
    }

    /// Apply an msacc action on every managed thread and reply to the requester from each one.
    ///
    /// Returns `None` for a double enable or double disable, as `THE_NON_VALUE`.
    // Port of erts/emulator/beam/erl_msacc.c:341 (erts_msacc_request), OTP-29.1.1.
    pub fn erts_msacc_request(
        &mut self,
        action: MsAccAction,
        make_reply: impl Fn() -> T::Message + Send + Sync + 'static,
    ) -> Option<usize> {
        erts_msacc_request(self.esdp, self.proc.pid(), action, make_reply)
    }

    /// Gather counters and send one reply from each managed and unmanaged thread.
    // Port of erts/emulator/beam/erl_msacc.c:329 (erts_msacc_request, ERTS_MSACC_GATHER), OTP-29.1.1.
    pub fn erts_msacc_gather(
        &mut self,
        make_reply: impl Fn(MsAccSnapshot) -> T::Message + Send + Sync + 'static,
    ) -> usize {
        erts_msacc_gather(self.esdp, self.proc.pid(), make_reply)
    }
}

impl<T: Task> Process<T> {
    /// Access a remote scheduler's timer through this process's BIF-timer tree.
    // Port of erts/emulator/beam/erl_hl_timer.c (try_access_sched_remote_btm, access_btm),
    // OTP-29.1.1.
    pub fn try_access_sched_remote_btm(
        &self,
        esdp: &ErtsSchedulerData<T>,
        refn: u64,
        cancel: bool,
    ) -> Option<Option<u64>> {
        let rq = &*esdp.run_queue;
        // Thread progress keeps the timer readable after releasing BTM.
        let timer = self.lock_btm().tree.lookup_timer(refn)?;
        let Some((remaining, unlinked)) =
            timer.access_btm(cancel, || rq.time_left_now_ms(esdp.local.as_deref()))
        else {
            return Some(None);
        };
        if unlinked {
            rq.queue_canceled_timer(esdp, timer.sid(), timer);
        }
        Some(Some(remaining))
    }

    /// Change the scheduler binding and return its previous scheduler id and whether to yield.
    // Port of erts/emulator/beam/bif.c (process_flag_2, am_scheduler), OTP-29.1.1.
    pub fn bind_scheduler(
        &self,
        esdp: &ErtsSchedulerData<T>,
        scheduler_id: usize,
    ) -> (usize, bool) {
        // `curr = erts_proc_sched_data(BIF_P)->run_queue`.
        self.shared.bind_scheduler(scheduler_id, esdp.worker)
    }

    /// Take the oldest signal from the outer queue for a task without an inner queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_receive_helper),
    // OTP-29.1.1.
    pub fn receive(&self, esdp: &ErtsSchedulerData<T>) -> Option<OwnedSignal<Event<T::Message>>> {
        let (signal, fetched) = self.input.fetch_first_if(|_| true);
        if let Some(args) = fetched.later_op {
            esdp.schedule_later_op_args(args);
        }
        erts_schedule_sched_sig_notify::<T>(|| self.pid(), fetched.notify);
        signal
    }

    /// Append the outer signal queue to the inner queues, retaining messages in `into`
    /// when receive tracing is enabled.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_fetch__), OTP-29.1.1.
    pub fn fetch_signals(
        &self,
        esdp: &ErtsSchedulerData<T>,
        into: &mut SigCont<'_, Event<T::Message>>,
        msgq: &mut MessageQueueList<Event<T::Message>>,
        recv_traced: bool,
    ) {
        let fetched = self.input.take_all(into, msgq, recv_traced);
        if let Some(args) = fetched.later_op {
            esdp.schedule_later_op_args(args);
        }
        erts_schedule_sched_sig_notify::<T>(|| self.pid(), fetched.notify);
    }

    /// Clear ACTIVE under MSGQ for a wait outside receive if no signals are queued.
    // Port of erts/emulator/beam/beam_common.c (erts_hibernate), OTP-29.1.1.
    pub fn clear_active_unless_queued(&self) -> bool {
        self.input.clear_active_unless_queued()
    }

    /// Record whether the middle signal queue holds unhandled signals.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming),
    // OTP-29.1.1.
    pub fn set_sig_q(&self, unhandled: bool) {
        self.input.set_sig_q(unhandled);
    }

    /// Change RUNNING_SYS to RUNNING after system work, or return the state for schedule-out.
    // Port of erts/emulator/beam/erl_process.c:10377-10404 (erts_schedule), OTP-29.1.1.
    pub fn running_sys_to_running(&self) -> Result<u32, u32> {
        self.run_state().running_sys_to_running()
    }

    /// Schedule dirty system execution for this running process unless it is exiting.
    // Port of erts/emulator/beam/erl_process.h (erts_schedule_dirty_sys_execution), OTP-29.1.1.
    pub fn set_dirty_active_sys(&self) {
        let state = self.input.state();
        debug_assert_ne!(
            state.load(Ordering::Acquire) & (psflg::RUNNING | psflg::RUNNING_SYS),
            0
        );
        let _ = state.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |word| {
            (word & (psflg::DIRTY_ACTIVE_SYS | psflg::EXITING) == 0)
                .then_some(word | psflg::DIRTY_ACTIVE_SYS)
        });
    }

    /// Send a message directly to this process's own outer queue.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    pub fn send_self(&self, esdp: &ErtsSchedulerData<T>, msg: T::Message) -> Result<(), Error> {
        let pid = self.pid();
        self.send_self_node(esdp, plain_event_node(pid.into(), Payload::Message(msg)))
    }

    /// Send an already allocated message node to this process's own outer queue.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message), OTP-29.1.1.
    pub fn send_self_node(
        &self,
        esdp: &ErtsSchedulerData<T>,
        signal: OwnedSignal<Event<T::Message>>,
    ) -> Result<(), Error> {
        let pid = self.pid();
        self.set_maybe_self_sigs();
        self.input
            .push_routed_node(
                &esdp.run_queue.progress_domain,
                || signal_buffer_slot(pid.into()),
                signal,
            )
            .map_err(|_| Error::NoProcess)?;
        Ok(())
    }

    /// Insert `ERTS_SIG_Q_OP_FLUSH` into the process's outer queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3545-3547 (proc_queue_signal),
    // OTP-29.1.1. The NULL sender leaves MAYBE_SELF_SIGS alone and the enable flag is zero
    // because the receiver is already running.
    pub fn queue_self_flush(
        &self,
        esdp: &ErtsSchedulerData<T>,
        from: arinsal_term::Term,
        force_flush: bool,
        slot: Option<usize>,
    ) -> Result<(), Error> {
        let signal = plain_event_node(from, Payload::Signal(Signal::Flush));
        let state = if force_flush {
            self.input
                .push_after_flush_node(signal)
                .map_err(|_| Error::NoProcess)?
        } else {
            let slot = slot.unwrap_or_else(|| signal_buffer_slot(from));
            self.input
                .push_routed_node(&esdp.run_queue.progress_domain, || slot, signal)
                .map_err(|_| Error::NoProcess)?
        };
        let _ = self
            .run_state()
            .sys_schedule(Some(state), 0, psflg::FREE, None);
        Ok(())
    }

    /// Whether `ERTS_PXSFLG_MAYBE_SELF_SIGS` is set.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal), OTP-29.1.1.
    pub fn maybe_self_sigs(&self) -> bool {
        self.shared.maybe_self_sigs()
    }

    /// Clear `ERTS_PXSFLG_MAYBE_SELF_SIGS`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7114-7122, OTP-29.1.1.
    pub fn clear_maybe_self_sigs(&self) {
        self.shared.clear_maybe_self_sigs();
    }

    /// Whether `ERTS_PROC_HAS_INCOMING_SIGNALS` sees signals in either queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:396-400, OTP-29.1.1.
    pub fn has_incoming_signals(&self) -> bool {
        self.proc_state().load(Ordering::Acquire) & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0
    }

    /// Preserve the signal task's priority after that task makes the process exit.
    // Port of erts/emulator/beam/erl_process.c (exit_permanent_prio_elevation), OTP-29.1.1.
    pub fn exit_permanent_sys_task_priority(&self, priority: Priority) {
        self.exit_permanent_sys_task_prio(self.input.state().load(Ordering::Acquire), priority);
    }

    /// A task of priority `prio` joined the delayed GC queues: `ERTS_PSFLG_DELAYED_SYS` is set
    /// and the actual priority is elevated to the task's.
    // Port of erts/emulator/beam/erl_process.c:11780-11800 (save_gc_task, the state update at the
    // end), OTP-29.1.1.
    pub fn save_gc_task_state(&self, prio: Priority) {
        let prio = prio.index() as u32;
        let state = self.input.state();
        let mut a = state.load(Ordering::Relaxed);
        while a & psflg::DELAYED_SYS == 0 || prio < psflg::act_prio(a) {
            let mut n = a | psflg::DELAYED_SYS;
            if prio < psflg::act_prio(a) {
                n = (n & !psflg::ACT_PRIO_MASK) | (prio << psflg::ACT_PRIO_OFFSET);
            }
            match state.compare_exchange(a, n, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => break,
                Err(current) => a = current,
            }
        }
    }

    /// Move the delayed GC task queues in front of `p->sys_task_qs` and set
    /// `ERTS_PSFLG_ACTIVE_SYS | ERTS_PSFLG_SYS_TASKS`, clearing `ERTS_PSFLG_DELAYED_SYS`.
    // Port of erts/emulator/beam/erl_process.c:11843-11938 (erts_set_gc_state, "Move delayed gc
    // tasks into sys tasks queues"), OTP-29.1.1.
    pub fn move_delayed_gc_tasks(
        &self,
        delayed: ErtsProcSysTaskQs<<T::Message as SignalMessage>::SysTask>,
    ) {
        let mut slot = self.lock_status();
        match slot.as_mut() {
            None => *slot = Some(Box::new(delayed)),
            Some(queues) => queues.push_delayed_front(delayed),
        }
        let state = self.input.state();
        let mut a = state.load(Ordering::Relaxed);
        let mask = psflg::DELAYED_SYS | psflg::ACTIVE_SYS | psflg::SYS_TASKS;
        while let Err(current) = state.compare_exchange(
            a,
            (a & !mask) | (psflg::ACTIVE_SYS | psflg::SYS_TASKS),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            a = current;
        }
    }
}

impl<T: Task> RunCtx<'_, T> {
    /// See [`Process::receive`].
    pub fn receive(&mut self) -> Option<OwnedSignal<Event<T::Message>>> {
        self.proc.receive(self.esdp)
    }
    /// See [`Process::fetch_signals`].
    pub fn fetch_signals(
        &mut self,
        into: &mut SigCont<'_, Event<T::Message>>,
        msgq: &mut MessageQueueList<Event<T::Message>>,
        recv_traced: bool,
    ) {
        self.proc.fetch_signals(self.esdp, into, msgq, recv_traced);
    }
    /// See [`Process::clear_active_unless_queued`].
    pub fn clear_active_unless_queued(&self) -> bool {
        self.proc.clear_active_unless_queued()
    }
    /// See [`Process::set_sig_q`].
    pub fn set_sig_q(&self, unhandled: bool) {
        self.proc.set_sig_q(unhandled);
    }
    /// See [`Process::running_sys_to_running`].
    pub fn running_sys_to_running(&self) -> Result<u32, u32> {
        self.proc.running_sys_to_running()
    }
    /// See [`Process::set_dirty_active_sys`].
    pub fn set_dirty_active_sys(&self) {
        self.proc.set_dirty_active_sys();
    }
    /// Send an opaque envelope to another process.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message), OTP-29.1.1.
    pub fn send(&mut self, to: Pid, msg: T::Message) -> Result<(), Error> {
        erts_send_message(self.esdp, self.proc.pid(), to, msg)
    }
    /// The scheduler data of the thread running this slice (`c_p->scheduler_data`).
    pub fn scheduler_data(&self) -> &ErtsSchedulerData<T> {
        self.esdp
    }
    /// See [`Process::send_self`].
    pub fn send_self(&mut self, msg: T::Message) -> Result<(), Error> {
        self.proc.send_self(self.esdp, msg)
    }
    /// See [`Process::send_self_node`].
    pub fn send_self_node(&mut self, signal: OwnedSignal<Event<T::Message>>) -> Result<(), Error> {
        self.proc.send_self_node(self.esdp, signal)
    }
    /// See [`Process::queue_self_flush`].
    pub fn queue_self_flush(
        &mut self,
        from: arinsal_term::Term,
        force_flush: bool,
        slot: Option<usize>,
    ) -> Result<(), Error> {
        self.proc
            .queue_self_flush(self.esdp, from, force_flush, slot)
    }

    /// See [`Process::maybe_self_sigs`].
    pub fn maybe_self_sigs(&self) -> bool {
        self.proc.maybe_self_sigs()
    }

    /// See [`Process::clear_maybe_self_sigs`].
    pub fn clear_maybe_self_sigs(&self) {
        self.proc.clear_maybe_self_sigs()
    }

    /// See [`Process::has_incoming_signals`].
    pub fn has_incoming_signals(&self) -> bool {
        self.proc.has_incoming_signals()
    }

    /// See [`Process::exit_permanent_sys_task_priority`].
    pub fn exit_permanent_sys_task_priority(&self, priority: Priority) {
        self.proc.exit_permanent_sys_task_priority(priority);
    }
    /// See [`Process::save_gc_task_state`].
    pub fn save_gc_task_state(&self, prio: Priority) {
        self.proc.save_gc_task_state(prio);
    }
    /// See [`Process::move_delayed_gc_tasks`].
    pub fn move_delayed_gc_tasks(
        &self,
        delayed: ErtsProcSysTaskQs<<T::Message as SignalMessage>::SysTask>,
    ) {
        self.proc.move_delayed_gc_tasks(delayed);
    }
    /// `fetch_sys_task(c_p, state, &qmask, &prio)`: see [`ProcShared`]'s method of that name.
    pub fn fetch_sys_task(&self, state: u32, delayed_qmask: u8) -> FetchedSysTask<T::Message> {
        self.proc.fetch_sys_task(state, delayed_qmask)
    }
    /// `schedule_process_sys_task(rp, prio, st, &fail_state)` on process `to`, which may be the
    /// running process itself: the task is linked into `to`'s `sys_task_qs` under
    /// `ERTS_PROC_LOCK_STATUS` and the process is scheduled. `Err` returns the task with the
    /// `fail_state` bits it hit, [`psflg::FREE`] when there is no such process.
    pub fn schedule_process_sys_task(
        &mut self,
        to: Pid,
        prio: Priority,
        task: <T::Message as SignalMessage>::SysTask,
        fail_state: u32,
    ) -> Result<(), SysTaskRefused<<T::Message as SignalMessage>::SysTask>> {
        self.esdp.run_queue.erts_schedule_process_sys_task(
            to,
            prio,
            task,
            fail_state,
            self.esdp.local.as_deref(),
        )
    }
    /// `erts_ensure_dirty_proc_signals_handled(rp, state, prio, 0)` for `to` when it executes
    /// dirty, as `maybe_elevate_sig_handling_prio` does after `erts_sig_prio`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1300-1318 (maybe_elevate_sig_handling_prio),
    // OTP-29.1.1.
    pub fn ensure_dirty_signals_handled(&self, to: Pid, prio: Priority) {
        let inner = &self.esdp.run_queue;
        if let Some(process) = inner.table.lookup(to) {
            let state = process.input.state().load(Ordering::Relaxed);
            if Inner::<T>::need_dirty_sig_handling(state) {
                inner.notify_dirty_signal_handler(&process, Some(prio));
            }
        }
    }
    /// User priority of a live process.
    pub fn process_priority(&self, pid: Pid) -> Option<Priority> {
        erts_proc_priority(self.esdp, pid)
    }
    /// `erts_atomic32_read_acqb(&rp->state)` of the process `pid`, `None` when there is none
    /// (`erts_proc_lookup_raw`).
    pub fn process_state_of(&self, pid: Pid) -> Option<u32> {
        let inner = &self.esdp.run_queue;
        let read = |process: &ProcRef<T>| process.input.state().load(Ordering::Acquire);
        if self.esdp.local.is_some() || thr_progress::is_managed_thread_of(&inner.progress) {
            inner.table.with_live_managed(pid, read)
        } else {
            inner.table.with_live(pid, read)
        }
    }
    /// The dirty process signal handler of priority `prio` (`erts_dirty_process_signal_handler`,
    /// `_high`, `_max`), when they are set.
    pub fn dirty_signal_handler(&self, prio: Priority) -> Option<Pid> {
        let handlers = self.esdp.run_queue.dirty_signal_handlers.get()?;
        Some(match prio {
            Priority::Max => handlers.max,
            Priority::High => handlers.high,
            Priority::Normal | Priority::Low => handlers.normal,
        })
    }
    /// Send an ordered control signal.
    pub fn signal(
        &mut self,
        to: Pid,
        signal: Signal<T::Message>,
    ) -> Result<(), SignalSendError<T::Message>> {
        erts_proc_sig_send_signal(self.esdp, self.proc.pid(), to, signal)
    }
    /// Queue a control signal that is already its own queue node, as
    /// `erts_proc_sig_send_monitor` hands the `ErtsMonitor` itself to `proc_queue_signal`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor), OTP-29.1.1.
    pub fn signal_node(
        &mut self,
        to: Pid,
        node: OwnedSignal<Event<T::Message>>,
    ) -> Result<(), SignalSendError<T::Message>> {
        erts_proc_sig_send_signal_node(self.esdp, self.proc.pid(), to, node)
    }
    /// A BIF timer delivering `msg` to the calling process after `ms`; its reference key.
    pub fn start_timer(&mut self, ms: u64, msg: T::Message) -> Result<u64, Error> {
        erts_start_timer(self.esdp, self.proc.pid(), ms, msg)
    }
    /// Port of erl_process.c:2351 (`erts_schedule_thr_prgr_later_op`), OTP-29.1.1.
    pub fn erts_schedule_thr_prgr_later_op(
        &mut self,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: *mut ErtsThrPrgrLaterOp,
    ) {
        erts_schedule_thr_prgr_later_op(self.esdp, later_func, later_data, lop);
    }
    /// Port of erl_process.c:2361 (`erts_schedule_thr_prgr_later_cleanup_op`), OTP-29.1.1.
    pub fn erts_schedule_thr_prgr_later_cleanup_op(
        &mut self,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: *mut ErtsThrPrgrLaterOp,
        size: usize,
    ) {
        erts_schedule_thr_prgr_later_cleanup_op(self.esdp, later_func, later_data, lop, size);
    }
    /// Port of erts/emulator/beam/erl_bif_info.c:5079-5091, OTP-29.1.1.
    /// Pause other running tasks until the callback returns.
    pub fn block_thread_progress(&mut self, duration: Duration) {
        erts_thr_progress_block_for(self.esdp, duration)
    }
}

/// Run `f` with the process in `esdp->current_process`, or return `None` off a process.
///
/// The scheduler retains the uncounted pointer while the callback runs; this takes no process
/// reference and cannot extend the pointer's lifetime.
// Port of erts/emulator/beam/erl_process.h (erts_get_current_process) and
// erl_nif.c:180-205 (`execution_state`), OTP-29.1.1.
#[inline(always)]
pub fn erts_get_current_process<T: Task, R>(
    esdp: &ErtsSchedulerData<T>,
    f: impl FnOnce(&Process<T>) -> R,
) -> Option<R> {
    let process = (*esdp.current_process.borrow())?;
    Some(f(&process))
}

/// Take a reference to the process the scheduler is executing.
// Port of erts/emulator/beam/erl_process.h (erts_proc_inc_refc), OTP-29.1.1.
pub fn erts_current_proc_ref<T: Task>(esdp: &ErtsSchedulerData<T>) -> ProcRef<T> {
    esdp.current_process
        .borrow()
        .expect("a running BIF has a current process")
        .inc_refc()
}

#[inline]
pub fn erts_current_process_state<T: Task>() -> Option<u32> {
    erts_get_scheduler_data::<T, _>(|esdp| {
        erts_get_current_process(esdp, |process| process.proc_state().load(Ordering::Acquire))
    })
    .flatten()
}

/// The scheduler-data operations BIFs reach through `erts_proc_sched_data(c_p)`.
impl<T: Task> ErtsSchedulerData<T> {
    /// Scheduler-wide reductions committed before this process turn.
    pub fn total_reductions(&self) -> u64 {
        erts_get_total_reductions(self)
    }
    /// Read exact reductions while all other managed schedulers are paused at a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        erts_get_exact_total_reductions(self)
    }
    /// Read run-queue lengths with optional active scheduler counts.
    // Port of erts/emulator/beam/erl_process.c:9240-9300 (erts_run_queues_len), OTP-29.1.1.
    pub fn erts_run_queues_len(&self, include_active: bool, include_dirty_io: bool) -> Vec<u64> {
        self.run_queue
            .erts_run_queues_len(include_active, include_dirty_io)
    }
    /// Read cheap scheduler counters without taking a scheduler-local snapshot.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        self.run_queue.statistics_counters()
    }
    /// `erts_sched_stats` plus the running slice's `current` reductions
    /// (`erts_current_reductions`: used so far, not yet reported).
    pub fn scheduler_stats(&self, current: u32) -> SchedulerStats {
        let rq = &*self.run_queue;
        rq.scheduler_stats(u64::from(current))
    }
    /// `esdp->sched_wall_time.enabled` changed by `reply_sched_wall_time`.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time), OTP-29.1.1.
    pub fn set_wall_time_enabled(&self, enabled: bool) {
        if let SchedulerWallTimeData::Normal(state) = &self.sched_wall_time {
            let mut value = state.get();
            value.set_enabled(enabled);
            state.set(value);
        }
    }
    /// `esdp->sched_wall_time.enabled` read by `erts_sched_wall_time_request`.
    // Port of erts/emulator/beam/erl_process.c (erts_sched_wall_time_request), OTP-29.1.1.
    pub fn scheduler_wall_time_enabled(&self) -> bool {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => state.get().enabled,
            SchedulerWallTimeData::Dirty(_) => true,
        }
    }
    /// The one-based scheduler id stored in `ErtsSchedulerData.no`.
    pub fn scheduler_id(&self) -> Option<usize> {
        self.worker.map(|worker| worker + 1)
    }
    /// Snapshot the scheduler's own wall-time counters on its owning thread.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time), OTP-29.1.1.
    pub fn scheduler_wall_time_snapshot(&self) -> SchedulerWallTimeSnapshot {
        let snapshot = self.wall_time_snapshot();
        SchedulerWallTimeSnapshot {
            scheduler: u32::try_from(self.scheduler_id().expect("normal scheduler data"))
                .unwrap_or(u32::MAX),
            working_ns: snapshot.active_ns,
            total_ns: snapshot.total_ns,
        }
    }
    /// Snapshot dirty schedulers while handling the request on the requester's scheduler.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time and
    // read_dirty_sched_wall_time), OTP-29.1.1.
    pub fn dirty_scheduler_wall_time_snapshots(
        &self,
        include_dirty_io: bool,
    ) -> Vec<SchedulerWallTimeSnapshot> {
        self.run_queue
            .dirty_scheduler_wall_time_snapshots(include_dirty_io)
    }
    /// Update `sched_wall_time.working` at a scheduler work/idle transition.
    // Port of erts/emulator/beam/erl_process.c (sched_wall_time_change), OTP-29.1.1.
    pub fn sched_wall_time_change(&self, working: bool) {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => {
                let mut value = state.get();
                value.change_working(working);
                state.set(value);
            }
            SchedulerWallTimeData::Dirty(state) => {
                state.change_working(
                    u64::try_from(self.run_queue.started_at.elapsed().as_nanos())
                        .unwrap_or(u64::MAX),
                    working,
                );
            }
        }
    }
    fn wall_time_snapshot(&self) -> SchedulerAccountingSnapshot {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => state.get().snapshot(),
            SchedulerWallTimeData::Dirty(state) => state.snapshot(
                u64::try_from(self.run_queue.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX),
            ),
        }
    }
    /// Runs `op` with every other managed thread blocked (`erts_thr_progress_block`).
    // Port of erts/emulator/beam/erl_process.c (erts_sched_stat_modify), OTP-29.1.1.
    pub fn with_thread_progress_blocked(&self, op: impl FnOnce()) {
        erts_proc_sig_send_pending(self);
        let mut op = Some(op);
        erts_thr_progress_block_during(self, &mut || op.take().expect("operation runs once")());
    }
}

fn take_lost_monitors<M: SignalMessage>(
    events: &mut Vec<OwnedSignal<Event<M>>>,
) -> Vec<(arinsal_term::Term, Signal<M>)> {
    events
        .drain(..)
        .filter_map(|event| {
            let from = event.from();
            let event = event.into_value();
            match event.payload {
                Payload::Signal(Signal::Monitor { half }) => {
                    Some((from, Signal::MonitorDownHalf { half }))
                }
                Payload::Signal(Signal::MonitorOpaque { reference, .. }) => {
                    Some((from, Signal::MonitorNoproc(reference)))
                }
                _ => None,
            }
        })
        .collect()
}

pub(crate) fn bounce_pending_monitors<T: Task>(
    rq: &Inner<T>,
    local: Option<&Local<T>>,
    dead: Pid,
    lost: Vec<(arinsal_term::Term, Signal<T::Message>)>,
) {
    for (watcher, signal) in lost {
        // A non-pid watcher (am_system) has no process to tell, as in bounce_rejected_monitor.
        let Some(watcher) = Pid::from_term(watcher) else {
            continue;
        };
        let _ = queue_signal(
            rq,
            local,
            None,
            dead.into(),
            watcher,
            event_node(dead.into(), Payload::Signal(signal)),
            None,
        );
    }
}
/// `schedule_process(p, state, 0)` of a child whose creator released its main lock: set
/// `ERTS_PSFLG_ACTIVE` and add the entry the state change decides. No entry when a signal has
/// already queued the child, or a scheduler runs it (its schedule-out sees `ACTIVE`).
// Port of erts/emulator/beam/erl_process.c:7010 (schedule_process: change_proc_schedule_state
// with set_state_flags = ERTS_PSFLG_ACTIVE, then add2runq) as erl_create_process calls it
// (:13121), and :12525 (the child joins its parent's run queue), OTP-29.1.1.
pub(crate) fn erts_schedule_process<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    process: ProcPtr<T>,
) -> Result<(), Error> {
    // erl_process.c:12500-12531 (alloc_process(rq, bound, ...)): the child's run queue is the
    // one it is bound to, else its creator's (`esdp->run_queue`).
    if !process.proc_runq_is_bound() {
        let local = esdp.and_then(|esdp| esdp.local.as_deref());
        process.init_runq_proc(rq.creator_run_queue(local), false);
    }
    let change = rq.change_proc_schedule_state(&process, 0, psflg::ACTIVE, false);
    rq.add2runq(&process, change.enqueue, change.enq_prio());
    Ok(())
}

/// Publish the held monitor of this scheduler, if any.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_pending), OTP-29.1.1.
pub(crate) fn send_pending_signal<T: Task>(rq: &Inner<T>, local: Option<&Local<T>>) {
    if let Some((to, sig)) = with_pending_slot(local, |slot| slot.take()).flatten() {
        send_held_monitor(rq, local, to, sig);
    }
}

/// Publish the held monitor only when it is for `to`, so the signal to `to` goes after it.
/// `to` is the receiver's tagged id word (`receiver->common.id`).
#[inline(always)]
pub(crate) fn send_pending_signal_to<T: Task>(rq: &Inner<T>, local: Option<&Local<T>>, to: u64) {
    if let Some(sig) = with_pending_slot(local, |slot| slot.take_for(to)).flatten() {
        send_held_monitor(rq, local, Pid::from_pixdata(to >> 4), sig);
    }
}

/// Hold `sig` as the scheduler's pending monitor for `to`; the one it replaces goes out first.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1102-1125 (esdp->pending_signal), OTP-29.1.1.
pub(crate) fn hold_pending_signal<T: Task>(
    rq: &Inner<T>,
    local: Option<&Local<T>>,
    to: Pid,
    sig: OwnedSignal<Event<T::Message>>,
) {
    let previous = with_pending_slot(local, |slot| slot.replace(to, sig))
        .expect("a process monitor is held only on a normal scheduler");
    if let Some((previous_to, previous)) = previous {
        send_held_monitor(rq, local, previous_to, previous);
    }
}

/// Send a held process monitor now: `proc_queue_signal` of the monitor itself, from its
/// sender (`c_p->common.id`, the node's sender). The monitor BIF has already returned, so a
/// dead target must bounce DOWN (erl_proc_sig_queue.c:1131-1135 and
/// erts_proc_sig_send_pending, `erts_proc_sig_send_monitor_down(.., am_noproc)`).
pub(crate) fn send_held_monitor<T: Task>(
    rq: &Inner<T>,
    local: Option<&Local<T>>,
    to: Pid,
    sig: OwnedSignal<Event<T::Message>>,
) {
    let from = sig.from();
    if let Err(error) = queue_signal(rq, local, None, from, to, sig, None) {
        bounce_rejected_monitor(rq, to, from, error.event, local);
    }
}

fn bounce_rejected_monitor<T: Task>(
    rq: &Inner<T>,
    dead: Pid,
    watcher: arinsal_term::Term,
    event: Event<T::Message>,
    local: Option<&Local<T>>,
) {
    // A monitor sent as a non-pid (am_system: a NIF resource monitor) has no process to tell:
    // erts reports the failed erts_proc_sig_send_monitor to the sender synchronously.
    let Some(watcher) = Pid::from_term(watcher) else {
        return;
    };
    let Event { payload, .. } = event;
    let signal = match payload {
        Payload::Signal(Signal::Monitor { half }) => Signal::MonitorDownHalf { half },
        Payload::Signal(Signal::MonitorOpaque { reference, .. }) => {
            Signal::MonitorNoproc(reference)
        }
        _ => unreachable!("a pending monitor retains its monitor signal"),
    };
    let _ = queue_signal(
        rq,
        local,
        None,
        dead.into(),
        watcher,
        event_node(dead.into(), Payload::Signal(signal)),
        None,
    );
}

/// Run `handle` on the task of `process`, whose cell the caller has locked, with a
/// context acting as that process.
pub(crate) fn run_as_target<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    process: &Process<T>,
    cell: &mut TaskCell<T>,
    pid: Pid,
    handle: &mut TargetHandler<'_, T>,
) -> bool {
    debug_assert_eq!(pid, process.pid());
    // The handling scheduler's own esdp, as erts' erts_internal_dirty_process_handle_signals_1
    // runs the target's signals with `c_p` the target and `esdp` the caller's scheduler.
    let task = cell.task_mut();
    let mut ctx = RunCtx {
        proc: process,
        esdp,
    };
    handle(task, &mut ctx)
}

/// Port of erl_process.c:2351 (`erts_schedule_thr_prgr_later_op`) using this thread's `esdp`.
pub fn erts_schedule_thr_prgr_later_op_current<T: Task>(
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
) -> bool {
    erts_get_scheduler_data::<T, _>(|esdp| {
        erts_schedule_thr_prgr_later_op(esdp, later_func, later_data, lop);
    })
    .is_some()
}

/// Port of erl_process.c:2361 (`erts_schedule_thr_prgr_later_cleanup_op`) using this thread's `esdp`.
pub fn erts_schedule_thr_prgr_later_cleanup_op_current<T: Task>(
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
    size: usize,
) -> bool {
    erts_get_scheduler_data::<T, _>(|esdp| {
        erts_schedule_thr_prgr_later_cleanup_op(esdp, later_func, later_data, lop, size);
    })
    .is_some()
}

// Port of erts/emulator/beam/erl_process.c (enqueue_later_op), OTP-29.1.1.
fn enqueue_later_op(awdp: &ErtsAuxWorkData, args: thr_progress::raw::LaterOpArgs) {
    let ssi = awdp
        .ssi
        .as_ref()
        .expect("later ops run on managed schedulers");
    // Port of erl_process.c:2344 (`set_aux_work_flags_wakeup_nob` in `enqueue_later_op`):
    // a nested schedule from `lop->func` must poke if the later-op flag was unset. A poke
    // leaves ERTS_SSI_FLG_WAITING set: a scheduler inside scheduler_wait handles the aux work
    // and keeps waiting instead of returning to erts_schedule and try_steal_task.
    thr_progress::enqueue_later_op_args(
        awdp.later_mut(),
        &ssi.aux_work,
        || {
            if awdp.sched_id == 0 {
                ssi::erts_sched_poke(ssi, aux_poll_interrupt);
            } else {
                ssi::erts_sched_poke(ssi, sched_poll_interrupt);
            }
        },
        args,
    );
}

/// Queue sized reclamation from a registered runtime thread. Unmanaged threads forward
/// the operation to a normal scheduler through misc auxiliary work.
// Port of erts/emulator/beam/erl_process.c (erts_schedule_thr_prgr_later_cleanup_op)
// and erl_node_tables.c (schedule_delayed_delete), OTP-29.1.1.
pub fn erts_schedule_thr_prgr_later_cleanup_op_from_thread(
    func: fn(*mut ()),
    data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
    size: usize,
) {
    let mut args = Some(thr_progress::raw::LaterOpArgs {
        func,
        data,
        lop,
        size: Some(size),
    });
    sched_data_key::with_head(|esdp| {
        if esdp.sched_type == SchedulerType::Normal {
            enqueue_later_op(&esdp.aux_work_data, args.take().expect("later op args"));
        }
    });
    if let Some(args) = args {
        let (func, arg) = misc_aux_work::callback(move || {
            sched_data_key::with_head(|esdp| enqueue_later_op(&esdp.aux_work_data, args))
                .expect("later op runs on a normal scheduler");
        });
        erts_schedule_misc_aux_work(1, func, arg);
    }
}

fn enqueue_later_op_args<T: Task>(args: thr_progress::raw::LaterOpArgs, inner: Option<&Inner<T>>) {
    let mut args = Some(args);
    if erts_get_scheduler_data::<T, _>(|esdp| {
        if esdp.sched_type.is_dirty() || esdp.thr_progress_data.is_none() {
            false
        } else {
            enqueue_later_op(&esdp.aux_work_data, args.take().expect("later op args"));
            true
        }
    }) == Some(true)
    {
        return;
    }
    let Some(inner) = inner else {
        return;
    };
    let args = args.expect("later op args");
    inner.erts_schedule_misc_aux_work(1, move || {
        erts_get_scheduler_data::<T, _>(|esdp| {
            enqueue_later_op(&esdp.aux_work_data, args);
        });
    });
}

/// Schedule a callback for a later thread-progress point on this scheduler.
// Port of erts/emulator/beam/erl_process.c:2351 (`erts_schedule_thr_prgr_later_op`), OTP-29.1.1.
pub fn erts_schedule_thr_prgr_later_op<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut thr_progress::ErtsThrPrgrLaterOp,
) {
    // Port of erl_process.c:2351 and dirty/non-scheduler callers that first
    // `erts_schedule_misc_aux_work(1, ...)` (erl_node_tables.c, erl_proc_sig_queue.c).
    let args = thr_progress::raw::LaterOpArgs {
        func: later_func,
        data: later_data,
        lop,
        size: None,
    };
    enqueue_later_op_args(args, Some(&esdp.run_queue));
}

/// Schedule a sized cleanup callback for a later thread-progress point on this scheduler.
// Port of erts/emulator/beam/erl_process.c:2361 (`erts_schedule_thr_prgr_later_cleanup_op`), OTP-29.1.1.
pub fn erts_schedule_thr_prgr_later_cleanup_op<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut thr_progress::ErtsThrPrgrLaterOp,
    size: usize,
) {
    let args = thr_progress::raw::LaterOpArgs {
        func: later_func,
        data: later_data,
        lop,
        size: Some(size),
    };
    enqueue_later_op_args(args, Some(&esdp.run_queue));
}

/// `esdp->current_process` of a normal scheduler, whose main lock the slice holds, or `None`
/// off a process. A process that blocks thread progress first releases that lock: a managed
/// thread waiting for it (`wait_for_locks` sleeps without a thread-progress wait) has to get
/// it to reach the progress point the block waits for.
// Port of the erts callers of erts_thr_progress_block running a process:
// beam_bif_load.c:467,713,857, bif.c:5056,5072,5096,5150, dist.c:5016,7175,
// erl_bif_info.c:2957,4456,5085,5375, erl_process.c:12122, erl_bif_trace.c:1089,3578,3711
// (`erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN); erts_thr_progress_block();`), OTP-29.1.1.
fn current_main_holder<T: Task>(esdp: &ErtsSchedulerData<T>) -> Option<ProcPtr<T>> {
    esdp.worker?;
    *esdp.current_process.borrow()
}

/// `erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN)` of the main lock [`current_main_holder`]'s
/// slice holds without a guard.
fn unlock_current_main<T: Task>(c_p: Option<&ProcPtr<T>>) {
    if let Some(c_p) = c_p {
        c_p.cell
            .safelock_unlock(c_p.input.proc_lock(), process_lock::ERTS_PROC_LOCK_MAIN);
    }
}

/// `erts_proc_lock(c_p, ERTS_PROC_LOCK_MAIN)`: retake what [`unlock_current_main`] released.
fn relock_current_main<T: Task>(c_p: Option<&ProcPtr<T>>) {
    if let Some(c_p) = c_p {
        c_p.cell
            .safelock_relock(c_p.input.proc_lock(), process_lock::ERTS_PROC_LOCK_MAIN);
    }
}

/// Block thread progress for `duration` from this scheduler, the caller's main lock released
/// meanwhile.
// Port of erts/emulator/beam/erl_bif_info.c:5079-5091 (erts_debug:set_internal_state(block,
// Ms): unlock MAIN, erts_thr_progress_block, sleep, erts_thr_progress_unblock, lock MAIN),
// OTP-29.1.1.
pub fn erts_thr_progress_block_for<T: Task>(esdp: &ErtsSchedulerData<T>, duration: Duration) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref());
    thr_progress::block(&esdp.run_queue.progress);
    if !duration.is_zero() {
        thread::sleep(duration);
    }
    thr_progress::unblock(&esdp.run_queue.progress);
    relock_current_main(c_p.as_ref());
}

/// Run `op` with thread progress blocked and the caller's main lock held: released before
/// the block and retaken once every other managed thread is blocked.
// Port of erts/emulator/beam/beam_bif_load.c:465-469 (finish_loading: unlock MAIN,
// erts_thr_progress_block, lock MAIN) and :516 (erts_thr_progress_unblock), OTP-29.1.1.
pub(crate) fn erts_thr_progress_block_during<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    op: &mut dyn FnMut(),
) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref());
    thr_progress::block(&esdp.run_queue.progress);
    relock_current_main(c_p.as_ref());
    op();
    thr_progress::unblock(&esdp.run_queue.progress);
}
/// Return the user priority of a live process.
// Port of erts/emulator/beam/erl_process.c:9444 (`erts_get_process_priority`), OTP-29.1.1.
pub fn erts_proc_priority<T: Task>(esdp: &ErtsSchedulerData<T>, pid: Pid) -> Option<Priority> {
    let process = esdp.run_queue.table.lookup(pid)?;
    Some(process.user_priority())
}
/// Handle pending signals for a process running on a dirty scheduler.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
// (`erts_internal_dirty_process_handle_signals_1`), OTP-29.1.1: the task cell is the
// main process lock, taken with a try-lock.
pub fn erts_internal_dirty_process_handle_signals_1<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    pid: Pid,
    handle: &mut TargetHandler<'_, T>,
) -> DirtySignals {
    let inner = &*esdp.run_queue;
    let Some(process) = inner.table.lookup(pid) else {
        return DirtySignals::NoProc;
    };
    let state = |process: &Process<T>| {
        if process.run_state().load(Ordering::SeqCst) == EXITED {
            Some(DirtySignals::NoProc)
        } else if !Inner::in_dirty_state(process) {
            Some(DirtySignals::Normal)
        } else {
            None
        }
    };
    if let Some(result) = state(&process) {
        return result;
    }
    // `state & (ERTS_PSFLG_SIG_Q | ERTS_PSFLG_NMSG_SIG_IN_Q | ERTS_PSFLG_MSG_SIG_IN_Q)`.
    if process.input.state().load(Ordering::Acquire) & (psflg::SIG_Q | psflg::SIG_IN_Q) == 0
        && !process.input.has_pending()
    {
        return DirtySignals::Idle;
    }
    let mut cell = match process.try_lock_main() {
        Some(cell) => cell,
        None => return state(&process).unwrap_or(DirtySignals::More),
    };
    if let Some(result) = state(&process) {
        return result;
    }
    let handled = run_as_target(esdp, &process, &mut cell, pid, handle);
    if handled {
        DirtySignals::Handled
    } else {
        DirtySignals::More
    }
}
/// Schedule work on every eligible normal scheduler at its next scheduling point.
// Port of erts/emulator/beam/erl_process.c:1948 (`erts_schedule_multi_misc_aux_work`), OTP-29.1.1.
pub fn erts_schedule_multi_misc_aux_work<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    work: impl Fn(usize) + Send + Sync + 'static,
) {
    esdp.run_queue
        .erts_schedule_multi_misc_aux_work(Arc::new(work));
}

/// Run `work` on the selected scheduler tids at their next scheduling point.
// Port of erts/emulator/beam/erl_process.c:1948 (`erts_schedule_multi_misc_aux_work`), OTP-29.1.1.
pub fn erts_schedule_multi_misc_aux_work_tids<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    ignore_self: bool,
    min_tid: usize,
    max_tid: usize,
    work: impl Fn() + Send + Sync + 'static,
) {
    esdp.run_queue.erts_schedule_multi_misc_aux_work_tids(
        ignore_self,
        min_tid,
        max_tid,
        Arc::new(work),
    );
}

/// Begin VM halt and run the callbacks as ports are reaped and shutdown completes.
// Port of erts/emulator/beam/erl_init.c (`erts_halt`), OTP-29.1.1.
pub fn erts_halt<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    code: i32,
    timeout: Option<(u64, TimerCallback)>,
    start: impl FnOnce() + Send + 'static,
    reap: impl Fn(HaltProgress) + Send + Sync + 'static,
    complete: impl FnOnce(i32) + Send + 'static,
) -> bool {
    esdp.run_queue.begin_halt(
        code,
        timeout,
        HaltActions {
            start: Box::new(start),
            reap: Arc::new(reap),
            complete: Box::new(complete),
        },
    )
}

/// Apply an msacc action on every managed thread and reply to `requester_pid` from each one.
///
/// Returns `None` for a double enable or double disable, as `THE_NON_VALUE`.
// Port of erts/emulator/beam/erl_msacc.c:342 (`erts_msacc_request`), OTP-29.1.1.
pub fn erts_msacc_request<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    requester_pid: Pid,
    action: MsAccAction,
    make_reply: impl Fn() -> T::Message + Send + Sync + 'static,
) -> Option<usize> {
    // Port of erl_msacc.c:356-361: double enable/disable uses the requester's TSD,
    // not `erts_msacc_enabled`.
    let msacc = crate::msacc::erts_msacc_tsd();
    match action {
        MsAccAction::Enable if msacc => return None,
        MsAccAction::Disable if !msacc => return None,
        _ => {}
    }
    let self_tid = esdp.aux_work_data.sched_id;
    let inner = Arc::clone(&esdp.run_queue);
    let managed_threads = ssi::aligned_sched_sleep_info().len();
    let make_reply = Arc::new(make_reply);
    // `erts_schedule_multi_misc_aux_work(1, 0, erts_no_aux_work_threads-1, reply_msacc, …)`.
    for tid in 0..managed_threads {
        if tid == self_tid {
            continue;
        }
        let inner = Arc::clone(&inner);
        let schedule_inner = Arc::clone(&inner);
        let make_reply = Arc::clone(&make_reply);
        schedule_inner.erts_schedule_misc_aux_work(tid, move || {
            crate::msacc::erts_msacc_apply_current_managed(action);
            let _ = inner.erts_queue_message(
                requester_pid,
                event_node(requester_pid.into(), Payload::Message(make_reply())),
                None,
            );
        });
    }
    crate::msacc::erts_msacc_request_unmanaged(action);
    // `reply_msacc` on the requesting scheduler (the ignore_self tid).
    crate::msacc::erts_msacc_apply_current_managed(action);
    let _ = erts_send_message(esdp, requester_pid, requester_pid, make_reply());
    match action {
        MsAccAction::Enable => crate::msacc::erts_msacc_set_enabled(true),
        MsAccAction::Disable => crate::msacc::erts_msacc_set_enabled(false),
        MsAccAction::Reset => {}
    }
    Some(managed_threads)
}

/// Gather counters and send one reply from each managed and unmanaged thread.
// Port of erts/emulator/beam/erl_msacc.c:329 (`erts_msacc_request`, ERTS_MSACC_GATHER), OTP-29.1.1.
pub fn erts_msacc_gather<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    requester_pid: Pid,
    make_reply: impl Fn(MsAccSnapshot) -> T::Message + Send + Sync + 'static,
) -> usize {
    let self_tid = esdp.aux_work_data.sched_id;
    let inner = Arc::clone(&esdp.run_queue);
    let make_reply = Arc::new(make_reply);
    let managed_threads = ssi::aligned_sched_sleep_info().len();
    for tid in 0..managed_threads {
        if tid == self_tid {
            continue;
        }
        let inner = Arc::clone(&inner);
        let schedule_inner = Arc::clone(&inner);
        let make_reply = Arc::clone(&make_reply);
        schedule_inner.erts_schedule_misc_aux_work(tid, move || {
            let snapshot = crate::msacc::erts_msacc_gather_current_managed();
            let _ = inner.erts_queue_message(
                requester_pid,
                event_node(requester_pid.into(), Payload::Message(make_reply(snapshot))),
                None,
            );
        });
    }
    let unmanaged = crate::msacc::erts_msacc_gather_unmanaged();
    let thread_count = managed_threads + unmanaged.len();
    for snapshot in unmanaged {
        let _ = erts_send_message(esdp, requester_pid, requester_pid, make_reply(snapshot));
    }
    let _ = erts_send_message(
        esdp,
        requester_pid,
        requester_pid,
        make_reply(crate::msacc::erts_msacc_gather_current_managed()),
    );
    thread_count
}

/// Cancel the exiting process's BIF timers by destroying its intrusive tree in place.
// Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer, erts_cancel_bif_timers),
// and erl_process.c (erts_continue_exit_process: `ERTS_CONTINUE_EXIT_TIMERS`), OTP-29.1.1.
pub fn erts_cancel_bif_timers<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    pid: Pid,
    reds: &mut isize,
    yield_state: &mut Option<BifTimerYieldState>,
) -> bool {
    const BTM_CANCEL_REDS: isize = 80;
    let rq = &*esdp.run_queue;
    rq.destroy_paused_bif_timers(pid);
    let mut cursor = yield_state
        .as_ref()
        .map_or_else(BifTimerYieldCursor::default, BifTimerYieldState::cursor);
    let result = rq.table.with_live(pid, |process| {
        let mut btm = process.lock_btm();
        btm.tree
            .foreach_destroy_yielding(&mut cursor, *reds, |mut node, _reds| {
                let (timer, sid, canceled) = node.as_mut().exit_cancel();
                if canceled {
                    // The process tree's reference goes with the timer to its owner's cleanup.
                    if esdp.worker == Some(sid - 1) {
                        let service = esdp
                            .timer_wheel
                            .as_ref()
                            .expect("the current scheduler owns a timer service");
                        with_scheduler_timer_service(service, |wheel| {
                            wheel.cleanup_canceled(timer)
                        });
                    } else {
                        rq.queue_canceled_timer(esdp, sid, timer);
                    }
                } else if node.as_ref().release_timer_btm_reference() {
                    // The wheel already let the timer go (it timed out, or it left the wheel
                    // after a cancel): `tw_timer_dec_refc` / `hl_timer_dec_refc` reaching zero
                    // on this scheduler schedules the destroy on this scheduler.
                    node.destroy_released_timer(
                        erts_schedule_thr_prgr_later_cleanup_op_current::<T>,
                    );
                }
                BTM_CANCEL_REDS
            })
    });
    let Some(reds_left) = result else {
        return true;
    };
    *reds = reds_left;
    if reds_left > 0 {
        yield_state.take();
        true
    } else {
        if let Some(state) = yield_state {
            state.set_cursor(cursor);
        } else {
            *yield_state = Some(BifTimerYieldState::new(cursor));
        }
        false
    }
}

/// Release a spawned child's main lock and schedule it on the calling scheduler's run queue
/// (erl_create_process: `erts_proc_unlock(p, locks)`, then `schedule_process`).
// Port of erts/emulator/beam/erl_process.c:13006-13121 (erl_create_process), OTP-29.1.1.
pub fn erts_schedule_spawned<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    spawned: SpawnedProcess<T::Message>,
) -> Result<(), Error> {
    let rq = &*esdp.run_queue;
    let process = spawned.unlock::<T>().ok_or(Error::NoProcess)?;
    erts_schedule_process(rq, Some(esdp), process)
}
/// `ErtsSchedSignalNotify`: what a fetch that lost a race with a sender-buffer insert asks
/// `sched_sig_notify` to do for process `pid`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1312-1316 (ErtsSchedSignalNotify), OTP-29.1.1.
struct ErtsSchedSignalNotify {
    pid: Pid,
    msig: bool,
    nmsig: bool,
}

/// The tail of `erts_proc_sig_fetch__`: when the fetch set an in-queue bit again on a process
/// missing the matching active flag, schedule `sched_sig_notify` as misc aux work, since the
/// locks the fetcher holds are unknown there. `pid` is read only then.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1494-1508 (erts_proc_sig_fetch__), OTP-29.1.1.
#[inline(always)]
fn erts_schedule_sched_sig_notify<T: Task>(pid: impl FnOnce() -> Pid, notify: mailbox::SigNotify) {
    if !notify.any() {
        return;
    }
    // `esdp && esdp->type == ERTS_SCHED_NORMAL ? (int) esdp->no : 1`.
    let tid = match sched_data_key::erts_get_scheduler_id() {
        0 => 1,
        no => no,
    };
    misc_aux_work::erts_schedule_misc_aux_work(
        tid,
        sched_sig_notify::<T>,
        misc_aux_work::boxed_arg(ErtsSchedSignalNotify {
            pid: pid(),
            msig: notify.msig,
            nmsig: notify.nmsig,
        }),
    );
}

/// `sched_sig_notify`: notify the process unless the flags it was asked about are handled or
/// another thread set the active flag meanwhile.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1528-1564 (sched_sig_notify), OTP-29.1.1.
fn sched_sig_notify<T: Task>(arg: misc_aux_work::Argument) {
    let ssnp = misc_aux_work::take_boxed_arg::<ErtsSchedSignalNotify>(arg);
    sched_data_key::erts_get_scheduler_data::<T, _>(|esdp| {
        erts_proc_lookup_raw(esdp, ssnp.pid, |proc| {
            let state = proc.process.input.state().load(Ordering::Acquire);
            let mut nmsig = ssnp.nmsig;
            let mut msig = ssnp.msig;
            if nmsig
                && (state & (psflg::SIG_Q | psflg::NMSG_SIG_IN_Q) == 0
                    || state & psflg::ACTIVE_SYS != 0)
            {
                // Either already handled or someone else set the active-sys flag.
                nmsig = false;
            }
            if msig && state & psflg::ACTIVE != 0 {
                // Someone else set the active flag.
                msig = false;
            }
            if msig || nmsig {
                // `erts_proc_notify_new_message(proc, 0)` or `erts_proc_notify_new_sig(proc,
                // state, msig ? ERTS_PSFLG_ACTIVE : 0)`.
                esdp.run_queue
                    .wake_after_publish(proc.process, Some(state), (nmsig, msig));
            }
        })
    });
}

/// The `Process *` that `erts_proc_lookup_raw` returns: no reference count is taken, so it
/// is valid only inside the lookup (the managed thread passes no progress point meanwhile).
pub struct RawProc<'a, T: Task> {
    process: &'a ProcRef<T>,
}

/// `erts_proc_lookup_raw(pid)` by a thread with scheduler data `esdp`, and `f` on the found
/// process. `None`: no process with that id (`do_send` returns 0).
// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: a normal
// scheduler is a managed thread; a dirty one delays thread progress for the lookup.
pub fn erts_proc_lookup_raw<T: Task, R>(
    esdp: &ErtsSchedulerData<T>,
    to: Pid,
    f: impl FnOnce(&RawProc<'_, T>) -> R,
) -> Option<R> {
    let inner = &*esdp.run_queue;
    let found = |process: &ProcRef<T>| f(&RawProc { process });
    if thr_progress::is_managed_thread_of(&inner.progress) {
        inner.table.with_live_managed(to, found)
    } else {
        inner.table.with_live(to, found)
    }
}

/// `erts_try_alloc_message_on_heap` on the receiver `rp` the lookup found: `prepare` builds the
/// message on its heap under its main lock, and the same call queues it and wakes the receiver.
// Port of erts/emulator/beam/erl_message.c (erts_send_message ->
// erts_try_alloc_message_on_heap under the receiver's main lock, then
// erts_queue_proc_message), OTP-29.1.1: the scheduler data is the sender's
// `c_p->scheduler_data`, so no thread-local read is made here.
pub fn erts_try_alloc_message_on_heap<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    rp: &RawProc<'_, T>,
    from: Pid,
    prepare: impl FnOnce(&mut T) -> Option<T::Message>,
) -> OnHeapSend {
    let process = rp.process;
    if receiver_off_heap_msgq(process) {
        return OnHeapSend::OffHeapMsgq;
    }
    let Some(mut cell) = process.try_lock_main() else {
        return OnHeapSend::Unavailable;
    };
    if receiver_volatile_heap(process) {
        return OnHeapSend::Unavailable;
    }
    let Some(message) = prepare(cell.task_mut()) else {
        return OnHeapSend::Declined;
    };
    let node = plain_event_node(from.into(), Payload::Message(message));
    // erts_queue_proc_message under the receiver's main lock; a receiver that exited
    // meanwhile drops the message (queue_messages on an EXITING receiver).
    let _ = esdp
        .run_queue
        .erts_queue_proc_message(process, node, esdp.local.as_deref());
    OnHeapSend::Queued
}

/// `erts_queue_proc_message` of a message node the sender allocated, on the receiver `rp` the
/// lookup found. `Err(NoProcess)`: the receiver exited meanwhile.
// Port of erts/emulator/beam/erl_message.c (erts_send_message -> erts_queue_proc_message),
// OTP-29.1.1.
pub fn erts_queue_message<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    rp: &RawProc<'_, T>,
    signal: OwnedSignal<Event<T::Message>>,
) -> Result<(), Error> {
    esdp.run_queue
        .erts_queue_proc_message(rp.process, signal, esdp.local.as_deref())
}

/// Queue a system message on a process already retained by the auxiliary request.
// Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
pub fn erts_queue_system_message<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    process: &ProcRef<T>,
    message: T::Message,
) -> Result<(), Error> {
    esdp.run_queue.erts_queue_proc_message(
        process,
        event_node(
            arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM),
            Payload::Message(message),
        ),
        esdp.local.as_deref(),
    )
}
/// `erts_send_message` of `msg` from `from` to `to` by a thread with scheduler data `esdp`.
// Port of erts/emulator/beam/erl_message.c (erts_send_message -> erts_queue_proc_message),
// OTP-29.1.1.
pub fn erts_send_message<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    from: impl Into<arinsal_term::Term>,
    to: Pid,
    msg: T::Message,
) -> Result<(), Error> {
    esdp.run_queue.erts_queue_message(
        to,
        event_node(from.into(), Payload::Message(msg)),
        esdp.local.as_deref(),
    )
}

/// Queue a control signal node from `from` to `to` through this scheduler.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (`proc_queue_signal`), OTP-29.1.1.
pub fn erts_proc_sig_send_signal_node<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    from: Pid,
    to: Pid,
    node: OwnedSignal<Event<T::Message>>,
) -> Result<(), SignalSendError<T::Message>> {
    let ordered_from = node.from();
    proc_queue_signal(
        &esdp.run_queue,
        Some(esdp),
        Some(from),
        ordered_from,
        to,
        node,
    )
    .map_err(SignalSendError::from_delivery)
}

/// Allocate and queue a control signal from `from` to `to` through this scheduler.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (`erts_proc_sig_send_*`), OTP-29.1.1.
pub fn erts_proc_sig_send_signal<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    from: Pid,
    to: Pid,
    signal: Signal<T::Message>,
) -> Result<(), SignalSendError<T::Message>> {
    let node = event_node(from.into(), Payload::Signal(signal));
    erts_proc_sig_send_signal_node(esdp, from, to, node)
}

pub(crate) fn proc_queue_signal<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    sender: Option<Pid>,
    from: arinsal_term::Term,
    to: Pid,
    signal: OwnedSignal<Event<T::Message>>,
) -> Result<(), DeliveryError<T::Message>> {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal:
    // `ASSERT(ERTS_SIG_IS_NON_MSG(sig))`), OTP-29.1.1: messages go through
    // erts_queue_proc_message.
    debug_assert!(mailbox::non_message_signal(&signal));
    let local = esdp.and_then(|esdp| esdp.local.as_deref());
    let tag = signal.tag();
    let monitor = sigtag::op(tag) == sigtag::OP_MONITOR && sigtag::ty(tag) == sigtag::TYPE_MON_PROC;
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal: `op ==
    // ERTS_SIG_Q_OP_MONITOR && type == ERTS_MON_TYPE_PROC` on a scheduler), OTP-29.1.1: the
    // monitor is held in `esdp->pending_signal`, as its original half.
    if monitor && local.is_some() {
        debug_assert_eq!(
            signal.from(),
            from,
            "a held monitor is sent from its node's sender"
        );
        hold_pending_signal(rq, local, to, signal);
        return Ok(());
    }
    // Erts sends the held monitor first when the next signal goes to its target
    // (erl_proc_sig_queue.c:1141-1150); a signal to another target leaves it held.
    let pending = with_pending_slot(local, |slot| slot.take_for(to.word())).flatten();
    queue_signal(rq, local, sender, from, to, signal, pending)
}

/// `proc_queue_signal` from `first_last_done:` on: the receiver lookup, the buffer-or-queue
/// enqueue of `pending` (a held monitor for `to`, which goes in front) and `signal`, then
/// `erts_proc_notify_new_sig` with the state the enqueue returned. A receiver that is gone
/// answers the held monitor with `noproc` and hands `signal` back.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal, from `rp =
// erts_proc_lookup_raw(pid)` / `first_last_done`), OTP-29.1.1.
fn queue_signal<T: Task>(
    rq: &Inner<T>,
    local: Option<&Local<T>>,
    sender: Option<Pid>,
    from: arinsal_term::Term,
    to: Pid,
    signal: OwnedSignal<Event<T::Message>>,
    pending: Option<OwnedSignal<Event<T::Message>>>,
) -> Result<(), DeliveryError<T::Message>> {
    // A normal scheduler (`local`) is a managed thread of thread progress; only another
    // thread is probed (erts_proc_lookup_raw vs erts_proc_lookup_raw_inc_refc).
    let managed = local.is_some() || thr_progress::is_managed_thread_of(&rq.progress);
    let mut signal = Some(signal);
    let mut pending = pending;
    let deliver = |process: &ProcRef<T>| -> Result<(), DeliveryError<T::Message>> {
        let signal = signal.take().expect("signal is delivered once");
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:1190-1192: `sender == rp`.
        if sender.map_or(from == arinsal_term::Term::from(to), |sender| sender == to) {
            process.set_maybe_self_sigs();
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal: `first..last`):
        // the signal held for this receiver goes in front of the new one, one enqueue for both.
        let (first, last) = match pending.take() {
            Some(held) => (held, Some(signal)),
            None => (signal, None),
        };
        let (first_kind, last_kind) = (
            signal_kind(&first),
            last.as_ref().map_or((false, false), signal_kind),
        );
        let kind = (first_kind.0 || last_kind.0, first_kind.1 || last_kind.1);
        // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal:
        // erts_proc_sig_queue_try_enqueue_to_buffer, else erts_proc_sig_queue_lock +
        // enqueue_signals, then erts_proc_notify_new_sig with the state the enqueue returned),
        // OTP-29.1.1: every signal schedules a receiver that is not active, links, monitors,
        // demonitors and aliases included, so a waiting target handles them as they arrive
        // instead of in one burst at its end.
        match process.input.push_routed_chain(
            &rq.progress_domain,
            || signal_buffer_slot(from),
            first,
            last,
        ) {
            Ok(state) => {
                rq.wake_after_publish(process, Some(state), kind);
                Ok(())
            }
            // A receiver that turned FREE after the lookup rejects the run and the sender sees
            // it gone (erl_proc_sig_queue.c:1221-1226, proc_queue_signal: `res = 0`); the held
            // monitor is answered with `noproc` (erts_proc_sig_send_monitor_down).
            Err((first, None)) => Err(DeliveryError::from_node(Error::NoProcess, first)),
            Err((first, Some(last))) => {
                let lost = take_lost_monitors(&mut vec![first]);
                bounce_pending_monitors(rq, local, to, lost);
                Err(DeliveryError::from_node(Error::NoProcess, last))
            }
        }
    };
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: no
    // reference count is taken on a managed thread's receiver.
    let delivered = if managed {
        rq.table.with_live_managed(to, deliver)
    } else {
        rq.table.with_live(to, deliver)
    };
    match delivered {
        Some(result) => result,
        None => {
            if let Some(held) = pending.take() {
                send_held_monitor(rq, local, to, held);
            }
            Err(DeliveryError::from_node(
                Error::NoProcess,
                signal.expect("a missing target does not consume the signal"),
            ))
        }
    }
}
/// Send the signal this scheduler holds in `esdp->pending_signal`
/// (`erts_proc_sig_send_pending`, erl_proc_sig_queue.c).
pub fn erts_proc_sig_send_pending<T: Task>(esdp: &ErtsSchedulerData<T>) {
    let rq = &*esdp.run_queue;
    send_pending_signal(rq, esdp.local.as_deref());
}
/// `erts_get_total_reductions` (erl_process.c).
pub fn erts_get_total_reductions<T: Task>(esdp: &ErtsSchedulerData<T>) -> u64 {
    esdp.run_queue.statistics_counters().1
}
/// Read the exact total reduction count after synchronizing other schedulers.
// Port of erts/emulator/beam/erl_process.c (`erts_get_exact_total_reductions`), OTP-29.1.1.
pub fn erts_get_exact_total_reductions<T: Task>(esdp: &ErtsSchedulerData<T>) -> u64 {
    esdp.run_queue.exact_total_reductions()
}
/// The scheduler statistics `statistics/1` reads (erl_process.c).
pub fn erts_sched_stats<T: Task>(esdp: &ErtsSchedulerData<T>) -> SchedulerStats {
    let rq = &*esdp.run_queue;
    rq.scheduler_stats(0)
}
/// `erts_sched_wall_time_change` (erl_process.c, sched_wall_time).
pub fn erts_sched_wall_time_change<T: Task>(esdp: &ErtsSchedulerData<T>, enabled: bool) {
    esdp.sched_wall_time_change(enabled);
}
pub(crate) fn erts_ptab_delete_element<T: Task>(esdp: &ErtsSchedulerData<T>, pid: Pid) {
    // Port of erts/emulator/beam/erl_process.c:14448-14456
    // (`erts_ptab_delete_element` while this process is still current), OTP-29.1.1.
    // One delete: the free-id ring hands the slot to the next spawn, and a second
    // delete of the same pix would destroy that process.
    esdp.run_queue.table.remove(pid);
}
/// A BIF timer from this scheduler to `pid` after `ms`; its reference key.
pub(crate) fn setup_bif_timer_self<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    pid: Pid,
    ms: u64,
    msg: T::Message,
) -> Result<u64, Error> {
    let rq = &*esdp.run_queue;
    let pos = rq.relative_bif_timeout(esdp.local.as_deref(), ms);
    let rcvr = pid.to_term().ok_or(Error::NoProcess)?;
    let refn = rq.btm_refn(esdp);
    rq.setup_bif_timer(esdp, rcvr, pos, msg, refn)
        .then_some(refn)
        .ok_or(Error::NoProcess)
}

/// Parse a BIF timer timeout into its position, wheel/tree and short-timer selection.
// Port of erts/emulator/beam/erl_hl_timer.c (`parse_timeout_pos`), OTP-29.1.1.
pub fn erts_parse_bif_timer_timeout<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    time: i64,
    absolute: bool,
) -> Option<TimeoutPos> {
    const START_MS: i64 = erl_time_sup::MONOTONIC_TIME_START_EXTERNAL / 1_000_000;
    const END_MS: i64 = erl_time_sup::MONOTONIC_TIME_END_EXTERNAL / 1_000_000;
    let now = esdp.run_queue.timer_monotonic_time(esdp.local.as_deref());
    let (deadline, delay, short_time) = if absolute {
        if !(START_MS..=END_MS).contains(&time) {
            return None;
        }
        let deadline = (time - START_MS) as u64;
        let tmo = deadline as i64 - (now / 1_000_000) as i64;
        (
            deadline,
            tmo.max(0) as u64,
            tmo < timer::BIF_TIMER_SHORT_TIME,
        )
    } else {
        let delay = u64::try_from(time).ok()?;
        let deadline = now.div_ceil(1_000_000) + delay;
        if deadline > (END_MS - START_MS) as u64 {
            return None;
        }
        (deadline, delay, delay < timer::BIF_TIMER_SHORT_TIME as u64)
    };
    Some(TimeoutPos {
        pos: deadline,
        hlt: delay >= twheel::TIMER_WHEEL_MSEC as u64,
        short_time,
    })
}

/// Schedule a message timer at a previously parsed timeout position.
// Port of erts/emulator/beam/erl_hl_timer.c (`setup_bif_timer`), OTP-29.1.1.
pub fn erts_schedule_timer<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    rcvr: arinsal_term::Term,
    timeout_pos: TimeoutPos,
    message: T::Message,
    refn: u64,
) {
    esdp.run_queue
        .setup_bif_timer(esdp, rcvr, timeout_pos, message, refn);
}

/// `access_btm` of the timer `refn` in this scheduler's `btm_tree`.
// Port of erts/emulator/beam/erl_hl_timer.c (`access_sched_local_btm`), OTP-29.1.1.
pub fn erts_access_sched_local_btm<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    refn: u64,
    cancel: bool,
) -> Option<u64> {
    esdp.run_queue.access_sched_local_btm(esdp, refn, cancel)
}

/// Start a timer delivering to the calling process.
// Port of erts/emulator/beam/erl_hl_timer.c (`setup_bif_timer`), OTP-29.1.1.
pub fn erts_start_timer<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    sender_pid: Pid,
    ms: u64,
    message: T::Message,
) -> Result<u64, Error> {
    erts_proc_sig_send_pending(esdp);
    setup_bif_timer_self(esdp, sender_pid, ms, message)
}

/// Scheduler facade. Dropping it stops and joins worker threads.
pub struct Scheduler<T: Task> {
    inner: Arc<Inner<T>>,
    /// `erts_aligned_scheduler_data` as `erts_init_scheduling` (erl_process.c) builds it: one
    /// entry per normal scheduler, handed to its thread by [`Scheduler::erts_start_schedulers`].
    sched_data: Mutex<Option<Vec<LocalInit>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// A table-list invocation that reconciles removals between 1000-slot scan chunks.
pub struct PtabListSnapshot<T: Task> {
    scheduler: Arc<Scheduler<T>>,
    marker: Option<usize>,
    invocation_interval: u64,
    count: usize,
    active: bool,
}

impl<T: Task> PtabListSnapshot<T> {
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    /// Read one table chunk directly into the caller's identifier buffer.
    pub fn scan_chunk_with(&self, first: u32, limit: u32, mut append_pid: impl FnMut(Pid)) -> u64 {
        self.scheduler.inner.table.scan_ptab_list_chunk(
            first,
            limit,
            self.invocation_interval,
            &mut append_pid,
        )
    }

    /// Number of elements present when this listing began.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Inspect the shared deletion list and advance this invocation marker.
    // Port of erts/emulator/beam/erl_ptab.c:1070 (ptab_list_bif_engine), OTP-29.1.1.
    pub fn inspect_deleted_with(
        &mut self,
        chunk_intervals: &[u64],
        max_reds: u32,
        append_pid: impl FnMut(Pid),
    ) -> (u32, bool) {
        let Some(marker) = self.marker else {
            self.active = false;
            return (0, true);
        };
        let result = self.scheduler.inner.table.inspect_ptab_list_deleted(
            marker,
            self.invocation_interval,
            chunk_intervals,
            max_reds,
            append_pid,
        );
        self.active = !result.1;
        result
    }

    /// Interval at which this listing began.
    // Port of erts/emulator/beam/erl_ptab.c:746 (erts_ptab_list), OTP-29.1.1.
    pub fn invocation_interval(&self) -> u64 {
        self.invocation_interval
    }
}

impl<T: Task> Drop for PtabListSnapshot<T> {
    fn drop(&mut self) {
        if self.active
            && let Some(marker) = self.marker
        {
            self.scheduler.inner.table.cancel_ptab_list(marker);
        }
    }
}

/// A point-in-time snapshot of scheduler work and execution counters.
#[derive(Clone, Debug)]
pub struct SchedulerStats {
    /// Runnable processes assigned to each worker.
    pub run_queue_lengths: Vec<u64>,
    /// Runnable or currently running processes assigned to each worker.
    pub active_tasks: Vec<u64>,
    /// Number of task dispatches since scheduler creation.
    pub context_switches: u64,
    /// The schedulers' `esdp->reductions` since scheduler creation: each slice's `reds`
    /// (erl_process.c:9739) and the port task reductions (erl_port_task.c:1917).
    pub reductions: u64,
    /// Workers currently executing a task.
    pub active_schedulers: u64,
    /// Nanoseconds since scheduler creation.
    pub elapsed_ns: u64,
    /// Processes waiting in the dirty CPU and dirty I/O run queues.
    pub dirty_run_queue_lengths: [u64; 2],
}

impl<T: Task> Scheduler<T> {
    /// `erts_start_timer_callback(tmo, callback, arg)`: `callback(arg)` runs on a scheduler
    /// thread once `ms` milliseconds have passed. Any thread may call it: a normal scheduler
    /// creates the timer on its own wheel, every other thread (dirty scheduler, aux or test
    /// thread) asks scheduler 1 to create it.
    // Port of erts/emulator/beam/erl_hl_timer.c:2718 (erts_start_timer_callback), OTP-29.1.1.
    pub fn erts_start_timer_callback(&self, ms: u64, callback: TimerCallback, arg: usize) {
        self.inner.erts_start_timer_callback(ms, callback, arg);
    }

    pub(crate) fn schedule_later_op_args(&self, args: thr_progress::raw::LaterOpArgs) {
        enqueue_later_op_args(args, Some(&self.inner));
    }

    /// Builds the run queues, the per-scheduler data and the dirty pools without starting a
    /// thread: processes spawned before [`Scheduler::erts_start_schedulers`] wait in the run
    /// queues, as erl_start creates the first process and the system processes before any
    /// scheduler thread exists.
    ///
    /// Port of erts/emulator/beam/erl_process.c:6090 (erts_init_scheduling) and :6380-6395
    /// (scheduler online counts), OTP-29.1.1: the requested count is installed before threads
    /// start, while current online begins at the scheduler total and each suspended scheduler
    /// updates it.
    pub fn erts_init_scheduling(config: Config, dirty_cpu_online: usize) -> Self {
        arinsal_term::set_reader_groups(config.workers);
        // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_init sizes the instances from
        // erts_no_schedulers), OTP-29.1.1. A launcher that already configured the allocators
        // (with `+Mdai`) or an earlier runtime in this process keeps its counts.
        let _ = arinsal_alloc::typed::configure(config.workers.max(1), 0);
        // Port of erts/emulator/beam/erl_process.c:6218-6223: `erts_no_aux_work_threads =
        // no_schedulers + 1 + erts_no_dirty_alloc_instances`.
        let no_schedulers = config.workers.max(1);
        let dirty = arinsal_alloc::typed::dirty_alloc_instances();
        ERTS_NO_AUX_WORK_THREADS.store((no_schedulers + 1 + dirty) as u64, Ordering::Relaxed);
        // Port of erts/emulator/beam/erl_process.c:5800 (erts_pre_init_process:
        // aux_work_timeout_early_init(max_no_aux_work_threads)), OTP-29.1.1.
        aux_work_tmo::aux_work_timeout_early_init(no_schedulers + 1 + dirty);
        // Port of erts/emulator/beam/erl_process.c:761 (erts_init_process ->
        // erts_init_proc_lock(ncpu)), OTP-29.1.1: `ncpu` is the configured cpu count.
        let ncpu = std::thread::available_parallelism().ok().map(usize::from);
        process_lock::flags::erts_init_proc_lock(ncpu, no_schedulers);
        // Port of erts/emulator/beam/erl_cpu_topology.c:1705-1708 (erts_init_cpu_topology:
        // `max_main_threads = erts_get_cpu_configured(cpuinfo)`, at most `no_schedulers`),
        // OTP-29.1.1.
        MAX_MAIN_THREADS.store(
            ncpu.map_or(no_schedulers, |ncpu| ncpu.min(no_schedulers)),
            Ordering::Relaxed,
        );
        Self::build(config, RealClock(monotonic_base()), dirty_cpu_online)
    }

    fn build(mut config: Config, clock: RealClock, dirty_cpu_online: usize) -> Self {
        assert!(config.max_processes > 0 && config.max_processes <= PID_LIMIT);
        assert!(config.reductions > 0);
        config.workers = config.workers.max(1);
        let dirty_cpu = config.dirty_cpu_schedulers.max(1);
        let dirty_io = config.dirty_io_schedulers.max(1);
        assert!((1..=dirty_cpu).contains(&dirty_cpu_online));
        let workers = config.workers;
        // Per-scheduler sleep info storage; its event is prepared by the scheduler thread in
        // erts/emulator/beam/erl_process.c:sched_thread_func, OTP-29.1.1.
        let dirty_allocators = arinsal_alloc::typed::dirty_alloc_instances();
        let sleep_info = ssi::init_sched_sleep_info(workers, dirty_allocators);
        let ssi = &sleep_info[1..=workers];
        let _ = arinsal_alloc::set_owner_notifier(
            erts_alloc_notify_delayed_dealloc::<T>,
            erts_alloc_ensure_handle_delayed_dealloc_call,
        );
        let _ = arinsal_alloc::set_aux_work_timeout_fn(erts_set_aux_work_timeout::<T>);
        let progress = thr_progress::init(
            workers,
            sleep_info.len() + config.additional_managed_threads,
            dirty_cpu + dirty_io + config.additional_unmanaged_threads,
        );
        thr_queue::erts_thr_q_init(workers);
        timer::erts_hl_timer_init::<T>(workers);
        misc_aux_work::init(misc_aux_work::ErtsMiscAuxWorkQueues::new(
            sleep_info.to_vec(),
        ));
        let balance = Arc::new(balance::Balance::new(
            workers,
            workers,
            config.compact_load,
            config.forced_wakeup_interval.is_some_and(|ms| ms > 0),
            Arc::clone(&progress),
        ));
        let now = clock.now_ms();
        let scheduler_data = (0..workers)
            .map(|_| AtomicPtr::new(std::ptr::null_mut()))
            .collect();
        let mut locals = Vec::new();
        for worker_id in 0..workers {
            locals.push(LocalInit {
                worker_id,
                check_time_reds: 0,
                last_monotonic_ms: now,
                profile_active: false,
            });
        }
        let inner = Arc::new(Inner {
            aux_work_tmo_timer: timer::AuxWorkTmoTimer::new(),
            table: ProcessTable::new(config.max_processes, Arc::clone(&progress)),
            config,
            run_queues: Arc::clone(&balance.rqs),
            scheduler_data,
            clock,
            cpu_bind_targets: RwLock::new(vec![None; workers]),
            cpu_bind_actual: RwLock::new(vec![None; workers]),
            stopped: AtomicBool::new(false),
            stop_suspended: (Mutex::new(0), Condvar::new()),
            halt_started: AtomicBool::new(false),
            halt_requested: AtomicBool::new(false),
            active_schedulers: AtomicUsize::new(0),
            worker_stats: (0..workers)
                .map(|_| WorkerCounters {
                    context_switches: AtomicU64::new(0),
                    scheduler_reductions: AtomicU64::new(0),
                    reductions: AtomicU64::new(0),
                })
                .collect(),
            aux_thread_awd: (0..=dirty_allocators)
                .map(|_| AtomicPtr::new(std::ptr::null_mut()))
                .collect(),
            debug_wait_completed_count: AtomicU32::new(0),
            debug_wait_completed_flags: AtomicU32::new(0),
            ssi,
            online_schedulers: AtomicUsize::new(workers),
            next_queue: AtomicUsize::new(0),
            scheduling_blocked: AtomicBool::new(false),
            multi_scheduling_blocked: AtomicBool::new(false),
            scheduler_suspend: Mutex::new(SchedulerSuspend::new(
                workers,
                dirty_cpu,
                dirty_cpu_online,
                dirty_io,
            )),
            started_at: Instant::now(),
            waiting_schedulers: AtomicUsize::new(0),
            progress_domain: Progress(Arc::clone(&progress)),
            progress,
            dirty: [
                DirtyPool::new(dirty_cpu, dirty_cpu_online),
                DirtyPool::new(dirty_io, dirty_io),
            ],
            // erl_process.c:7459 (`schdlr_sspnd.last_msb_dirty_type = ERTS_SCHED_DIRTY_IO`).
            last_msb_dirty_type: AtomicU8::new(SchedulerType::DirtyIo as u8),
            dirty_signal_handlers: OnceLock::new(),
            balance,
        });
        Self {
            inner,
            sched_data: Mutex::new(Some(locals)),
            threads: Mutex::new(Vec::new()),
        }
    }

    /// Starts the normal scheduler threads with the data [`Scheduler::erts_init_scheduling`]
    /// built, then the dirty CPU and dirty I/O schedulers and the run queue supervisor. A
    /// second call does nothing.
    // Port of erts/emulator/beam/erl_process.c:8909 (erts_start_schedulers), OTP-29.1.1.
    pub fn erts_start_schedulers(&self) {
        let Some(locals) = self
            .sched_data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        let inner = &self.inner;
        let dirty_cpu = inner.dirty[0].threads.len();
        let dirty_io = inner.dirty[1].threads.len();
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        // Port of erts/emulator/beam/erl_process.c:8909 (erts_start_schedulers), OTP-29.1.1,
        // in its order: the run-queue supervisor, the normal schedulers, the dirty CPU and
        // dirty I/O schedulers.
        //
        // The run-queue supervisor exists only when `+sfwi` (`erts_runq_supervision_interval`)
        // is non-zero; erl_process.c gives it a 16 kilo word stack.
        if let Some(interval) = inner.config.forced_wakeup_interval.filter(|&ms| ms > 0) {
            let inner = inner.clone();
            threads.push(
                arinsal_alloc::ethr::ethr_thr_create(
                    Some("erts_runq_sup".to_owned()),
                    Some(16),
                    move || runq_supervisor(inner, interval),
                )
                .expect("spawn run queue supervisor thread"),
            );
        }
        for (id, local) in locals.into_iter().enumerate() {
            let inner = inner.clone();
            // `opts.suggested_stack_size = erts_sched_thread_suggested_stack_size`.
            let stack_size = inner.config.sched_thread_stack_sizes[0];
            threads.push(
                arinsal_alloc::ethr::ethr_thr_create(
                    Some(format!("erts_sched_{}", id + 1)),
                    Some(stack_size),
                    move || worker_loop(inner, id, local.into_local()),
                )
                .expect("spawn scheduler thread"),
            );
        }
        for (kind, count) in [(DirtyKind::Cpu, dirty_cpu), (DirtyKind::Io, dirty_io)] {
            for index in 0..count {
                let inner = inner.clone();
                let (name, stack_size) = match kind {
                    DirtyKind::Cpu => (
                        format!("erts_dcpus_{}", index + 1),
                        inner.config.sched_thread_stack_sizes[1],
                    ),
                    DirtyKind::Io => (
                        format!("erts_dios_{}", index + 1),
                        inner.config.sched_thread_stack_sizes[2],
                    ),
                };
                threads.push(
                    arinsal_alloc::ethr::ethr_thr_create(Some(name), Some(stack_size), move || {
                        dirty_scheduler_loop(inner, kind, index)
                    })
                    .expect("spawn dirty scheduler thread"),
                );
            }
        }
        let workers = inner.config.workers;
        for tid in std::iter::once(0).chain(workers + 1..ssi::aligned_sched_sleep_info().len()) {
            let inner = Arc::clone(inner);
            let id = if tid == 0 { 1 } else { tid + 1 - workers };
            threads.push(
                arinsal_alloc::ethr::ethr_thr_create(
                    Some(format!("erts_aux_{id}")),
                    Some(inner.config.sched_thread_stack_sizes[0]),
                    move || aux_thread_loop(inner, tid, id),
                )
                .expect("spawn aux thread"),
            );
        }
    }

    /// Run `f` on the process-local exit words of `pid`.
    ///
    /// The words live on the scheduler process, not behind the task cell, so a running
    /// process and another process can publish them without taking each other's cell lock.
    pub fn with_proc_flags<R>(&self, pid: Pid, f: impl FnOnce(&AtomicU32) -> R) -> Option<R> {
        // Port of erts/emulator/beam/erl_process_lock.h:1135 (erts_proc_lookup_raw),
        // OTP-29.1.1: the slot load does not increment the process refcount.
        self.inner
            .table
            .with_live(pid, |process| f(&process.exit_flags))
    }
    /// Run `f` on the state word (`p->state`, [`psflg`]) of `pid`.
    // Port of erts/emulator/beam/erl_process_lock.h:1135 (erts_proc_lookup_raw) followed by a
    // read or cmpxchg of `rp->state`, OTP-29.1.1.
    pub fn with_proc_state<R>(&self, pid: Pid, f: impl FnOnce(&AtomicU32) -> R) -> Option<R> {
        self.inner
            .table
            .with_live(pid, |process| f(process.input.state()))
    }
    /// Whether signals wait in the outer signal queue of `pid`. `None` when the process is not
    /// alive. A light caller reads its own state only while this is false.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1547 (pending signal probe), OTP-29.1.1.
    pub fn input_has_pending(&self, pid: Pid) -> Option<bool> {
        self.inner
            .table
            .with_live(pid, |process| process.input.has_pending())
    }
    /// Whether `pid` is alive with no exit started and no signals queued: the state word has none of
    /// `ERTS_PSFLG_EXITING | SIG_Q | MSG_SIG_IN_Q | NMSG_SIG_IN_Q`. `None` when the process is gone.
    // Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_1: the state test before BIF_TRAP1),
    // OTP-29.1.1.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw: the thread-progress delay
    // only on an unmanaged thread, erts_thr_progress_is_managed_thread), OTP-29.1.1.
    pub fn is_quiet(&self, pid: Pid) -> Option<bool> {
        let check = |process: &ProcRef<T>| {
            process.input.state().load(Ordering::Acquire)
                & (psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
                == 0
        };
        if thr_progress::is_managed_thread_of(&self.inner.progress) {
            self.inner.table.with_live_managed(pid, check)
        } else {
            self.inner.table.with_live(pid, check)
        }
    }
    /// [`Scheduler::is_quiet`] of a managed caller, by the tagged pid word
    /// (`erts_proc_lookup_raw(pid)` followed by the state test of `is_process_alive_1`).
    pub fn is_quiet_word(&self, word: u64) -> Option<bool> {
        self.inner.table.with_live_managed_word(word, |process| {
            process.input.state().load(Ordering::Acquire)
                & (psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
                == 0
        })
    }
    /// Run `op` between `erts_thr_progress_block` and `erts_thr_progress_unblock`. On a
    /// normal scheduler running a process (a BIF that reaches the scheduler through its
    /// handle) the process's main lock is released before the block and retaken after it,
    /// as every erts caller in a process does ([`current_main_holder`]).
    // Port of erts/emulator/beam/erl_thr_progress.c:1386,1441 and erl_bif_info.c:4454-4460
    // (unlock MAIN, erts_thr_progress_block, lock MAIN), OTP-29.1.1.
    pub fn with_thread_progress_blocked(&self, op: impl FnOnce()) {
        let c_p = sched_data_key::erts_get_scheduler_data::<T, _>(current_main_holder).flatten();
        unlock_current_main(c_p.as_ref());
        thr_progress::block(&self.inner.progress);
        relock_current_main(c_p.as_ref());
        op();
        thr_progress::unblock(&self.inner.progress);
    }
    /// Port of erl_process.c:2351 (`erts_schedule_thr_prgr_later_op`), OTP-29.1.1.
    /// A dirty scheduler or unmanaged thread forwards with `erts_schedule_misc_aux_work(1, ...)`.
    pub fn erts_schedule_thr_prgr_later_op(
        &self,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: *mut ErtsThrPrgrLaterOp,
    ) {
        enqueue_later_op_args(
            thr_progress::raw::LaterOpArgs {
                func: later_func,
                data: later_data,
                lop,
                size: None,
            },
            Some(&self.inner),
        );
    }
    /// Port of erl_process.c:2361 (`erts_schedule_thr_prgr_later_cleanup_op`), OTP-29.1.1.
    pub fn erts_schedule_thr_prgr_later_cleanup_op(
        &self,
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: *mut ErtsThrPrgrLaterOp,
        size: usize,
    ) {
        enqueue_later_op_args(
            thr_progress::raw::LaterOpArgs {
                func: later_func,
                data: later_data,
                lop,
                size: Some(size),
            },
            Some(&self.inner),
        );
    }
    /// The thread progress domain of this scheduler, for tables whose elements are freed after
    /// thread progress ([`ProgressSlot`]).
    pub fn progress(&self) -> Progress {
        Progress(Arc::clone(&self.inner.table.progress))
    }
    /// Spawn a normal-priority task.
    pub fn spawn(&self, task: T) -> Result<Pid, Error> {
        self.spawn_priority(task, Priority::Normal)
    }
    /// Insert a child at `priority` with its main lock held by the caller, who schedules it
    /// with [`RunCtx::schedule_spawned`] or [`Self::schedule_spawned`].
    pub fn spawn_unscheduled_handle(
        &self,
        task: T,
        priority: Priority,
    ) -> Result<SpawnedProcess<T::Message>, Error> {
        let (process, main_lock) =
            self.inner
                .table
                .insert(&self.inner.progress_domain, task, priority, None, 0)?;
        Ok(SpawnedProcess::new(process, main_lock))
    }
    /// Insert a child built by `make` and set up in place by `init` before it is published,
    /// on the one-based scheduler `scheduler_id` when given; the caller schedules it with
    /// [`RunCtx::schedule_spawned`].
    ///
    /// Port of erts/emulator/beam/erl_process.c (erl_create_process: alloc_process, then the
    /// fields initialized in place), OTP-29.1.1.
    #[inline(always)]
    pub fn spawn_unscheduled_init<E>(
        &self,
        make: impl FnOnce() -> T,
        init: impl FnOnce(Pid, &mut T) -> Result<(), E>,
        priority: Priority,
        scheduler_id: Option<usize>,
    ) -> Result<SpawnedProcess<T::Message>, SpawnInitError<E>> {
        self.spawn_unscheduled_try_init(|| Ok(make()), init, priority, scheduler_id)
    }

    /// Like [`Self::spawn_unscheduled_init`], but lets task construction fail after the process
    /// slot is allocated and before it becomes visible in the process table.
    #[inline(always)]
    pub fn spawn_unscheduled_try_init<E>(
        &self,
        make: impl FnOnce() -> Result<T, E>,
        init: impl FnOnce(Pid, &mut T) -> Result<(), E>,
        priority: Priority,
        scheduler_id: Option<usize>,
    ) -> Result<SpawnedProcess<T::Message>, SpawnInitError<E>> {
        let bound = match scheduler_id {
            Some(id) => {
                let worker = id
                    .checked_sub(1)
                    .filter(|worker| *worker < self.inner.config.workers)
                    .ok_or(SpawnInitError::Table(Error::Capacity))?;
                Some(worker)
            }
            None => None,
        };
        let (process, main_lock) = self.inner.table.insert_try_init(
            &self.inner.progress_domain,
            make,
            init,
            priority,
            bound,
            0,
        )?;
        Ok(SpawnedProcess::new(process, main_lock))
    }

    /// Like [`Self::spawn_unscheduled_try_init`], but separates fallible preparation from the
    /// infallible task constructor so the task is written directly into its allocated cell.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process/alloc_process), OTP-29.1.1.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)] // The ErlSpawnOpts fields erl_create_process reads.
    pub fn spawn_unscheduled_try_prepare_init<P, E>(
        &self,
        prepare: impl FnOnce() -> Result<P, E>,
        build: impl FnOnce(P, &mut std::mem::MaybeUninit<T>) -> &mut T,
        init: impl FnOnce(Pid, &mut T) -> Result<(), E>,
        priority: Priority,
        scheduler_id: Option<usize>,
        alloc_ix: Option<usize>,
        static_flags: u8,
    ) -> Result<SpawnedProcess<T::Message>, SpawnInitError<E>> {
        let bound = match scheduler_id {
            Some(id) => {
                let worker = id
                    .checked_sub(1)
                    .filter(|worker| *worker < self.inner.config.workers)
                    .ok_or(SpawnInitError::Table(Error::Capacity))?;
                Some(worker)
            }
            None => None,
        };
        let (process, main_lock) = self.inner.table.insert_try_prepare_init(
            &self.inner.progress_domain,
            prepare,
            build,
            init,
            priority,
            bound,
            alloc_ix,
            static_flags,
        )?;
        Ok(SpawnedProcess::new(process, main_lock))
    }
    /// [`Self::spawn_unscheduled_handle`] bound to the one-based scheduler `scheduler_id`.
    pub fn spawn_unscheduled_on_handle(
        &self,
        task: T,
        scheduler_id: usize,
        priority: Priority,
    ) -> Result<SpawnedProcess<T::Message>, Error> {
        let worker = scheduler_id.checked_sub(1).ok_or(Error::Capacity)?;
        if worker >= self.inner.config.workers {
            return Err(Error::Capacity);
        }
        let (process, main_lock) = self.inner.table.insert(
            &self.inner.progress_domain,
            task,
            priority,
            Some(worker),
            0,
        )?;
        Ok(SpawnedProcess::new(process, main_lock))
    }
    /// Release the main lock of a child returned by `spawn_unscheduled_*` and schedule it, from
    /// a thread that is not a normal scheduler (erl_create_process's `schedule_process`).
    // Port of erts/emulator/beam/erl_process.c:13006-13121 (erl_create_process), OTP-29.1.1.
    pub fn schedule_spawned(&self, spawned: SpawnedProcess<T::Message>) -> Result<(), Error> {
        // A thread that is not a managed scheduler passes no progress point of its own: the
        // reference taken before the unlock keeps the child alive if it exits at once.
        let counted = spawned
            .process
            .downcast::<T>()
            .ok_or(Error::NoProcess)?
            .inc_refc();
        spawned.unlock::<T>().ok_or(Error::NoProcess)?;
        erts_schedule_process(&self.inner, None, ProcPtr::of(&counted))
    }
    /// Spawn onto one run queue without binding the process to that scheduler.
    ///
    /// Boot system processes are created on the boot scheduler's run queue. A
    /// non-scheduler thread would otherwise spread them, which wakes schedulers
    /// that are still in their initial `scheduler_wait`.
    ///
    /// `static_flags` is the new process' `p->static_flags` (erl_create_process).
    pub fn spawn_priority_on(
        &self,
        task: T,
        priority: Priority,
        worker: usize,
        static_flags: u8,
    ) -> Result<Pid, Error> {
        if worker >= self.inner.ssi.len() {
            return Err(Error::Capacity);
        }
        let (process, main_lock) = self.inner.table.insert(
            &self.inner.progress_domain,
            task,
            priority,
            None,
            static_flags,
        )?;
        let pid = process.pid();
        // erl_create_process: `erts_proc_unlock(p, locks)`, then schedule_process with the
        // entry on run queue `worker`.
        drop(process.resume_main(main_lock));
        let change = self
            .inner
            .change_proc_schedule_state(&process, 0, psflg::ACTIVE, false);
        if change.enqueue.is_some() {
            process.init_runq_proc(worker, false);
            self.inner
                .add2runq(&process, change.enqueue, change.enq_prio());
        }
        Ok(pid)
    }
    /// Spawn a task at a chosen scheduler priority.
    pub fn spawn_priority(&self, task: T, priority: Priority) -> Result<Pid, Error> {
        let spawned = self.spawn_unscheduled_handle(task, priority)?;
        let pid = spawned.pid;
        self.schedule_spawned(spawned)?;
        Ok(pid)
    }
    /// Queue a message from one logical sender.
    pub fn send(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        msg: T::Message,
    ) -> Result<(), Error> {
        self.inner
            .erts_queue_message(to, event_node(from.into(), Payload::Message(msg)), None)
    }
    /// [`Self::send`] of a message node the sender allocated.
    pub fn send_node(&self, to: Pid, signal: OwnedSignal<Event<T::Message>>) -> Result<(), Error> {
        self.inner.erts_queue_message(to, signal, None)
    }

    /// Queue an external message. The ordering term is valid only during the enqueue.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn erts_queue_dist_message(
        &self,
        to: Pid,
        from: arinsal_term::Term,
        message: OwnedSignal<Event<T::Message>>,
    ) {
        let enqueue = |process: &ProcRef<T>| {
            if let Some((state, later_op)) =
                process
                    .input
                    .push_dist_message(&self.inner.progress_domain, from, message)
            {
                self.inner
                    .wake_after_publish(process, Some(state), (false, true));
                if let Some(later_op) = later_op {
                    self.schedule_later_op_args(later_op);
                }
            }
        };
        if thr_progress::is_managed_thread_of(&self.inner.progress) {
            self.inner.table.with_live_managed(to, enqueue);
        } else {
            self.inner.table.with_live(to, enqueue);
        }
    }
    /// Queue an ordered block of messages from one logical sender and notify the receiver
    /// after the block is published.
    ///
    /// Port of erts/emulator/beam/erl_port_task.c (`erts_port_task_execute` runs port
    /// tasks to a scheduling boundary) and erl_proc_sig_queue.h
    /// (`erts_proc_notify_new_message`), OTP-29.1.1.
    pub fn send_block(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        messages: Vec<T::Message>,
    ) -> Result<(), Error> {
        if messages.is_empty() {
            return Ok(());
        }
        let from = from.into();
        self.send_node_block(
            to,
            messages
                .into_iter()
                .map(|message| plain_event_node(from, Payload::Message(message)))
                .collect(),
        )
    }
    /// [`Self::send_block`] of message nodes the sender allocated.
    pub fn send_node_block(
        &self,
        to: Pid,
        mut events: Vec<OwnedSignal<Event<T::Message>>>,
    ) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        send_pending_signal_to(&self.inner, None, to.word());
        let process = self.inner.table.lookup(to).ok_or(Error::NoProcess)?;
        self.inner.erts_queue_proc_messages(&process, &mut events)
    }
    /// Queue a signal in the same ordered stream.
    pub fn signal(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        signal: Signal<T::Message>,
    ) -> Result<(), SignalSendError<T::Message>> {
        let from = from.into();
        proc_queue_signal(
            &self.inner,
            None,
            None,
            from,
            to,
            event_node(from, Payload::Signal(signal)),
        )
        .map_err(SignalSendError::from_delivery)
    }
    /// Queue a signal as `proc_queue_signal(NULL, from, to, sig, 0, op)`: there is no sender
    /// process, so `ERTS_PXSFLG_MAYBE_SELF_SIGS` is not set (`from` is a port), and
    /// `erts_internal_hash(from)` selects the outer-queue buffer slot.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1830-1836 (send_gen_exit_signal:
    // `order_by = sender ? sender->id : from`) and :1190-1203 (proc_queue_signal: MAYBE_SELF_SIGS
    // only when `sender == rp`; buffer slot `erts_internal_hash(from)`), OTP-29.1.1.
    pub fn signal_null_sender(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        signal: Signal<T::Message>,
    ) -> Result<(), SignalSendError<T::Message>> {
        let from = from.into();
        proc_queue_signal(
            &self.inner,
            None,
            None,
            from,
            to,
            T::Message::signal_node(from, signal),
        )
        .map_err(SignalSendError::from_delivery)
    }
    /// User priority of a live process.
    pub fn process_priority(&self, pid: Pid) -> Option<Priority> {
        self.inner
            .table
            .with_live(pid, |process| process.user_priority())
    }
    /// Send an ordered signal from a process running on this thread, without a turn context.
    /// The erts BIF path (`erts_proc_sig_send_*` from `c_p`) holds a process monitor on the
    /// scheduler, so this shares the turn's delivery rules and needs no `RunCtx`.
    pub fn signal_ordered(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        signal: Signal<T::Message>,
    ) -> Result<(), SignalSendError<T::Message>> {
        let from = from.into();
        // proc_queue_signal: `is_normal_sched = esdp && esdp->type == ERTS_SCHED_NORMAL`.
        let is_normal_sched = self.inner.current_worker().is_some();
        // Port of erts_proc_sig_send_* in erl_proc_sig_queue.c, OTP-29.1.1:
        // construct the concrete signal node, then queue it directly.
        // proc_queue_signal (erl_proc_sig_queue.c:1101, `is_normal_sched`): a BIF on a normal
        // scheduler holds a process monitor as the scheduler's pending signal; the node itself
        // is held, as erts holds the `ErtsMonitor`.
        let monitor = matches!(&signal, Signal::Monitor { .. }) && is_normal_sched;
        let node = T::Message::signal_node(from, signal);
        if monitor {
            hold_pending_signal(&self.inner, None, to, node);
            return Ok(());
        }
        proc_queue_signal(&self.inner, None, None, from, to, node)
            .map_err(SignalSendError::from_delivery)
    }
    /// Queue a signal using `from` to select the sender's buffer.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal), OTP-29.1.1.
    pub fn signal_ordered_node(
        &self,
        from: arinsal_term::Term,
        to: Pid,
        node: OwnedSignal<Event<T::Message>>,
    ) -> Result<(), SignalSendError<T::Message>> {
        proc_queue_signal(&self.inner, None, None, from, to, node)
            .map_err(SignalSendError::from_delivery)
    }
    /// Run one copy of `work` on every scheduler at its next scheduling point.
    pub fn erts_schedule_multi_misc_aux_work(&self, work: impl Fn(usize) + Send + Sync + 'static) {
        self.inner.erts_schedule_multi_misc_aux_work(Arc::new(work));
    }
    /// Port of erts/emulator/beam/erl_process.c:1948 (`erts_schedule_multi_misc_aux_work`),
    /// OTP-29.1.1.
    pub fn erts_schedule_multi_misc_aux_work_tids(
        &self,
        ignore_self: bool,
        min_tid: usize,
        max_tid: usize,
        work: impl Fn() + Send + Sync + 'static,
    ) {
        self.inner.erts_schedule_multi_misc_aux_work_tids(
            ignore_self,
            min_tid,
            max_tid,
            Arc::new(work),
        );
    }
    /// Run `work` on aux work tid `sched_id` at its next auxiliary work point: `0` is the
    /// standard aux thread and `1..=N` are normal schedulers.
    // Port of erts/emulator/beam/erl_process.c:1940-1945, OTP-29.1.1.
    pub fn erts_schedule_misc_aux_work(
        &self,
        sched_id: usize,
        work: impl FnOnce() + Send + 'static,
    ) {
        self.inner.erts_schedule_misc_aux_work(sched_id, work);
    }
    /// Queue a one-shot operation on the current run queue, or run queue 0 outside a scheduler.
    ///
    /// Port of erts/emulator/beam/erl_process.c (erts_schedule_misc_op), OTP-29.1.1.
    pub fn erts_schedule_misc_op(&self, callback: fn(usize), arg: usize) {
        self.inner.erts_schedule_misc_op(callback, arg);
    }
    /// Put a port with scheduled tasks on its run queue (`prt->run_queue`), or the run
    /// queue the migration paths send it to, and notify that run queue's scheduler.
    pub fn enqueue_port(&self, port: Arc<dyn RunPort>) {
        self.inner.enqueue_port(port);
    }
    /// The run queue of a port created on the calling thread: the calling normal
    /// scheduler's run queue, else run queue 0.
    ///
    /// Port of erts/emulator/beam/io.c:352-359 (create_port), OTP-29.1.1.
    pub fn current_run_queue(&self) -> usize {
        self.inner.current_worker().unwrap_or(0)
    }
    /// Wake a task that is waiting without a mailbox event.
    pub fn wake(&self, pid: Pid) -> bool {
        self.inner.wake_waiting(pid)
    }
    /// Register the dirty signal handler processes for normal (and low), high and max
    /// priority processes. `message` builds the notification naming a process in a dirty
    /// state with signals to handle. Returns `false` when handlers are already set.
    ///
    /// Port of erts/emulator/beam/erl_init.c:2570-2597 (dirty signal handler startup),
    /// OTP-29.1.1.
    pub fn set_dirty_signal_handlers(
        &self,
        normal: Pid,
        high: Pid,
        max: Pid,
        message: impl Fn(Pid) -> Option<T::Message> + Send + Sync + 'static,
    ) -> bool {
        self.inner
            .dirty_signal_handlers
            .set(DirtySignalHandlers {
                normal,
                high,
                max,
                message: Box::new(message),
            })
            .is_ok()
    }
    /// Whether the task is currently executing on a dirty scheduler.
    ///
    /// Port of erts/emulator/beam/erl_process.c:9216
    /// (`erts_internal_is_process_executing_dirty_1`), OTP-29.1.1.
    pub fn is_executing_dirty(&self, pid: Pid) -> bool {
        self.inner.table.lookup(pid).is_some_and(|process| {
            process.input.state().load(Ordering::Acquire)
                & (psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS)
                != 0
        })
    }
    /// Number of dirty CPU and dirty I/O scheduler threads.
    pub fn dirty_scheduler_counts(&self) -> (usize, usize) {
        (
            self.inner.dirty[0].threads.len(),
            self.inner.dirty[1].threads.len(),
        )
    }
    /// Set how many dirty CPU scheduler threads may execute dirty jobs.
    ///
    /// Port of erts/emulator/beam/erl_process.c:erts_set_schedulers_online,
    /// dcpu_sched_ix_resume_wake, dcpu_sched_ix_suspend_wake, and dcpu_sched_ix_wake,
    /// OTP-29.1.1: only
    /// schedulers crossing the online boundary are woken, and scheduler 1 is woken after a
    /// decrease so it can take work left by a newly suspended scheduler.
    pub fn set_dirty_cpu_online(&self, online: usize) -> bool {
        let pool = &self.inner.dirty[0];
        if online == 0 || online > pool.threads.len() {
            return false;
        }
        let previous = {
            let mut state = self.inner.scheduler_suspend.lock().unwrap();
            let previous = state.online.dirty_cpu;
            if online != previous {
                state.online.dirty_cpu = online;
                state.changing |= SCHDLR_SSPND_CHNG_DCPU_ONLN;
            }
            previous
        };
        if online == previous {
            return true;
        }
        pool.online.store(online, Ordering::Release);
        if online > previous {
            for index in previous..online {
                if self.inner.multi_scheduling_blocked.load(Ordering::Acquire) {
                    pool.wake_thread(index);
                } else {
                    pool.scheduler_ix_resume_wake(index);
                }
            }
        } else {
            for index in online..previous {
                pool.scheduler_ix_suspend_wake(index);
            }
            pool.wake_thread(0);
        }
        true
    }
    /// Number of dirty CPU schedulers that have reached their requested online state.
    ///
    /// Port of erts/emulator/beam/erl_process.c:8147-8149 (`erts_schedulers_state`),
    /// OTP-29.1.1: this is `schdlr_sspnd.curr_online`, which can lag the requested count.
    pub fn dirty_cpu_schedulers_online(&self) -> usize {
        self.inner
            .scheduler_suspend
            .lock()
            .unwrap()
            .current_online
            .dirty_cpu
    }
    /// Whether a pid currently identifies a live task.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw: a managed thread
    // delays no thread progress), OTP-29.1.1.
    pub fn lookup(&self, pid: Pid) -> bool {
        if thr_progress::is_managed_thread_of(&self.inner.progress) {
            self.inner.table.with_live_managed(pid, |_| ()).is_some()
        } else {
            self.inner.table.with_live(pid, |_| ()).is_some()
        }
    }

    /// The tracer references of `pid` (`common.tracee.first_ref`), read under its
    /// ERTS_PROC_LOCK_TRACE, or `None` when no process has that pid.
    // Port of erts/emulator/beam/erl_trace.c (get_tracer_ref on a process locked with
    // ERTS_PROC_LOCK_TRACE), OTP-29.1.1.
    pub fn erts_proc_tracee(&self, pid: Pid) -> Option<ErtsTracerRefOwners<T::Message>> {
        self.inner.table.lookup(pid).map(|process| {
            process
                .lock_trace()
                .iter()
                .filter_map(|reference| {
                    Some(ErtsTracerRef {
                        session: T::Message::trace_session_owner(&reference.session)?,
                        flags: reference.flags,
                        tracer: reference.tracer.clone(),
                    })
                })
                .collect()
        })
    }

    /// Change the tracer references of `pid` under its ERTS_PROC_LOCK_TRACE and publish the
    /// summary word, for a writer that holds no context of the tracee; `None` when no process
    /// has that pid. erts writes them with ERTS_PROC_LOCKS_ALL ([`RunCtx::erts_change_tracee`]).
    // Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
    // erts_sum_all_trace_flags), OTP-29.1.1.
    pub fn erts_proc_change_tracee<R>(
        &self,
        pid: Pid,
        sensitive: u32,
        change: impl FnOnce(&mut ErtsTracerRefs<T::Message>) -> R,
    ) -> Option<R> {
        let process = self.inner.table.lookup(pid)?;
        Some(process_lock::change_tracee(
            &process.shared,
            sensitive,
            change,
        ))
    }

    /// `ERTS_TRACE_FLAGS(erts_proc_lookup(pid))`: the trace flags summary word of `pid`, read
    /// without a lock, or `None` when no process has that pid.
    // Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS: `common.tracee.
    // all_trace_flags`, read by other processes without a lock), OTP-29.1.1.
    pub fn erts_proc_trace_flags(&self, pid: Pid) -> Option<u32> {
        self.inner
            .table
            .lookup(pid)
            .map(|process| process.trace_flags.load(Ordering::Acquire))
    }

    /// The process table interval the live task with this pid started in.
    /// Port of erts/emulator/beam/erl_db.c (heir_started_interval), OTP-29.1.1.
    pub fn started_interval(&self, pid: Pid) -> Option<u64> {
        self.inner
            .table
            .lookup(pid)
            .map(|process| process.started_interval)
    }
    /// `p->static_flags` of the live process `pid`, read without its lock: erl_create_process
    /// sets it before the process is published and nothing writes it later.
    ///
    /// Port of erts/emulator/beam/erl_bif_info.c (erts_internal_is_system_process_1:
    /// `erts_proc_lookup(pid)->static_flags`), OTP-29.1.1.
    pub fn static_flags(&self, pid: Pid) -> Option<u8> {
        self.inner
            .table
            .lookup(pid)
            .map(|process| process.static_flags)
    }
    /// [`Self::started_interval`] of a new ETS heir, after making sure the table interval is
    /// later, so a later incarnation of the same pid starts in a different interval.
    ///
    /// Port of erts/emulator/beam/erl_db.c (set_heir) and utils.c
    /// (ensure_later_interval_nob), OTP-29.1.1.
    pub fn heir_started_interval(&self, pid: Pid) -> Option<u64> {
        let started = self.started_interval(pid)?;
        let interval = &self.inner.table.interval;
        if interval.load(Ordering::Relaxed) <= started {
            interval.fetch_add(1, Ordering::Relaxed);
        }
        Some(started)
    }
    /// Whether a scheduler is executing the task right now.
    // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_state2status: ERTS_PSFLG_RUNNING), OTP-29.1.1.
    pub fn is_running(&self, pid: Pid) -> bool {
        self.inner
            .table
            .lookup(pid)
            .is_some_and(|process| process.run_state().load(Ordering::Acquire) == RUNNING)
    }
    /// Inspect a task only while its scheduler state is `WAITING`.
    ///
    /// The task-cell mutex excludes worker execution while the callback reads
    /// task state; the state is checked again after acquiring that mutex.
    /// Inspect a waiting task while holding its scheduler-owned task cell.
    /// Port of erts/emulator/beam/erl_debugger.c:570-600, OTP-29.1.1.
    pub fn inspect_waiting<R>(&self, pid: Pid, inspect: impl FnOnce(&T) -> R) -> Option<R> {
        // A suspended process may still sit in a run queue (erts: not RUNNING); its task is
        // owned by the cell until a worker claims it, and claiming sets RUNNING first.
        let inspectable = |state| state == WAITING || state == QUEUED;
        let process = self.inner.table.lookup(pid)?;
        if !inspectable(process.run_state().load(Ordering::Acquire)) {
            return None;
        }
        let cell = process.lock_main();
        inspectable(process.run_state().load(Ordering::Acquire)).then(|| inspect(cell.task()))
    }
    /// Try the process main lock while its scheduler signal queues are empty.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14836-14888
    /// (`erts_try_lock_sig_free_proc`) and `erl_bif_info.c:1381-1417`, OTP-29.1.1:
    /// a failed try-lock falls back to a process-info request signal.
    pub fn inspect_signal_free<R>(
        &self,
        pid: Pid,
        inspect: impl FnOnce(&T) -> R,
    ) -> Result<R, SignalFreeError> {
        let inspectable = |state| state == WAITING || state == QUEUED;
        let has_pending_signals = |process: &Process<T>| process.input.has_pending();
        // Port of erts/emulator/beam/erl_process.c:14836 (erts_try_lock_sig_free_proc):
        // `erts_proc_lookup_raw` takes no reference, then one try-lock attempt and a second
        // look at the state and the signal queue.
        self.inner
            .table
            .with_live(pid, |process| {
                let state = process.run_state().load(Ordering::Acquire);
                if state == EXITED {
                    return Err(SignalFreeError::NoProcess);
                }
                if !inspectable(state) || has_pending_signals(process) {
                    return Err(SignalFreeError::Busy);
                }
                // ERTS uses `erts_proc_trylock`; waiting for a running target here would
                // turn a cheap process_info into a scheduler stall.
                let cell = match process.try_lock_main() {
                    Some(cell) => cell,
                    None => return Err(SignalFreeError::Busy),
                };
                let state = process.run_state().load(Ordering::Acquire);
                if state == EXITED {
                    return Err(SignalFreeError::NoProcess);
                }
                if !inspectable(state) || has_pending_signals(process) {
                    return Err(SignalFreeError::Busy);
                }
                Ok(inspect(cell.task()))
            })
            .unwrap_or(Err(SignalFreeError::NoProcess))
    }
    /// Mutate a task through its main lock while it is not executing and its signal queue is
    /// empty; otherwise the caller must send a signal.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14836-14888 (`erts_try_lock_sig_free_proc`)
    /// as `erts_internal_suspend_process_2` uses it (erl_process.c:9140), OTP-29.1.1.
    pub fn modify_signal_free<R>(
        &self,
        pid: Pid,
        body: impl FnOnce(&mut T) -> R,
    ) -> Result<R, SignalFreeError> {
        let process = self
            .inner
            .table
            .lookup(pid)
            .ok_or(SignalFreeError::NoProcess)?;
        let state = process.run_state().load(Ordering::Acquire);
        if state == EXITED {
            return Err(SignalFreeError::NoProcess);
        }
        // erts_try_lock_sig_free_proc: `fail_state` is SIG_Q | NMSG_SIG_IN_Q | MSG_SIG_IN_Q.
        if process.input.state().load(Ordering::Acquire) & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0 {
            return Err(SignalFreeError::Busy);
        }
        let mut cell = match process.try_lock_main() {
            Some(cell) => cell,
            None => return Err(SignalFreeError::Busy),
        };
        let state = process.run_state().load(Ordering::Acquire);
        if state == EXITED {
            return Err(SignalFreeError::NoProcess);
        }
        // erts_try_lock_sig_free_proc: `fail_state` is SIG_Q | NMSG_SIG_IN_Q | MSG_SIG_IN_Q.
        if process.input.state().load(Ordering::Acquire) & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0 {
            return Err(SignalFreeError::Busy);
        }
        Ok(body(cell.task_mut()))
    }
    /// Run `body` while holding `pid`'s main lock, when the receiver is not executing.
    ///
    /// The task-cell mutex is the process main lock: `run_slice` sets `RUNNING`
    /// and then holds the cell for the whole slice, and a dirty job does the
    /// same after setting `ERTS_PSFLG_DIRTY_RUNNING`. `std::sync::Mutex` is not reentrant,
    /// so a process that sends to itself fails the try-lock.
    ///
    /// Port of erts/emulator/beam/erl_message.c:661 (`erts_proc_trylock`) and
    /// the volatile-heap check in `erts_try_alloc_message_on_heap`, OTP-29.1.1.
    /// `None` means the caller should allocate a heap fragment instead.
    pub fn try_with_task<R>(&self, pid: Pid, body: impl FnOnce(&mut T) -> R) -> Option<R> {
        let process = self.inner.table.lookup(pid)?;
        if receiver_volatile_heap(&process) {
            return None;
        }
        let mut cell = process.try_lock_main()?;
        if receiver_volatile_heap(&process) {
            return None;
        }
        Some(body(cell.task_mut()))
    }
    /// [`Self::try_with_task`] for a send: one lookup that also reports the receiver's
    /// `ERTS_PSFLG_OFF_HEAP_MSGQ` before any lock attempt, as erts_send_message reads
    /// `receiver->state` from the process it found.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message,
    // erts_alloc_message_heap_state, erts_try_alloc_message_on_heap), OTP-29.1.1.
    pub fn try_with_receiver_task<R>(
        &self,
        pid: Pid,
        body: impl FnOnce(&mut T) -> R,
    ) -> OnHeapTask<R> {
        let Some(process) = self.inner.table.lookup(pid) else {
            return OnHeapTask::Unavailable;
        };
        if receiver_off_heap_msgq(&process) {
            return OnHeapTask::OffHeapMsgq;
        }
        if receiver_volatile_heap(&process) {
            return OnHeapTask::Unavailable;
        }
        let Some(mut cell) = process.try_lock_main() else {
            return OnHeapTask::Unavailable;
        };
        if receiver_volatile_heap(&process) {
            return OnHeapTask::Unavailable;
        }
        OnHeapTask::Done(body(cell.task_mut()))
    }
    /// Copy helper for a sender that has no [`RunCtx`]: queue `prepare`'s message
    /// before the main lock drops. A [`RunCtx`] send must use [`Self::try_with_task`]
    /// and publish through that context, so the message stays on the sender's worker.
    ///
    /// Port of erts/emulator/beam/erl_message.c:874 (`erts_queue_proc_message` while
    /// the main lock is held), OTP-29.1.1.
    pub fn try_send_on_heap(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        prepare: impl FnOnce(&mut T) -> Option<T::Message>,
    ) -> OnHeapSend {
        let from = from.into();
        let Some(process) = self.inner.table.lookup(to) else {
            return OnHeapSend::Unavailable;
        };
        if receiver_off_heap_msgq(&process) {
            return OnHeapSend::OffHeapMsgq;
        }
        if receiver_volatile_heap(&process) {
            return OnHeapSend::Unavailable;
        }
        let mut cell = match process.try_lock_main() {
            Some(cell) => cell,
            None => return OnHeapSend::Unavailable,
        };
        if receiver_volatile_heap(&process) {
            return OnHeapSend::Unavailable;
        }
        let Some(message) = prepare(cell.task_mut()) else {
            return OnHeapSend::Declined;
        };
        // erts_queue_proc_message under the receiver's main lock; the notify reaches the
        // calling scheduler through `erts_get_scheduler_data()` (erts_schedule_process), and a
        // receiver that exited meanwhile drops the message (queue_messages on an EXITING
        // receiver).
        let mut node = Some(event_node(from, Payload::Message(message)));
        let inner = &*self.inner;
        let queued = erts_get_scheduler_data::<T, _>(|esdp| {
            let local = esdp
                .local
                .as_deref()
                .filter(|_| std::ptr::eq(&*esdp.run_queue, inner));
            inner.erts_queue_proc_message(&process, node.take().expect("taken once"), local)
        });
        if queued.is_none() {
            let _ = inner.erts_queue_proc_message(&process, node.take().expect("not taken"), None);
        }
        OnHeapSend::Queued
    }
    /// Number of live process table elements, O(1) like `erts_ptab_count`.
    pub fn process_count(&self) -> usize {
        self.inner.table.ids.count()
    }
    /// Number of live tasks; this scan is for diagnostics.
    pub fn live_count(&self) -> usize {
        self.inner.table.live_count()
    }
    /// Return scheduler-owned task counts and cumulative execution counters.
    pub fn stats(&self) -> SchedulerStats {
        self.inner.scheduler_stats(0)
    }

    /// Read run-queue lengths, with optional active scheduler counts, directly from the
    /// scheduler and dirty run-queue counters.
    // Port of erts/emulator/beam/erl_process.c:9240-9300 (erts_run_queues_len), OTP-29.1.1.
    pub fn erts_run_queues_len(&self, include_active: bool, include_dirty_io: bool) -> Vec<u64> {
        self.inner
            .erts_run_queues_len(include_active, include_dirty_io)
    }

    /// Read the counters used by the cheap `statistics/1` selectors without requesting worker
    /// snapshots.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        self.inner.statistics_counters()
    }

    /// Read reductions after all other managed schedulers have reached a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        self.inner.exact_total_reductions()
    }

    /// Set the number of worker threads allowed to dispatch tasks.
    // Port of erts/emulator/beam/erl_process.c:8228 (erts_set_schedulers_online, the normal
    // scheduler part), OTP-29.1.1.
    pub fn set_online_schedulers(&self, online: usize) -> bool {
        if online == 0 || online > self.inner.config.workers {
            return false;
        }
        let inner = &*self.inner;
        let mut state = inner.scheduler_suspend.lock().unwrap();
        let previous = state.online.normal;
        if online == previous {
            return true;
        }
        state.online.normal = online;
        state.changing |= SCHDLR_SSPND_CHNG_ONLN;
        inner.online_schedulers.store(online, Ordering::Release);
        let n = inner.ssi.len();
        if state.full_block.ongoing || state.normal_block.ongoing {
            // Suspended by the block already: a poke makes each one redo its online
            // accounting in suspend_scheduler.
            for ix in previous.min(online)..previous.max(online) {
                ssi::erts_sched_poke(&inner.ssi[ix], sched_poll_interrupt);
            }
        } else if online > previous {
            inner.balance.change_no_used_runqs(online);
            for ix in previous..online {
                inner.resume_run_queue(ix);
            }
            for ix in online..n {
                inner.suspend_run_queue(ix);
            }
        } else {
            inner.balance.change_no_used_runqs(online);
            for ix in online..n {
                inner.suspend_run_queue(ix);
            }
            for ix in online..previous {
                inner.wake_scheduler(ix);
            }
        }
        true
    }

    /// Completed run queue balance checks (`erts_debug:get_internal_state(nbalance)`).
    pub fn balance_checks(&self) -> u64 {
        self.inner.balance.checks()
    }

    /// Return the number of scheduler workers owned by this runtime.
    pub fn worker_count(&self) -> usize {
        self.inner.ssi.len()
    }

    /// Current multi-scheduling state from the effective blocker lists.
    // Port of erts/emulator/beam/erl_process.c (`erts_is_multi_scheduling_blocked`), OTP-29.1.1.
    pub fn multi_scheduling_state(&self) -> &'static str {
        self.inner.scheduler_suspend.lock().unwrap().blocker_state()
    }

    /// Visit unique blocker PIDs in blocker-list order while holding the suspend mutex.
    // Port of erts/emulator/beam/erl_process.c (`erts_multi_scheduling_blockers`), OTP-29.1.1.
    pub fn with_multi_scheduling_blockers<R, E>(
        &self,
        normal: bool,
        body: impl FnOnce(usize, &mut dyn Iterator<Item = Pid>) -> Result<R, E>,
    ) -> Result<R, E> {
        if self.inner.config.workers == 1 {
            let mut empty = std::iter::empty();
            return body(0, &mut empty);
        }
        let state = self.inner.scheduler_suspend.lock().unwrap();
        let blockers = if normal {
            &state.normal_block.blockers
        } else {
            &state.full_block.blockers
        };
        let mut unique = blockers.iter().enumerate().filter_map(|(index, entry)| {
            blockers
                .iter()
                .take(index)
                .all(|previous| previous.pid != entry.pid)
                .then_some(entry.pid)
        });
        body(blockers.len(), &mut unique)
    }

    /// Whether the selected block remains ongoing after an unblock request.
    // Port of erts/emulator/beam/erl_process.c:8625-8648 (`erts_block_multi_scheduling`), OTP-29.1.1.
    pub fn multi_scheduling_block_type_ongoing(&self, normal: bool) -> bool {
        let state = self.inner.scheduler_suspend.lock().unwrap();
        if normal {
            state.normal_block.ongoing
        } else {
            state.full_block.ongoing
        }
    }

    /// Apply one `erts_block_multi_scheduling` request for `pid`.
    // Port of erts/emulator/beam/erl_process.c:8484-8665 (`erts_block_multi_scheduling`), OTP-29.1.1.
    pub fn block_multi_scheduling(
        &self,
        pid: Pid,
        on: bool,
        normal: bool,
        all: bool,
    ) -> SchedulerSuspendResult {
        if on && self.inner.table.lookup(pid).is_none() {
            return SchedulerSuspendResult::Invalid;
        }
        let entry = SchedulerProcListEntry { pid };
        {
            let mut state = self.inner.scheduler_suspend.lock().unwrap();
            if on {
                let (queued, blocked) = if normal {
                    (
                        !state.normal_block.change_queue.is_empty(),
                        !state.normal_block.blockers.is_empty(),
                    )
                } else {
                    (
                        !state.full_block.change_queue.is_empty(),
                        !state.full_block.blockers.is_empty(),
                    )
                };
                let full_was_ongoing = state.full_block.ongoing;
                if normal {
                    state.normal_block.ongoing = true;
                } else {
                    state.full_block.ongoing = true;
                }
                if queued {
                    if normal {
                        state.normal_block.change_queue.push_last(entry);
                    } else {
                        state.full_block.change_queue.push_last(entry);
                    }
                    if full_was_ongoing {
                        SchedulerSuspendResult::YieldDoneMschedBlocked
                    } else {
                        SchedulerSuspendResult::YieldDoneNmschedBlocked
                    }
                } else if blocked || (normal && self.inner.config.workers == 1) {
                    if normal {
                        state.normal_block.blockers.push_last(entry);
                    } else {
                        state.full_block.blockers.push_last(entry);
                    }
                    self.inner.apply_multi_scheduling_state(
                        state.full_block.ongoing,
                        state.normal_block.ongoing,
                    );
                    state.change_result()
                } else {
                    state.changing |= if normal {
                        SCHDLR_SSPND_CHNG_NMSB
                    } else {
                        SCHDLR_SSPND_CHNG_MSB
                    };
                    if normal {
                        state.normal_block.change_queue.push_last(entry);
                    } else {
                        state.full_block.change_queue.push_last(entry);
                    }
                    self.inner.apply_multi_scheduling_state(
                        state.full_block.ongoing,
                        state.normal_block.ongoing,
                    );
                    for index in 1..state.online.normal {
                        self.inner.wake_scheduler(index);
                    }
                    if !normal {
                        for pool in &self.inner.dirty {
                            for index in 0..pool.threads.len() {
                                pool.scheduler_ix_suspend_wake(index);
                            }
                        }
                    }
                    if state.full_block.ongoing {
                        SchedulerSuspendResult::YieldDoneMschedBlocked
                    } else {
                        SchedulerSuspendResult::YieldDoneNmschedBlocked
                    }
                }
            } else {
                let ongoing = if normal {
                    state.normal_block.ongoing
                } else {
                    state.full_block.ongoing
                };
                if !ongoing {
                    state.change_result()
                } else {
                    let block = if normal {
                        &mut state.normal_block
                    } else {
                        &mut state.full_block
                    };
                    block.blockers.remove(pid, all);
                    if all {
                        block.change_queue.remove(pid, true);
                    }
                    if block.blockers.is_empty() && block.change_queue.is_empty() {
                        block.ongoing = false;
                        state.changing |= if normal {
                            SCHDLR_SSPND_CHNG_NMSB
                        } else {
                            SCHDLR_SSPND_CHNG_MSB
                        };
                        self.inner.apply_multi_scheduling_state(
                            state.full_block.ongoing,
                            state.normal_block.ongoing,
                        );
                    }
                    state.change_result()
                }
            }
        }
    }

    /// Request CPU affinity for each normal scheduler; `None` restores its inherited mask.
    // Port of erts/emulator/beam/erl_cpu_topology.c (erts_bind_schedulers,
    // write_schedulers_bind_change), OTP-29.1.1.
    pub fn set_cpu_bindings(&self, bindings: &[Option<usize>]) -> bool {
        if bindings.len() != self.worker_count() {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            let _cpuinfo_lock = CPUINFO_BIND_LOCK
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *self
                .inner
                .cpu_bind_targets
                .write()
                .unwrap_or_else(|error| error.into_inner()) = bindings.to_vec();
        }
        #[cfg(not(target_os = "linux"))]
        {
            *self
                .inner
                .cpu_bind_targets
                .write()
                .unwrap_or_else(|error| error.into_inner()) = bindings.to_vec();
        }
        // Port of erts/emulator/beam/erl_process.c:3932 (erts_sched_notify_check_cpu_bind:
        // ERTS_RUNQ_FLGS_SET(rq, ERTS_RUNQ_FLG_CHK_CPU_BIND), wake_scheduler), OTP-29.1.1.
        for worker in 0..bindings.len() {
            self.inner.balance.rqs[worker]
                .flags
                .fetch_or(balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
            self.inner.wake_scheduler(worker);
        }
        true
    }

    /// Return the CPU ids successfully applied to normal scheduler threads.
    // Port of erts/emulator/beam/erl_cpu_topology.c:930 (erts_get_schedulers_binds), OTP-29.1.1.
    pub fn cpu_bindings(&self) -> Vec<Option<usize>> {
        #[cfg(target_os = "linux")]
        let _cpuinfo_lock = CPUINFO_BIND_LOCK
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner
            .cpu_bind_actual
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Return the configured number of normal scheduler workers.
    pub fn scheduler_count(&self) -> usize {
        self.inner.config.workers
    }

    /// Pause or resume all task dispatch on this scheduler.
    pub fn set_scheduling_blocked(&self, blocked: bool) {
        self.inner.apply_multi_scheduling_state(blocked, false);
    }

    /// Pause normal-priority tasks while higher and lower priorities remain runnable.
    pub fn set_normal_scheduling_blocked(&self, blocked: bool) {
        self.inner.apply_multi_scheduling_state(false, blocked);
    }

    /// Wake every scheduler. A signal dispatcher is not a scheduler, so its enqueue
    /// can lose the sleeping-flag race; the unconditional wake is the permit that
    /// `Thread::park` still observes.
    ///
    /// Port of erts/emulator/beam/erl_process.c:1575 (`erts_sched_poke` from the
    /// signal dispatcher), OTP-29.1.1.
    pub fn poke_schedulers(&self) {
        self.inner.wake_all_workers();
    }

    /// Inspect or set the next free process table id for internal-state tests.
    ///
    /// Returns the data of the next pid to hand out (the invalid data when the table is full).
    pub fn test_next_process_id(&self, set: bool, next_id: u64) -> u64 {
        self.inner.table.test_next_id(set, next_id)
    }

    /// Process-table slot of a pid; `erlang:processes/0` lists pids in this order.
    pub fn process_table_index(&self, pid: Pid) -> u32 {
        self.inner.table.index(pid)
    }

    /// Live pids in process-table slots `first..limit`, at most `max`, and the slot
    /// after the last one inspected (`erts_ptab_processes_next`).
    pub fn pids_in_table_range(&self, first: u32, limit: u32, max: usize) -> (Vec<Pid>, u32) {
        self.inner.table.pids_in_range(first, limit, max)
    }

    /// Initialize a table-list invocation and scan its first chunk under one list lock.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_list / ptab_list_bif_engine), OTP-29.1.1.
    pub fn begin_ptab_list_chunk(
        self: &Arc<Self>,
        limit: u32,
        track_deletions: bool,
        reserve_ids: impl FnOnce(usize),
        append_pid: impl FnMut(Pid),
    ) -> (PtabListSnapshot<T>, u64, usize) {
        let (marker, invocation_interval, count) =
            self.inner
                .table
                .begin_ptab_list_chunk(limit, track_deletions, reserve_ids, append_pid);
        (
            PtabListSnapshot {
                scheduler: Arc::clone(self),
                marker,
                invocation_interval,
                count,
                active: marker.is_some(),
            },
            invocation_interval,
            count,
        )
    }

    /// Bytes of the process table: the slot array and the free identifier ring.
    // Port of erts/emulator/beam/erl_ptab.c:349 (erts_ptab_mem_size), OTP-29.1.1.
    pub fn process_table_bytes(&self) -> u64 {
        let table = &self.inner.table;
        (table.ids.process_slot_count() as usize * std::mem::size_of::<AtomicPtr<()>>()
            + table.ids.free_id_bytes()) as u64
    }

    /// Process-table size (`erlang:system_info(process_limit)`).
    pub fn process_table_size(&self) -> u32 {
        self.inner.table.ids.layout().max()
    }
    /// Atom index stored in `p->common.u.alive.reg->name`, if this process has a name.
    pub fn registered_atom_index(&self, pid: Pid) -> Option<u32> {
        let process = self.inner.table.lookup(pid)?;
        let index = process.reg_atom.load(Ordering::Acquire);
        (index != u32::MAX).then_some(index)
    }

    /// Publish `p->common.u.alive.reg` for `pid`. The caller holds the register-table write lock.
    pub fn set_registered_atom_index(&self, pid: Pid, index: u32) {
        if let Some(process) = self.inner.table.lookup(pid) {
            process.reg_atom.store(index, Ordering::Release);
        }
    }

    /// Clear `p->common.u.alive.reg` when it still names `index`.
    pub fn clear_registered_atom_index(&self, pid: Pid, index: u32) -> bool {
        let Some(process) = self.inner.table.lookup(pid) else {
            return false;
        };
        process
            .reg_atom
            .compare_exchange(index, u32::MAX, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Start a port timer (`ms > 0`) on the timer wheel of the scheduler executing the port.
    /// Returns the `ErtsTimer *` word the port keeps in `prt->common.timer`: it holds one of
    /// the timer's two references until the receiver's timeout wins the word
    /// (`erts_port_timeout_proc` returns `true`) or the port passes it to
    /// [`Scheduler::cancel_port_timer`].
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:3031 (erts_set_port_timer), OTP-29.1.1.
    pub fn start_port_timer(&self, ms: u64, receiver: PortTimerReceiver) -> u64 {
        self.inner.start_port_timer(ms, receiver)
    }

    /// Cancel the port timer `tmr`, a word the port swapped out of `prt->common.timer`; its
    /// reference goes with the timer to the owning scheduler.
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:3063 (erts_cancel_port_timer ->
    /// continue_cancel_ptimer), OTP-29.1.1.
    pub fn cancel_port_timer(&self, tmr: u64) {
        erts_get_scheduler_data::<T, _>(|esdp| self.inner.continue_cancel_ptimer(esdp, tmr))
            .expect("a port timer is canceled on a scheduler thread");
    }

    /// Schedule an opaque envelope for future delivery. Called on a normal scheduler of this
    /// runtime, whose wheel gets the timer (setup_bif_timer, erl_hl_timer.c). Returns the
    /// timer's reference key.
    pub fn start_timer(&self, pid: Pid, ms: u64, msg: T::Message) -> Result<u64, Error> {
        self.inner.start_timer(pid, ms, msg)
    }
    /// The number of BIF timers in `pid`'s bif-timer tree (`p->bif_timers`).
    pub fn bif_timers_of(&self, pid: Pid) -> usize {
        self.inner
            .table
            .with_live(pid, |process| process.lock_btm().tree.len())
            .unwrap_or(0)
    }

    /// Hold every BIF timer aimed at `pid` until [`Scheduler::resume_target_timers`]; used
    /// while the process is suspended.
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:2874 (erts_pause_bif_timers), OTP-29.1.1.
    pub fn pause_target_timers(&self, pid: Pid) {
        erts_get_scheduler_data::<T, _>(|esdp| self.inner.broadcast_target_timers(esdp, pid, true))
            .expect("BIF timers are paused on a scheduler thread");
    }
    /// Re-arm the timers held by [`Scheduler::pause_target_timers`] with their remaining time.
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:2949 (erts_resume_paused_bif_timers), OTP-29.1.1.
    pub fn resume_target_timers(&self, pid: Pid) {
        erts_get_scheduler_data::<T, _>(|esdp| {
            self.inner.broadcast_target_timers(esdp, pid, false)
        })
        .expect("BIF timers are resumed on a scheduler thread");
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod in_signal_tests {
    use super::*;

    struct Envelope(bool);
    impl SignalMessage for Envelope {
        type MonitorData = EmptyMonitorData;
        type Tracer = ();
        type TraceSession = Arc<dyn std::any::Any + Send + Sync>;
        type TraceSessionOwner = Arc<dyn std::any::Any + Send + Sync>;
        type MonitorHalf = ();
        type SysTask = ();

        fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
            0
        }

        fn trace_session_owner(session: &Self::TraceSession) -> Option<Self::TraceSessionOwner> {
            Some(Arc::clone(session))
        }

        fn is_altact_msg(&self) -> bool {
            self.0
        }
    }

    #[test]
    fn priority_message_sets_nmsg_sig_in_q() {
        let input: Incoming<Event<Envelope>> = Incoming::default();
        input.push(Event {
            payload: Payload::Message(Envelope(false)),
        });
        assert_eq!(
            input.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q,
            psflg::MSG_SIG_IN_Q
        );
        input.push(Event {
            payload: Payload::Message(Envelope(true)),
        });
        assert_eq!(
            input.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q,
            psflg::SIG_IN_Q
        );
        let mut inner = SignalQueue::default();
        assert_eq!(
            input.take_all_if(|_| true, |queue| inner.append(queue)).0,
            0
        );
    }
}

#[cfg(test)]
mod spawn_request_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct LinkSignalProbe(Arc<AtomicUsize>, u64);

    impl Task for LinkSignalProbe {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, 1);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.1
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            esdp: &crate::ErtsSchedulerData<Self>,
            _: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |this, ctx| {
                while let Some(event) = ctx.receive() {
                    if matches!(event.into_value().payload, Payload::Signal(Signal::Link)) {
                        this.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                {
                    let _ = ctx.clear_active_unless_queued();
                }
            })
        }
    }

    #[test]
    // erl_create_process (erl_process.c:12535, :13121): a signal to a child its creator has
    // not scheduled enqueues it as any inactive process (active_sys_enqueue), and the
    // scheduler that dequeues it waits for the main lock the creator holds.
    fn signals_to_a_locked_child_wait_for_its_main_lock() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        });
        let observed = Arc::new(AtomicUsize::new(0));
        let spawned = scheduler
            .spawn_unscheduled_handle(LinkSignalProbe(Arc::clone(&observed), 0), Priority::Normal)
            .unwrap();
        let child = spawned.pid();
        let state = |scheduler: &Scheduler<LinkSignalProbe>| {
            scheduler
                .with_proc_state(child, |state| state.load(Ordering::SeqCst))
                .unwrap()
        };
        assert_eq!(state(&scheduler) & ANY_ACTIVE, 0, "a new child is inactive");
        scheduler
            .signal(Pid::new(7, 0), child, Signal::Link)
            .unwrap();
        assert_ne!(
            state(&scheduler) & psflg::ACTIVE_SYS,
            0,
            "the signal enqueued the child"
        );

        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            observed.load(Ordering::Relaxed),
            0,
            "the child ran while its creator held the main lock"
        );

        scheduler.schedule_spawned(spawned).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while observed.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(observed.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod dirty_state_tests {
    use super::*;

    struct Idle {
        id: u64,
    }

    impl Task for Idle {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            _esdp: &crate::ErtsSchedulerData<Self>,
            _: u32,
            _calls: &mut u32,
        ) {
            {
                let _ = c_p.clear_active_unless_queued();
            }
        }
    }

    #[test]
    fn dirty_wake_takes_the_most_recent_eligible_sleeper() {
        let pool = DirtyPool::<Idle>::new(4, 4);
        pool.online.store(3, Ordering::Release);
        // Every scheduler waits in scheduler_wait; a wake clears its WAITING flag.
        for thread in &pool.threads {
            thread.ssi.flags.store(
                ssi::ERTS_SSI_FLG_SLEEPING | ssi::ERTS_SSI_FLG_WAITING,
                Ordering::SeqCst,
            );
        }
        let mut queue = pool.queue.lock().unwrap();
        queue.sleepers.extend([0, 1, 2, 3]);
        // Thread 3 is offline, so thread 2 slept last among those that may run.
        pool.wake_one(&mut queue);
        assert_eq!(Vec::from(queue.sleepers.clone()), vec![0, 1, 3]);
        pool.wake_one(&mut queue);
        pool.wake_one(&mut queue);
        pool.wake_one(&mut queue);
        assert_eq!(Vec::from(queue.sleepers.clone()), vec![3]);
        drop(queue);
        let woken: Vec<bool> = pool
            .threads
            .iter()
            .map(|thread| thread.ssi.flags.load(Ordering::SeqCst) & ssi::ERTS_SSI_FLG_WAITING == 0)
            .collect();
        assert_eq!(woken, vec![true, true, true, false]);
    }

    #[test]
    fn dirty_busy_wait_thresholds_match_erts_spin_counts() {
        let defaults = [None, None, None];
        assert!(scheduler_spin_count(&defaults, 0, "medium") == 10_000);
        assert!(scheduler_spin_count(&defaults, 1, "short") == 10_000);
        assert!(scheduler_spin_count(&defaults, 2, "short") == 10_000);

        for (threshold, expected) in [
            ("none", 0),
            ("very_short", 5_000),
            ("short", 10_000),
            ("medium", 10_000),
            ("long", 20_000),
            ("very_long", 40_000),
        ] {
            let configured = [None, Some(threshold.to_owned()), None];
            assert!(scheduler_spin_count(&configured, 1, "short") == expected);
        }
    }

    #[test]
    fn executing_dirty_excludes_queued_dirty_work() {
        let scheduler = crate::start_scheduler::<Idle>(Config::default());
        let pid = scheduler.spawn(Idle { id: 0 }).unwrap();
        let process = scheduler.inner.table.lookup(pid).unwrap();
        process
            .input
            .state()
            .fetch_or(psflg::DIRTY_CPU_PROC, Ordering::Release);

        assert!(!scheduler.is_executing_dirty(pid));

        process
            .input
            .state()
            .fetch_or(psflg::DIRTY_RUNNING, Ordering::Release);
        assert!(scheduler.is_executing_dirty(pid));
    }

    /// Every entry, a proxy too, counts in `rq->len` and `prio_info[prio].len` from
    /// enqueue_process to dequeue_process (erl_process.c:3951-4030); a `Not` entry is none.
    #[test]
    fn run_queue_lengths_count_every_entry() {
        let scheduler = crate::start_scheduler::<Idle>(Config::default());
        let pid = scheduler.spawn(Idle { id: 0 }).unwrap();
        let process = scheduler.inner.table.lookup(pid).unwrap();
        let rq = run_queue::ProcQueues::<Idle>::new(None);
        let normal = queue_index(Priority::Normal.index());
        let high = queue_index(Priority::High.index());
        rq.push(Scheduled::at_prio(&process, Enqueue::Real, normal));
        rq.push(Scheduled::at_prio(&process, Enqueue::Proxy, high));
        rq.push(Scheduled::at_prio(&process, Enqueue::Not, high));
        assert_eq!(rq.total_len(), 2);
        assert_eq!(rq.len(Priority::Normal.index()), 1);
        assert_eq!(rq.len(Priority::High.index()), 1);
        let first = rq.pop_next().unwrap();
        assert_eq!(first.kind, Enqueue::Proxy);
        assert_eq!(rq.len(Priority::High.index()), 0);
        assert_eq!(rq.total_len(), 1);
        assert_eq!(rq.drain().len(), 1);
        assert_eq!(rq.total_len(), 0);
        assert_eq!(rq.len(Priority::Normal.index()), 0);
    }

    /// A dirty run queue takes one entry per priority queue of a process; the bits live in
    /// `xstate`, one set per dirty run queue (erl_process.c:6532 fin_dirty_enq_s_change and
    /// 4288 clear_proc_dirty_queue_bit).
    #[test]
    fn a_dirty_queue_takes_one_entry_per_priority() {
        let scheduler = crate::start_scheduler::<Idle>(Config::default());
        let pid = scheduler.spawn(Idle { id: 0 }).unwrap();
        let process = scheduler.inner.table.lookup(pid).unwrap();
        let normal = queue_index(Priority::Normal.index());
        assert!(process.fin_dirty_enq_s_change(false, normal, DirtyKind::Cpu));
        // A second entry is refused, and a process struct reserved for it is released.
        process
            .input
            .state()
            .fetch_or(psflg::IN_RUNQ, Ordering::Relaxed);
        assert!(!process.fin_dirty_enq_s_change(true, normal, DirtyKind::Cpu));
        assert_eq!(
            process.input.state().load(Ordering::Relaxed) & psflg::IN_RUNQ,
            0
        );
        assert!(process.fin_dirty_enq_s_change(false, normal, DirtyKind::Io));
        process.clear_dirty_queue_bit(normal, DirtyKind::Cpu);
        assert!(process.fin_dirty_enq_s_change(false, normal, DirtyKind::Cpu));
    }

    /// Dirty enqueue uses a proxy when system work raised the actual priority above the
    /// user priority, as `check_dirty_enqueue_in_prio_queue` does in erl_process.c:6512.
    #[test]
    fn dirty_enqueue_uses_proxy_for_elevated_actual_priority() {
        let state = AtomicU32::new(psflg::RUNNING | psflg::ACTIVE);
        let entry = RunStateWord(&state).yield_running_dirty(
            DirtyKind::Cpu,
            Priority::High.index(),
            Priority::Normal.index(),
            schedule_out_unset_psflags(0, false, 0),
            Ordering::Release,
        );
        assert_eq!(entry, Enqueue::Proxy);
        let word = state.load(Ordering::Relaxed);
        assert_eq!(word & psflg::RUNNING, 0);
        assert_eq!(word & psflg::DIRTY_CPU_PROC, psflg::DIRTY_CPU_PROC);
        assert_eq!(word & psflg::IN_RUNQ, 0);
    }

    /// Low and normal have `IN_PRQ` bits of their own (erl_process.h ERTS_PSFLG_IN_PRQ_LOW /
    /// _NORMAL; erl_process.c:6569 check_enqueue_in_prio_queue indexes them by `aprio`),
    /// although both share the normal run queue: an elevation of a queued low process to
    /// normal takes a proxy entry, and its dequeue clears only the normal bit.
    #[test]
    fn low_and_normal_have_separate_in_prq_bits() {
        let low = balance::PRIORITY_LOW;
        let normal = balance::PRIORITY_NORMAL;
        // The entry goes to the actual priority of the word (an elevation sets it).
        let at = |word: &mut u32, prio: usize| {
            *word = (*word & !psflg::ACT_PRIO_MASK) | ((prio as u32) << psflg::ACT_PRIO_OFFSET);
            check_enqueue(word)
        };
        let mut word = psflg::ACTIVE;
        assert_eq!(at(&mut word, low), Enqueue::Real);
        assert_eq!(word & psflg::IN_PRQ_MASK, psflg::IN_PRQ_LOW);
        assert_eq!(
            (word & psflg::PRQ_PRIO_MASK) >> psflg::PRQ_PRIO_OFFSET,
            low as u32
        );
        assert_eq!(at(&mut word, low), Enqueue::Not);
        assert_eq!(at(&mut word, normal), Enqueue::Proxy);
        assert_eq!(
            word & psflg::IN_PRQ_MASK,
            psflg::IN_PRQ_LOW | psflg::IN_PRQ_NORMAL
        );
        // The real entry keeps its own priority.
        assert_eq!(
            (word & psflg::PRQ_PRIO_MASK) >> psflg::PRQ_PRIO_OFFSET,
            low as u32
        );
        assert_eq!(at(&mut word, normal), Enqueue::Not);
        assert_eq!(at(&mut word, low), Enqueue::Not);
        let state = AtomicU32::new(word);
        assert!(RunStateWord(&state).claim(true, normal).0);
        let word = state.load(Ordering::Relaxed);
        assert_eq!(word & psflg::IN_PRQ_MASK, psflg::IN_PRQ_LOW);
        assert_ne!(word & psflg::IN_RUNQ, 0);
    }

    #[test]
    fn on_heap_send_requires_a_stable_receiver() {
        let scheduler = crate::start_scheduler::<Idle>(Config::default());
        // Children never scheduled: no worker runs them, so the test owns their state word.
        // The test stores run states directly, which a running worker would race with.
        let spawn = || {
            let spawned = scheduler
                .spawn_unscheduled_handle(Idle { id: 0 }, Priority::Normal)
                .unwrap();
            spawned.pid()
        };
        let from = spawn();
        let to = spawn();
        let target = scheduler.inner.table.lookup(to).unwrap();
        // Active and not executing, with no entry a worker could take.
        target
            .input
            .state()
            .fetch_or(psflg::ACTIVE, Ordering::Release);
        // A queued receiver is not executing. Collection fetches the outer queue
        // before scanning, so the on-heap term is a root by then.
        assert!(matches!(
            scheduler.try_send_on_heap(from, to, |_| Some(())),
            OnHeapSend::Queued
        ));
        target
            .input
            .state()
            .fetch_and(!RUN_STATE_MASK, Ordering::Release);
        assert!(matches!(
            scheduler.try_send_on_heap(from, to, |_| Some(())),
            OnHeapSend::Queued
        ));
        // ERTS_PSFLGS_VOLATILE_HEAP: an exiting receiver's heap is not used.
        target
            .input
            .state()
            .fetch_or(psflg::EXITING, Ordering::Release);
        assert!(matches!(
            scheduler.try_send_on_heap(from, to, |_| Some(())),
            OnHeapSend::Unavailable
        ));
        target
            .input
            .state()
            .fetch_and(!psflg::EXITING, Ordering::Release);
        // A scheduler running the receiver holds its main lock: the trylock fails.
        let held = target.try_lock_main().expect("main lock free");
        assert!(scheduler.try_with_task(to, |_| ()).is_none());
        drop(held);
        target
            .input
            .state()
            .fetch_or(psflg::DIRTY_RUNNING, Ordering::Release);
        assert!(scheduler.try_with_task(to, |_| ()).is_none());
        target
            .input
            .state()
            .fetch_and(!psflg::DIRTY_RUNNING, Ordering::Release);
        // erts_alloc_message_heap_state: an off-heap queue is reported before any lock attempt.
        target
            .input
            .state()
            .fetch_or(psflg::OFF_HEAP_MSGQ, Ordering::AcqRel);
        assert_eq!(
            scheduler.try_send_on_heap(from, to, |_| Some(())),
            OnHeapSend::OffHeapMsgq
        );
        assert_eq!(
            scheduler.try_with_receiver_task(to, |_| ()),
            OnHeapTask::OffHeapMsgq
        );
        target
            .input
            .state()
            .fetch_and(!psflg::OFF_HEAP_MSGQ, Ordering::AcqRel);
        assert_eq!(
            scheduler.try_with_receiver_task(to, |_| ()),
            OnHeapTask::Done(())
        );
        let _held = target.lock_main();
        assert!(scheduler.try_with_task(to, |_| ()).is_none());
        assert_eq!(
            scheduler.try_with_receiver_task(to, |_| ()),
            OnHeapTask::Unavailable
        );
    }
}

#[cfg(test)]
mod proc_timer_cancel_tests {
    use super::*;

    /// Arms a receive timer and cancels it in the same slice, then reports whether the
    /// owner's wheel still holds a timer.
    struct ArmCancel {
        id: u64,
        result: std::sync::mpsc::Sender<(bool, bool)>,
    }

    impl Task for ArmCancel {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |this, ctx| {
                let esdp = ctx.esdp();
                let wheel = esdp.timer_wheel.as_ref().expect("normal scheduler");
                crate::erts_set_proc_timer_term(
                    ctx.receive_timer(),
                    ctx.pid(),
                    esdp,
                    crate::receive_timeout_pos(60_000),
                );
                let armed = with_scheduler_timer_service(wheel, |wheel| wheel.has_timers());
                crate::erts_cancel_proc_timer::<Self>(ctx.receive_timer());
                let left = with_scheduler_timer_service(wheel, |wheel| wheel.has_timers());
                let _ = this.result.send((armed, left));
                let _ = ctx.clear_active_unless_queued();
            });
        }
    }

    // erl_hl_timer.c:2832 (erts_cancel_proc_timer -> continue_cancel_ptimer -> cancel_tw_timer):
    // the owner removes the receive timer from its wheel at cancel time.
    #[test]
    fn owner_cancel_removes_the_receive_timer_at_once() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 4,
            ..Config::default()
        });
        let (tx, rx) = std::sync::mpsc::channel();
        scheduler.spawn(ArmCancel { id: 0, result: tx }).unwrap();
        let (armed, left) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(armed, "erts_set_proc_timer_term put the timer on the wheel");
        assert!(
            !left,
            "erts_cancel_proc_timer removed it from the owner's wheel"
        );
    }

    /// Arms the receive timer, then waits again at a later position (a non-matching message
    /// makes the receive scan and wait once more), cancels once and reports whether the
    /// owner's wheel still holds a timer.
    struct ArmTwiceCancelOnce {
        id: u64,
        result: std::sync::mpsc::Sender<bool>,
    }

    impl Task for ArmTwiceCancelOnce {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |this, ctx| {
                let esdp = ctx.esdp();
                let wheel = esdp.timer_wheel.as_ref().expect("normal scheduler");
                let first = crate::receive_timeout_pos(60_000);
                crate::erts_set_proc_timer_term(ctx.receive_timer(), ctx.pid(), esdp, first);
                crate::erts_set_proc_timer_term(
                    ctx.receive_timer(),
                    ctx.pid(),
                    esdp,
                    first + 5_000,
                );
                crate::erts_cancel_proc_timer::<Self>(ctx.receive_timer());
                let left = with_scheduler_timer_service(wheel, |wheel| wheel.has_timers());
                let _ = this.result.send(left);
                let _ = ctx.clear_active_unless_queued();
            });
        }
    }

    // erl_hl_timer.c:2786 (erts_set_proc_timer_term: the timer set by the first wait of a
    // receive stays, F_INSLPQUEUE): a second wait inserts no second timer, so one cancel
    // empties the wheel. Not a wall-clock check: a timer fires at its position or later,
    // however loaded the machine is.
    #[test]
    fn later_wait_of_one_receive_keeps_the_first_timer() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 4,
            ..Config::default()
        });
        let (tx, rx) = std::sync::mpsc::channel();
        scheduler
            .spawn(ArmTwiceCancelOnce { id: 0, result: tx })
            .unwrap();
        let left = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!left, "the second wait inserted a second receive timer");
    }

    /// Arms a receive timer while `esdp->current_process` is mutably borrowed, as a
    /// re-entering schedule-out would leave it. erts reaches the timer through `c_p`, so
    /// this must not panic.
    struct ArmUnderCurrentBorrow {
        id: u64,
        result: std::sync::mpsc::Sender<bool>,
    }

    impl Task for ArmUnderCurrentBorrow {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |this, ctx| {
                let esdp = ctx.esdp();
                let wheel = esdp.timer_wheel.as_ref().expect("normal scheduler");
                {
                    let _current = esdp.current_process.borrow_mut();
                    crate::erts_set_proc_timer_term(
                        ctx.receive_timer(),
                        ctx.pid(),
                        esdp,
                        crate::receive_timeout_pos(60_000),
                    );
                }
                let armed = with_scheduler_timer_service(wheel, |wheel| wheel.has_timers());
                crate::erts_cancel_proc_timer::<Self>(ctx.receive_timer());
                let _ = this.result.send(armed);
                let _ = ctx.clear_active_unless_queued();
            });
        }
    }

    // erl_hl_timer.c:2786 (erts_set_proc_timer_term(c_p, etmo)): the timer is `c_p->common.timer`,
    // not a borrow of `esdp->current_process`.
    #[test]
    fn set_proc_timer_term_uses_c_p_not_current_process_refcell() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 4,
            ..Config::default()
        });
        let (tx, rx) = std::sync::mpsc::channel();
        scheduler
            .spawn(ArmUnderCurrentBorrow { id: 0, result: tx })
            .unwrap();
        let armed = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            armed,
            "erts_set_proc_timer_term put the timer on the wheel while current_process was borrowed"
        );
    }
}

#[cfg(test)]
mod offline_scheduler_tests {
    use super::*;

    struct YieldForever {
        id: u64,
    }

    impl Task for YieldForever {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            _c_p: &mut crate::CP<'_, Self>,
            _esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
        }
    }

    #[test]
    fn offlining_workers_migrates_runnable_processes() {
        let scheduler = crate::start_scheduler(Config {
            workers: 4,
            max_processes: 32,
            ..Config::default()
        });
        for _ in 0..10 {
            scheduler.spawn(YieldForever { id: 0 }).unwrap();
        }

        // erts_set_schedulers_online returns once the run queues are marked suspended; each
        // offlined scheduler evacuates its queue on its own thread (suspend_scheduler ->
        // evacuate_run_queue), so the end state is awaited, not a fixed delay.
        assert!(scheduler.set_online_schedulers(1));
        let deadline = Instant::now() + Duration::from_secs(60);
        let stats = loop {
            let stats = scheduler.stats();
            if stats.active_tasks[0] >= 10 && stats.run_queue_lengths[0] >= 9 {
                break stats;
            }
            assert!(
                Instant::now() < deadline,
                "offlined workers did not migrate their processes: {:?} {:?}",
                stats.active_tasks,
                stats.run_queue_lengths
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(stats.active_tasks[0] >= 10);
        assert!(stats.run_queue_lengths[0] >= 9);
    }
}

#[cfg(test)]
mod proxy_requeue_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// One task type for both processes: the blocker holds the only worker until released, the
    /// waker wakes itself during its first run, so it is pushed again while it runs.
    struct Probe {
        id: u64,
        kind: ProbeKind,
    }
    enum ProbeKind {
        Blocker(Arc<AtomicBool>),
        SelfWaker(Arc<AtomicU32>),
        /// Yields once, then exits.
        Yielder(Arc<AtomicU32>),
    }

    impl Task for Probe {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |this, ctx| {
                match &mut this.kind {
                    ProbeKind::Blocker(release) => {
                        while !release.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                    }
                    ProbeKind::Yielder(runs) => {
                        return if runs.fetch_add(1, Ordering::AcqRel) == 0 {
                        } else {
                            {
                                ctx.erts_proc_exit_free(this);
                            }
                        };
                    }
                    ProbeKind::SelfWaker(runs) => {
                        if runs.fetch_add(1, Ordering::AcqRel) == 0 {
                            let me = ctx.pid();
                            ctx.send(me, ()).unwrap();
                        } else {
                            // The message is never consumed, so leave for good on the second run.
                            return {
                                ctx.erts_proc_exit_free(this);
                            };
                        }
                    }
                }
                {
                    let _ = ctx.clear_active_unless_queued();
                }
            })
        }
    }

    /// The priority fields of the state word follow erts: `erl_create_process` sets user and
    /// actual priority, `active_sys_enqueue` elevates ACT_PRIO with `ERTS_PSFLG_SYS_TASKS`,
    /// `erts_set_process_priority` keeps the elevation, and `fetch_sys_task` drops it again.
    /// No priority change touches the run state bits.
    #[test]
    fn state_word_priority_transitions_follow_erts() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        });
        let release = Arc::new(AtomicBool::new(false));
        let _blocker = scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Blocker(Arc::clone(&release)),
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let pid = scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Yielder(Arc::new(AtomicU32::new(0))),
            })
            .unwrap();
        let process = scheduler.inner.table.lookup(pid).unwrap();
        let word = || process.input.state().load(Ordering::SeqCst);
        let normal = Priority::Normal.index() as u32;
        assert_eq!(psflg::usr_prio(word()), normal);
        assert_eq!(psflg::act_prio(word()), normal);
        assert_eq!(word() & psflg::SYS_TASKS, 0);
        let fail_state = psflg::EXITING | psflg::FREE;

        // active_sys_enqueue links the task and elevates the actual priority to it.
        scheduler
            .inner
            .schedule_process_sys_task(&process, Priority::High, (), fail_state)
            .ok()
            .unwrap();
        assert_eq!(psflg::act_prio(word()), 1);
        assert_eq!(psflg::usr_prio(word()), normal);
        assert_ne!(word() & psflg::SYS_TASKS, 0);
        assert_ne!(word() & psflg::ACTIVE_SYS, 0);
        assert_eq!(process.priority(), Priority::High);
        assert_eq!(process.user_priority(), Priority::Normal);

        // A lower task priority does not lower an elevated actual priority.
        scheduler
            .inner
            .schedule_process_sys_task(&process, Priority::Low, (), fail_state)
            .ok()
            .unwrap();
        assert_eq!(psflg::act_prio(word()), 1);

        // erts_set_process_priority: the user priority changes, the elevation stays.
        process.set_user_priority(Priority::Low, 0);
        assert_eq!(psflg::usr_prio(word()), 3);
        assert_eq!(psflg::act_prio(word()), 1);
        process.set_user_priority(Priority::Max, 0);
        assert_eq!(psflg::act_prio(word()), 0);
        process.set_user_priority(Priority::Low, 0);
        assert_eq!(psflg::act_prio(word()), 1);

        // fetch_sys_task: the high task first, the actual priority drops to the low task's;
        // with the last task fetched SYS_TASKS clears and ACT_PRIO = USR_PRIO.
        let (task, qmask) = process.fetch_sys_task(word(), 0);
        assert_eq!(task.map(|(prio, ())| prio), Some(Priority::High));
        assert_eq!(qmask, LOW_BIT);
        assert_ne!(word() & psflg::SYS_TASKS, 0);
        assert_eq!(psflg::act_prio(word()), 3);
        let (task, qmask) = process.fetch_sys_task(word(), 0);
        assert_eq!(task.map(|(prio, ())| prio), Some(Priority::Low));
        assert_eq!(qmask, 0);
        assert_eq!(word() & psflg::SYS_TASKS, 0);
        assert_eq!(psflg::act_prio(word()), 3);
        assert_eq!(process.priority(), Priority::Low);
        process.set_user_priority(Priority::Normal, 0);
        assert_eq!(psflg::act_prio(word()), normal);
        release.store(true, Ordering::Release);
    }

    /// The task is at the start of the process struct and the state word at
    /// `process_state_offset` from it, so `c_p` reaches both by fixed offsets, as erts code
    /// reaches `c_p->state`.
    #[test]
    fn state_word_is_at_a_fixed_offset_from_the_task() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        });
        let release = Arc::new(AtomicBool::new(false));
        let _blocker = scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Blocker(Arc::clone(&release)),
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let pid = scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Yielder(Arc::new(AtomicU32::new(0))),
            })
            .unwrap();
        let process = scheduler.inner.table.lookup(pid).unwrap();
        let base = std::ptr::from_ref::<Process<Probe>>(&process).addr();
        let task = std::ptr::from_ref::<Probe>(process.lock_main().task()).addr();
        assert_eq!(task, base);
        let state = std::ptr::from_ref::<AtomicU32>(process.input.state()).addr();
        assert_eq!(state - base, process_state_offset::<Probe>());
        release.store(true, Ordering::Release);
    }

    /// `ERTS_PSFLG_EXITING`, `SUSPENDED` and `OFF_HEAP_MSGQ` are bits of the one state word at
    /// their erts positions, readable through every accessor.
    #[test]
    fn exiting_suspended_off_heap_are_state_word_bits() {
        assert_eq!(psflg::EXITING, 1 << 11);
        assert_eq!(psflg::SUSPENDED, 1 << 16);
        assert_eq!(psflg::GC, 1 << 17);
        assert_eq!(psflg::SYS_TASKS, 1 << 18);
        assert_eq!(psflg::ACTIVE_SYS, 1 << 20);
        assert_eq!(psflg::OFF_HEAP_MSGQ, 1 << 24);
        assert_eq!(psflg::USR_PRIO_MASK, 0b1100);
        assert_eq!(psflg::ACT_PRIO_MASK, 0b0011);
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        });
        let release = Arc::new(AtomicBool::new(false));
        let pid = scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Blocker(Arc::clone(&release)),
            })
            .unwrap();
        assert_eq!(scheduler.is_quiet(pid), Some(true));
        scheduler
            .with_proc_state(pid, |state| {
                state.fetch_or(psflg::EXITING, Ordering::AcqRel)
            })
            .unwrap();
        assert_eq!(scheduler.is_quiet(pid), Some(false));
        let process = scheduler.inner.table.lookup(pid).unwrap();
        assert!(!receiver_off_heap_msgq(&process));
        process
            .input
            .state()
            .fetch_or(psflg::OFF_HEAP_MSGQ, Ordering::AcqRel);
        assert!(receiver_off_heap_msgq(&process));
        release.store(true, Ordering::Release);
    }

    /// A proxy entry runs the process before its real entry is dequeued; the process is woken
    /// again while the real entry is still linked. The new entry must not link the real node a
    /// second time (`ERTS_PSFLG_IN_RUNQ`, `check_enqueue_in_prio_queue`).
    #[test]
    fn requeue_while_the_real_entry_is_still_linked_does_not_link_it_twice() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        });
        let release = Arc::new(AtomicBool::new(false));
        let runs = Arc::new(AtomicU32::new(0));
        scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Blocker(Arc::clone(&release)),
            })
            .unwrap();
        // Let the blocker start so the next process queues behind it.
        std::thread::sleep(Duration::from_millis(50));
        let pid = scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::SelfWaker(Arc::clone(&runs)),
            })
            .unwrap();
        let process = scheduler.inner.table.lookup(pid).unwrap();
        // The elevated priority a system task gives: a proxy entry in the high queue.
        scheduler
            .inner
            .schedule_process_sys_task(&process, Priority::High, (), psflg::EXITING | psflg::FREE)
            .ok()
            .unwrap();
        release.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(10);
        while runs.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            runs.load(Ordering::Acquire),
            2,
            "the woken process runs a second time"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert!(scheduler.inner.run_queues[0].is_empty());
        assert_eq!(runs.load(Ordering::Acquire), 2, "no further run");
    }

    /// A duplicate (proxy) entry of a process that has already run and queued itself again
    /// through its real entry runs it once (the state decides, `execute_process`); the later
    /// entry of the same process finds it exited and runs nothing, without touching its state.
    #[test]
    fn a_duplicate_entry_of_a_requeued_process_runs_it_once_and_the_later_entry_is_retired() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        });
        let release = Arc::new(AtomicBool::new(false));
        let runs = Arc::new(AtomicU32::new(0));
        scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Blocker(Arc::clone(&release)),
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let pid = scheduler
            .spawn(Probe {
                id: 0,
                kind: ProbeKind::Yielder(Arc::clone(&runs)),
            })
            .unwrap();
        let process = scheduler.inner.table.lookup(pid).unwrap();
        // Queue order: real entry, then the duplicate. The real entry runs first and yields,
        // which queues the process again behind the duplicate.
        scheduler.inner.run_queues[0].push(Scheduled::at_prio(
            &process,
            Enqueue::Proxy,
            process.priority().index(),
        ));
        release.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(10);
        while runs.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(runs.load(Ordering::Acquire), 2, "run, yield, run, exit");
        assert!(scheduler.inner.run_queues[0].is_empty());
        assert_eq!(process.run_state().load(Ordering::Acquire), EXITED);
    }
}

#[cfg(test)]
mod rq_double_enqueue_tests {
    use super::*;

    struct YieldForever {
        id: u64,
    }

    impl Task for YieldForever {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            _c_p: &mut crate::CP<'_, Self>,
            _esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
        }
    }

    /// Processes yield on several schedulers while another thread keeps adding proxy entries
    /// (the second entry an elevated system task gives). A stale proxy may run a process
    /// between its `IN_RUNQ` decision and its link, so two run queues can link the real node
    /// at once; `raw.rs` asserts that (`!rq_link.in_runq`) in debug builds.
    #[test]
    fn concurrent_requeue_and_proxy_entries_never_link_a_process_twice() {
        let scheduler = crate::start_scheduler(Config {
            workers: 6,
            max_processes: 256,
            ..Config::default()
        });
        let processes: Vec<_> = (0..12)
            .map(|_| {
                let pid = scheduler.spawn(YieldForever { id: 0 }).unwrap();
                scheduler.inner.table.lookup(pid).unwrap()
            })
            .collect();
        let stop = Arc::new(AtomicBool::new(false));
        let proxies: Vec<_> = (0..3)
            .map(|seed| {
                let inner = Arc::clone(&scheduler.inner);
                let processes = processes.clone();
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut x = 0x9e37_79b9_u32.wrapping_mul(seed + 1);
                    while !stop.load(Ordering::Relaxed) {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        let process = &processes[x as usize % processes.len()];
                        // The elevated priority a system task gives: active_sys_enqueue links
                        // the task and enqueues a proxy entry at the task priority.
                        let _ = inner.schedule_process_sys_task(
                            process,
                            Priority::High,
                            (),
                            psflg::EXITING | psflg::FREE,
                        );
                        let state = process.input.state().load(Ordering::Relaxed);
                        let _ = process.fetch_sys_task(state, 0);
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_secs(8));
        stop.store(true, Ordering::Relaxed);
        for handle in proxies {
            handle.join().unwrap();
        }
    }
}

impl<T: Task> Drop for Scheduler<T> {
    // A scheduler never returns from process_main: a stopped one suspends inside
    // erts_schedule for good (`stop_suspended_scheduler`), so the threads are not joined. The
    // owner waits until every scheduler has suspended before it shuts the table down.
    // Port of erts/emulator/beam/erl_process.c (suspend_scheduler; erts_exit leaves the
    // scheduler threads suspended), OTP-29.1.1.
    fn drop(&mut self) {
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.wake_stopped_threads();
        for pool in &self.inner.dirty {
            pool.wake_all();
        }
        let current = std::thread::current().id();
        let mut on_worker = false;
        let threads = self.threads.get_mut().unwrap_or_else(|e| e.into_inner());
        // Schedulers that never started have nothing to suspend.
        let started = !threads.is_empty();
        self.inner.balance.wake_runq_supervisor();
        for handle in threads.iter() {
            on_worker |= handle.thread().id() == current;
        }
        // Dropping the handles detaches the threads.
        threads.clear();
        let schedulers = if started {
            ssi::aligned_sched_sleep_info().len()
                + self
                    .inner
                    .dirty
                    .iter()
                    .map(|pool| pool.threads.len())
                    .sum::<usize>()
        } else {
            0
        };
        let shutdown = move |inner: &Inner<T>| {
            let (count, all_suspended) = &inner.stop_suspended;
            let mut count = count.lock().unwrap_or_else(|e| e.into_inner());
            while *count < schedulers {
                count = all_suspended.wait(count).unwrap_or_else(|e| e.into_inner());
            }
            drop(count);
            inner.erts_db_shutdown();
            inner.table.scheduler_shutdown();
        };
        if on_worker {
            // The last handle dropped on a worker (a process exiting while the owner already
            // released its handle): that worker suspends only after this slice, and still
            // holds the cell of the exiting process. A helper thread waits for it (it holds its
            // own `Inner` reference, so the table stays alive).
            let inner = Arc::clone(&self.inner);
            let _ = std::thread::Builder::new()
                .name("sched-shutdown".into())
                .spawn(move || shutdown(&inner));
        } else {
            shutdown(&self.inner);
        }
    }
}

impl<T: Task> Scheduler<T> {
    /// Stop the workers and detach the table's processes without joining. The runtime keeps
    /// the scheduler for the VM lifetime, so its owner calls this at VM shutdown to break the
    /// runtime -> scheduler -> process -> runtime cycle; a worker blocked in a driver call
    /// cannot hold the caller up. The final `Drop` waits until the schedulers have suspended.
    pub fn release(&self) {
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.wake_stopped_threads();
        for pool in &self.inner.dirty {
            pool.wake_all();
        }
        self.inner.balance.wake_runq_supervisor();
        self.inner.table.release_all();
    }
}

/// `unset_psflags` of schedule_out_process for the state word `a` it starts from: the running
/// bits of the scheduler type, and on a normal scheduler `ERTS_PSFLG_DIRTY_ACTIVE_SYS` when the
/// process has GC delayed or disabled (`p_flags`, read under the main lock): the dirty GC is
/// delayed until the next collection asks for it again.
// Port of erts/emulator/beam/erl_process.c:6744-6763 (schedule_out_process: unset_psflags),
// OTP-29.1.1. A dirty scheduler's claim sets ERTS_PSFLG_RUNNING as well (claim_masked).
fn schedule_out_unset_psflags(a: u32, dirty_sched: bool, p_flags: u32) -> u32 {
    use arinsal_term::pflags::{F_DELAY_GC, F_DISABLE_GC};
    if dirty_sched {
        psflg::RUNNING | psflg::RUNNING_SYS | psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS
    } else if a & psflg::DIRTY_ACTIVE_SYS != 0 && p_flags & (F_DELAY_GC | F_DISABLE_GC) != 0 {
        psflg::RUNNING | psflg::RUNNING_SYS | psflg::DIRTY_ACTIVE_SYS
    } else {
        psflg::RUNNING | psflg::RUNNING_SYS
    }
}

/// schedule_out_process of a dirty scheduler for the process whose dirty job ended: the dirty
/// running bits go, then the state transition `p->state` asks for and the enqueue (another
/// dirty run queue, or a normal one). Dirty schedulers keep no reduction or run queue
/// counters. A process left inactive in no run queue reports `inactive` to the
/// runnable-process profiler under `ERTS_PROC_LOCK_STATUS`.
// Port of erts/emulator/beam/erl_process.c:9744 and :6695-6840 (erts_schedule,
// `!is_normal_sched`: schedule_out_process from `state`), OTP-29.1.1.
fn schedule_out_dirty<T: Task>(esdp: &ErtsSchedulerData<T>, process: &ProcRef<T>) {
    let inner: &Inner<T> = &esdp.run_queue;
    // erl_process.c:9725 (ERTS_PROC_LOCK_STATUS), taken only when profiling as on a normal
    // scheduler (sched_out_proc).
    let profiled = T::runnable_procs_profiled();
    let status = profiled.then(|| process.lock_status());
    // Port of erts/emulator/beam/erl_process.c:6807-6818 (schedule_out_process: `!runq` and
    // `!(n & (ACTIVE_SYS|DIRTY_ACTIVE_SYS)) && (!(n & ACTIVE) || (n & SUSPENDED))`),
    // OTP-29.1.1.
    let left_inactive = |n: u32| {
        n & (psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) == 0
            && (n & psflg::ACTIVE == 0 || n & psflg::SUSPENDED != 0)
    };
    let mut inactive = false;
    // Port of erts/emulator/beam/erl_process.c:6744-6747 (schedule_out_process: a dirty
    // scheduler unsets ERTS_PSFLG_DIRTY_RUNNING_SYS), OTP-29.1.1. A dirty system task that ran
    // is done; the DIRTY_CPU/IO_PROC bits were cleared when the slice started (run_slice), so
    // whatever is set now the slice asked for.
    process.input.state().fetch_and(
        !(psflg::DIRTY_ACTIVE_SYS | psflg::DIRTY_RUNNING_SYS),
        Ordering::AcqRel,
    );
    // Port of erts/emulator/beam/erl_process.c:9742-9780 and :6695-6840 (schedule_out_process
    // works from `state`: `ERTS_PSFLG_FREE` marks a process that finished its exit, the dirty
    // bits a dirty run queue, `ERTS_PSFLG_ACTIVE` a runnable process), OTP-29.1.1.
    let state = process.input.state().load(Ordering::Acquire);
    let unset = schedule_out_unset_psflags(state, true, 0);
    let prio = process.priority().index();
    if state & psflg::FREE != 0 {
        // Port of erts/emulator/beam/erl_process.c:14209 (erts_do_exit_process cancels the
        // process timer), OTP-29.1.1.
        inner.cancel_proc_timer(esdp, process);
        // A freed process is in no run queue (erl_process.c:14716 inactivated it); the dirty
        // running bits go (schedule_out_process unset_psflags).
        inactive = left_inactive(state & !unset);
        process.input.state().fetch_and(
            !(psflg::RUNNING | psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS),
            Ordering::SeqCst,
        );
    } else if state
        & !unset
        & (psflg::DIRTY_IO_PROC | psflg::DIRTY_CPU_PROC | psflg::DIRTY_ACTIVE_SYS)
        != 0
    {
        // Port of erts/emulator/beam/erl_process.c:9873 (schedule_out to a dirty run queue),
        // OTP-29.1.1.
        let kind = if state & !unset & psflg::DIRTY_IO_PROC != 0 {
            DirtyKind::Io
        } else {
            DirtyKind::Cpu
        };
        let entry = process.run_state().yield_running_dirty(
            kind,
            prio,
            process.user_priority().index(),
            unset,
            Ordering::Release,
        );
        inner.enqueue_dirty(Scheduled::at_prio(process, entry, prio), kind);
        // Port of erts/emulator/beam/erl_process.c:9763 (ensure signals are handled while
        // scheduled dirty), OTP-29.1.1.
        let state = process.input.state().load(Ordering::Acquire);
        if Inner::<T>::need_dirty_sig_handling(state) {
            inner.notify_dirty_signal_handler(process, Some(process.priority()));
        }
    } else {
        // Port of erts/emulator/beam/erl_process.c:6695-6800 and :10190 (schedule_out_process;
        // a finished dirty job moves the process back to a normal run queue), OTP-29.1.1.
        let (n, kind) = process.run_state().schedule_out_process(state, unset);
        if n & ANY_ACTIVE == 0 || kind == Enqueue::Not {
            inactive = left_inactive(n);
        } else {
            inner.add2runq(process, Some(kind), psflg::act_prio(n) as usize);
        }
    }
    if profiled && inactive {
        inner.profile_runnable_proc(process, false);
    }
    drop(status);
}

/// `beam_jit_wait_locked`: the running process waits, `ERTS_PSFLG_ACTIVE` cleared in its state
/// word `state`. The caller holds `ERTS_PROC_LOCKS_MSG_RECEIVE`, which every sender holds while
/// it enqueues: a signal enqueued after the receive's last fetch finds the process inactive
/// and schedules it (erts_proc_notify_new_message).
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1192-1196 (beam_jit_wait_locked:
// `erts_atomic32_read_band_relb(&c_p->state, ~ERTS_PSFLG_ACTIVE)`), OTP-29.1.1.
pub fn erts_wait_clear_active(state: &AtomicU32) {
    state.fetch_and(!psflg::ACTIVE, Ordering::Release);
}

/// `erts_set_proc_timer_term(c_p, tmo)` as `wait_timeout` reaches it: set the receive timer
/// of `c_p` (`timer` is `c_p->common.timer`, `pid` is `c_p->common.id`) at wheel position
/// `timeout_pos`, unless one is already set for this receive (`F_INSLPQUEUE`: the timer stays
/// set across the waits of one receive until the receiver cancels it). Called during the
/// slice, before the process clears `ERTS_PSFLG_ACTIVE` to wait. The timer goes on
/// `esdp->timer_wheel`, its id in the timer word before it can fire. The process is reached
/// through `c_p`, not through a borrow of `esdp->current_process`.
// Port of erts/emulator/beam/erl_hl_timer.c:2786-2830 (erts_set_proc_timer_term ->
// set_proc_timer_common -> create_tw_timer / create_hl_timer, called by
// jit/beam_jit_common.cpp:1208 beam_jit_wait_timeout while the process runs), OTP-29.1.1.
pub fn erts_set_proc_timer_term<T: Task>(
    timer: &ReceiveTimer,
    pid: Pid,
    esdp: &ErtsSchedulerData<T>,
    timeout_pos: u64,
) {
    // ERTS_HLT_ASSERT(c_p->common.timer == ERTS_PTMR_NONE); a later wait of the same receive
    // (F_INSLPQUEUE) keeps the timer that is already set.
    if timer.word.load(Ordering::Relaxed) != 0 {
        return;
    }
    // set_proc_timer_common: `esdp = erts_proc_sched_data(c_p)`, a normal scheduler; a
    // process never waits on a dirty scheduler.
    let Some(service) = esdp.timer_wheel.as_ref() else {
        panic!("a receive timer is set on a normal scheduler (set_proc_timer_common)");
    };
    // create_tw_timer / create_hl_timer: `receiver.proc = c_p`, `erts_proc_inc_refc(c_p)`.
    let Some(process) = esdp.run_queue.table.with_live_managed(pid, ProcRef::clone) else {
        panic!("a receive timer is set by a live process");
    };
    // `erts_atomic_set_relb(&c_p->common.timer, tmr)`: the timer can fire only in this
    // scheduler's later bump, after the store.
    let tmr =
        with_scheduler_timer_service(service, |wheel| wheel.insert_proc(timeout_pos, process));
    timer.word.store(tmr, Ordering::Release);
}

/// `erts_set_proc_timer_uword(c_p, tmo)` when the last suspend releases a receive timer.
/// Returns the new wheel position when a nonzero delay arms a timer.
// Port of erts/emulator/beam/erl_hl_timer.c:2808-2830 (erts_set_proc_timer_uword),
// OTP-29.1.1.
pub fn erts_set_proc_timer_uword<T: Task>(
    timer: &ReceiveTimer,
    pid: Pid,
    esdp: &ErtsSchedulerData<T>,
    timeout_ms: u64,
) -> Option<u64> {
    debug_assert_eq!(timer.word.load(Ordering::Relaxed), 0);
    if timeout_ms == 0 {
        // Arinsal represents ERTS' active F_TIMO state with the existing timed-out timer word.
        timer.word.store(PTMR_TIMEDOUT, Ordering::Release);
        return None;
    }
    let timeout_pos = receive_timeout_pos(timeout_ms);
    erts_set_proc_timer_term(timer, pid, esdp, timeout_pos);
    Some(timeout_pos)
}

/// Run one slice of a process on a dirty scheduler (no per-scheduler `Local`); its outcome is
/// in `p->state` for the next [`erts_schedule_dirty`].
// Port of erts/emulator/beam/beam_common.c:179 (erts_dirty_process_main: one dirty job),
// OTP-29.1.1.
fn run_slice<T: Task>(esdp: &ErtsSchedulerData<T>, process: &ProcRef<T>) {
    let kind = esdp
        .dirty_no
        .map(|(kind, _)| kind)
        .expect("a dirty scheduler has its pool");
    // Port of erts/emulator/beam/erl_process.c:10183 (schedule: `reds = context_reds` for
    // every process scheduled in), OTP-29.1.1.
    let budget = CONTEXT_REDS_SYS;
    let dirty_call_start = Instant::now();
    // Port of erts/emulator/beam/erl_nif.c:462 (erts_call_dirty_nif) and bif.c:5789
    // (erts_call_dirty_bif), OTP-29.1.1: the dirty call clears ERTS_PSFLG_DIRTY_CPU_PROC and
    // ERTS_PSFLG_DIRTY_IO_PROC when it starts; ERTS_PSFLG_DIRTY_RUNNING keeps the process in
    // its dirty state while it runs, and a bit set again by the slice asks for another one.
    process.input.state().fetch_and(
        !(psflg::DIRTY_CPU_PROC | psflg::DIRTY_IO_PROC),
        Ordering::AcqRel,
    );
    // Port of erts/emulator/beam/beam_common.c:206-302 (erts_dirty_process_main:
    // DIRTY_RUNNING_SYS runs the dirty system task then `goto do_dirty_schedule`; otherwise
    // erts_call_dirty_bif/nif then `goto context_switch` — never Erlang on a dirty scheduler).
    let dirty_running_sys =
        process.input.state().load(Ordering::Acquire) & psflg::DIRTY_RUNNING_SYS != 0;
    let mut cell = process.lock_main();
    // Port of erts/emulator/beam/erl_process.c:10288-10293 (erts_schedule: trace_schedule_in
    // with the main lock held, before erts_dirty_process_main runs the dirty call), OTP-29.1.1.
    {
        let mut c_p = CP::new(process, &mut cell);
        schedule_in_accounting(esdp);
        crate::msacc::erts_msacc_set_state(MsaccState::Emulator);
        let mut sys_calls = 0;
        let _ = T::schedule_in(&mut c_p, esdp, budget, &mut sys_calls);
    }
    let (ran_dirty_call, dirty_calls) = if !dirty_running_sys {
        // Port of erts/emulator/beam/beam_common.c:282 (erts_dirty_process_main copies
        // `c_p->arg_reg` into `esdp->registers->x_reg_array` before the dirty call), OTP-29.1.1.
        T::copy_in_registers(&mut CP::new(process, &mut cell), &esdp.registers);
        if let Some(job) = cell.task_mut().take_dirty_job(kind, &esdp.registers) {
            // Port of erts/emulator/beam/erl_nif.c:468-499 (erts_call_dirty_nif), OTP-29.1.1:
            // the job runs without the main lock, so a dirty signal handler can take it.
            drop(cell);
            let result = job();
            cell = process.lock_main();
            cell.task_mut().finish_dirty_job(result, &esdp.registers);
            let calls = match kind {
                DirtyKind::Cpu => {
                    let reds = erts_time2reds(dirty_call_start.elapsed())
                        .saturating_add(u64::from(esdp.virtual_reds()))
                        .min(i32::MAX as u64);
                    reds as u32
                }
                DirtyKind::Io => esdp.virtual_reds().saturating_add(1),
            };
            (true, calls)
        } else {
            (false, 0)
        }
    } else {
        (false, 0)
    };
    {
        let mut c_p = CP::new(process, &mut cell);
        // Port of erts/emulator/beam/beam_common.c:179-300 (erts_dirty_process_main:
        // DIRTY_RUNNING_SYS runs erts_execute_dirty_system_task on the switched-out process,
        // its roots the saved `arg_reg`, and `goto do_dirty_schedule` saves nothing; a dirty
        // call loads `reg` from `arg_reg` and `context_switch` saves it back), OTP-29.1.1.
        let mut calls = dirty_calls;
        if dirty_running_sys {
            T::run(&mut c_p, esdp, budget, &mut calls);
        } else {
            if !ran_dirty_call {
                T::run(&mut c_p, esdp, budget, &mut calls);
            }
            T::copy_out_registers(&mut c_p, &esdp.registers);
        }
        internal_sched_out_proc(&mut c_p, esdp, calls);
        crate::msacc::erts_msacc_set_state(MsaccState::Other);
    }
    erts_proc_sig_send_pending(esdp);
    drop(cell);
}

/// The schedule-in half of a normal `erts_schedule`: take the main lock of the selected
/// process, refresh the accounting caches, set `p->scheduler_data`, emit the schedule-in
/// trace events and run the `ERTS_PSFLG_RUNNING_SYS` work ([`Task::schedule_in`]). Returns
/// with the main lock held, which `process_main` keeps for the slice, and whether the
/// process executes; `false` (`goto sched_out_proc`) comes with the reductions the
/// schedule-in used in `calls`.
// Port of erts/emulator/beam/erl_process.c:10208-10450 (erts_schedule: `erts_proc_lock(p,
// ERTS_PROC_LOCK_MAIN)`, `p->scheduler_data = esdp`, trace_schedule_in, the RUNNING_SYS
// signal handling and system tasks, the GC check, then `return p` with the main lock held),
// OTP-29.1.1.
fn schedule_in<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    process: &ProcRef<T>,
    calls: &mut u32,
) -> (HeldMainLock, bool) {
    // `schedule_next` has synchronized the scheduler's accounting state with these flags.
    let mut cell = process.lock_main();
    let execute = {
        let mut c_p = CP::new(process, &mut cell);
        schedule_in_accounting(esdp);
        crate::msacc::erts_msacc_set_state(MsaccState::Emulator);
        // Port of erts/emulator/beam/erl_process.c:10232 (erts_schedule: `p->scheduler_data =
        // esdp` for a normal scheduler, before trace_schedule_in), OTP-29.1.1.
        if let Some(slot) = c_p.task().scheduler_data() {
            slot.set_scheduler(Some(esdp));
        }
        T::schedule_in(&mut c_p, esdp, esdp.run_queue.config.reductions, calls)
    };
    // Port of erts/emulator/beam/erl_process.c:10437-10447 (erts_schedule: `if (reds !=
    // context_reds) { actual_reds = context_reds - reds - esdp->virtual_reds;
    // esdp->virtual_reds = 0; ... ERTS_PROC_REDUCTIONS_EXECUTED(esdp, rq, prio, reds,
    // actual_reds); }`), OTP-29.1.1: a process that runs after its RUNNING_SYS work has the
    // work counted in its run queue here; `sched_out_proc` counts it at schedule-out.
    if execute && *calls != 0 {
        let inner = &esdp.run_queue;
        let context_reds = inner.config.reductions;
        let actual = u64::from(calls.saturating_sub(esdp.virtual_reds.replace(0)));
        let reds = context_reds.saturating_sub(*calls);
        if let Some(id) = esdp.worker {
            inner.balance.rqs[id.min(inner.balance.rqs.len() - 1)]
                .reductions_executed(process.user_priority().index(), i64::from(reds));
            owner_add(&inner.worker_stats[id].scheduler_reductions, actual);
            owner_add(&inner.worker_stats[id].reductions, actual);
        }
        if let Some(local) = esdp.local.as_deref() {
            local.reductions_executed(actual);
        }
        *calls = 0;
    }
    (cell.keep_locked(), execute)
}

/// The schedule-out of `c_p`, whose slice used `calls` reductions, that a normal and a dirty
/// `erts_schedule` share: `reds = actual_reds = calls - esdp->virtual_reds`, `p->reds +=
/// actual_reds`, then trace_schedule_out of a traced process. Process_main stored the slice's
/// state (`c_p->i`, `c_p->arity`, `c_p->fcalls`) before it called erts_schedule.
// Port of erts/emulator/beam/erl_process.c:9678-9718 (erts_schedule: `internal_sched_out_proc:`
// up to trace_schedule_out), OTP-29.1.1. `esdp->virtual_reds = 0` is at the next schedule-in
// (schedule_in_accounting).
fn internal_sched_out_proc<T: Task>(c_p: &mut CP<'_, T>, esdp: &ErtsSchedulerData<T>, calls: u32) {
    let actual_reds = calls.saturating_sub(esdp.virtual_reds.get());
    c_p.task().add_reds(u64::from(actual_reds));
    T::trace_schedule_out(c_p, esdp);
}

/// The schedule-out half of a normal `erts_schedule` (`sched_out_proc:` up to the unlock) of
/// the process `p` that just ran, its main lock `held` since the slice, in erts order: the
/// reductions (`reds`, `actual_reds`, `function_calls`, `p->reds`), trace_schedule_out,
/// `esdp->reductions`, schedule_out_process (one `p->state` cmpxchg, then the run queue
/// selected by select_enqueue_run_queue, its own `rq` locked), ERTS_PROC_REDUCTIONS_EXECUTED,
/// `esdp->current_process = NULL`, `p->scheduler_data = NULL` and the main lock released.
/// Returns with `rq` locked, as schedule_out_process does.
// Port of erts/emulator/beam/erl_process.c:9660-9790 (erts_schedule: `internal_sched_out_proc:`
// on a normal scheduler) and :6695-6840 (schedule_out_process, is_normal_sched), OTP-29.1.1.
fn sched_out_proc<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    p: &ProcRef<T>,
    held: HeldMainLock,
    calls: u32,
    fcalls: &mut u32,
    rq: &mut run_queue::RqHold<'_, T>,
) {
    let inner: &Inner<T> = &esdp.run_queue;
    let local = esdp
        .local
        .as_deref()
        .expect("a normal scheduler has its local state");
    let id = local.worker_id;
    let stats = &inner.worker_stats[id];
    let mut cell = p.resume_main(held);
    // erl_process.c:9678-9687 (`reds = actual_reds = calls - esdp->virtual_reds`, at least
    // ERTS_PROC_MIN_CONTEXT_SWITCH_REDS_COST = CONTEXT_REDS/10, erl_process.h:529).
    // `esdp->virtual_reds = 0` is at the next schedule-in (schedule_in_accounting); nothing
    // adds to it in between.
    let actual = calls.saturating_sub(esdp.virtual_reds.get());
    let reds = actual.max(CONTEXT_REDS_SYS / 10);
    // erl_process.c:9690-9694 (`fcalls = erts_atomic32_add_read_acqb(&function_calls, reds)`
    // when erts_sched_poll_enabled()).
    if erts_sched_poll_enabled().is_some() {
        *fcalls = FUNCTION_CALLS
            .fetch_add(reds, Ordering::AcqRel)
            .wrapping_add(reds);
    }
    let p_flags = {
        let mut c_p = CP::new(p, &mut cell);
        internal_sched_out_proc(&mut c_p, esdp, calls);
        c_p.task().p_flags()
    };
    // erl_process.c:9725 (ERTS_PROC_LOCK_STATUS): it keeps the `inactive` of the runnable
    // process profiler ahead of the `active` of a sender that finds the process inactive;
    // nothing else under it here needs it, so it is taken only when profiling.
    let profiled = T::runnable_procs_profiled();
    let status = profiled.then(|| p.lock_status());
    // erl_process.c:9739 (`esdp->reductions += reds`).
    owner_add(&stats.scheduler_reductions, u64::from(reds));
    // erl_process.c:9744 (schedule_out_process "returns with rq locked", the process enqueued
    // on it). The lock covers the enqueue of the slice that just ended up to the dequeue, so a
    // thief (trylock EBUSY) cannot take the process between the two.
    // erl_process.c:9737 (`state = erts_atomic32_read_nob(&p->state)`), passed on to
    // schedule_out_process, which returns the word it stored.
    let state = p.input.state().load(Ordering::Relaxed);
    let (own, state) = schedule_out_process(esdp, local, p, state, p_flags, profiled);
    rq.lock();
    if let Some(next) = own {
        rq.locked().push(next);
    }
    // erl_process.c:9748 (ERTS_PROC_REDUCTIONS_EXECUTED(esdp, rq, usr_prio, reds,
    // actual_reds), erl_process.h:529).
    inner.balance.rqs[id].reductions_executed(psflg::usr_prio(state) as usize, i64::from(reds));
    owner_add(&stats.reductions, u64::from(actual));
    local.reductions_executed(u64::from(actual));
    drop(status);
    // erl_process.c:9753-9761 (`esdp->current_process = NULL; p->scheduler_data = NULL;
    // erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN|...)`).
    *esdp.current_process.borrow_mut() = None;
    {
        let mut c_p = CP::new(p, &mut cell);
        if let Some(slot) = c_p.task().scheduler_data() {
            slot.set_scheduler(None);
        }
    }
    drop(cell);
    // erl_process.c:9770 (ERTS_MSACC_SET_STATE_CACHED(ERTS_MSACC_STATE_OTHER) after the unlock).
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
}

/// schedule_out_process of a normal scheduler for the process `p` it ran (`p_flags` read
/// under the main lock): the state transition `p->state` asks for, then the run queue
/// select_enqueue_run_queue picks. Returns the entry for this scheduler's own run queue,
/// which the caller pushes with it locked; an entry for another run queue (bound elsewhere,
/// emigrating, or dirty) is enqueued here. A process left inactive in no run queue reports
/// `inactive` to the runnable-process profiler (`profiled`, ERTS_PROC_LOCK_STATUS held).
// Port of erts/emulator/beam/erl_process.c:6695-6840 (schedule_out_process, is_normal_sched)
// and :6600-6680 (select_enqueue_run_queue), OTP-29.1.1. `state` is the caller's read of
// `p->state` (`*statep`); the word stored is returned with the entry.
fn schedule_out_process<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    local: &Local<T>,
    p: &ProcRef<T>,
    state: u32,
    p_flags: u32,
    profiled: bool,
) -> (Option<Scheduled<T>>, u32) {
    let inner: &Inner<T> = &esdp.run_queue;
    // Port of erts/emulator/beam/erl_process.c:6807-6818 (`!runq` and
    // `!(n & (ACTIVE_SYS|DIRTY_ACTIVE_SYS)) && (!(n & ACTIVE) || (n & SUSPENDED))`).
    let left_inactive = |n: u32| {
        n & (psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) == 0
            && (n & psflg::ACTIVE == 0 || n & psflg::SUSPENDED != 0)
    };
    let unset = schedule_out_unset_psflags(state, false, p_flags);
    let prio = psflg::act_prio(state) as usize;
    let mut inactive = false;
    let mut own = None;
    let mut stored = state & !unset;
    if state & psflg::FREE != 0 {
        // Port of erts/emulator/beam/erl_process.c:14209 (erts_do_exit_process cancels the
        // process timer), OTP-29.1.1.
        inner.cancel_proc_timer(esdp, p);
        // A freed process is in no run queue (erl_process.c:14716 inactivated it).
        inactive = left_inactive(state & !unset);
    } else if state
        & !unset
        & (psflg::DIRTY_IO_PROC | psflg::DIRTY_CPU_PROC | psflg::DIRTY_ACTIVE_SYS)
        != 0
    {
        // Port of erts/emulator/beam/erl_process.c:6489-6529 and :6640-6656
        // (check_dirty_enqueue_in_prio_queue, select_enqueue_run_queue to a dirty run queue;
        // the queue is chosen from the word the change stores, `n &= ~unset_psflags`).
        let kind = if state & !unset & psflg::DIRTY_IO_PROC != 0 {
            DirtyKind::Io
        } else {
            DirtyKind::Cpu
        };
        let entry = p.run_state().yield_running_dirty(
            kind,
            prio,
            psflg::usr_prio(state) as usize,
            unset,
            Ordering::Release,
        );
        inner.enqueue_dirty(Scheduled::at_prio(p, entry, prio), kind);
        // Port of erts/emulator/beam/erl_process.c:9763 (ensure signals are handled while
        // scheduled dirty), OTP-29.1.1.
        let state = p.input.state().load(Ordering::Acquire);
        if Inner::<T>::need_dirty_sig_handling(state) {
            inner.notify_dirty_signal_handler(p, Some(p.priority()));
        }
    } else {
        // Port of erts/emulator/beam/erl_process.c:6695-6800 (schedule_out_process: one
        // cmpxchg clears the running bits, keeps or clears ERTS_PSFLG_ACTIVE_SYS and decides
        // the entry of a process still active). A receive timer that fired during the slice
        // kept ERTS_PSFLG_ACTIVE in beam_jit_wait_locked (beam_jit_common.cpp:1192-1196),
        // or found the process inactive under the MSG_RECEIVE lock and scheduled it
        // (erl_hl_timer.c:692 proc_timeout_common).
        let (n, kind) = p.run_state().schedule_out_process(state, unset);
        stored = n;
        if n & ANY_ACTIVE == 0 || kind == Enqueue::Not {
            // Waiting, or already queued at this or a higher priority (a proxy entry, or the
            // entry a sender made for ERTS_PSFLG_ACTIVE_SYS): that entry runs it. A suspended
            // process is in no run queue.
            inactive = left_inactive(n);
        } else {
            // `enq_prio`: the actual priority of the stored word (check_enqueue_in_prio_queue).
            let enq_prio = psflg::act_prio(n) as usize;
            let next = Scheduled::at_prio(p, kind, enq_prio);
            // Port of erts/emulator/beam/erl_process.c:6801-6826 (schedule_out_process:
            // `runq = select_enqueue_run_queue(...)`; another run queue is locked, enqueued
            // on and notified, smp_notify_inc_runq), OTP-29.1.1.
            let runq = inner.select_enqueue_run_queue(p, enq_prio);
            if runq == local.worker_id {
                own = Some(next);
            } else {
                inner.run_queues[runq].push(next);
                inner.wake_scheduler(runq);
            }
        }
    }
    if profiled && inactive {
        inner.profile_runnable_proc(p, false);
    }
    (own, stored)
}

/// One slice of `c_p` on a normal scheduler, its main lock `held` by `erts_schedule`; returns
/// the lock still held and the reductions the slice used (`calls`). Its outcome is in
/// `p->state` for the next `erts_schedule(esdp, p, calls)`. The registers are saved by the
/// switch-out itself, not here: `context_switch_simplified` copies the `c_p->arity` live ones
/// out, `do_schedule` saves nothing (erts_hibernate has filled `c_p->arg_reg` already).
// Port of erts/emulator/beam/jit/arm/process_main.cpp:93-162, 235 (process_main:
// copy_in_registers after erts_schedule returns; copy_out_registers only in
// context_switch_simplified_local), OTP-29.1.1.
fn run_process<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    process: &ProcRef<T>,
    held: HeldMainLock,
) -> (HeldMainLock, u32) {
    let budget = esdp.run_queue.config.reductions;
    let mut cell = process.resume_main(held);
    let mut calls = 0;
    {
        let mut c_p = CP::new(process, &mut cell);
        T::copy_in_registers(&mut c_p, &esdp.registers);
        T::run(&mut c_p, esdp, budget, &mut calls);
    }
    (cell.keep_locked(), calls)
}

/// The `execute_process:` step of `erts_schedule`: the state transition that starts running
/// the dequeued entry's process, `false` for a stale entry (the process is not runnable, or
/// runs elsewhere), which the caller drops before it picks again.
// Port of erts/emulator/beam/erl_process.c:10046-10110 (erts_schedule: execute_process;
// clear_proc_dirty_queue_bit on a dirty scheduler, then the psflg_band_mask transition, which
// sets ERTS_PSFLG_DIRTY_RUNNING for a dirty scheduler), OTP-29.1.1.
fn execute_process<T: Task>(item: &mut Scheduled<T>, dirty: Option<DirtyKind>) -> bool {
    let proxy = item.kind == Enqueue::Proxy;
    let (runs, state) = match dirty {
        Some(kind) => {
            item.process
                .clear_dirty_queue_bit(usize::from(item.prio), kind);
            item.process.run_state().claim_dirty(proxy)
        }
        None => item
            .process
            .run_state()
            .claim(proxy, usize::from(item.prio)),
    };
    // Port of erts/emulator/beam/erl_process.c:10142-10154 (erts_schedule: an inactive free
    // process reached by its own entry, not a proxy: erts_proc_dec_refc of the reference
    // erts_continue_exit_process took because the entry was still queued), OTP-29.1.1. The
    // entry owns that reference now; a dirty entry already owned one, which goes at once
    // (the dirty scheduler's erts_proc_dec_refc at :10170 is the entry's own).
    if !runs && !proxy && state & (psflg::ACTIVE | psflg::FREE) == psflg::FREE {
        let exit_refc = item.process.adopt_exit_refc();
        if item.count.is_none() {
            item.count = Some(exit_refc);
        } else {
            drop(exit_refc);
        }
    }
    runs
}

/// Update the process's last scheduler and record its selection when statistics are enabled.
// Port of erts/emulator/beam/erl_process.c:10208-10224 (schedule), OTP-29.1.1.
fn record_sched_stat<T: Task>(process: &Process<T>, scheduler_id: usize) {
    if sched_stat::enabled() {
        let scheduler_id = scheduler_id + 1;
        let previous_scheduler = process
            .sched_stat_scheduler_id
            .swap(scheduler_id, Ordering::Relaxed);
        sched_stat::record_execution(
            process.user_priority().index(),
            previous_scheduler != 0 && previous_scheduler != scheduler_id,
        );
    }
}

/// `erts_set_aux_work_timeout(ix, type, enable)` as the allocator calls it: the type update,
/// then `setup_aux_work_timer(erts_get_scheduler_data())` when the timer has to start.
// Port of erts/emulator/beam/erl_process.c:2892 (erts_set_aux_work_timeout) and :2882
// (setup_aux_work_timer), OTP-29.1.1.
fn erts_set_aux_work_timeout<T: Task>(ix: usize, type_: u32, enable: bool) -> u32 {
    let (old, setup) = aux_work_tmo::erts_set_aux_work_timeout(ix, type_, enable);
    if setup
        && erts_get_scheduler_data::<T, _>(|esdp| esdp.run_queue.setup_aux_work_timer(esdp))
            .is_none()
    {
        // No `esdp`: set_aux_work_flags_wakeup_nob(ERTS_SCHED_SLEEP_INFO_IX(0), SET_TMO).
        ssi::set_aux_work_flags_wakeup_nob(
            &ssi::aligned_sched_sleep_info()[1],
            ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO,
        );
    }
    old
}

/// Result of [`Task::erts_async_ready_clean`] (`ERTS_ASYNC_READY_*`, erl_async.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsyncReadyClean {
    /// The ready queue and its retired nodes are clean.
    Clean,
    /// The queue has work that can be drained immediately.
    Dirty,
    /// Queue node reclamation waits for the saved thread-progress value.
    NeedThrProgress(u64),
}

/// `erts_break_requested` (sys.c): set by the signal dispatcher on SIGINT, handled by the
/// standard aux thread.
static ERTS_BREAK_REQUESTED: AtomicU32 = AtomicU32::new(0);

/// `ERTS_BREAK_REQUESTED`.
// Port of erts/emulator/beam/sys.h:577 (ERTS_BREAK_REQUESTED), OTP-29.1.1.
pub fn erts_break_requested() -> bool {
    ERTS_BREAK_REQUESTED.load(Ordering::Relaxed) != 0
}

/// `ERTS_SET_BREAK_REQUESTED` / `ERTS_UNSET_BREAK_REQUESTED`.
// Port of erts/emulator/sys/unix/sys.c:125-128, OTP-29.1.1.
pub fn erts_set_break_requested(requested: bool) {
    ERTS_BREAK_REQUESTED.store(u32::from(requested), Ordering::Relaxed);
}

/// Wake the standard aux thread.
// Port of erts/emulator/beam/erl_process.c (erts_aux_thread_poke), OTP-29.1.1.
pub fn erts_aux_thread_poke() {
    if let Some(ssi) = ssi::aligned_sched_sleep_info().first() {
        ssi::erts_sched_poke(ssi, aux_poll_interrupt);
    }
}

/// A finished async job was put on the ready queue of normal scheduler `no` (one-based):
/// `set_aux_work_flags_wakeup_nob(ERTS_SCHED_SLEEP_INFO_IX(no - 1), ASYNC_READY)`.
///
/// Port of erts/emulator/beam/erl_process.c:1992 (erts_notify_check_async_ready_queue),
/// OTP-29.1.1: the `notify` callback of each async ready queue.
pub fn erts_notify_check_async_ready_queue(no: usize) {
    if let Some(ssi) = ssi::aligned_sched_sleep_info().get(no) {
        ssi::set_aux_work_flags_wakeup_nob(ssi, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY);
    }
}

// Port of erts/emulator/beam/erl_process.c:2079 (erts_alloc_notify_delayed_dealloc), OTP-29.1.1.
fn erts_alloc_notify_delayed_dealloc<T: Task>(instance: usize) {
    let flags = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
    if erts_get_scheduler_data::<T, _>(|esdp| {
        if esdp.sched_type.is_dirty() {
            return false;
        }
        esdp.aux_work_data
            .schedule_aux_work_wakeup(esdp, instance, flags);
        true
    }) != Some(true)
    {
        ssi::set_aux_work_flags_wakeup_relb(&ssi::aligned_sched_sleep_info()[instance], flags);
    }
}

// Port of erts/emulator/beam/erl_process.c:2092
// (erts_alloc_ensure_handle_delayed_dealloc_call), OTP-29.1.1.
fn erts_alloc_ensure_handle_delayed_dealloc_call(instance: usize) {
    ssi::set_aux_work_flags_wakeup_nob(
        &ssi::aligned_sched_sleep_info()[instance],
        ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD,
    );
}

/// A scheduler of a stopped runtime suspends here for good: it stops holding back thread
/// progress, counts itself suspended for the owner waiting in `Scheduler::drop`, and sleeps.
// Port of erts/emulator/beam/erl_process.c (suspend_scheduler: erts_thr_progress_active(esdp,
// 0), erts_thr_progress_prepare_wait, the schdlr_sspnd counts and the wait on the
// scheduler's sleep event; erts_exit never wakes it), OTP-29.1.1.
fn stop_suspended_scheduler<T: Task>(esdp: &ErtsSchedulerData<T>) -> ! {
    if let Some(id) = esdp.worker {
        esdp.run_queue.balance.rqs[id].set_executing(false);
    }
    if esdp.thr_progress_data.is_some() {
        thr_progress::scheduler_prepare_wait();
    }
    let (count, all_suspended) = &esdp.run_queue.stop_suspended;
    *count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    all_suspended.notify_all();
    match esdp.worker {
        Some(id) => loop {
            esdp.run_queue.ssi[id].event.wait();
        },
        None => {
            let (kind, index) = esdp.dirty_no.expect("a dirty scheduler has its pool");
            let ssi = &esdp.run_queue.dirty[kind.index()].threads[index].ssi;
            loop {
                ssi.event.wait();
            }
        }
    }
}

/// `erts_schedule(esdp, p, calls)` of a normal scheduler, one function as in erts: the
/// schedule-out of `p` (the process that ran last, its main lock held, `calls` its reductions;
/// `sched_out_proc:`), then `check_activities_to_run` (CPU binding, aux work, timers, balance,
/// ports, the dequeue, the schedule-in). Every path without a process to run, and a schedule-in
/// that ended in `goto sched_out_proc`, continues the loop; it returns the process selected
/// with its main lock held and never returns without one: on a stopped runtime the scheduler
/// suspends inside it for good.
// Port of erts/emulator/beam/erl_process.c:9607-10450 (erts_schedule, with the label
// `check_activities_to_run` as the loop head and :9853-9866 continue_check_activities_to_run:
// ERTS_RUNQ_FLG_CHK_CPU_BIND -> erts_sched_check_cpu_bind), OTP-29.1.1.
fn erts_schedule<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    mut p: Option<(ProcPtr<T>, HeldMainLock)>,
    mut calls: u32,
) -> (ProcPtr<T>, HeldMainLock) {
    debug_assert!(
        esdp.dirty_no.is_none(),
        "erts_schedule_dirty serves dirty schedulers"
    );
    let inner: &Inner<T> = &esdp.run_queue;
    let id = esdp.worker.expect("a normal scheduler has its number");
    // erl_process.c:9640 (`rq = erts_get_runq_current(esdp)`): this scheduler's run queue,
    // its counters and flags, found once.
    let own_rq = &inner.run_queues[id];
    let rqb = &inner.balance.rqs[id];
    let local = esdp
        .local
        .as_deref()
        .expect("a normal scheduler has its local state");
    let managed_thread = esdp
        .thr_progress_data
        .as_ref()
        .expect("a normal scheduler is a managed thread");
    let timer_service = esdp
        .timer_wheel
        .as_ref()
        .expect("a normal scheduler has its timer wheel");
    // erl_process.c:9612 (`int fcalls = 0`): the function_calls total the schedule-out reads,
    // checked by every pass of this call.
    let mut fcalls = 0;
    // Port of erts/emulator/beam/erl_process.c:9666-9668 (erts_schedule: `if
    // (esdp->pending_signal.sig) erts_proc_sig_send_pending(p, esdp)` once, at entry, with only
    // the main lock of `p` held), OTP-29.1.1: the send may look the receiver up, which needs this
    // scheduler's local state, not yet borrowed here. `goto sched_out_proc` does not send again.
    if p.is_some() {
        erts_proc_sig_send_pending(esdp);
    }
    // erts_schedule keeps rq->mtx across the jump from scheduler_wait back
    // to check_activities_to_run, until a path explicitly releases it.
    let mut rq = run_queue::RqHold::new(own_rq);
    'check_activities_to_run: loop {
        if esdp.run_queue.stopped.load(Ordering::Acquire) {
            // A stop never drops a finished slice.
            if let Some((p, held)) = p.take() {
                sched_out_proc(esdp, &p, held, calls, &mut fcalls, &mut rq);
            }
            rq.unlock();
            stop_suspended_scheduler(esdp);
        }
        // The schedule-out half of the slice that just ran comes first; every `None` below
        // happens after it.
        match p.take() {
            Some((p, held)) => sched_out_proc(esdp, &p, held, calls, &mut fcalls, &mut rq),
            // erts_schedule(NULL, ...) and scheduler_wait both continue with rq locked.
            None => rq.lock(),
        }
        calls = 0;
        // Port of erts/emulator/beam/erl_process.c:9803 (check_time_reds) and
        // erl_time_sup.c (erts_get_monotonic_time resets check_time_reds), OTP-29.1.1: a
        // busy scheduler reads the clock once per ERTS_CHECK_TIME_REDS reductions.
        let check_time = local.check_time_reds.get() >= CONTEXT_REDS_SYS;
        // erts_bump_timers runs with the run queue unlocked, and only once a timer is due.
        inner.poll_timers_with(timer_service, local, check_time, &mut || rq.unlock());
        rq.lock();
        // Port of erts/emulator/beam/erl_process.c:9812-9822 (check_activities_to_run:
        // check_balance and immigrate), OTP-29.1.1.
        if rqb.check_balance_reds.load(Ordering::Relaxed) <= 0 {
            // check_balance unlocks the run queue while it computes.
            rq.unlock();
            inner.balance.check_balance(id);
            rq.lock();
        }
        if inner.balance.path_flags(id) & balance::IMMIGRATE_QMASK != 0 {
            // Port of erts/emulator/beam/erl_process.c:4115 (immigrate: erts_runq_unlock(c_rq) first,
            // it returns with c_rq locked), OTP-29.1.1.
            rq.unlock();
            inner.immigrate(local);
            rq.lock();
        }
        // erl_process.c:9833 (`continue_check_activities_to_run:`): the label the sys-schedule,
        // steal and suspend paths return to, past the timers and the balance check.
        'continue_check_activities_to_run: loop {
            // Port of erts/emulator/beam/erl_process.c:9841-9854 (continue_check_activities_to_run:
            // ERTS_RUNQ_FLG_SUSPENDED or ERTS_RUNQ_FLG_MSB_EXEC → unset EXEC, suspend_scheduler,
            // set EXEC; ERTS_RUNQ_FLG_CHK_CPU_BIND → unset it, erts_sched_check_cpu_bind),
            // OTP-29.1.1. Under blocked multi-scheduling scheduler 1 passes here on every pass;
            // msb_scheduler_type_switch keeps it running unless dirty work takes over.
            let flags = rqb.flags.load(Ordering::Acquire);
            if flags & (balance::FLG_CHK_CPU_BIND | balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC)
                != 0
            {
                if flags & (balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC) != 0 {
                    rqb.set_executing(false);
                    suspend_scheduler(esdp, local, managed_thread, timer_service, &mut rq);
                    rqb.set_executing(true);
                    // A stopped runtime suspends this scheduler for good at the top of
                    // erts_schedule; otherwise erts continues with the run queue locked, so a
                    // scheduler 1 that dirty work handed back to executes before it can switch
                    // again.
                    if inner.stopped.load(Ordering::Acquire) {
                        continue 'check_activities_to_run;
                    }
                }
                if flags & balance::FLG_CHK_CPU_BIND != 0 {
                    erts_sched_chk_cpu_bind_flag(esdp);
                }
            }
            // Port of erts/emulator/beam/erl_process.c:9857-9866 (`leader_update =
            // erts_thr_progress_update(...); aux_work = read(ssi->aux_work); if (aux_work |
            // leader_update) { erts_runq_unlock; leader_update; handle_aux_work; erts_runq_lock
            // }`), OTP-29.1.1.
            thr_progress::scheduler_progress(managed_thread, &mut rq);
            let aux_work = inner.ssi[id].aux_work.load(Ordering::Acquire);
            if aux_work != 0 {
                rq.unlock();
                // erl_process.c:9864 discards the result before selecting runnable work.
                let _ = inner.handle_aux_work(
                    Some(esdp),
                    &esdp.aux_work_data,
                    managed_thread,
                    aux_work,
                    false,
                );
                rq.lock();
            }
            // erl_process.c:9871 (`flags = ERTS_RUNQ_FLGS_GET_NOB(rq)`) and :9881
            // (`runq_got_work_to_execute_flags(flags)`).
            let item = 'item: {
                if !rqb.has_runnable_work() {
                    // Port of erts/emulator/beam/erl_process.c:9881-9942 (prepare for scheduler
                    // wait: wakeup_other cleared, suspended → back to the flags, INACTIVE →
                    // empty_runq, otherwise try_steal_task, the suspend check after it, then
                    // scheduler_wait), OTP-29.1.1.
                    local.wakeup_other.set(0);
                    local.wakeup_other_reds.set(0);
                    let flags = rqb.flags.load(Ordering::Acquire);
                    if flags & balance::FLG_SUSPENDED != 0 {
                        continue 'continue_check_activities_to_run;
                    }
                    if flags & balance::FLG_INACTIVE != 0 {
                        inner.balance.empty_runq(id);
                    } else {
                        // Port of erts/emulator/beam/erl_process.c:4646-4658 (try_steal_task:
                        // `flags = empty_runq_get_old_flags(rq); if (flags &
                        // ERTS_RUNQ_FLG_SUSPENDED) return 0; erts_runq_unlock(rq)`), OTP-29.1.1.
                        let old = inner.balance.empty_runq(id);
                        if old & balance::FLG_SUSPENDED == 0 {
                            rq.unlock();
                            match inner.try_steal_task(local) {
                                // The stolen entry goes through execute_process like a local one.
                                Some(Stolen::Process(mut found)) => {
                                    if execute_process(&mut found, None) {
                                        break 'item found;
                                    }
                                    // A stale entry: pick_next_process with rq locked.
                                    rq.lock();
                                    continue 'continue_check_activities_to_run;
                                }
                                Some(Stolen::Port) => {
                                    rq.lock();
                                    continue 'continue_check_activities_to_run;
                                }
                                None => {}
                            }
                            // Port of erts/emulator/beam/erl_process.c:4717-4719
                            // (try_steal_task: `end_try_steal_task: erts_runq_lock(rq); return
                            // runq_got_work_to_execute(rq)`), OTP-29.1.1.
                            rq.lock();
                            if rqb.has_runnable_work() {
                                continue 'continue_check_activities_to_run;
                            }
                        }
                        // Port of erts/emulator/beam/erl_process.c:9915-9930 (the suspend check
                        // after try_steal_task: suspended, or blocked multi-scheduling with dirty
                        // work and no halt; non_empty_runq, then "Go suspend..."), OTP-29.1.1.
                        let flags = rqb.flags.load(Ordering::Acquire);
                        if flags & balance::FLG_SUSPENDED != 0
                            || (flags & (balance::FLG_HALTING | balance::FLG_MSB_EXEC)
                                == balance::FLG_MSB_EXEC
                                && inner.have_dirty_work())
                        {
                            inner.balance.non_empty_runq(id);
                            continue 'continue_check_activities_to_run;
                        }
                    }
                    // Port of erts/emulator/beam/erl_process.c:9938-9943 (erts_schedule), OTP-29.1.1.
                    rqb.set_executing(false);
                    scheduler_wait(esdp, &mut fcalls, &mut rq);
                    rqb.set_executing(true);
                    inner.balance.non_empty_runq(id);
                    continue 'check_activities_to_run;
                }
                // Port of erts/emulator/beam/erl_process.c:9946-9949 (`is_normal_sched && fcalls >
                // (2 * context_reds) && prepare_for_sys_schedule(esdp)`), OTP-29.1.1.
                if fcalls > 2 * inner.config.reductions
                    && let Some(set) = prepare_for_sys_schedule()
                {
                    // Port of erts/emulator/beam/erl_process.c:9953-9971 (erts_runq_unlock around
                    // erts_check_io and the timer bump, `fcalls = 0`, clear_sys_scheduling, then
                    // `goto continue_check_activities_to_run`), OTP-29.1.1.
                    rq.unlock();
                    set.poll.poll(Some(Duration::ZERO));
                    inner.poll_timers(timer_service, local, true);
                    rq.lock();
                    fcalls = 0;
                    clear_sys_scheduling();
                    continue 'continue_check_activities_to_run;
                }
                // Port of erts/emulator/beam/erl_process.c:9973-9974 (`if (flags &
                // ERTS_RUNQ_FLG_MISC_OP) exec_misc_ops(rq)`), OTP-29.1.1.
                if own_rq.misc_ops_pending() {
                    let ops = rq.locked().detach_misc_ops(run_queue::MISC_OPS_PER_PASS);
                    if ops.is_some() {
                        rq.unlock();
                        run_queue::raw::execute_misc_ops(ops);
                        rq.lock();
                    }
                }
                // Hold the run-queue lock across the wakeup check. A scheduler woken here
                // must not steal the process this scheduler is about to run.
                // Port of erts/emulator/beam/erl_process.c:9976 (`runq_get_wakeup_other_params(rq)
                // ->check(rq, flags)`), OTP-29.1.1.
                wakeup_other_check(inner, local);
                // Port of erts/emulator/beam/erl_process.c:9977-9986 (find a new port to run:
                // `if (flags & PORT_BIT) { erts_port_task_execute(rq, ...); if (flags &
                // ERTS_RUNQ_FLG_HALTING) goto check_activities_to_run; }`), OTP-29.1.1. Port
                // execution releases the run queue, so another scheduler can steal a port while
                // this one is inside erts_port_task_execute.
                let flags = rqb.flags.load(Ordering::Acquire);
                if rqb.len(balance::PORT_PRIO_LEVEL) > 0 {
                    rq.unlock();
                    if !local.profile_active.get() {
                        let count = inner.active_schedulers.fetch_add(1, Ordering::Relaxed) + 1;
                        local.profile_active.set(true);
                        profile_scheduler_transition::<T>(id, true, count);
                    }
                    inner.execute_port(local);
                    // Dequeue holds the run queue again so a concurrent steal cannot take the
                    // process this scheduler is about to run.
                    rq.lock();
                    if flags & balance::FLG_HALTING != 0 {
                        continue 'check_activities_to_run;
                    }
                }
                // Port of erts/emulator/beam/erl_process.c:9988-10020 (pick_next_process), OTP-29.1.1:
                // one list per priority; bound processes sit in it like any other. A stale entry
                // is dropped and `goto pick_next_process` with rq still locked (:10046-10170,
                // execute_process); no process at all is `goto check_activities_to_run` (:10014).
                loop {
                    match rq.locked().pop_next() {
                        Some(mut found) => {
                            if execute_process(&mut found, None) {
                                break 'item found;
                            }
                        }
                        None => continue 'check_activities_to_run,
                    }
                }
            };
            // The chosen process is off the run queue. Release the lock for the slice so another
            // scheduler can steal work that is still queued (erts_runq_unlock after
            // execute_process).
            rq.unlock();
            let process = item.process;
            // Port of erts/emulator/beam/erl_process.c:10170-10180 and :10208-10224 (erts_schedule:
            // `rq->procs.context_switches++`, `esdp->current_process = p`, the sched_stat
            // record), OTP-29.1.1.
            record_sched_stat(&process, id);
            owner_add(&inner.worker_stats[local.worker_id].context_switches, 1);
            if !local.profile_active.get() {
                let count = inner.active_schedulers.fetch_add(1, Ordering::Relaxed) + 1;
                local.profile_active.set(true);
                profile_scheduler_transition::<T>(id, true, count);
            }
            *esdp.current_process.borrow_mut() = Some(process);
            let mut in_calls = 0;
            let (held, execute) = schedule_in(esdp, &process, &mut in_calls);
            if execute {
                return (process, held);
            }
            // erl_process.c:10370-10427 (`goto sched_out_proc`): the schedule-in work used the
            // process's reductions or left it dirty work; it is scheduled out without running.
            calls = in_calls;
            p = Some((process, held));
            continue 'check_activities_to_run;
        }
    }
}

/// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)` as the generated
/// `process_main` calls it: `esdp` is NULL (a normal scheduler, found with
/// `erts_get_scheduler_data()`), `p` the process whose slice just ended with its main lock
/// held (NULL in the first call), `scheduler_data` the `p->scheduler_data` the caller read
/// (`None` with `p` NULL), `calls` its reductions. Returns the next process with its main
/// lock held; never NULL.
// Port of erts/emulator/beam/erl_process.c:9607-9660 (erts_schedule: `is_normal_sched =
// !esdp`, `esdp = p->scheduler_data` or erts_get_scheduler_data(), `ASSERT(esdp->current_process
// == p)`), OTP-29.1.1.
pub fn erts_schedule_c_abi<T: Task>(
    p: *mut T,
    scheduler_data: Option<SchedDataAddr<T>>,
    calls: i32,
) -> *mut T {
    let schedule = |esdp: &ErtsSchedulerData<T>| {
        let previous = (!p.is_null()).then(|| proc_ref::raw::current_process_held(esdp, p));
        debug_assert!(calls >= 0, "erts_schedule: calls >= 0");
        let (next, held) = erts_schedule(esdp, previous, calls as u32);
        let mut cell = next.resume_main(held);
        let task: *mut T = CP::new(&next, &mut cell).task();
        // `esdp->current_process` keeps the process; its main lock stays held.
        let _ = cell.keep_locked();
        task
    };
    match scheduler_data {
        Some(esdp) => sched_data_key::erts_proc_sched_data_addr(esdp, schedule),
        None => sched_data_key::erts_get_scheduler_data::<T, _>(schedule),
    }
    .expect("erts_schedule runs on a normal scheduler thread")
}

/// `suspend_scheduler` of a normal scheduler, entered with its run queue locked and
/// `ERTS_RUNQ_FLG_SUSPENDED` or `ERTS_RUNQ_FLG_MSB_EXEC` set; it returns with the run queue
/// locked (unless the runtime stopped). With `ERTS_SSI_FLG_MSB_EXEC` it returns at once when
/// msb_scheduler_type_switch keeps this scheduler executing. Otherwise: evacuate the run queue (all but scheduler 1), leave the
/// active count, then handle aux work, evacuate and bump timers between sleeps on the ssi
/// event until `ERTS_SSI_FLG_SUSPENDED` is cleared by `resume_run_queue`. A wake while a
/// suspend change is in progress re-runs the online accounting under `schdlr_sspnd.mtx`.
// Port of erts/emulator/beam/erl_process.c:7790 (suspend_scheduler, ERTS_SCHED_NORMAL),
// OTP-29.1.1.
fn suspend_scheduler<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    local: &Local<T>,
    managed_thread: &thr_progress::ManagedThread,
    timer_service: &TimerService<T>,
    rq: &mut run_queue::RqHold<'_, T>,
) {
    let inner = &esdp.run_queue;
    let id = local.worker_id;
    let ssi = &*inner.ssi[id];
    // Port of erts/emulator/beam/erl_process.c:7840-7846 (suspend_scheduler: with
    // ERTS_SSI_FLG_MSB_EXEC, msb_scheduler_type_switch decides under the run-queue lock whether
    // scheduler 1 suspends and lets scheduler 1 of another type execute), OTP-29.1.1.
    if ssi.flags.load(Ordering::Relaxed) & ssi::ERTS_SSI_FLG_MSB_EXEC != 0
        && !inner.msb_scheduler_type_switch(SchedulerType::Normal)
    {
        return;
    }
    // erl_process.c:7800 (`ErtsStuckBoundProcesses sbp`): the bound processes the
    // evacuations leave here; they rejoin this run queue on resume.
    let mut sbp = Vec::new();
    // evacuate_run_queue takes the run-queue lock itself here.
    rq.unlock();
    if id != 0 {
        inner.evacuate_offline_local(local, &mut sbp);
    }
    // Port of erts/emulator/beam/erl_process.c:7860 (suspend_scheduler:
    // erts_sched_check_cpu_bind_prep_suspend after evacuate_run_queue), OTP-29.1.1.
    #[cfg(target_os = "linux")]
    erts_sched_check_cpu_bind(esdp, true);
    sched_cpu_bind_main_status(id + 1, false);
    // Port of erts/emulator/beam/erl_process.c:3490 (profile_scheduler am_inactive).
    if local.profile_active.get() {
        let count = inner.active_schedulers.fetch_sub(1, Ordering::Relaxed) - 1;
        local.profile_active.set(false);
        profile_scheduler_transition::<T>(id, false, count);
    }
    inner.balance.empty_runq(id);
    // schdlr_sspnd_dec_nscheds(&schdlr_sspnd.active) and the online accounting.
    inner.normal_scheduler_transition(local, id, false);
    // Port of erts/emulator/beam/erl_process.c:7795-8108 (suspend_scheduler: `int
    // thr_prgr_active = 1`; the thread leaves thread progress and wall-time "working" only
    // when it goes to sleep, and comes back at aux work, an evacuation, a due timer or the
    // resume), OTP-29.1.1.
    let mut thr_prgr_active = true;
    let mut flgs = ssi::sched_prep_spin_suspended(ssi, ERTS_SSI_FLG_SUSPENDED);
    while flgs & ERTS_SSI_FLG_SUSPENDED != 0 {
        let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
        let evacuate = id != 0 && inner.run_queues[id].has_runnable_work();
        if (aux_work != 0 || evacuate) && !thr_prgr_active {
            thr_progress::erts_thr_progress_active(true);
            thr_prgr_active = true;
            erts_sched_wall_time_change(esdp, true);
        }
        if aux_work != 0 {
            aux_work = inner.handle_aux_work(
                Some(esdp),
                &esdp.aux_work_data,
                managed_thread,
                aux_work,
                true,
            );
            // Port of erts/emulator/beam/erl_process.c:8016-8017 (suspend_scheduler: `if
            // (aux_work && erts_thr_progress_update(tpd)) erts_thr_progress_leader_update(tpd)`),
            // OTP-29.1.1.
            if aux_work != 0 {
                thr_progress::scheduler_progress(managed_thread, rq);
            }
        }
        if evacuate {
            inner.evacuate_offline_local(local, &mut sbp);
        }
        // `stopped` is set before the stop's ssi_wake, like aux work before its wake: the
        // wake of a scheduler that already holds ERTS_SSI_FLG_SUSPENDED changes no flag
        // `sched_prep_spin_suspended` could report, so the sleep flags published above are
        // followed by this read, not preceded by it (SeqCst pairs with the waker's flags RMW).
        if aux_work == 0 && !inner.stopped.load(Ordering::SeqCst) {
            // erts_check_next_timeout_time: sleep until the next timer of this scheduler.
            let timeout_time = with_scheduler_timer_service(timer_service, |wheel| {
                wheel.has_timers().then(|| {
                    let next = wheel.check_next_timeout_time(|| inner.clock.now_ms());
                    Instant::now() + Duration::from_nanos(inner.clock.ns_until_pos(next))
                })
            });
            if thr_prgr_active {
                thr_progress::erts_thr_progress_active(false);
                thr_prgr_active = false;
                erts_sched_wall_time_change(esdp, false);
            }
            thr_progress::erts_thr_progress_prepare_wait();
            local.set_msacc_state(MsaccState::Sleep);
            ssi::suspend_scheduler_sleep(ssi, timeout_time);
            local.set_msacc_state(MsaccState::Other);
            thr_progress::erts_thr_progress_finalize_wait();
        }
        // erl_process.c:8048-8054 (`if (current_time >= timeout_time) { thr_prgr_active = 1
        // ...; erts_bump_timers }`).
        inner.poll_timers_with(timer_service, local, true, &mut || {
            if !thr_prgr_active {
                thr_progress::erts_thr_progress_active(true);
                thr_prgr_active = true;
                erts_sched_wall_time_change(esdp, true);
            }
        });
        // A stopped runtime suspends this scheduler for good at the top of erts_schedule.
        if inner.stopped.load(Ordering::Acquire) {
            if !thr_prgr_active {
                thr_progress::erts_thr_progress_active(true);
                erts_sched_wall_time_change(esdp, true);
            }
            for item in sbp {
                inner.run_queues[id].push(item);
            }
            return;
        }
        flgs =
            ssi::sched_prep_spin_suspended(ssi, ssi::ERTS_SSI_FLG_WAITING | ERTS_SSI_FLG_SUSPENDED);
        if flgs & ERTS_SSI_FLG_SUSPENDED != 0
            && inner.scheduler_suspend.lock().unwrap().changing != 0
        {
            // Back under schdlr_sspnd.mtx: account an online change made while suspended.
            inner.normal_scheduler_transition(local, id, false);
        }
    }
    // schdlr_sspnd_inc_nscheds(&schdlr_sspnd.active).
    inner.normal_scheduler_transition(local, id, true);
    // erl_process.c:8104-8107 (`if (!thr_prgr_active) { erts_thr_progress_active(..., 1);
    // sched_wall_time_change(esdp, 1); }`).
    if !thr_prgr_active {
        thr_progress::erts_thr_progress_active(true);
        erts_sched_wall_time_change(esdp, true);
    }
    schedule_bound_processes(rq, sbp);
    // Port of erts/emulator/beam/erl_process.c:8118 (suspend_scheduler:
    // erts_sched_check_cpu_bind_post_suspend with the run queue locked), OTP-29.1.1.
    erts_sched_check_cpu_bind_post_suspend(esdp);
}

/// `erts_runq_lock(esdp->run_queue)` and `schedule_bound_processes(rq, &sbp)`: the bound
/// processes evacuation left on this scheduler rejoin its run queue, which stays locked.
// Port of erts/emulator/beam/erl_process.c:8113-8116 (suspend_scheduler) and :4258
// (schedule_bound_processes), OTP-29.1.1.
fn schedule_bound_processes<T: Task>(rq: &mut run_queue::RqHold<'_, T>, sbp: Vec<Scheduled<T>>) {
    rq.lock();
    let locked = rq.locked();
    for item in sbp {
        locked.push(item);
    }
}

// Port of erts/emulator/beam/erl_process.c:3452-3672 (scheduler_wait), OTP-29.1.1.
// Normal scheduler wait enters and leaves with rq->mtx held. A poke ends the
// sleep, but the scheduler stays in this loop until a wake clears WAITING.
fn scheduler_wait<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    fcalls: &mut u32,
    rq: &mut run_queue::RqHold<'_, T>,
) {
    let inner = &esdp.run_queue;
    let id = esdp.worker.expect("a normal scheduler has its number");
    let local = esdp
        .local
        .as_deref()
        .expect("a normal scheduler has local state");
    let managed_thread = esdp
        .thr_progress_data
        .as_ref()
        .expect("a normal scheduler is a managed thread");
    let timer_service = esdp
        .timer_wheel
        .as_ref()
        .expect("a normal scheduler has its timer wheel");
    let ssi = &*inner.ssi[id];
    let mut flgs = ssi::sched_prep_spin_wait(ssi);
    if flgs & ssi::ERTS_SSI_FLG_SUSPENDED != 0 {
        return;
    }
    // sched_waiting: publish the out-of-work flags before the waiting counts.
    let run_queue = &inner.balance.rqs[id];
    run_queue.flags.fetch_or(
        balance::FLG_OUT_OF_WORK | balance::FLG_HALFTIME_OUT_OF_WORK,
        Ordering::AcqRel,
    );
    inner.waiting_schedulers.fetch_add(1, Ordering::Relaxed);
    run_queue.waiting.store(true, Ordering::Release);
    if local.profile_active.replace(false) {
        let count = inner.active_schedulers.fetch_sub(1, Ordering::Relaxed) - 1;
        profile_scheduler_transition::<T>(id, false, count);
    }
    rq.unlock();

    let mut spincount = esdp.ssi_spin_count;
    let mut thr_prgr_active = true;
    loop {
        let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
        if aux_work != 0 {
            if !thr_prgr_active {
                thr_progress::erts_thr_progress_active(true);
                thr_prgr_active = true;
                erts_sched_wall_time_change(esdp, true);
            }
            aux_work = inner.handle_aux_work(
                Some(esdp),
                &esdp.aux_work_data,
                managed_thread,
                aux_work,
                true,
            );
            if aux_work != 0 {
                thr_progress::scheduler_progress(managed_thread, rq);
            }
        }

        if aux_work != 0 {
            flgs = ssi.flags.load(Ordering::Acquire);
            let now = inner.scheduler_time(local, true);
            if now >= with_scheduler_timer_service(timer_service, |wheel| wheel.next_timeout_time())
            {
                inner.bump_timers(timer_service, local, now);
            }
        } else {
            let timeout = with_scheduler_timer_service(timer_service, |wheel| {
                wheel.check_next_timeout_time(|| inner.scheduler_time(local, true))
            });
            let mut now = inner.scheduler_time(local, true);
            if now >= timeout {
                if !thr_prgr_active {
                    thr_progress::erts_thr_progress_active(true);
                    thr_prgr_active = true;
                    erts_sched_wall_time_change(esdp, true);
                }
            } else if let Some(set) = prepare_for_sys_schedule() {
                if thr_prgr_active {
                    thr_progress::erts_thr_progress_active(false);
                    thr_prgr_active = false;
                    erts_sched_wall_time_change(esdp, false);
                }
                flgs = ssi::sched_spin_wait(ssi, 0);
                if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING, || {
                        set.poll.interrupt(false);
                    });
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        let deadline = inner.clock.0 + Duration::from_millis(timeout);
                        set.poll
                            .poll(Some(deadline.saturating_duration_since(Instant::now())));
                        now = inner.scheduler_time(local, true);
                    }
                }
                *fcalls = 0;
                clear_sys_scheduling();
            } else {
                if thr_prgr_active {
                    thr_progress::erts_thr_progress_active(false);
                    thr_prgr_active = false;
                    erts_sched_wall_time_change(esdp, false);
                }
                thr_progress::erts_thr_progress_prepare_wait();
                flgs = ssi::sched_spin_wait(ssi, spincount);
                if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING, || {});
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        let deadline = inner.clock.0 + Duration::from_millis(timeout);
                        let msacc = erts_msacc_push_and_set_state(MsaccState::Sleep);
                        ssi::tse_twait_until(ssi, deadline);
                        drop(msacc);
                        now = inner.scheduler_time(local, true);
                    }
                }
                thr_progress::erts_thr_progress_finalize_wait();
            }
            if now >= timeout {
                inner.bump_timers(timer_service, local, now);
            }
        }

        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break;
        }
        flgs = ssi::sched_prep_cont_spin_wait(ssi);
        spincount = esdp.ssi_aux_work_spin_count;
        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break;
        }
    }

    ssi::sched_wait_clear(ssi, flgs);
    if !thr_prgr_active {
        thr_progress::erts_thr_progress_active(true);
        erts_sched_wall_time_change(esdp, true);
    }
    rq.lock();
    inner.waiting_schedulers.fetch_sub(1, Ordering::Relaxed);
    run_queue.waiting.store(false, Ordering::Release);
}

/// Start function of a normal scheduler thread: builds its `esdp`, runs [`process_main`],
/// then leaves thread progress.
// Port of erts/emulator/beam/erl_process.c:8840 (sched_thread_func) and :5994
// (init_scheduler_data), OTP-29.1.1.
fn worker_loop<T: Task>(inner: Arc<Inner<T>>, id: usize, local: Local<T>) {
    // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_scheduler), OTP-29.1.1:
    // scheduler `no` owns allocator instance `no`.
    arinsal_alloc::register_thread(arinsal_alloc::ThreadKind::Scheduler(id + 1))
        .expect("scheduler owns its allocator instance");
    arinsal_term::set_reader_group(id);
    // Port of erts/emulator/beam/erl_process.c:8861 (sched_thread_func registers the
    // scheduler as a managed thread), OTP-29.1.1.
    // Port of erts/emulator/beam/erl_process.c:8750 (sched_thread_func sets
    // ERTS_RUNQ_FLG_EXEC before entering the scheduler loop), OTP-29.1.1.
    inner.balance.rqs[id].set_executing(true);
    // Port of erts/emulator/beam/erl_process.c:8752-8754 (sched_thread_func fetches and
    // prepares the scheduler thread's timed event before registering progress callbacks).
    #[cfg(target_os = "macos")]
    inner.ssi[id].event.prepare_timed();
    erts_msacc_init_thread("scheduler", id + 1, true);
    let aux_work_data = ErtsAuxWorkData::new(
        id + 1,
        Some(inner.ssi[id].clone()),
        ssi::aligned_sched_sleep_info().len(),
    );
    let managed_thread =
        thr_progress::register_managed_thread(&inner.progress, id + 1, inner.ssi[id].clone());
    // Port of erts/emulator/beam/erl_process.c (sched_thread_func: erts_sched_init_time_sup
    // creates the timer wheel and the timer service on the scheduler thread), OTP-29.1.1.
    let timer_wheel = TimerService {
        canceled_queue: CanceledTimerQueue::new(),
        wheel: UnsafeCell::new(
            Wheel::new(
                inner.clock.now_ms(),
                erts_schedule_thr_prgr_later_cleanup_op_current::<T>,
            )
            .for_worker(id),
        ),
    };
    let local_cell = Rc::new(local);
    let ssi_spin_count = scheduler_spin_count(&inner.config.busy_wait_thresholds, 0, "medium");
    let ssi_aux_work_spin_count =
        scheduler_aux_work_spin_count(&inner.config.busy_wait_thresholds, 0, "medium");
    let esdp = ErtsSchedulerData {
        worker: Some(id),
        sched_type: SchedulerType::Normal,
        ref_unique: unique::SchedRefUnique::new_normal(id as u32 + 1),
        match_pseudo_process: MatchPseudoProcess::default(),
        worker_count: inner.config.workers,
        virtual_reds: Cell::new(0),
        rand_state: Cell::new(0),
        sched_wall_time: SchedulerWallTimeData::Normal(Cell::new(SchedWallTime::default())),
        timer_wheel: Some(timer_wheel),
        local: Some(local_cell),
        thr_progress_data: Some(managed_thread),
        aux_work_data,
        current_process: RefCell::new(None),
        ssi_spin_count,
        ssi_aux_work_spin_count,
        dirty_no: None,
        process_slots: inner.table.process_slots,
        process_pix_mask: inner.table.pix_mask,
        run_queue: inner,
        registers: T::SchedulerData::default(),
        #[cfg(target_os = "linux")]
        cpu_id: Cell::new(None),
    };
    esdp.timer_wheel
        .as_ref()
        .expect("normal scheduler timer service")
        .canceled_queue
        .init(esdp.run_queue.progress.current_value());
    esdp.run_queue.scheduler_data[id]
        .store(std::ptr::from_ref(&esdp).cast_mut(), Ordering::Release);
    // Read the start affinity before this scheduler binds itself (erts_cpu_info_update).
    #[cfg(target_os = "linux")]
    CPUINFO_AFFINITY.get_or_init(|| rustix::thread::sched_getaffinity(None).ok());
    esdp.initialize_random_state();
    let _sched_data_key = sched_data_key::SchedDataKey::set(&esdp);
    // Port of erts/emulator/beam/erl_process.c:8784 (sched_thread_func:
    // erts_sched_init_check_cpu_bind, which ends in erts_thr_set_main_status), OTP-29.1.1.
    sched_cpu_bind_main_status(id + 1, true);
    // Port of erts/emulator/beam/erl_process.c:8746 (sched_thread_func: `if (no == 1)
    // erts_aux_work_timeout_late_init(esdp)`) and :2843, OTP-29.1.1.
    if id == 0 && aux_work_tmo::erts_aux_work_timeout_late_init() {
        esdp.run_queue.start_aux_work_timer();
    }
    T::process_main(&esdp)
}

/// The scheduling loop of a normal scheduler: each turn hands the slice that just ended to
/// [`erts_schedule`] and runs the process it returns.
// Port of erts/emulator/beam/beam_emu.c:375 (process_main: `c_p = erts_schedule(NULL, c_p,
// reds_used)`, then the slice) and jit/x86/process_main.cpp (schedule_next), OTP-29.1.1.
fn process_main_emu<T: Task>(esdp: &ErtsSchedulerData<T>) -> ! {
    // `c_p` and `reds_used` of process_main: the process that ran last and its reductions.
    let mut c_p: Option<(ProcPtr<T>, HeldMainLock)> = None;
    let mut reds_used = 0;
    loop {
        let (item, held) = erts_schedule(esdp, c_p.take(), reds_used);
        // A managed thread runs its later operations at its progress point
        // (`scheduler_progress`), so the unmanaged-runtime pass of `run_one` is not needed.
        let (held, calls) = run_process(esdp, &item, held);
        reds_used = calls;
        c_p = Some((item, held));
    }
}

/// `max_main_threads`: normal schedulers numbered up to it are ethr main threads while they
/// are not suspended.
// Port of erts/emulator/beam/erl_cpu_topology.c:63 (max_main_threads), OTP-29.1.1.
static MAX_MAIN_THREADS: AtomicUsize = AtomicUsize::new(0);

/// The main-thread tail of erl_cpu_topology.c's scheduler binding functions:
/// `if (esdp->no <= max_main_threads) erts_thr_set_main_status(on, on ? esdp->no : 0)`.
// Port of erts/emulator/beam/erl_cpu_topology.c:481-482
// (erts_sched_check_cpu_bind_prep_suspend), :491-492 (erts_sched_check_cpu_bind_post_suspend)
// and :597-598 (erts_sched_init_check_cpu_bind), OTP-29.1.1.
fn sched_cpu_bind_main_status(no: usize, on: bool) {
    if no <= MAX_MAIN_THREADS.load(Ordering::Relaxed) {
        thr_progress::erts_thr_set_main_status(on, if on { no } else { 0 });
    }
}

/// `cpuinfo->affinity`: the CPU set the runtime was started with, read before any scheduler
/// binds itself; unbinding a scheduler restores it.
// Port of erts/emulator/beam/erl_cpu_topology.c (`static erts_cpu_info_t *cpuinfo`,
// erts_cpu_info_update), OTP-29.1.1.
#[cfg(target_os = "linux")]
static CPUINFO_AFFINITY: OnceLock<Option<rustix::thread::CpuSet>> = OnceLock::new();

/// `cpuinfo_rwmtx`: scheduler binding and topology changes take the write lock; the binding
/// snapshot and fork preparation take the read lock.
// Port of erts/emulator/beam/erl_cpu_topology.c (`cpuinfo_rwmtx`), OTP-29.1.1.
#[cfg(target_os = "linux")]
static CPUINFO_BIND_LOCK: RwLock<()> = RwLock::new(());

/// The `ERTS_RUNQ_FLG_CHK_CPU_BIND` test of `continue_check_activities_to_run`: clears the flag
/// and runs [`erts_sched_check_cpu_bind`] when it is set.
// Port of erts/emulator/beam/erl_process.c:9841-9854 (continue_check_activities_to_run),
// OTP-29.1.1.
#[inline(always)]
fn erts_sched_chk_cpu_bind_flag<T: Task>(esdp: &ErtsSchedulerData<T>) {
    let id = esdp.worker.expect("a normal scheduler has its number");
    let flags = &esdp.run_queue.balance.rqs[id].flags;
    if flags.load(Ordering::Acquire) & balance::FLG_CHK_CPU_BIND != 0 {
        flags.fetch_and(!balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
        #[cfg(target_os = "linux")]
        erts_sched_check_cpu_bind(esdp, false);
    }
}

/// `erts_sched_check_cpu_bind_post_suspend(esdp)`: a resumed scheduler looks at its binding
/// on its next pass.
// Port of erts/emulator/beam/erl_cpu_topology.c:487 (erts_sched_check_cpu_bind_post_suspend:
// ERTS_RUNQ_FLGS_SET(esdp->run_queue, ERTS_RUNQ_FLG_CHK_CPU_BIND)), OTP-29.1.1.
fn erts_sched_check_cpu_bind_post_suspend<T: Task>(esdp: &ErtsSchedulerData<T>) {
    let id = esdp.worker.expect("a normal scheduler has its number");
    sched_cpu_bind_main_status(id + 1, true);
    esdp.run_queue.balance.rqs[id]
        .flags
        .fetch_or(balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
}

/// `erts_sched_check_cpu_bind(esdp)`: binds the scheduler thread to the CPU its run queue's
/// bind target names (or unbinds it), `esdp->cpu_id` recording the binding applied.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_check_cpu_bind), OTP-29.1.1.
// `prep_suspend` is erl_cpu_topology.c:444 (erts_sched_check_cpu_bind_prep_suspend): a
// scheduler that suspends unbinds from its CPU.
#[cfg(target_os = "linux")]
fn erts_sched_check_cpu_bind<T: Task>(esdp: &ErtsSchedulerData<T>, prep_suspend: bool) {
    let _cpuinfo_lock = CPUINFO_BIND_LOCK
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let inner = &*esdp.run_queue;
    let id = esdp.worker.expect("a normal scheduler has its number");
    let requested = inner
        .cpu_bind_targets
        .read()
        .unwrap_or_else(|error| error.into_inner())[id];
    let target = if !prep_suspend && id < inner.online_schedulers.load(Ordering::Acquire) {
        requested
    } else {
        None
    };
    if esdp.cpu_id.get() == Some(target) {
        return;
    }
    let Some(inherited) = CPUINFO_AFFINITY
        .get_or_init(|| rustix::thread::sched_getaffinity(None).ok())
        .as_ref()
    else {
        return;
    };
    let mut mask = rustix::thread::CpuSet::new();
    match target {
        Some(cpu) if cpu < rustix::thread::CpuSet::MAX_CPU => mask.set(cpu),
        Some(_) => return,
        None => mask = *inherited,
    }
    if rustix::thread::sched_setaffinity(None, &mask).is_ok() {
        inner
            .cpu_bind_actual
            .write()
            .unwrap_or_else(|error| error.into_inner())[id] = target;
        esdp.cpu_id.set(Some(target));
    } else if target.is_some() && rustix::thread::sched_setaffinity(None, inherited).is_ok() {
        inner
            .cpu_bind_actual
            .write()
            .unwrap_or_else(|error| error.into_inner())[id] = None;
        esdp.cpu_id.set(Some(None));
    }
}

/// Each auxiliary thread handles work for its allocator instance from the corresponding SSI.
// Port of erts/emulator/beam/erl_process.c:3177 (aux_thread), OTP-29.1.1.
fn aux_thread_loop<T: Task>(inner: Arc<Inner<T>>, tid: usize, id: usize) -> ! {
    // Port of erl_process.c:3180,3207 (aux_thread: id = ix==0 ? 1 : …).
    erts_msacc_init_thread("aux", id, true);
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    arinsal_alloc::register_delayed_dealloc_handler_thread(tid);
    let ssi = &ssi::aligned_sched_sleep_info()[tid];
    let aux_work_data = ErtsAuxWorkData::new(tid, Some(ssi.clone()), 0);
    let managed = if tid == 0 {
        thr_progress::register_managed_thread(&inner.progress, 0, ssi.clone())
    } else {
        thr_progress::register_managed_thread_without_esdp(&inner.progress, false, ssi.clone())
    };
    inner.aux_thread_awd[id - 1].store(
        std::ptr::from_ref(&aux_work_data).cast_mut(),
        Ordering::Release,
    );
    let fallback = if tid == 0 { AUX_POLL.get() } else { None };

    // Port of erl_process.c:3232 (aux_thread: sched_prep_spin_wait before the loop and at
    // the end of each turn).
    ssi::sched_prep_spin_wait(ssi);
    loop {
        // Port of erl_process.c:3239 (aux_thread: handle_aux_work when ssi->aux_work is
        // set, including ERTS_SSI_AUX_WORK_MISC re-armed by misc_aux_work_clean DIRTY).
        let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
        if aux_work != 0 {
            aux_work = inner.handle_aux_work(None, &aux_work_data, &managed, aux_work, true);
            if aux_work != 0 {
                thr_progress::scheduler_progress(&managed, &mut ());
            }
        }
        if inner.stopped.load(Ordering::Acquire) {
            stop_suspended_aux_thread(&inner, ssi);
        }
        // erl_process.c:3249,3298: sleep only with no runnable aux work, then re-arm either way.
        if aux_work != 0 {
            ssi::sched_prep_spin_wait(ssi);
            continue;
        }
        // Port of erl_process.c:3251 (aux_thread: `ix == 0 && ERTS_BREAK_REQUESTED`).
        if tid == 0 && erts_break_requested() {
            T::erts_do_break_handling();
        }

        // Port of erl_process.c:3277-3297 (aux_thread: erts_thr_progress_prepare_wait,
        // sched_spin_wait(ssi, 0), sched_set_sleeptype(TSE_SLEEPING), erts_tse_wait,
        // erts_thr_progress_finalize_wait).
        thr_progress::scheduler_prepare_wait();
        let mut flgs = ssi::sched_spin_wait(ssi, 0);
        if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
            match fallback {
                // Port of erl_process.c:3262-3275 (aux_thread, ERTS_POLL_USE_FALLBACK, ix == 0):
                // sleep in erts_check_io on the fallback pollset.
                Some(poll) => {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING, || {
                        poll.interrupt(false);
                    });
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        poll.poll(None);
                    }
                }
                // The fallback pollset is part of the VM's check_io; a scheduler without a VM
                // has none and TSE-sleeps as the other aux threads do.
                None => {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING, || {});
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        crate::msacc::erts_msacc_set_state(MsaccState::Sleep);
                        ssi.event.wait();
                        crate::msacc::erts_msacc_set_state(MsaccState::Other);
                    }
                }
            }
        }
        thr_progress::scheduler_finalize_wait();
        ssi::sched_prep_spin_wait(ssi);
    }
}

fn stop_suspended_aux_thread<T: Task>(inner: &Inner<T>, ssi: &ErtsSchedulerSleepInfo) -> ! {
    thr_progress::scheduler_prepare_wait();
    let (count, all_suspended) = &inner.stop_suspended;
    *count.lock().unwrap_or_else(|error| error.into_inner()) += 1;
    all_suspended.notify_all();
    loop {
        ssi.event.wait();
    }
}

/// What the receiver's BTM lock (`ERTS_PROC_LOCK_BTM`) protects: `p->bif_timers`, the BIF
/// timers aimed at the process (timer id to the scheduler whose wheel holds it), inserted when
/// the timer is created, removed when it fires or is canceled and walked on exit
/// (erts_cancel_bif_timers); and `p->paused_bif_timers`, set while a suspend holds them, with the
/// timers taken off the wheels and the time each had left.
struct ProcBtm<T: Task> {
    tree: BifTimerTree<T>,
    paused: Option<PausedBifTimers<T>>,
}

/// Port of erts/emulator/beam/erl_process.h (`ErtsPausedBifTimers`), OTP-29.1.1.
struct PausedBifTimers<T: Task> {
    count: u32,
    list: Vec<(u64, T::Message)>,
}

// Port of erts/emulator/beam/erl_process.c:5564-5577 (medium wakeup-other threshold), OTP-29.1.1.
const CONTEXT_REDS: i64 = 4_000;
const WAKEUP_OTHER_LIMIT: i64 = 10 * CONTEXT_REDS;
const WAKEUP_OTHER_FIXED_INC: i64 = CONTEXT_REDS / 10;

/// Wake another scheduler once this run queue has kept more work than it runs.
///
/// Port of erts/emulator/beam/erl_process.c:5610 (wakeup_other_check), OTP-29.1.1, with the
/// default medium threshold (decrement shift 0, full mask).
/// Body of the run queue supervisor thread.
// Port of erts/emulator/beam/erl_process.c:5761 (runq_supervisor), OTP-29.1.1.
fn runq_supervisor<T: Task>(inner: Arc<Inner<T>>, interval_ms: u64) {
    let stopped = || inner.stopped.load(Ordering::Acquire);
    while !stopped() {
        // erts_milli_sleep(erts_runq_supervision_interval)
        thread::sleep(Duration::from_millis(interval_ms));
        let mut no_rqs = inner.balance.no_runqs_to_supervise();
        if no_rqs == 0 {
            no_rqs = inner.balance.runq_supervisor_wait(stopped);
        }
        if stopped() {
            break;
        }
        inner.runq_supervise(no_rqs);
    }
}

fn wakeup_other_check<T: Task>(inner: &Inner<T>, local: &Local<T>) {
    let wo_reds = local.wakeup_other_reds.get();
    if wo_reds == 0 {
        return;
    }
    let left_len = i64::from(inner.balance.rqs[local.worker_id].total_len()) - 1;
    if left_len < 1 {
        local
            .wakeup_other
            .set((local.wakeup_other.get() - wo_reds).max(0));
    } else {
        let wakeup_other = local.wakeup_other.get() + left_len * wo_reds + WAKEUP_OTHER_FIXED_INC;
        local.wakeup_other.set(wakeup_other);
        if wakeup_other > WAKEUP_OTHER_LIMIT {
            if inner.waiting_schedulers.load(Ordering::Relaxed) != 0 {
                inner.wake_scheduler_on_empty_runq(local.worker_id);
            }
            local.wakeup_other.set(0);
        }
    }
    local.wakeup_other_reds.set(0);
}

/// Start function of a dirty scheduler thread: builds its `esdp` and runs
/// [`erts_dirty_process_main`].
// Port of erts/emulator/beam/erl_process.c:8830, 8880 (sched_dirty_cpu_thread_func,
// sched_dirty_io_thread_func) and :5994 (init_scheduler_data), OTP-29.1.1.
fn dirty_scheduler_loop<T: Task>(inner: Arc<Inner<T>>, kind: DirtyKind, index: usize) {
    // CPU IDs follow normal schedulers; IO IDs follow CPU ones.
    let normal_schedulers = unique::normal_scheduler_count();
    let thr_id = normal_schedulers
        + match kind {
            DirtyKind::Cpu => index as u32 + 1,
            DirtyKind::Io => inner.config.dirty_cpu_schedulers as u32 + index as u32 + 1,
        };
    // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_scheduler), OTP-29.1.1: a dirty
    // scheduler uses instance 0 unless dirty allocator instances are configured.
    let _ = arinsal_alloc::register_thread(match kind {
        DirtyKind::Cpu => arinsal_alloc::ThreadKind::DirtyCpu(index + 1),
        DirtyKind::Io => arinsal_alloc::ThreadKind::DirtyIo(index + 1),
    });
    erts_msacc_init_thread(
        match kind {
            DirtyKind::Cpu => "dirty_cpu_scheduler",
            DirtyKind::Io => "dirty_io_scheduler",
        },
        index + 1,
        false,
    );
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    let threshold_ix = match kind {
        DirtyKind::Cpu => 1,
        DirtyKind::Io => 2,
    };
    let ssi_spin_count =
        scheduler_spin_count(&inner.config.busy_wait_thresholds, threshold_ix, "short");
    let ssi_aux_work_spin_count =
        scheduler_aux_work_spin_count(&inner.config.busy_wait_thresholds, threshold_ix, "short");
    let wall_time = Arc::clone(&inner.dirty[kind.index()].threads[index].wall_time);
    let esdp = ErtsSchedulerData {
        worker: None,
        sched_type: kind.into(),
        ref_unique: unique::SchedRefUnique::new_dirty(thr_id),
        match_pseudo_process: MatchPseudoProcess::default(),
        worker_count: inner.config.workers,
        virtual_reds: Cell::new(0),
        rand_state: Cell::new(0),
        sched_wall_time: SchedulerWallTimeData::Dirty(wall_time),
        timer_wheel: None,
        local: None,
        thr_progress_data: None,
        aux_work_data: ErtsAuxWorkData::new(thr_id as usize, None, 0),
        current_process: RefCell::new(None),
        ssi_spin_count,
        ssi_aux_work_spin_count,
        dirty_no: Some((kind, index)),
        process_slots: inner.table.process_slots,
        process_pix_mask: inner.table.pix_mask,
        run_queue: inner,
        registers: T::dirty_scheduler_data(),
        #[cfg(target_os = "linux")]
        cpu_id: Cell::new(None),
    };
    esdp.initialize_random_state();
    let wake_inner = Arc::downgrade(&esdp.run_queue);
    let _unmanaged = thr_progress::register_unmanaged_thread(&esdp.run_queue.progress, move || {
        if let Some(inner) = wake_inner.upgrade() {
            inner.dirty[kind.index()].wake_thread(index);
        }
    });
    let _sched_data_key = sched_data_key::SchedDataKey::set(&esdp);
    erts_dirty_process_main(&esdp);
}

/// The scheduling loop of a dirty scheduler: each turn hands the job that just ended to
/// [`erts_schedule`] and runs the process it returns.
// Port of erts/emulator/beam/beam_common.c:179 (erts_dirty_process_main), OTP-29.1.1.
fn erts_dirty_process_main<T: Task>(esdp: &ErtsSchedulerData<T>) -> ! {
    let mut c_p: Option<ProcRef<T>> = None;
    let (kind, index) = esdp.dirty_no.expect("a dirty scheduler has its pool");
    loop {
        let item = erts_schedule_dirty(esdp, kind, index, c_p.take());
        run_slice(esdp, &item);
        c_p = Some(item);
    }
}

/// The dirty-scheduler half of [`erts_schedule`]: schedule-out of the job that ended, then the
/// dequeue from the dirty run queue, waiting while it is empty. A stopped or halting runtime
/// suspends the scheduler inside it for good.
// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule, `!is_normal_sched`
// branches) and :3404 (scheduler_wait on a dirty run queue), OTP-29.1.1.
fn erts_schedule_dirty<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    kind: DirtyKind,
    index: usize,
    p: Option<ProcRef<T>>,
) -> ProcRef<T> {
    let inner = &esdp.run_queue;
    let pool = &inner.dirty[kind.index()];
    let thread = &pool.threads[index];
    let ssi = &thread.ssi;
    let spin_count = esdp.ssi_spin_count;
    // Port of erts/emulator/beam/erl_process.c:9744-9760 (erts_schedule: schedule_out_process,
    // then `esdp->current_process = NULL`), OTP-29.1.1.
    if let Some(process) = p {
        // schedule_out unsets ERTS_PSFLG_DIRTY_RUNNING in the state change that enqueues the
        // process (erl_process.c:6744-6747), before another scheduler can take it.
        schedule_out_dirty(esdp, &process);
        *esdp.current_process.borrow_mut() = None;
        esdp.sched_wall_time_change(false);
        pool.active.fetch_sub(1, Ordering::Relaxed);
    }
    let item = {
        let mut queue = pool.queue.lock().unwrap();
        loop {
            if inner.stopped.load(Ordering::Acquire) || inner.halt_requested.load(Ordering::Acquire)
            {
                drop(queue);
                stop_suspended_scheduler(esdp);
            }
            // Port of erts/emulator/beam/erl_process.c:9829-9833 (check_activities_to_run: a
            // dirty scheduler with ERTS_SSI_FLG_SUSPENDED or ERTS_SSI_FLG_MSB_EXEC goes to
            // suspend_scheduler, then continues with the run queue), OTP-29.1.1.
            if ssi.flags.load(Ordering::Acquire)
                & (ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC)
                != 0
            {
                drop(queue);
                dirty_suspend_scheduler(inner, kind, index);
                if inner.stopped.load(Ordering::Acquire)
                    || inner.halt_requested.load(Ordering::Acquire)
                {
                    stop_suspended_scheduler(esdp);
                }
            } else {
                drop(queue);
            }
            inner.dirty_scheduler_transition(kind, index, true);
            queue = pool.queue.lock().unwrap();
            // Port of erts/emulator/beam/erl_process.c:9988-10030 (pick_next_process and
            // dequeue_process on the dirty run queue), OTP-29.1.1.
            // Port of erts/emulator/beam/erl_process.c:10046-10170 (execute_process; a stale
            // entry goes back to pick_next_process), OTP-29.1.1.
            let picked = loop {
                if pool.procs.is_empty() {
                    break None;
                }
                match pool.procs.pop_next() {
                    Some(mut item) => {
                        if execute_process(&mut item, Some(kind)) {
                            break Some(item);
                        }
                    }
                    None => break None,
                }
            };
            if let Some(item) = picked {
                break item;
            }
            // Port of erts/emulator/beam/erl_process.c:9895-9901 (prepare for scheduler wait on
            // a dirty scheduler: SUSPENDED or MSB_EXEC → "Go suspend..."), OTP-29.1.1. Under
            // blocked multi-scheduling this hands execution back to normal scheduler 1.
            if ssi.flags.load(Ordering::Acquire)
                & (ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC)
                != 0
            {
                continue;
            }
            // Port of erts/emulator/beam/erl_process.c:3452 (scheduler_wait, dirty run queue):
            // publish SLEEPING|WAITING under the run-queue lock, join rq->sleepers, unlock,
            // then spin and sleep on ssi->event until a wake clears WAITING.
            let flgs = ssi::sched_prep_spin_wait(ssi);
            if flgs & ERTS_SSI_FLG_SUSPENDED != 0 {
                // "Go suspend instead..."
                continue;
            }
            queue.sleepers.push_back(index);
            drop(queue);
            dirty_scheduler_sleep(ssi, spin_count, esdp.ssi_aux_work_spin_count);
            queue = pool.queue.lock().unwrap();
            if let Some(position) = queue.sleepers.iter().position(|&slot| slot == index) {
                queue.sleepers.remove(position);
            }
        }
    };
    esdp.sched_wall_time_change(true);
    pool.active.fetch_add(1, Ordering::Relaxed);
    *esdp.current_process.borrow_mut() = Some(item.process);
    // The job holds the dirty run queue entry's reference until its schedule-out
    // (erl_process.c:9782 erts_proc_dec_refc_free_func when `dec_refc`).
    let process = item.process;
    item.count.unwrap_or_else(|| process.inc_refc())
}

/// `suspend_scheduler` of a dirty scheduler: with `ERTS_SSI_FLG_MSB_EXEC` (dirty scheduler 1
/// under blocked multi-scheduling) first hand execution back to normal scheduler 1, then leave
/// the active count and sleep on the ssi event until `ERTS_SSI_FLG_SUSPENDED` is cleared (by a
/// resume, or by msb_scheduler_type_switch handing execution to this scheduler).
// Port of erts/emulator/beam/erl_process.c:7790 (suspend_scheduler, dirty types) and :7840
// (msb_scheduler_type_switch call), OTP-29.1.1.
fn dirty_suspend_scheduler<T: Task>(inner: &Inner<T>, kind: DirtyKind, index: usize) {
    let ssi = &inner.dirty[kind.index()].threads[index].ssi;
    if ssi.flags.load(Ordering::Relaxed) & ssi::ERTS_SSI_FLG_MSB_EXEC != 0 {
        debug_assert_eq!(index, 0);
        if !inner.msb_scheduler_type_switch(SchedulerType::from(kind)) {
            return;
        }
    }
    // Scheduler counts change after leaving the run-queue lock and before sleeping.
    inner.dirty_scheduler_transition(kind, index, false);
    loop {
        let flgs = ssi::sched_prep_spin_suspended(ssi, ERTS_SSI_FLG_SUSPENDED);
        // Read after the sleep flags are published: a stop's wake leaves ERTS_SSI_FLG_SUSPENDED
        // set, so only this read (see suspend_scheduler) sees a stop that raced the prep.
        if flgs & ERTS_SSI_FLG_SUSPENDED == 0
            || inner.stopped.load(Ordering::SeqCst)
            || inner.halt_requested.load(Ordering::SeqCst)
        {
            return;
        }
        crate::msacc::erts_msacc_set_state(MsaccState::Sleep);
        ssi::suspend_scheduler_sleep(ssi, None);
        crate::msacc::erts_msacc_set_state(MsaccState::Other);
    }
}

/// The waiting part of `scheduler_wait` on a dirty scheduler, entered with SLEEPING|WAITING
/// published: spin, then sleep on `ssi->event` (no timeout, a dirty scheduler has no timers)
/// until a wake clears WAITING, then clear every flag but SUSPENDED and MSB_EXEC.
// Port of erts/emulator/beam/erl_process.c:3580-3632 (scheduler_wait: sched_spin_wait,
// sched_set_sleeptype(ERTS_SSI_FLG_TSE_SLEEPING), erts_tse_twait(ssi->event, -1),
// sched_prep_cont_spin_wait), OTP-29.1.1.
fn dirty_scheduler_sleep(ssi: &ErtsSchedulerSleepInfo, spincount: u32, aux_work_spincount: u32) {
    let mut spincount = spincount;
    let mut flgs;
    loop {
        flgs = ssi::sched_spin_wait(ssi, spincount);
        if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
            flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING, || {});
            if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                crate::msacc::erts_msacc_set_state(MsaccState::Sleep);
                ssi.event.wait();
                crate::msacc::erts_msacc_set_state(MsaccState::Other);
            }
        }
        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break;
        }
        flgs = ssi::sched_prep_cont_spin_wait(ssi);
        spincount = aux_work_spincount;
        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break;
        }
    }
    ssi::sched_wait_clear(ssi, flgs);
}

/// Return the erts spin count for `+sbwt`, `+sbwtdcpu`, or `+sbwtdio`.
// Port of erts/emulator/beam/erl_process.c:75-86,5852-5887, OTP-29.1.1.
fn scheduler_spin_count(thresholds: &[Option<String>; 3], index: usize, default: &str) -> u32 {
    let threshold = thresholds[index].as_deref().unwrap_or(default);
    let sys_sched = match threshold {
        "very_long" => 40,
        "long" => 20,
        "medium" | "short" => 10,
        "very_short" => 5,
        "none" => 0,
        _ => unreachable!("busy wait thresholds are validated at argument parsing"),
    };
    sys_sched * 1_000
}

/// Return the erts aux-work spin count for `+sbwt`, `+sbwtdcpu`, or `+sbwtdio`.
// Port of erts/emulator/beam/erl_process.c:70-81,5852-5887
// (ERTS_SCHED_AUX_WORK_SLEEP_SPINCOUNT_FACT_*, erts_sched_set_busy_wait_threshold), OTP-29.1.1.
fn scheduler_aux_work_spin_count(
    thresholds: &[Option<String>; 3],
    index: usize,
    default: &str,
) -> u32 {
    let threshold = thresholds[index].as_deref().unwrap_or(default);
    let aux_work_fact = match threshold {
        "very_long" | "long" | "medium" => 1_000,
        _ => 0,
    };
    let sys_sched = scheduler_spin_count(thresholds, index, default) / 1_000;
    sys_sched * aux_work_fact
}

/// Send the scheduler profile message of a worker's transition, from `sender` (the process the
/// worker ran last or runs next, used only to route the signal).
///
/// Port of erts/emulator/beam/erl_process.c:9969-10010 (erts_schedule: profile_scheduler when a
/// scheduler becomes active or inactive) and erl_trace.c:1957 (profile_scheduler), OTP-29.1.1: no
/// process lock is taken.
fn profile_scheduler_transition<T: Task>(
    scheduler_id: usize,
    active: bool,
    active_schedulers: usize,
) {
    T::scheduler_profile_event(scheduler_id as u32 + 1, active, active_schedulers as u32);
}

#[cfg(test)]
mod worker_drop_tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::mpsc;

    type Slot = Arc<Mutex<Option<Scheduler<DropFromWorker>>>>;

    struct DropFromWorker {
        id: u64,
        slot: Option<Slot>,
        shutdown: mpsc::Sender<()>,
    }

    impl Task for DropFromWorker {
        const COMMON_ID_OFFSET: usize = std::mem::offset_of!(Self, id);
        fn common_id_mut(&mut self) -> &mut u64 {
            &mut self.id
        }
        type Message = ();
        type SchedulerData = ();

        fn run(
            c_p: &mut crate::CP<'_, Self>,
            esdp: &crate::ErtsSchedulerData<Self>,
            _budget: u32,
            _calls: &mut u32,
        ) {
            esdp.with_ctx(c_p, |this, ctx| {
                // The last scheduler handle drops on this worker while its cell is locked.
                match &this.slot {
                    Some(slot) => {
                        drop(slot.lock().unwrap().take());
                        {
                            ctx.erts_proc_exit_free(this);
                        }
                    }
                    None => {
                        let _ = ctx.clear_active_unless_queued();
                    }
                }
            })
        }

        fn scheduler_shutdown(&mut self) {
            let _ = self.shutdown.send(());
        }
    }

    #[test]
    fn last_handle_dropped_by_exiting_worker_does_not_deadlock() {
        let scheduler = crate::start_scheduler(Config {
            workers: 1,
            max_processes: 8,
            ..Config::default()
        });
        let slot: Slot = Arc::new(Mutex::new(None));
        let (shutdown, shutdown_seen) = mpsc::channel();
        // A parked bystander proves the shutdown pass ran over the table.
        scheduler
            .spawn(DropFromWorker {
                id: 0,
                slot: None,
                shutdown,
            })
            .unwrap();
        let (unused, _) = mpsc::channel();
        let task = DropFromWorker {
            id: 0,
            slot: Some(Arc::clone(&slot)),
            shutdown: unused,
        };
        let mut guard = slot.lock().unwrap();
        scheduler.spawn(task).unwrap();
        *guard = Some(scheduler);
        drop(guard);
        shutdown_seen
            .recv_timeout(Duration::from_secs(10))
            .expect("scheduler shutdown must complete after the worker released its cell");
    }
}

/// A scheduler started the way `erl_start` starts one: erl_process.c:6090
/// (erts_init_scheduling), then erl_process.c:8909 (erts_start_schedulers).
#[cfg(test)]
pub(crate) fn start_scheduler<T: Task>(config: Config) -> Scheduler<T> {
    let dirty_cpu_online = config.dirty_cpu_schedulers.max(1);
    let scheduler = Scheduler::erts_init_scheduling(config, dirty_cpu_online);
    scheduler.erts_start_schedulers();
    scheduler
}
