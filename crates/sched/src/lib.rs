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
//! [`RunCtx::consume`] lets the VM account for
//! reductions; a task that leaves `ERTS_PSFLG_ACTIVE` set in its state receives a fresh budget.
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
//! flags and sets the event of a sleeper. An enqueue publishes to the run queue and advances
//! a SeqCst work epoch before it wakes; a scheduler reads the epoch before it publishes its
//! flags and looks again after, so either it sees the work or the enqueuer sees the flags.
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
//!                 if let arinsal_sched::Payload::Message(value) = event.payload {
//!                     let _ = ctx.send(event.from, value);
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

mod aux_work_tmo;
mod balance;
pub mod erl_process_psd;
pub mod erl_time_sup;
mod mailbox;
mod misc_aux_work;
mod msacc;
mod ports;
mod proc_ref;
mod process_lock;
pub use process_lock::{
    ERTS_P2P_FLG_ALLOW_OTHER_X, ERTS_P2P_FLG_TRY_LOCK, ERTS_PROC_LOCK_BTM, ERTS_PROC_LOCK_LINK,
    ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_MSGQ, ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCK_TRACE,
    ERTS_PROC_LOCKS_ALL, ErtsProcLocks, Pid2ProcError,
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
pub mod sys_time;
mod thr_progress;
mod thr_queue;
pub use thr_queue::ThrQueue;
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
    SignalQueue, YieldAdjMsgQ,
};
pub use thr_progress::{
    ErtsThrPrgrLaterOp, erts_code_ix_finalize_wait, erts_thr_instruction_barrier,
    outstanding_blocking_code_barriers,
};
use timer::BifTimerYieldCursor;
pub use timer::{BifTimerYieldState, PortTimerReceiver, TimerId, TimerRef};

use arinsal_term::ptab::{PTAB_ID_DATA_MASK, PtabIdRing};
use proc_ref::raw::{HeldMainLock, ProcLock, ProcLockGuard};
pub use proc_ref::{CP, SignalProbe};
use proc_ref::{ErasedProcRef, ProcPtr, ProcRef, TaskCell};
pub use sched_data_key::{
    ProcSchedData, erts_get_scheduler_data, erts_proc_sched_data, erts_proc_sched_data_ref,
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
use std::sync::mpsc;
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
    BifTimerOwner, BifTimerTree, CanceledTimer, TimerEvent, TimerPayload, Wheel,
    with_scheduler_timer_service,
};

type TimerInsert<'a, M> = dyn FnMut(usize, u64, TimerPayload<M>) + 'a;

/// The scheduler pollset of `erl_check_io.c` (`ERTS_POLL_USE_SCHEDULER_POLLING`): frequently
/// re-enabled read descriptors are polled by the schedulers themselves.
pub trait SchedPoll: Send + Sync + 'static {
    /// `erts_check_io(ssi->psi, timeout)` on the scheduler pollset: handle ready descriptors
    /// (they schedule their port tasks), waiting up to `timeout` (`None` waits for an
    /// interrupt or an event).
    fn poll(&self, timeout: Option<Duration>);
    /// `erts_check_io_interrupt`.
    fn interrupt(&self);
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
        set.poll.interrupt();
    }
}

/// The fallback pollset (`flbk_pollset`, erl_check_io.c) the standard aux thread poll-sleeps
/// in (`ssi->psi = erts_create_pollset_thread(-2, tpd)`, `ERTS_POLL_USE_FALLBACK`); set once
/// by the VM's check_io before the schedulers start.
static AUX_POLL: OnceLock<Box<dyn SchedPoll>> = OnceLock::new();

/// `erts_check_io_interrupt(ssi->psi, 1)` of the standard aux thread: the fallback pollset.
pub(crate) fn aux_poll_interrupt() {
    if let Some(poll) = AUX_POLL.get() {
        poll.interrupt();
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

/// A scheduler-local callback and its opaque argument, as in `erts_misc_aux_work_t`.
// Port of erts/emulator/beam/erl_process.c:1799-1803, OTP-29.1.1.
struct ErtsMiscAuxWorkInfo<T: Task> {
    func: fn(Option<&Local<T>>, usize, misc_aux_work::Argument),
    arg: misc_aux_work::Argument,
}

/// Per-thread auxiliary state. A normal scheduler stores this in its `esdp`; the standard
/// auxiliary thread has its own instance, like `aligned_aux_work_data[0]` in erts.
// Port of erts/emulator/beam/erl_process.h (ErtsAuxWorkData), OTP-29.1.1.
struct ErtsAuxWorkData {
    sched_id: usize,
    /// `current_thr_prgr`, `latest_wakeup`, and `later_op` of erl_process.h `ErtsAuxWorkData`.
    /// Mutated only by the owning scheduler thread, as `awdp` is in erts.
    later: UnsafeCell<thr_progress::AuxWorkLater>,
    dd_thr_prgr: Cell<Option<u64>>,
}

impl ErtsAuxWorkData {
    fn new(sched_id: usize) -> Self {
        Self {
            sched_id,
            later: UnsafeCell::new(thr_progress::AuxWorkLater::new()),
            dd_thr_prgr: Cell::new(None),
        }
    }

    /// Whether the thread progress value `handle_delayed_dealloc` asked for has been reached, so
    /// the owner has to run `ERTS_SSI_AUX_WORK_DD_THR_PRGR` again. erts keeps that flag set in
    /// the SSI until then; here the handler clears it and every place that looks at
    /// `later_op_ready` looks at this too.
    fn dd_thr_prgr_ready(&self, progress: &thr_progress::ThrProgress) -> bool {
        self.dd_thr_prgr
            .get()
            .is_some_and(|target| thr_progress::erts_thr_progress_has_reached(progress, target))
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
/// update `word` for an entry at priority `prio` (`aprio`, 0..=3) unless the process is
/// already queued at the same or a higher priority. The `IN_PRQ_*` bit and `PRQ_PRIO` are
/// indexed by the priority itself, so low and normal have bits of their own although they
/// share the normal run queue (enqueue_process).
///
/// A suspended process without system work gets no entry (erl_process.c:6582-6590): it keeps
/// `ERTS_PSFLG_ACTIVE` outside every run queue until a resume, which comes as a signal and
/// so queues it with `ERTS_PSFLG_ACTIVE_SYS`.
fn check_enqueue(word: &mut u32, prio: usize) -> Enqueue {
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
    *word = (*word & !psflg::PRQ_PRIO_MASK)
        | psflg::IN_RUNQ
        | ((prio as u32) << psflg::PRQ_PRIO_OFFSET);
    Enqueue::Real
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
    fn change_proc_schedule_state(&self, clear: u32, set: u32, prio: usize) -> Option<Enqueue> {
        let mut a = self.0.load(Ordering::SeqCst);
        loop {
            if a & (psflg::FREE | psflg::ACTIVE) == psflg::FREE {
                return None;
            }
            let mut n = (a & !clear) | set;
            let mut enqueue = Enqueue::Not;
            if (n & (psflg::SUSPENDED | ANY_RUNNING | psflg::IN_RUNQ | psflg::ACTIVE))
                == psflg::ACTIVE
                || (n & (psflg::RUNNING | psflg::RUNNING_SYS | psflg::EXITING)) == psflg::EXITING
            {
                enqueue = check_enqueue(&mut n, prio);
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return (enqueue != Enqueue::Not).then_some(enqueue),
                Err(current) => {
                    if enqueue == Enqueue::Not && n == current {
                        return None;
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
    fn wake(&self, known: Option<u32>, prio: usize) -> Option<Enqueue> {
        // The state word the sender's own read-modify-write produced is the first guess;
        // an active receiver then needs no further access to the shared word.
        let mut a = match known {
            Some(word) => word,
            None => self.0.load(Ordering::SeqCst),
        };
        loop {
            if a & (psflg::FREE | psflg::ACTIVE) != 0 {
                // Free and not active is never scheduled; active needs nothing.
                return None;
            }
            let mut n = a | psflg::ACTIVE;
            let mut enqueue = Enqueue::Not;
            if n & (ANY_RUNNING | psflg::IN_RUNQ | psflg::ACTIVE) == psflg::ACTIVE {
                enqueue = check_enqueue(&mut n, prio);
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return (enqueue != Enqueue::Not).then_some(enqueue),
                Err(current) => a = current,
            }
        }
    }

    /// Set `ERTS_PSFLG_ACTIVE_SYS` plus `enable` (`ERTS_PSFLG_ACTIVE` when messages came with
    /// the signals) for non-message signals to handle, and decide whether the process needs
    /// an entry at `prio`: any process not executing does, unless already queued there.
    /// `None` when no entry is to be made. A child its creator has not yet scheduled is
    /// enqueued like any other process; the scheduler that dequeues it waits for its main
    /// lock, which the creator holds until it calls `schedule_process`.
    // Port of erts/emulator/beam/erl_process.c:7028-7158 (active_sys_enqueue without a system
    // task, as erts_proc_sys_schedule calls it with fail_state = ERTS_PSFLG_FREE), OTP-29.1.1.
    fn sys_schedule(&self, known: Option<u32>, prio: usize, enable: u32) -> Option<Enqueue> {
        let enable = enable | psflg::ACTIVE_SYS;
        let mut a = match known {
            Some(word) => word,
            None => self.0.load(Ordering::SeqCst),
        };
        loop {
            if a & psflg::FREE != 0 {
                return None;
            }
            let mut n = a | enable;
            let mut enqueue = Enqueue::Not;
            if a & ANY_RUNNING == 0 {
                enqueue = check_enqueue(&mut n, prio);
            }
            if n == a && enqueue == Enqueue::Not {
                return None;
            }
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return (enqueue != Enqueue::Not).then_some(enqueue),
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
    fn schedule_out_process(&self, prio: usize, unset: u32) -> (u32, Enqueue) {
        const SYS_WORK: u32 = psflg::SIG_Q | psflg::NMSG_SIG_IN_Q | psflg::SYS_TASKS;
        let mut a = self.0.load(Ordering::SeqCst);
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
                enqueue = check_enqueue(&mut n, prio);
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

    /// A queued process gets an entry at the higher priority `prio` (`active_sys_enqueue`):
    /// `None` when it is not queued.
    fn enqueue_higher(&self, prio: usize) -> Option<Enqueue> {
        let mut decision = Enqueue::Not;
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |mut word| {
                // A process with dirty work is queued on a dirty run queue; a normal
                // scheduler must not run it (its signals go to a dirty signal handler).
                if run_state_of(word) != QUEUED || word & psflg::DIRTY_WORK != 0 {
                    return None;
                }
                decision = check_enqueue(&mut word, prio);
                Some(word)
            })
            .ok()
            .map(|_| decision)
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
const UNBOUND_WORKER: usize = usize::MAX;

/// The sentinel pid for an absent sender: erts' `am_undefined` where a `Pid` is required.
///
/// Not a live process-table id. Identifier data `0` is the first pid erts hands out
/// (`<0.0.0>`), so the sentinel is the invalid element (`ERTS_PTAB_ID_DATA_MASK`), which
/// `erts_ptab_new_element` never returns.
// Port of erts/emulator/beam/erl_nif.c:963 (`from = c_p ? c_p->common.id : am_undefined`)
// and erl_ptab.h (`ERTS_PTAB_INVALID_DATA`), OTP-29.1.1.
pub const UNDEFINED_PID: Pid = Pid::from_data(arinsal_term::ptab::PTAB_INVALID_DATA);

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

/// Local pid: the 60-bit process-table data of erts (`serial << 28 | number`).
///
/// Ordering follows the data, as erts compares internal pids
/// (erts/emulator/beam/utils.c:1768, erts_cmp_compound), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Pid {
    data: u64,
}

pub(crate) fn signal_buffer_slot(from: arinsal_term::Term) -> usize {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10284 (`erts_internal_hash(from)`),
    // OTP-29.1.1.
    arinsal_term::internal_hash(from) as usize
}

impl From<Pid> for arinsal_term::Term {
    fn from(pid: Pid) -> Self {
        Self::pid_from_data(pid.data)
    }
}

impl Pid {
    /// Pid from its number (at most 28 bits) and serial.
    pub fn new(number: u32, serial: u32) -> Self {
        debug_assert!(number <= arinsal_term::ptab::MAX_INTERNAL_PID_NUMBER);
        Self::from_data((u64::from(serial) << arinsal_term::ptab::PID_NUM_SIZE) | u64::from(number))
    }

    /// Pid from process-table data.
    pub const fn from_data(data: u64) -> Self {
        Self {
            data: data & PTAB_ID_DATA_MASK,
        }
    }

    /// Process-table data.
    pub const fn data(self) -> u64 {
        self.data
    }

    /// Number printed as `N` in `<0.N.S>`.
    pub const fn number(self) -> u32 {
        (self.data & arinsal_term::ptab::MAX_INTERNAL_PID_NUMBER as u64) as u32
    }

    /// Serial printed as `S` in `<0.N.S>`.
    pub const fn serial(self) -> u32 {
        (self.data >> arinsal_term::ptab::PID_NUM_SIZE) as u32
    }

    /// Convert to the term crate's tagged local pid.
    pub fn to_term(self) -> Option<arinsal_term::Term> {
        Some(arinsal_term::Term::pid_from_data(self.data))
    }

    /// Whether this is the sentinel for an absent sender (`am_undefined` in erts'
    /// `enif_send` when `c_p == NULL`). A live pid, including `<0.0.0>`, is not absent.
    pub const fn is_undefined(self) -> bool {
        self.data == arinsal_term::ptab::PTAB_INVALID_DATA
    }

    /// Decode a tagged local pid.
    pub fn from_term(term: arinsal_term::Term) -> Option<Self> {
        term.as_pid_data().map(Self::from_data)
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

/// `sys_priority` value when no system task elevates the process.
const NO_SYS_PRIORITY: u8 = 4;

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
    /// A process system task, or a kick for the system tasks the receiver already holds. The
    /// payload is the VM's task; the scheduler delivers it at the task's priority.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_SYNC... system task
    // signal handled by sched_sig_sys_task, erl_process.c:11518), OTP-29.1.1.
    SysTask(SharedPayload),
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
    /// data. A port has no pid to send `Link` from.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_LINK with a port origin),
    // OTP-29.1.1.
    PortLink(u64),
    /// A port drops its link to the receiver: the receiver removes its half.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK with a port origin),
    // OTP-29.1.1.
    PortUnlink(u64),
    /// A port confirms an unlink operation, identified so a stale acknowledgement cannot remove
    /// a newer link to the same port (erts `ERTS_SIG_Q_OP_UNLINK_ACK`).
    PortUnlinkAck { port: u64, unlink_id: u64 },
    /// Monitor DOWN signal carrying an opaque reason envelope.
    MonitorDown { reference: u64, reason: Box<M> },
    /// Monitor DOWN signal whose reason is an immediate term, carried by value.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:2836-2900 (erts_proc_sig_send_monitor_down),
    // OTP-29.1.1: an immediate reason travels in the signal itself, with no allocation.
    MonitorDownImmediate { reference: u64, reason: u64 },
    /// Monitor DOWN message the sender already built (a non-immediate reason, erl_proc_sig_queue.c:2836-2900).
    MonitorDownMsg { reference: u64, message: Box<M> },
    /// Alias activation.
    Alias(u64),
    /// Alias deactivation.
    Unalias(u64),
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

/// An external pid as a signal from another node carries it (erts copies the pid term into
/// the signal's own heap): the node name atom index and creation, then the pid data words.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ExternalPid {
    /// `node->sysname`: the node name atom index.
    pub sysname: u32,
    /// `node->creation`.
    pub creation: u32,
    /// `data.ui[0]`.
    pub number: u32,
    /// `data.ui[1]`.
    pub serial: u32,
}

/// The fields of [`Signal::DistExit`] (`ErtsExitSignalData` with an external `from`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DistExitSignal<M: SignalMessage> {
    /// `xsigd->from`.
    pub from: ExternalPid,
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
    pub remote: ExternalPid,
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
    /// Scheduler-only opaque timer envelope. VM BIF timers build their final message before expiry.
    Timer {
        reference: TimerId,
        message: Box<M>,
    },
}

/// One message or signal, including its logical sender.
pub struct Event<M: SignalMessage> {
    /// `Eterm from` of the erts signal or message: a pid, a port id, `am_system` or
    /// `am_undefined` (erl_message.c erts_queue_message, erl_proc_sig_queue.c ErtsSignalCommon).
    pub from: arinsal_term::Term,
    /// Opaque message or typed control signal.
    pub payload: Payload<M>,
}

/// A message envelope as the signal queue sees it.
pub trait SignalMessage: Send + 'static {
    /// The concrete shared allocation used by process monitor halves.
    type MonitorData: arinsal_alloc::typed::FixAllocRefCount + Send + Sync + 'static;
    /// One specific origin or target monitor node, as carried by an erts monitor signal.
    type MonitorHalf: Send + 'static;
    /// `ErtsTracer`: the tracer a tracer reference (`ErtsTracerRef.tracer`) names.
    type Tracer: Clone + Send + 'static;
    /// The reference stored in a monitor half (`ErtsMonitorData.ref`).
    fn monitor_reference(half: &Self::MonitorHalf) -> u64;
    /// A priority message or a message sent through an alias: erts sends it as an
    /// `ERTS_SIG_Q_OP_ALTACT_MSG` non-message signal (erl_proc_sig_queue.c, handle_altact_msg),
    /// OTP-29.1.1.
    fn is_altact_msg(&self) -> bool {
        false
    }
    /// The Erlang reference key of a BIF timer message: the timer is created with the key as its
    /// identity, so the reference alone finds it.
    fn timer_ref_key(&self) -> Option<u64> {
        None
    }
    /// The queue node of a non-message signal sent by `from`. A signal may live in storage of
    /// its own, as erts queues a monitor's own node as the monitor signal
    /// (erl_proc_sig_queue.c, erts_proc_sig_send_monitor); the default allocates a node.
    fn signal_node(from: arinsal_term::Term, signal: Signal<Self>) -> OwnedSignal<Event<Self>>
    where
        Self: Sized,
    {
        OwnedSignal::new(Event {
            from,
            payload: Payload::Signal(signal),
        })
    }
}

/// The queue node of `payload` sent by `from` (`erts_alloc_message` for a message).
fn event_node<M: SignalMessage>(
    from: arinsal_term::Term,
    payload: Payload<M>,
) -> OwnedSignal<Event<M>> {
    match payload {
        Payload::Signal(signal) => M::signal_node(from, signal),
        payload => OwnedSignal::new(Event { from, payload }),
    }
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
    type MonitorHalf = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }
}
impl SignalMessage for u32 {
    type MonitorData = EmptyMonitorData;
    type Tracer = ();
    type MonitorHalf = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }
}
impl SignalMessage for u64 {
    type MonitorData = EmptyMonitorData;
    type Tracer = ();
    type MonitorHalf = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }
}
impl SignalMessage for usize {
    type MonitorData = EmptyMonitorData;
    type Tracer = ();
    type MonitorHalf = ();

    fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
        0
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_MSG: messages, including
// timer timeouts, versus non-message signals), OTP-29.1.1.
impl<M: SignalMessage> InSignal for Event<M> {
    fn is_message(&self) -> bool {
        match &self.payload {
            Payload::Message(message) => !message.is_altact_msg(),
            // OTP queues timer expirations as ErtsMessage values through erts_queue_message.
            Payload::Timer { .. } => true,
            Payload::Signal(_) => false,
        }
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

/// A process monitor held on this scheduler until its target gets another signal or the
/// sending process is scheduled out. Port of erts `esdp->pending_signal`
/// (erl_proc_sig_queue.c:1102-1125, erts_proc_sig_send_pending), OTP-29.1.1.
struct PendingProcMonitor {
    from: arinsal_term::Term,
    to: Pid,
    /// The monitor signal node itself, as erts holds the `ErtsMonitor` it would queue.
    node: sig_queue::HeldNode,
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_pending), OTP-29.1.1.
fn restore_held_monitor<M: SignalMessage>(held: PendingProcMonitor) -> OwnedSignal<Event<M>> {
    held.node.into_signal::<Event<M>>()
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

/// Take the held process monitor of this scheduler when it is for `to`, so the signal to `to`
/// is sent after it. Port of erl_proc_sig_queue.c:1141-1150, OTP-29.1.1.
fn take_held_monitor_for(to: Pid) -> Option<PendingProcMonitor> {
    // Every send asks, as erts tests `esdp->pending_signal.to` (erl_proc_sig_queue.c:1146,
    // erl_message.c:469 prepend_pending_sig_maybe).
    sched_data_key::with_head(|esdp| {
        let slot = &esdp.pending_signal;
        if slot.to.get() != Some(to) {
            return None;
        }
        slot.to.set(None);
        slot.held.take()
    })
    .flatten()
}

/// `esdp->pending_signal`: `to` is `Some` exactly while `held` is; the receiver is readable
/// without touching the held monitor, so the check every send makes is one load.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.pending_signal), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct PendingSlot {
    to: Cell<Option<Pid>>,
    held: Cell<Option<PendingProcMonitor>>,
}

impl PendingSlot {
    fn take(&self) -> Option<PendingProcMonitor> {
        self.to.get()?;
        self.to.set(None);
        self.held.take()
    }

    fn replace(&self, held: PendingProcMonitor) -> Option<PendingProcMonitor> {
        self.to.set(Some(held.to));
        self.held.replace(Some(held))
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
    /// The prefix `state` word, when [`Self::STATE_IN_PREFIX`].
    fn state_word(&self) -> Option<&std::sync::atomic::AtomicU32> {
        None
    }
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
    /// `profile_runnable_proc(p, status)`: a runnable-process profile event of `c_p`
    /// (`active` or `inactive`) to the system profiler, when runnable-proc profiling is on.
    /// The scheduler reports `inactive` from the schedule-out that left the process in no run
    /// queue, under the main lock, so it is ordered before the next schedule-in's `active`.
    // Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc) as
    // erl_process.c:6809-6818 (schedule_out_process) calls it, OTP-29.1.1.
    fn profile_runnable_proc(
        _c_p: &mut CP<'_, Self>,
        _esdp: &ErtsSchedulerData<Self>,
        _active: bool,
    ) where
        Self: Sized,
    {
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
    /// scheduler's register array when the slice switches out.
    ///
    /// Port of erts/emulator/beam/beam_common.c:306 (copy_out_registers, called by
    /// process_main before erts_schedule), OTP-29.1.1.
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
    fn reap_signals(&mut self, _pid: Pid, _events: Vec<Event<Self::Message>>) {}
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
pub type TargetHandler<'a, T> = dyn FnMut(&mut dyn std::any::Any, &mut RunCtx<'_, T>) -> bool + 'a;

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
    /// The lock was held and the queue push failed.
    Failed(Error),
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
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

// Port of erts/emulator/beam/erl_hl_timer.c:670-679 (get_timeout_pos), OTP-29.1.1.
fn real_timeout_pos(base: Instant, ms: u64) -> u64 {
    // 64-bit nanoseconds (584 years) keep the tick conversion a single machine division, as
    // ERTS_MONOTONIC_TO_CLKTCKS is on ErtsMonotonicTime.
    let elapsed = base.elapsed();
    let nanos = elapsed
        .as_secs()
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::from(elapsed.subsec_nanos()));
    if ms == 0 {
        return nanos / 1_000_000;
    }
    (nanos.saturating_sub(1) / 1_000_000)
        .saturating_add(ms)
        .saturating_add(1)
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

    fn time_left_now_ms(&self) -> u64 {
        // Port of erts/emulator/beam/erl_hl_timer.c:682-689 (get_time_left), OTP-29.1.1.
        let nanos = self.0.elapsed().as_nanos();
        let ticks = nanos.saturating_sub(1) / 1_000_000 + u128::from(nanos != 0);
        u64::try_from(ticks).unwrap_or(u64::MAX)
    }

    fn timer_position(&self, ms: u64) -> (u64, u64) {
        let nanos = self.0.elapsed().as_nanos();
        let now_ms = u64::try_from(nanos / 1_000_000).unwrap_or(u64::MAX);
        let deadline = if ms == 0 {
            now_ms
        } else {
            u64::try_from(nanos.saturating_sub(1) / 1_000_000)
                .unwrap_or(u64::MAX)
                .saturating_add(ms)
                .saturating_add(1)
        };
        (now_ms, deadline)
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
    process: ErasedProcRef,
    /// The child's main lock, held since before it entered the process table.
    main_lock: Option<HeldMainLock>,
    /// Releases `main_lock` on the typed process (`erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN)`).
    unlock_main: fn(&ErasedProcRef, HeldMainLock),
    _message: std::marker::PhantomData<fn() -> M>,
}

fn unlock_spawned_main<T: Task>(process: &ErasedProcRef, held: HeldMainLock) {
    let unlocked =
        process.with_typed(|process: &ProcRef<T>| drop(process.cell.resume_locked(held)));
    debug_assert!(
        unlocked.is_some(),
        "a spawned child unlocks as its own type"
    );
}

impl<M> SpawnedProcess<M> {
    fn new<T: Task<Message = M>>(process: ProcRef<T>, main_lock: HeldMainLock) -> Self
    where
        M: SignalMessage,
    {
        Self {
            pid: process.pid(),
            process: process.erase(),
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
            let mut cell = process.cell.resume_locked(held);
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
        change: impl FnOnce(&mut Vec<ErtsTracerRef<M::Tracer>>) -> R,
    ) -> Option<R>
    where
        M: SignalMessage,
    {
        self.process.with_typed(|process: &ProcRef<T>| {
            process_lock::change_tracee(&process.shared, sensitive, change)
        })
    }

    /// The typed process with its main lock released: `erts_proc_unlock(p, locks)` before
    /// `schedule_process(p, state, 0)`.
    fn unlock<T: Task<Message = M>>(mut self) -> Option<ProcRef<T>> {
        if let Some(held) = self.main_lock.take() {
            (self.unlock_main)(&self.process, held);
        }
        self.process.clone().downcast::<T>()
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
    erts_get_scheduler_data::<T, _>(|esdp| esdp.run_queue.continue_cancel_ptimer(old))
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
    pub fn erts_tracee(&self) -> parking_lot::MutexGuard<'_, Vec<ErtsTracerRef<M::Tracer>>> {
        self.shared().tracee.lock()
    }

    /// Change the tracer references of the process itself, which holds its main lock, and
    /// publish the summary word (`erts_change_proc_trace_session_flags` on `c_p`). For code that
    /// has the process but not its `RunCtx`.
    // Port of erts/emulator/beam/erl_trace.c:3680-3830 (new_tracer_ref, delete_tracer_ref,
    // erts_sum_all_trace_flags), OTP-29.1.1.
    pub fn erts_change_tracee<R>(
        &self,
        sensitive: u32,
        change: impl FnOnce(&mut Vec<ErtsTracerRef<M::Tracer>>) -> R,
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
        self.send_self_node(
            pid,
            OwnedSignal::new(Event {
                from: pid.into(),
                payload: Payload::Message(msg),
            }),
        )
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

    /// [`RunCtx::fetch_signals`] for a caller without the run context (a collection): move
    /// the whole outer queue to the end of `into`, the receiver's middle queue, setting
    /// `ERTS_PSFLG_SIG_Q` when it leaves signals there to handle.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:1997 (erts_proc_sig_fetch), OTP-29.1.1.
    pub fn fetch_signals<S: Task>(
        &self,
        scheduler: &Scheduler<S>,
        into: &mut SignalQueue<Event<M>>,
        recv_traced: bool,
    ) {
        if let Some(args) = self.input().take_all(into, recv_traced) {
            scheduler.schedule_later_op_args(args);
        }
    }

    /// Move the whole outer queue, through `splice`, to the end of a queue when it holds only
    /// messages that `accept` takes; otherwise leave it for the scheduler. Returns the number
    /// of signals moved.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1332 (erts_proc_sig_fetch__), OTP-29.1.1.
    pub fn fetch_messages_if<S: Task>(
        &self,
        scheduler: &Scheduler<S>,
        accept: impl Fn(&M) -> bool,
        into: impl FnOnce(&mut SignalQueue<Event<M>>),
    ) -> usize {
        let (count, later_op) = self.input().take_all_if(
            |event| matches!(&event.payload, Payload::Message(message) if accept(message)),
            into,
        );
        if let Some(args) = later_op {
            scheduler.schedule_later_op_args(args);
        }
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
pub struct ErtsTracerRef<Tr> {
    /// `ref->session`: the trace session object.
    pub session: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    /// `ref->flags`.
    pub flags: u64,
    /// `ref->tracer`.
    pub tracer: Tr,
}

struct ProcShared<M: SignalMessage> {
    /// Creation order of this incarnation, so a reused pid is distinguishable.
    /// Port of erts/emulator/beam/erl_ptab.c:530 (`u.alive.started_interval`), OTP-29.1.1.
    started_interval: u64,
    /// `p->static_flags` (erl_process.h `ERTS_STC_FLG_*`): set by erl_create_process before the
    /// process is published and never written again, so another process reads it after a
    /// table lookup without the process lock (erl_bif_info.c `erts_internal:is_system_process/1`).
    static_flags: u8,
    /// Priority of the highest pending system task, [`NO_SYS_PRIORITY`] when none: the
    /// lowest set bit of erts `p->sys_task_qs->qmask`, which `fetch_sys_task` and
    /// `erts_set_process_priority` recompute the actual priority from. The actual and user
    /// priorities and `ERTS_PSFLG_SYS_TASKS` are in the state word.
    sys_priority: AtomicU8,
    /// `Process.next/prev`, `schedule_count` and `ERTS_PSFLG_IN_RUNQ`: the run queue links.
    rq_link: run_queue::RqLink,
    bound_worker: AtomicUsize,
    scheduler_id: AtomicUsize,
    /// `ERTS_PSD_SCHED_ID`: last normal scheduler that selected this process for sched stats.
    sched_stat_scheduler_id: AtomicUsize,
    /// `p->bif_timers`: the BIF timers aimed at this process, timer id to the scheduler whose
    /// wheel holds it. Inserted when the timer is created, removed when it fires or is
    /// canceled, and walked on exit (erts_cancel_bif_timers). The lock is the timer's own
    /// (ERTS_PROC_LOCK_BTM), not a global one.
    btm: parking_lot::Mutex<ProcBtm<M>>,
    /// See [`proc_flags`]. Read on exit without the process cell lock.
    exit_flags: AtomicU32,
    /// `p->common.trace_flags` (`ERTS_P_ALL_TRACE_FLAGS`): the trace flags of every session on
    /// the process summed, written under ERTS_PROC_LOCKS_ALL and read by anyone without a lock
    /// (`ERTS_TRACE_FLAGS(p)`). Port of erts/emulator/beam/erl_ptab.h
    /// (`ErtsPTabElementCommon.trace_flags`), OTP-29.1.1.
    trace_flags: AtomicU32,
    /// `p->common.tracee.first_ref`: the tracer references of the process, one per trace
    /// session. erts writes them under ERTS_PROC_LOCKS_ALL and reads them under any one
    /// process lock; this mutex is ERTS_PROC_LOCK_TRACE, taken alone, last in lock order.
    // Port of erts/emulator/beam/erl_ptab.h (`ErtsTracee.first_ref`), OTP-29.1.1.
    tracee: parking_lot::Mutex<Vec<ErtsTracerRef<M::Tracer>>>,
    /// ERTS_PROC_LOCK_STATUS: the lock of the PSD slots erts guards with it
    /// (`ERTS_PSD_ETS_OWNED_TABLES`, `ERTS_PSD_SCHED_ID`, erl_process.h:913-950), taken by
    /// another process without the main lock (erl_db.c save_owned_table/delete_owned_table).
    // Port of erts/emulator/beam/erl_process_lock.h (ERTS_PROC_LOCK_STATUS), OTP-29.1.1.
    status: parking_lot::Mutex<()>,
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

#[repr(C)]
struct Process<T: Task> {
    /// The process main lock: embedded in the process, as erts' `p->lock`, with no allocation.
    /// The task it guards is the first member of the process struct, so the task's native
    /// prefix (`c_p`) and the process struct have the same address, and every field below is
    /// at a fixed offset from `c_p` (erts reads `c_p->state` at `offsetof(Process, state)`).
    cell: ProcLock<TaskCell<T>>,
    shared: ProcShared<T::Message>,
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
    fn pid(&self) -> Pid {
        arinsal_term::Term::from_immed_word(self.id())
            .and_then(Pid::from_term)
            .expect("common.id is a local pid")
    }

    /// After the task sits in this block, `Incoming::state` is `c_p->state` in the prefix.
    fn bind_prefix_state(&mut self) {
        let (cell, shared) = (&mut self.cell, &mut self.shared);
        if let Some(live) = cell.get_mut().task().state_word() {
            shared.input.bind_state(live);
        }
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

impl<T: Task> std::ops::Deref for Process<T> {
    type Target = ProcShared<T::Message>;
    #[inline(always)]
    fn deref(&self) -> &ProcShared<T::Message> {
        &self.shared
    }
}

impl<M: SignalMessage> ProcShared<M> {
    fn scheduler_worker(&self) -> usize {
        self.scheduler_id.load(Ordering::Relaxed).saturating_sub(1)
    }

    fn set_scheduler_worker(&self, worker: usize) {
        self.scheduler_id.store(worker + 1, Ordering::Relaxed);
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

    /// A system task at `prio` is queued: record it in the task queue mask, set
    /// `ERTS_PSFLG_SYS_TASKS` and elevate the actual priority to it. Returns the state before.
    // Port of erts/emulator/beam/erl_process.c:7028-7100 (active_sys_enqueue: the
    // `ERTS_PSFLGS_ACT_PRIO_MASK` elevation in the cmpxchg loop and the `sys_task_qs->qmask`
    // update), OTP-29.1.1.
    fn elevate_sys_task_prio(&self, prio: Priority, enable_flags: u32) -> u32 {
        let task_prio = prio.index() as u32;
        self.sys_priority
            .fetch_min(task_prio as u8, Ordering::SeqCst);
        let mut a = self.input.state().load(Ordering::SeqCst);
        loop {
            let mut n = a | psflg::SYS_TASKS | enable_flags;
            if psflg::act_prio(a) > task_prio {
                n = (n & !psflg::ACT_PRIO_MASK) | (task_prio << psflg::ACT_PRIO_OFFSET);
            }
            match self
                .input
                .state()
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return a,
                Err(current) => a = current,
            }
        }
    }

    /// Every system task ran: clear `ERTS_PSFLG_SYS_TASKS` and drop the actual priority back
    /// to the user priority, unless a task queued meanwhile.
    // Port of erts/emulator/beam/erl_process.c:10712-10776 (fetch_sys_task: `update_state`
    // recomputes ACT_PRIO from the user priority and the remaining qmask), OTP-29.1.1.
    fn reset_sys_task_prio(&self) {
        self.sys_priority.store(NO_SYS_PRIORITY, Ordering::SeqCst);
        let mut a = self.input.state().load(Ordering::SeqCst);
        loop {
            let st_prio = u32::from(self.sys_priority.load(Ordering::SeqCst));
            let prio = psflg::usr_prio(a).min(st_prio);
            let mut n = (a & !psflg::ACT_PRIO_MASK) | (prio << psflg::ACT_PRIO_OFFSET);
            if st_prio == u32::from(NO_SYS_PRIORITY) {
                n &= !psflg::SYS_TASKS;
            }
            if n == a {
                return;
            }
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
    /// elevated. It takes effect when the process is next queued.
    // Port of erts/emulator/beam/erl_process.c:9456-9545 (erts_set_process_priority),
    // OTP-29.1.1.
    fn set_user_priority(&self, nprio: Priority) {
        let nprio = nprio.index() as u32;
        let mut a = self.input.state().load(Ordering::Relaxed);
        if psflg::usr_prio(a) == nprio {
            return;
        }
        loop {
            let aprio = if a & psflg::SYS_TASKS == 0 {
                nprio
            } else {
                nprio.min(u32::from(self.sys_priority.load(Ordering::SeqCst)))
            };
            let n = (a & !(psflg::USR_PRIO_MASK | psflg::ACT_PRIO_MASK))
                | (nprio << psflg::USR_PRIO_OFFSET)
                | (aprio << psflg::ACT_PRIO_OFFSET);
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

    fn bound_worker(&self) -> Option<usize> {
        let worker = self.bound_worker.load(Ordering::Acquire);
        (worker != UNBOUND_WORKER).then_some(worker)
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
    fn index(&self, pid: Pid) -> u32 {
        self.ids.layout().data2pix(pid.data())
    }

    fn insert(
        &self,
        task: T,
        priority: Priority,
        bound_worker: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcRef<T>, HeldMainLock), Error> {
        self.insert_try_init(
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
        make: impl FnOnce() -> Result<T, E>,
        init: impl FnOnce(Pid, &mut T) -> Result<(), E>,
        priority: Priority,
        bound_worker: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcRef<T>, HeldMainLock), SpawnInitError<E>> {
        self.insert_with_cell_init(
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
        prepare: impl FnOnce() -> Result<P, E>,
        build: impl FnOnce(P, &mut std::mem::MaybeUninit<T>) -> &mut T,
        init: impl FnOnce(Pid, &mut T) -> Result<(), E>,
        priority: Priority,
        bound_worker: Option<usize>,
        alloc_ix: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcRef<T>, HeldMainLock), SpawnInitError<E>> {
        self.insert_with_cell_init(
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
        init: impl FnOnce(Pid, &mut TaskCell<T>) -> Result<(), E>,
        priority: Priority,
        bound_worker: Option<usize>,
        alloc_ix: Option<usize>,
        static_flags: u8,
    ) -> Result<(ProcRef<T>, HeldMainLock), SpawnInitError<E>> {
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
                shared: ProcShared {
                    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element:
                    // erts_current_interval_nob), OTP-29.1.1.
                    started_interval: context.started_interval,
                    static_flags,
                    sys_priority: AtomicU8::new(NO_SYS_PRIORITY),
                    rq_link: run_queue::RqLink::default(),
                    bound_worker: AtomicUsize::new(bound_worker.unwrap_or(UNBOUND_WORKER)),
                    scheduler_id: AtomicUsize::new(0),
                    sched_stat_scheduler_id: AtomicUsize::new(0),
                    btm: parking_lot::Mutex::new(ProcBtm {
                        tree: BifTimerTree::default(),
                        paused: None,
                    }),
                    exit_flags: AtomicU32::new(0),
                    trace_flags: AtomicU32::new(0),
                    tracee: parking_lot::Mutex::new(Vec::new()),
                    status: parking_lot::Mutex::new(()),
                    ptab_deleted: AtomicBool::new(false),
                    reg_atom: AtomicU32::new(u32::MAX),
                    rtimer: ReceiveTimer::default(),
                    input: Incoming::with_state(psflg::initial(priority.index() as u32)),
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
        let main_lock = process.cell.lock().keep_locked();
        // The table's reference (erts `refc` 1 at erts_ptab_new_element).
        self.ids.process_slot_store(
            context.pix as u32,
            process.clone().into_raw(),
            Ordering::Release,
        );
        drop(context);
        Ok((process, main_lock))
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

    /// [`ProcessTable::lookup`] for a managed thread of this scheduler: the slot read and the
    /// reference increment, with no thread-progress delay and so no thread-local read.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw + erts_proc_inc_refc),
    // OTP-29.1.1.
    fn lookup_managed(&self, pid: Pid) -> Option<ProcRef<T>> {
        self.with_live_managed(pid, ProcRef::clone)
    }

    /// [`ProcessTable::lookup`], or [`ProcessTable::lookup_managed`] when `managed`.
    #[inline]
    fn lookup_from(&self, pid: Pid, managed: bool) -> Option<ProcRef<T>> {
        if managed {
            self.lookup_managed(pid)
        } else {
            self.lookup(pid)
        }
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
        let word = pid.to_term()?.tagged_word();
        let pix = self.index(pid) as usize;
        ProcRef::with_slot_managed(self.process_slots, pix, word, f)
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
        let old = self
            .ids
            .process_slot_swap(pix, std::ptr::null_mut(), Ordering::AcqRel);
        if old.is_null() {
            return;
        }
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
                if let Some(process) = self.load_slot(self.index(pid))
                    && let Some(mut cell) = process.cell.try_lock()
                {
                    cell.task_mut().scheduler_shutdown();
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
                lock_cell(&process).task_mut().scheduler_shutdown();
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
pub(crate) struct TimerService<M: SignalMessage> {
    wheel: Wheel<M>,
    /// `srv->canceled_queue`: timers other threads cancelled, removed by the owner in its
    /// ERTS_SSI_AUX_WORK_CNCLD_TMRS aux work.
    canceled: Arc<thr_queue::ThrQueue<CanceledTimer>>,
}

struct LocalInit<T: Task> {
    worker_id: usize,
    message_slabs: Vec<Vec<OwnedSignal<Event<T::Message>>>>,
    check_time_reds: u32,
    /// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.last_monotonic_time),
    /// OTP-29.1.1: the time of this scheduler's latest clock read.
    last_monotonic_ms: u64,
    profile_active: bool,
    last_process: Option<Pid>,
}

impl<T: Task> LocalInit<T> {
    /// Runs on the scheduler thread; `now` is its first clock read.
    fn into_local(self) -> Local<T> {
        Local {
            worker_id: self.worker_id,
            message_slabs: RefCell::new(self.message_slabs),
            check_time_reds: Cell::new(self.check_time_reds),
            last_monotonic_ms: Cell::new(self.last_monotonic_ms),
            suspend_counted: Cell::new(false),
            current_online: Cell::new(true),
            profile_active: Cell::new(self.profile_active),
            last_process: Cell::new(self.last_process),
            wakeup_other: Cell::new(0),
            wakeup_other_reds: Cell::new(0),
            _task: std::marker::PhantomData,
        }
    }
}
pub use thr_progress::{
    debug_print_state as thread_progress_debug_print_state, thread_progress_wait,
};

fn progress_wait<R>(wait: impl FnOnce() -> R) -> R {
    thr_progress::thread_progress_wait(wait)
}

/// Lock a task cell; a contended lock is waited for as a thread progress wait, so a
/// thread that blocks thread progress while its process holds the cell is not waiting on
/// this scheduler (erl_thr_progress.c:884-913, erts_thr_progress_prepare_wait /
/// finalize_wait around a blocking wait, OTP-29.1.1).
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

fn lock_cell<T: Task>(process: &Process<T>) -> ProcLockGuard<'_, TaskCell<T>> {
    match process.cell.try_lock() {
        Some(cell) => cell,
        None => progress_wait(|| process.cell.lock()),
    }
}

struct Inner<T: Task> {
    config: Config,
    table: ProcessTable<T>,
    /// Process queues of each normal run queue (`rq->procs`); the owner dequeues from its own,
    /// other schedulers enqueue to it and steal from it.
    run_queues: Arc<[run_queue::ProcQueues<T>]>,
    /// `canceled_queue` of each scheduler's timer service (`ERTS_SCHEDULER_IX(i)->timer_service`).
    canceled_timers: Vec<Arc<thr_queue::ThrQueue<CanceledTimer>>>,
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
    runq_halting: Arc<[AtomicBool]>,
    active_schedulers: AtomicUsize,
    worker_stats: Vec<WorkerCounters>,
    /// TID 0 in `erts_schedule_misc_aux_work` belongs to the standard aux thread.
    aux_ssi: Arc<ErtsSchedulerSleepInfo>,
    misc_aux_work: Vec<thr_queue::ThrQueue<ErtsMiscAuxWorkInfo<T>>>,
    /// One cache-aligned SSI per scheduler; it owns the scheduler's ERTS aux-work word.
    // Port of erts/emulator/beam/erl_process.c:6231 (aligned scheduler sleep info), OTP-29.1.1.
    ssi: Vec<Arc<ErtsSchedulerSleepInfo>>,
    online_schedulers: AtomicUsize,
    next_queue: AtomicUsize,
    scheduling_blocked: AtomicBool,
    /// Full multi-scheduling block; `block_normal` leaves dirty schedulers eligible.
    // Port of erts/emulator/beam/erl_process.c (`schdlr_sspnd.msb.ongoing`), OTP-29.1.1.
    multi_scheduling_blocked: AtomicBool,
    scheduling_blocker: AtomicUsize,
    /// Owns the block lists and the scheduler transition counts under one mutex.
    // Port of erts/emulator/beam/erl_process.c (`schdlr_sspnd`), OTP-29.1.1.
    scheduler_suspend: Mutex<SchedulerSuspend>,
    started_at: Instant,
    /// Per-run-queue publication count. An enqueue on scheduler A must not
    /// make scheduler B abandon `scheduler_wait` and steal.
    work_epochs: Vec<AtomicU64>,
    /// Port of erts/emulator/beam/erl_process.c:342 (`no_waiting_scheds`), OTP-29.1.1.
    waiting_schedulers: AtomicUsize,
    fanin_stats: bool,
    fanin_delivered: AtomicU64,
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
    /// Cumulative actual reductions used by `SchedulerStats`, including port task reductions.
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

fn invoke_misc_aux_work<T, F>(
    _local: Option<&Local<T>>,
    worker: usize,
    arg: misc_aux_work::Argument,
) where
    T: Task,
    F: FnOnce(usize) + Send + 'static,
{
    misc_aux_work::take_boxed_arg::<F>(arg)(worker);
}

impl<T: Task> Inner<T> {
    /// Update scheduler visibility while `schdlr_sspnd.mtx` serializes the block lists.
    // Port of erts/emulator/beam/erl_process.c:8559-8648 (`erts_block_multi_scheduling`), OTP-29.1.1.
    fn apply_multi_scheduling_state(&self, full: bool, normal: bool) {
        let blocked = full || normal;
        let previous_full = self.multi_scheduling_blocked.swap(full, Ordering::AcqRel);
        let previous_blocked = self.scheduling_blocked.swap(blocked, Ordering::AcqRel);
        self.scheduling_blocker
            .store(if blocked { 0 } else { usize::MAX }, Ordering::Release);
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
            let mut cell = lock_cell(process);
            cell.task_mut().resume_internal_suspend()
        };
        if resumed {
            let prio = process.priority().index();
            if let Some(kind) =
                process
                    .run_state()
                    .change_proc_schedule_state(psflg::SUSPENDED, 0, prio)
            {
                self.enqueue(Scheduled::at_prio(process, kind, prio));
            }
        }
    }

    /// Send the monitor this scheduler holds for `to` before another send to `to` goes out.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_pending via
    // proc_queue_signal: the pending signal goes first when the next signal has the same
    // receiver), OTP-29.1.1. Every send path must call it, message sends included.
    fn publish_held_monitor_for(&self, to: Pid, local: Option<&Local<T>>) {
        let Some(held) = take_held_monitor_for(to) else {
            return;
        };
        let from = held.from;
        let to = held.to;
        let signal = restore_held_monitor::<T::Message>(held);
        let Some(process) = self.table.lookup(to) else {
            bounce_rejected_monitor(self, to, from, signal.into_value(), local);
            return;
        };
        if let Err(error) = self.deliver_process_node(&process, signal, local, true, false) {
            bounce_rejected_monitor(self, to, from, error.event, local);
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
        if self.runq_halting[0].load(Ordering::Acquire) {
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
            let _ = self.deliver(
                process.pid().into(),
                handler,
                Payload::Message(message),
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
    fn set_aux_work_flags_wakeup(&self, worker: usize, flags: u32) {
        let Some(ssi) = self.ssi.get(worker) else {
            return;
        };
        if ssi.aux_work.load(Ordering::Relaxed) & flags != flags {
            let previous = ssi.aux_work.fetch_or(flags, Ordering::Release);
            if previous & flags != flags {
                ssi::erts_sched_poke(ssi, sched_poll_interrupt);
            }
        }
    }

    fn set_aux_work_flags_wakeup_tid(&self, tid: usize, flags: u32) {
        if tid == 0 {
            // Port of erts/emulator/beam/erl_process.c (set_aux_work_flags_wakeup_nob:
            // erts_sched_poke of the aux thread's ssi), OTP-29.1.1.
            let previous = self.aux_ssi.aux_work.fetch_or(flags, Ordering::Release);
            if previous & flags != flags {
                ssi::erts_sched_poke(&self.aux_ssi, aux_poll_interrupt);
            }
        } else {
            self.set_aux_work_flags_wakeup(tid - 1, flags);
        }
    }

    fn unset_aux_work_flags_tid(&self, tid: usize, flags: u32) {
        let ssi = if tid == 0 {
            &self.aux_ssi
        } else {
            &self.ssi[tid - 1]
        };
        ssi.aux_work.fetch_and(!flags, Ordering::AcqRel);
    }

    fn aux_work_flags_tid(&self, tid: usize) -> &AtomicU32 {
        if tid == 0 {
            &self.aux_ssi.aux_work
        } else {
            &self.ssi[tid - 1].aux_work
        }
    }

    /// Queue one callback for `worker` and poke its SSI after the queue publication.
    // Port of erts/emulator/beam/erl_process.c:1922-1944, OTP-29.1.1.
    fn erts_schedule_misc_aux_work<F>(&self, tid: usize, callback: F)
    where
        F: FnOnce(usize) + Send + 'static,
    {
        self.erts_schedule_misc_aux_work_raw(
            tid,
            invoke_misc_aux_work::<T, F>,
            misc_aux_work::boxed_arg(callback),
        );
    }

    /// Queue one erts-style function and opaque request argument on `tid`.
    // Port of erts/emulator/beam/erl_process.c:1922-1944 (erts_schedule_misc_aux_work), OTP-29.1.1.
    fn erts_schedule_misc_aux_work_raw(
        &self,
        tid: usize,
        func: fn(Option<&Local<T>>, usize, misc_aux_work::Argument),
        arg: misc_aux_work::Argument,
    ) {
        let Some(queue) = self.misc_aux_work.get(tid) else {
            return;
        };
        queue.push(ErtsMiscAuxWorkInfo { func, arg });
        self.set_aux_work_flags_wakeup_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC);
    }

    /// Schedule the same operation on each scheduler, as `erts_schedule_multi_misc_aux_work`.
    // Port of erts/emulator/beam/erl_process.c:1948-1987, OTP-29.1.1.
    fn erts_schedule_multi_misc_aux_work(&self, work: Arc<dyn Fn(usize) + Send + Sync + 'static>) {
        for worker in 0..self.config.workers {
            let work = Arc::clone(&work);
            self.erts_schedule_misc_aux_work(worker + 1, move |worker| work(worker));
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
            let work = Arc::clone(&work);
            self.erts_schedule_misc_aux_work(tid, move |_| work());
        }
    }

    /// `erts_notify_canceled_timer(esdp, rsid)`: scheduler `rsid` (1..N) has canceled timers
    /// queued on its timer service.
    // Port of erts/emulator/beam/erl_process.c (erts_notify_canceled_timer), OTP-29.1.1.
    #[inline]
    fn erts_notify_canceled_timer(&self, rsid: usize) {
        debug_assert!(rsid != 0);
        self.set_aux_work_flags_wakeup_tid(rsid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS);
    }

    fn begin_halt(
        &self,
        pid: Pid,
        code: i32,
        timeout: Option<(u64, TimerCallback<T::Message>)>,
        actions: HaltActions,
        local: Option<&Local<T>>,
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
            progress: AtomicI32::new(self.runq_halting.len() as i32),
            code,
            reap: Mutex::new(Some(reap)),
            complete: Mutex::new(Some(complete)),
        }));
        if let Some((ms, callback)) = timeout {
            let _ =
                self.start_callback_timer(pid, ms, TimerPayload::Callback(pid, callback), local);
        }
        self.halt_requested.store(true, Ordering::Release);
        start();
        for pool in &self.dirty {
            pool.wake_all();
        }
        let halting = Arc::clone(&self.runq_halting);
        self.erts_schedule_multi_misc_aux_work(Arc::new(move |worker| {
            halting[worker].store(true, Ordering::Release);
            state.scheduler_reached_halt();
        }));
        true
    }

    /// Dispatch queued work in the OTP SSI flag order; each handler clears its own bit.
    // Port of erts/emulator/beam/erl_process.c:2665 (handle_aux_work), OTP-29.1.1.
    fn handle_aux_work(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
        local: Option<&Local<T>>,
        waiting: bool,
    ) {
        let tid = aux_work_data.sched_id;
        let ssi = if tid == 0 {
            &self.aux_ssi
        } else {
            &self.ssi[tid - 1]
        };
        let later = aux_work_data.later_cell();
        thr_progress::haw_thr_prgr_current_reset(later);
        let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
        let mut ignore = 0u32;

        // HANDLE_AUX_WORK: keep flags in expected frequency order (erl_process.c:2705-2757).
        // The delayed scheduler-wakeup queue (`handle_delayed_aux_work_wakeup`) is owned by
        // the scheduler delayed-wakeup task; its `ErtsAuxWorkData.delayed_wakeup` state is not
        // part of the later-op/allocator port here.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP;
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD != 0 {
            self.handle_allocator_dd(aux_work_data, managed);
            aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD;
            if aux_work & !ignore == 0 {
                return;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR != 0 {
            self.handle_allocator_dd_thr_progress(aux_work_data, managed);
            aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
            if aux_work & !ignore == 0 {
                return;
            }
        }
        let fix_alloc = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM
            | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
        ignore |= fix_alloc;
        if aux_work & fix_alloc != 0 {
            aux_work = self.handle_fix_alloc(tid, aux_work);
            if aux_work & !ignore == 0 {
                return;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP != 0 {
            let current = thr_progress::haw_thr_prgr_current(later, &self.progress);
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
                return;
            }
        }
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
        // Only normal schedulers own a timer service (erts sets CNCLD_TMRS on rsid >= 1).
        if tid != 0 && aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS != 0 {
            self.handle_canceled_timers(tid);
            aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
            if aux_work & !ignore == 0 {
                return;
            }
        }
        // Canceled-timer progress cleanup (`handle_canceled_timers_thr_prgr`) is owned by the
        // scheduler timer-service task.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
        // Only normal schedulers own an async ready queue (`awdp->async_ready.queue` is NULL
        // on the aux and dirty threads, erl_process.c:8782/8844/8894).
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY != 0 {
            aux_work = self.handle_async_ready(tid, aux_work);
            if aux_work & !ignore == 0 {
                return;
            }
        }
        // ASYNC_READY must be before ASYNC_READY_CLEAN.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN != 0 {
            aux_work = self.handle_async_ready_clean(tid, aux_work);
            if aux_work & !ignore == 0 {
                return;
            }
        }
        // Misc aux progress gating (`handle_misc_aux_work_thr_prgr`) belongs to the misc-queue
        // task, which owns `ErtsAuxWorkData.misc` and its queue progress marker.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
        if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC != 0
            || !self.misc_aux_work[tid].is_empty()
        {
            self.unset_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC);
            while let Some(work) = self.misc_aux_work[tid].pop() {
                (work.func)(local, tid.saturating_sub(1), work.arg);
            }
            // Port of erl_process.c:1845 (misc_aux_work_clean, ERTS_THR_Q_DIRTY).
            if !self.misc_aux_work[tid].is_empty() {
                let ssi = if tid == 0 {
                    &self.aux_ssi
                } else {
                    &self.ssi[tid - 1]
                };
                ssi.aux_work.fetch_or(
                    ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC,
                    Ordering::Release,
                );
            }
            aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
            if aux_work & !ignore == 0 {
                return;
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
                return;
            }
        }
        // `handle_mseg_cache_check` belongs to the allocator mseg-cache task.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK;
        // `handle_yield` and `handle_reap_ports` belong to scheduler-yield and port-reaper tasks;
        // `handle_debug_wait_completed` belongs to the VM debug-wait task.
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD;
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_REAP_PORTS;
        ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DEBUG_WAIT_COMPLETED;
        let remaining = aux_work & !ignore;
        if waiting && remaining == 0 {
            let current = aux_work_data.later_ref().current_thr_prgr();
            if thr_progress::haw_thr_prgr_current_check_progress(current, &self.progress) {
                if tid == 0 {
                    ssi::erts_sched_poke(&self.aux_ssi, aux_poll_interrupt);
                } else {
                    self.wake_scheduler(tid - 1);
                }
            }
        }
    }

    // Port of erts/emulator/beam/erl_process.c:2000 (handle_async_ready), OTP-29.1.1.
    fn handle_async_ready(&self, tid: usize, mut aux_work: u32) -> u32 {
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
        flags.fetch_or(
            ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN,
            Ordering::AcqRel,
        );
        (aux_work & !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY)
            | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN
    }

    // Port of erts/emulator/beam/erl_process.c:2024 (handle_async_ready_clean), OTP-29.1.1.
    fn handle_async_ready_clean(&self, tid: usize, aux_work: u32) -> u32 {
        match T::erts_async_ready_clean(tid) {
            AsyncReadyClean::Clean => {
                self.unset_aux_work_flags_tid(
                    tid,
                    ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN,
                );
                aux_work & !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN
            }
            AsyncReadyClean::Dirty => aux_work,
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

    /// Arms the aux work timer one second ahead on scheduler `worker`'s wheel.
    // Port of erts/emulator/beam/erl_process.c:2776 (start_aux_work_timer), OTP-29.1.1.
    fn start_aux_work_timer(&self) {
        let _ = self.create_timer(0, TimerPayload::AuxWorkTimeout, 1000);
    }

    /// The aux work timer expired on scheduler `worker`: set each thread's requested flags,
    /// then run again unless nobody asks any more.
    // Port of erts/emulator/beam/erl_process.c:2851 (aux_work_timeout), OTP-29.1.1.
    fn aux_work_timeout(
        &self,
        worker: usize,
        timer_insert: Option<&mut TimerInsert<'_, T::Message>>,
    ) {
        for (tid, type_) in aux_work_tmo::aux_work_timeout_types(self.ssi.len()) {
            self.set_aux_work_flags_wakeup_tid(tid, type_);
        }
        if aux_work_tmo::aux_work_timeout_rearm() {
            if let Some(insert) = timer_insert {
                insert(worker, 1000, TimerPayload::AuxWorkTimeout);
            } else {
                self.start_aux_work_timer();
            }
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

    // Port of erts/emulator/beam/erl_process.c:2200 (handle_canceled_timers) and
    // erl_hl_timer.c:1753 (erts_handle_canceled_timers -> handle_canceled_queue), OTP-29.1.1:
    // the owner removes the timers other threads cancelled from its wheel.
    fn handle_canceled_timers(&self, tid: usize) {
        self.unset_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS);
        self.with_owner_timer_service(tid - 1, |service| {
            let queue = Arc::clone(&service.canceled);
            while let Some(canceled) = queue.pop() {
                service.wheel.cleanup_canceled(canceled.timer);
            }
        });
    }

    // Port of erl_process.c:2141 (handle_delayed_dealloc), OTP-29.1.1.
    fn handle_allocator_dd(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
    ) {
        let tid = aux_work_data.sched_id;
        self.unset_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD);
        let status = arinsal_alloc::typed::handle_owner_work(tid);
        if status.need_thr_progress && !status.more_work {
            let target = thr_progress::erts_thr_progress_later(managed);
            aux_work_data.dd_thr_prgr.set(Some(target));
            self.set_aux_work_flags_wakeup_tid(
                tid,
                ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR,
            );
        }
    }

    // Port of erl_process.c:2157 (handle_delayed_dealloc_thr_prgr), OTP-29.1.1.
    fn handle_allocator_dd_thr_progress(
        &self,
        aux_work_data: &ErtsAuxWorkData,
        managed: &thr_progress::ManagedThread,
    ) {
        let tid = aux_work_data.sched_id;
        self.unset_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR);
        let Some(target) = aux_work_data.dd_thr_prgr.get() else {
            return;
        };
        if !thr_progress::erts_thr_progress_has_reached(&self.progress, target) {
            return;
        }
        let status = arinsal_alloc::typed::handle_owner_work(tid);
        if status.more_work {
            self.set_aux_work_flags_wakeup_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD);
        } else if status.need_thr_progress {
            let target = thr_progress::erts_thr_progress_later(managed);
            aux_work_data.dd_thr_prgr.set(Some(target));
            self.set_aux_work_flags_wakeup_tid(
                tid,
                ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR,
            );
        } else {
            aux_work_data.dd_thr_prgr.set(None);
        }
    }

    fn wake_waiting(&self, pid: Pid) -> bool {
        let Some(process) = self.table.lookup(pid) else {
            return false;
        };
        self.wake_waiting_process(process)
    }

    fn wake_waiting_process(&self, process: ProcRef<T>) -> bool {
        let prio = process.priority().index();
        let Some(kind) = process.run_state().wake(None, prio) else {
            return false;
        };
        self.enqueue(Scheduled::at_prio(&process, kind, prio));
        true
    }

    fn fanin_delivery(&self, _process: &Process<T>, count: usize) {
        if !self.fanin_stats {
            return;
        }
        let delivered = self
            .fanin_delivered
            .fetch_add(count as u64, Ordering::Relaxed)
            + count as u64;
        if delivered.is_multiple_of(250_000)
            || delivered / 250_000 > (delivered - count as u64) / 250_000
        {
            eprintln!(
                "ARINSAL_SCHED_STATS delivered={delivered} live={} process_peak_rss_mib={}",
                self.table.live_count(),
                process_peak_rss_bytes().map_or_else(
                    || "unavailable".to_owned(),
                    |bytes| format!("{:.1}", bytes as f64 / 1_048_576.0)
                )
            );
        }
    }

    /// Run queue a runnable process joins.
    ///
    /// Port of erts/emulator/beam/erl_process.c:6631 (select_enqueue_run_queue), OTP-29.1.1:
    /// an unbound process joins the run queue it last ran on (`p->run_queue`); a run queue
    /// that is offline or blocked by multi-scheduling emigrates its work to an online one.
    fn select_run_queue(&self, process: &Process<T>) -> usize {
        // Port of erts/emulator/beam/erl_process.c:8484-8540 (erts_block_multi_scheduling), OTP-29.1.1.
        if self.scheduling_blocked.load(Ordering::Acquire) {
            return self
                .scheduling_blocker
                .load(Ordering::Acquire)
                .min(self.config.workers - 1);
        }
        let online = self.online_schedulers.load(Ordering::Relaxed).max(1);
        let home = process.scheduler_worker().min(self.config.workers - 1);
        if home < online { home } else { home % online }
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

    /// Port of erts/emulator/beam/erl_process.c:6868 (add2runq) and 6631
    /// (select_enqueue_run_queue), OTP-29.1.1: enqueue on the process's own run
    /// queue (`p->run_queue`), changed only by migration, emigration, or binding.
    /// `smp_notify_inc_runq` wakes that run queue's scheduler only if it sleeps.
    /// Another scheduler takes the process by `try_steal_task` after it ran out of
    /// work, or by `wakeup_other_check` once the surplus passes the limit.
    fn enqueue(&self, item: Scheduled<T>) {
        if let Some(worker) = item.process.bound_worker() {
            item.process.set_scheduler_worker(worker);
            self.run_queues[worker].push(item);
            self.note_queued(worker);
            self.wake_scheduler(worker);
        } else {
            let scheduler = self.enqueue_run_queue(&item.process);
            self.push_run_queue(scheduler, item);
        }
    }

    /// Port of erts/emulator/beam/erl_process.c:6656-6672 (select_enqueue_run_queue for
    /// the normal queue), OTP-29.1.1: the process's run queue, unless the migration paths
    /// tell it to emigrate.
    fn enqueue_run_queue(&self, process: &Process<T>) -> usize {
        let runq = self.select_run_queue(process);
        if self.scheduling_blocked.load(Ordering::Acquire) {
            return runq;
        }
        match self
            .balance
            .check_emigration_need(runq, process.priority().index())
        {
            Some(to) if to < self.online_schedulers.load(Ordering::Acquire) => to,
            _ => runq,
        }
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
                process.priority().index() == prio && process.bound_worker().is_none()
            });
            let Some(item) = taken.pop() else {
                continue;
            };
            if Self::is_current_entry(&item) {
                item.process.set_scheduler_worker(id);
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
        let last = self.run_queues.len() - 1;
        let runq = if self.scheduling_blocked.load(Ordering::Acquire) {
            // erl_process.c:8484 (erts_block_multi_scheduling): the other run queues are
            // evacuated to the blocking scheduler's run queue.
            self.scheduling_blocker.load(Ordering::Acquire).min(last)
        } else {
            let online = self.online_schedulers.load(Ordering::Acquire).max(1);
            let runq = port.run_queue().get().min(last);
            match self
                .balance
                .check_emigration_need(runq, balance::PORT_PRIO_LEVEL)
            {
                Some(to) if to < online => to,
                _ if runq >= online => runq % online,
                _ => runq,
            }
        };
        port.run_queue().set(runq);
        runq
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
        // Publish the queue change before a parker's final epoch check.
        self.note_queued(runq);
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
        self.note_queued(runq);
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
                self.note_queued(runq);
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
            let mut chain =
                victim.take_chain(queue, max, |process| process.bound_worker().is_none());
            if chain.is_empty() {
                continue;
            }
            drop(victim);
            let first = chain.pop_first().expect("stolen run-queue process");
            chain.visit_all(|process| {
                if process.run_state().load(Ordering::Acquire) == QUEUED {
                    process.set_scheduler_worker(id);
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

    /// Publish that `worker`'s run queue changed. Only that scheduler's sleep
    /// check observes it. Another scheduler stays in `scheduler_wait` until
    /// `wake_scheduler` or `wakeup_other_check` pokes it.
    ///
    /// Port of erts/emulator/beam/erl_process.c:3914 (smp_notify_inc_runq), OTP-29.1.1.
    fn note_queued(&self, worker: usize) {
        if let Some(epoch) = self.work_epochs.get(worker) {
            epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn push_run_queue(&self, scheduler: usize, item: Scheduled<T>) {
        item.process.set_scheduler_worker(scheduler);
        self.run_queues[scheduler].push(item);
        // Publish the queue change before a parker's final epoch check.
        self.note_queued(scheduler);
        self.wake_scheduler(scheduler);
    }

    /// A process created outside any parent joins the current scheduler's run queue.
    ///
    /// Port of erts/emulator/beam/erl_process.c:12525-12531 (erl_create_process), OTP-29.1.1.
    /// A thread that is not a scheduler has no run queue of its own and spreads
    /// new processes across the online run queues.
    ///
    /// Port of erts/emulator/beam/erl_process.c:12525-12531 (erl_create_process), OTP-29.1.1.
    fn enqueue_new(&self, item: Scheduled<T>) {
        if item.process.bound_worker().is_some() {
            self.enqueue(item);
            return;
        }
        let online = self.online_schedulers.load(Ordering::Relaxed).max(1);
        let scheduler = self
            .current_worker()
            .unwrap_or_else(|| self.next_queue.fetch_add(1, Ordering::Relaxed))
            % online;
        item.process.set_scheduler_worker(scheduler);
        let scheduler = self.enqueue_run_queue(&item.process);
        self.push_run_queue(scheduler, item);
    }

    // Port of erts/emulator/beam/erl_process.c:5476-5510 (change_no_used_runqs), OTP-29.1.1.
    fn evacuate_offline_local(&self, local: &Local<T>) {
        let online = self.online_schedulers.load(Ordering::Acquire).max(1);
        // Port of erts/emulator/beam/erl_process.c (erts_block_multi_scheduling), OTP-29.1.1:
        // while multi-scheduling is blocked, all work moves to the blocking scheduler.
        let blocker = self
            .scheduling_blocked
            .load(Ordering::Acquire)
            .then(|| self.scheduling_blocker.load(Ordering::Acquire))
            .filter(|blocker| *blocker < online);
        // Port of erts/emulator/beam/erl_process.c:5503 (change_no_used_runqs evacuation
        // target `qix % used`), OTP-29.1.1.
        let target = blocker.unwrap_or(local.worker_id % online);
        // Port of erts/emulator/beam/erl_process.c:4305 (evacuate_run_queue), OTP-29.1.1.
        let worker = local.worker_id;
        if target != worker {
            // Port of erts/emulator/beam/erl_process.c:4351-4372 (evacuate scheduled
            // ports), OTP-29.1.1.
            let mut evacuated = false;
            while self.move_port(worker, target) {
                evacuated = true;
            }
            if evacuated {
                self.note_queued(target);
                self.wake_scheduler(target);
            }
        }
        // Every entry moves, bound ones included (evacuate_run_queue rebinds them).
        let moved = self.run_queues[worker].drain();
        for item in moved {
            if Self::is_current_entry(&item) {
                item.process.set_scheduler_worker(target);
            }
            self.run_queues[target].push(item);
            self.note_queued(target);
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
        for ssi in self.ssi.iter().chain([&self.aux_ssi]) {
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

    /// Adds a timer to the receiver's paused list; when the receiver was resumed in the
    /// meantime, the timer goes back on `wheel` with a fresh identity.
    fn stash_paused(
        &self,
        wheel: &mut Wheel<T::Message>,
        id: u64,
        pid: Pid,
        remaining: u64,
        payload: TimerPayload<T::Message>,
    ) {
        let rejected = {
            let mut payload = Some(payload);
            self.table.with_live(pid, |process| {
                if let Some(paused) = process.btm.lock().paused.as_mut() {
                    paused
                        .list
                        .push((remaining, payload.take().expect("payload present")));
                }
            });
            payload
        };
        if let Some(payload) = rejected {
            self.insert_timer_on_wheel(wheel, id, self.clock.timeout_pos(remaining), payload);
        }
    }

    fn destroy_paused_bif_timers(&self, pid: Pid) {
        // Port of erts/emulator/beam/erl_hl_timer.c:2988 (erts_destroy_paused_bif_timers).
        let _ = self.table.with_live(pid, |process| {
            process.btm.lock().paused.take();
        });
    }

    /// Pause (`erts_pause_bif_timers`) or resume (`erts_resume_paused_bif_timers`) the BIF
    /// timers aimed at `pid`. The pause cancels each timer through the receiver's own tree
    /// under its BTM lock, whichever scheduler's wheel holds it, and keeps its message and time
    /// left in the receiver's paused list; nested pauses only count.
    // Port of erts/emulator/beam/erl_hl_timer.c:2874 (erts_pause_bif_timers) and :2949
    // (erts_resume_paused_bif_timers), OTP-29.1.1.
    fn broadcast_target_timers(&self, pid: Pid, pause: bool) {
        let Some(process) = self.table.lookup(pid) else {
            return;
        };
        if !pause {
            self.resume_bif_timers(&process);
            return;
        }
        // Exit has to destroy the paused list (erts_destroy_paused_bif_timers).
        proc_flags::publish(&process.exit_flags, proc_flags::BIF_TIMERS);
        let current = self.current_worker();
        let mut btm = process.btm.lock();
        if let Some(paused) = btm.paused.as_mut() {
            paused.count += 1;
            return;
        }
        let taken = btm.tree.pause_all(self.clock.time_left_now_ms());
        let mut list = Vec::with_capacity(taken.len());
        for timer in taken {
            list.push((timer.remaining, timer.payload));
            // access_btm after a won cancel: the owner removes the timer from its service at
            // once (`sid == esdp->no`), any other scheduler's timer goes on its owner's
            // canceled-timer queue (queue_canceled_timer).
            if current == Some(timer.sid - 1) {
                self.with_owner_timer_service(timer.sid - 1, |service| {
                    service.wheel.cleanup_canceled(timer.timer)
                })
                .expect("the current scheduler owns its timer service");
            } else {
                self.canceled_timers[timer.sid - 1].push(CanceledTimer { timer: timer.timer });
                self.erts_notify_canceled_timer(timer.sid);
            }
        }
        btm.paused = Some(PausedBifTimers { count: 1, list });
    }

    /// The last resume re-arms the held timers with the time they had left, each with a fresh
    /// identity, on the resuming scheduler's wheel.
    fn resume_bif_timers(&self, process: &Process<T>) {
        let list = {
            let mut btm = process.btm.lock();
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
        for (remaining, payload) in list {
            let _ = self.create_timer(self.btm_refn(), payload, remaining);
        }
    }

    /// `esdp->timer_wheel` of the calling thread when it is scheduler `worker` of this
    /// runtime.
    // Port of erts/emulator/beam/erl_hl_timer.c (the owner reaches its wheel through
    // `erts_get_scheduler_data()->timer_wheel`), OTP-29.1.1.
    fn with_owner_timer_service<R>(
        &self,
        worker: usize,
        f: impl FnOnce(&mut TimerService<T::Message>) -> R,
    ) -> Option<R> {
        erts_get_scheduler_data::<T, _>(|esdp| {
            if esdp.worker != Some(worker) || !std::ptr::eq(Arc::as_ptr(&esdp.run_queue), self) {
                return None;
            }
            esdp.timer_wheel
                .as_ref()
                .map(|service| with_scheduler_timer_service(service, f))
        })
        .flatten()
    }

    // Port of erts/emulator/beam/erl_process.c:7028 (active_sys_enqueue), OTP-29.1.1:
    // elevate the actual priority to the task priority and, when the process already
    // sits in a lower priority run queue, enqueue it once more at the task priority
    // (erts uses a proxy process struct for that second entry).
    fn deliver_sys_task(
        &self,
        from: arinsal_term::Term,
        to: Pid,
        payload: Payload<T::Message>,
        priority: Priority,
    ) -> Result<(), Error> {
        let process = self.table.lookup(to).ok_or(Error::NoProcess)?;
        let before =
            Priority::from_index(psflg::act_prio(process.elevate_sys_task_prio(priority, 0)) as u8);
        self.deliver(from, to, payload, None)?;
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:1275
        // (maybe_elevate_sig_handling_prio), OTP-29.1.1: a dirty target cannot run at the
        // elevated priority, so its matching dirty signal handler is notified.
        let state = process.input.state().load(Ordering::SeqCst);
        if Self::need_dirty_sig_handling(state) {
            self.notify_dirty_signal_handler(&process, Some(priority));
        }
        if priority.index() < before.index() {
            let prio = priority.index();
            // Port of erts/emulator/beam/erl_process.c:7028 (active_sys_enqueue): a queued process
            // gets an entry at the higher priority unless it already has one there or higher.
            if let Some(kind) = process.run_state().enqueue_higher(prio)
                && kind != Enqueue::Not
            {
                let item = Scheduled::at_prio(&process, kind, prio);
                // The extra entry counts in the run queue lengths like any other entry
                // (enqueue_process does not tell proxies apart).
                if let Some(worker) = process.bound_worker() {
                    self.run_queues[worker].push(item);
                    self.note_queued(worker);
                    self.wake_scheduler(worker);
                } else {
                    // The entry joins the run queue the process sits in (erts_get_runq_proc).
                    let scheduler = self.select_run_queue(&process);
                    self.run_queues[scheduler].push(item);
                    self.note_queued(scheduler);
                    self.wake_scheduler(scheduler);
                }
            }
        }
        Ok(())
    }

    fn deliver(
        &self,
        from: arinsal_term::Term,
        to: Pid,
        payload: Payload<T::Message>,
        local: Option<&Local<T>>,
    ) -> Result<(), DeliveryError<T::Message>> {
        self.deliver_node(to, event_node(from, payload), local)
    }

    /// [`Self::deliver`] of a signal node the sender allocated.
    fn deliver_node(
        &self,
        to: Pid,
        signal: OwnedSignal<Event<T::Message>>,
        local: Option<&Local<T>>,
    ) -> Result<(), DeliveryError<T::Message>> {
        // A scheduler worker already participates in thread progress, so its send mirrors
        // erts_proc_lookup_raw without adding an unmanaged delay point per message.
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:1076-1170 (proc_queue_signal),
        // OTP-29.1.1: lookup, enqueue, then make one notification decision.
        let force_enqueue = !signal.is_lazy()
            && matches!(&signal.payload, Payload::Signal(Signal::LiteralAreaCopy(_)));
        // erts_proc_lookup_raw: a managed thread (normal scheduler or the aux thread)
        // delays nothing. `local` is only Some on a scheduler that already holds its
        // Local borrow; misc aux work still runs on a managed thread with `local` None.
        let managed = local.is_some() || thr_progress::is_managed_thread_of(&self.progress);
        let mut signal = Some(signal);
        let enqueue = |process: &ProcRef<T>| {
            let signal = signal.take().expect("signal is delivered once");
            self.fanin_delivery(process, 1);
            let from = node_from(&signal);
            let kind = signal_kind(&signal);
            match process.input.push_routed_node(
                &self.progress_domain,
                || signal_buffer_slot(from),
                signal,
            ) {
                Ok(state) => {
                    self.wake_after_publish(process, local, force_enqueue, Some(state), kind);
                    Ok(())
                }
                Err(signal) => Err(DeliveryError::from_node(Error::NoProcess, signal)),
            }
        };
        let delivered = if managed {
            self.table.with_live_managed(to, enqueue)
        } else {
            self.table.with_live(to, enqueue)
        };
        match delivered {
            Some(result) => result,
            None => Err(DeliveryError::from_node(
                Error::NoProcess,
                signal.expect("a missing target does not consume the signal"),
            )),
        }
    }

    /// `proc_queue_signal` with `sender == NULL`: no `MAYBE_SELF_SIGS`, buffer slot from
    /// `erts_internal_hash(from)` rather than the pid in the event node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1190-1203, OTP-29.1.1.
    fn deliver_null_sender(
        &self,
        to: Pid,
        order_by_hash: u64,
        signal: OwnedSignal<Event<T::Message>>,
        local: Option<&Local<T>>,
    ) -> Result<(), DeliveryError<T::Message>> {
        let force_enqueue = !signal.is_lazy()
            && matches!(&signal.payload, Payload::Signal(Signal::LiteralAreaCopy(_)));
        let managed = local.is_some() || thr_progress::is_managed_thread_of(&self.progress);
        let mut signal = Some(signal);
        let enqueue = |process: &ProcRef<T>| {
            let signal = signal.take().expect("signal is delivered once");
            self.fanin_delivery(process, 1);
            let kind = signal_kind(&signal);
            let state = match process.input.push_routed_node(
                &self.progress_domain,
                || order_by_hash as usize,
                signal,
            ) {
                Ok(state) => state,
                Err(signal) => return Err(DeliveryError::from_node(Error::NoProcess, signal)),
            };
            self.wake_after_publish(process, local, force_enqueue, Some(state), kind);
            Ok(())
        };
        let delivered = if managed {
            self.table.with_live_managed(to, enqueue)
        } else {
            self.table.with_live(to, enqueue)
        };
        match delivered {
            Some(result) => result,
            None => Err(DeliveryError::from_node(
                Error::NoProcess,
                signal.expect("a missing target does not consume the signal"),
            )),
        }
    }

    fn deliver_live(
        &self,
        process: &ProcRef<T>,
        from: arinsal_term::Term,
        payload: Payload<T::Message>,
        local: Option<&Local<T>>,
    ) -> Result<(), Error> {
        self.deliver_live_node(process, event_node(from, payload), local)
            .map_err(Into::into)
    }

    fn deliver_live_node(
        &self,
        process: &ProcRef<T>,
        signal: OwnedSignal<Event<T::Message>>,
        local: Option<&Local<T>>,
    ) -> Result<(), DeliveryError<T::Message>> {
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:1560-1563, OTP-29.1.1.
        // Literal-copy requests are non-message signals and enter a shared run queue.
        let force_enqueue = !signal.is_lazy()
            && matches!(&signal.payload, Payload::Signal(Signal::LiteralAreaCopy(_)));
        self.fanin_delivery(process, 1);
        self.deliver_process_node(process, signal, local, true, force_enqueue)?;
        Ok(())
    }

    fn deliver_process_node(
        &self,
        process: &ProcRef<T>,
        signal: OwnedSignal<Event<T::Message>>,
        local: Option<&Local<T>>,
        wake: bool,
        force_enqueue: bool,
    ) -> Result<u32, DeliveryError<T::Message>> {
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:712-800 (enqueue_signals), OTP-29.1.1:
        // an exited receiver is detected under the msgq lock, where its exit closed the queue.
        // No state load first: the closed in-queue rejects the signal, and the read-modify-write
        // that sets the in-queue bits returns the state word the wake decision works from.
        let from = node_from(&signal);
        if from == arinsal_term::Term::from(process.pid()) {
            process.set_maybe_self_sigs();
        }
        let kind = signal_kind(&signal);
        let state = match process.input.push_routed_node(
            &self.progress_domain,
            || signal_buffer_slot(from),
            signal,
        ) {
            Ok(state) => state,
            Err(signal) => return Err(DeliveryError::from_node(Error::NoProcess, signal)),
        };
        if wake {
            self.wake_after_publish(process, local, force_enqueue, Some(state), kind);
        }
        Ok(state)
    }

    fn deliver_block(
        &self,
        process: &ProcRef<T>,
        events: &mut Vec<OwnedSignal<Event<T::Message>>>,
        local: Option<&Local<T>>,
        wake: bool,
        force_enqueue: bool,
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
        self.fanin_delivery(process, count);
        if process
            .input
            .push_block_routed(&self.progress_domain, events, |event| {
                signal_buffer_slot(node_from(event))
            })
            .is_err()
        {
            return Err(Error::NoProcess);
        }
        if wake {
            self.wake_after_publish(process, local, force_enqueue, None, kind);
        }
        Ok(())
    }

    fn wake_after_publish(
        &self,
        process: &ProcRef<T>,
        local: Option<&Local<T>>,
        force_enqueue: bool,
        state: Option<u32>,
        (nonmsg, msgs): (bool, bool),
    ) {
        // Port of erts/emulator/beam/erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message),
        // OTP-29.1.1: read the state and schedule only a process that is not active. The
        // SeqCst load orders after the SeqCst enqueue (see the wake protocol above).
        let prio = process.priority().index();
        // erts tests the state word the enqueue returned (erts_proc_notify_new_sig), not a
        // fresh read; it reads only when no state was returned.
        let state = state.unwrap_or_else(|| process.input.state().load(Ordering::SeqCst));
        let need_dirty = Self::need_dirty_sig_handling(state);
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:10411-10418 and
        // erl_proc_sig_queue.h:2063-2088 (erts_proc_notify_new_sig / erts_proc_notify_new_message),
        // OTP-29.1.1: non-message signals schedule the process for system work
        // (ERTS_PSFLG_ACTIVE_SYS, plus ERTS_PSFLG_ACTIVE when messages came along); messages
        // alone make it active.
        let kind = if nonmsg {
            let enable = if msgs { psflg::ACTIVE } else { 0 };
            if state & (psflg::EXITING | psflg::ACTIVE_SYS) == 0 || !state & enable != 0 {
                process.run_state().sys_schedule(Some(state), prio, enable)
            } else {
                None
            }
        } else {
            process.run_state().wake(Some(state), prio)
        };
        // Port of erts/emulator/beam/erl_proc_sig_queue.h:2086 (erts_proc_notify_new_message):
        // the handler is notified from the state read before scheduling.
        if need_dirty {
            self.notify_dirty_signal_handler(process, None);
        }
        let Some(kind) = kind else {
            return;
        };
        // The receive timer stays set: the receiver cancels it when it matches a message
        // (erts_proc_notify_new_message only schedules the process).
        let item = Scheduled::at_prio(process, kind, prio);
        if force_enqueue {
            self.enqueue(item);
        } else {
            self.place_runnable(item, local);
        }
    }

    /// A woken process joins the tail of its own run queue (select_enqueue_run_queue,
    /// enqueue_process); a run queue of another scheduler gets its scheduler woken, if it
    /// sleeps.
    // Port of erts/emulator/beam/erl_process.c:3954 (enqueue_process appends to the priority
    // queue) and :6656-6672 (select_enqueue_run_queue), OTP-29.1.1.
    fn place_runnable(&self, item: Scheduled<T>, local: Option<&Local<T>>) {
        let online_schedulers;
        if let Some(local) = local
            && item.process.bound_worker().is_none()
            && {
                // Keep the queue choice on one scheduler-count snapshot, as
                // `select_enqueue_run_queue` chooses one run queue for the enqueue.
                online_schedulers = self.online_schedulers.load(Ordering::Acquire);
                online_schedulers > 1 || local.worker_id == 0
            }
        {
            // With one scheduler online the target run queue is run queue 0, this one
            // (select_enqueue_run_queue returns the only online queue).
            let scheduler = if online_schedulers > 1 {
                self.enqueue_run_queue(&item.process)
            } else {
                0
            };
            if scheduler == local.worker_id {
                item.process.set_scheduler_worker(local.worker_id);
                self.run_queues[scheduler].push(item);
            } else {
                self.push_run_queue(scheduler, item);
            }
            return;
        }
        self.enqueue(item);
    }

    /// `erts_cancel_proc_timer` on behalf of the receiver itself (its exit).
    // Port of erts/emulator/beam/erl_hl_timer.c:2832-2846 (erts_cancel_proc_timer), OTP-29.1.1.
    fn cancel_proc_timer(&self, process: &Process<T>) {
        let old = process.rtimer.word.swap(0, Ordering::AcqRel);
        if is_wheel_timer(old) {
            self.continue_cancel_ptimer(old);
        }
    }

    /// The receiver swapped its receive timer `tmr` out of `c_p->common.timer`; its reference
    /// goes with the timer to the owner, the scheduler in `roflgs & ERTS_TMR_ROFLG_SID_MASK`.
    // Port of erts/emulator/beam/erl_hl_timer.c:1778 (continue_cancel_ptimer), OTP-29.1.1:
    // the owner cleans the timer up at once (cleanup_sched_local_canceled_timer); any other
    // thread queues it on the owner's canceled-timer queue (queue_canceled_timer).
    fn continue_cancel_ptimer(&self, tmr: u64) {
        let sid = timer::timer_sid::<T::Message>(tmr);
        if self
            .with_owner_timer_service(sid - 1, |service| service.wheel.cleanup_canceled(tmr))
            .is_none()
        {
            self.canceled_timers[sid - 1].push(CanceledTimer { timer: tmr });
            self.erts_notify_canceled_timer(sid);
        }
    }

    /// The receive timer `expected` fired: mark the process timed out, and schedule it if it
    /// waits. A running or runnable process sees the mark when it next waits or is scheduled
    /// in.
    // Port of erts/emulator/beam/erl_hl_timer.c:692-706 (proc_timeout_common), OTP-29.1.1:
    // take MSG_RECEIVE around the state read so wait cannot clear ACTIVE between the timeout
    // check and the timeout callback's wake decision.
    fn proc_timeout(
        &self,
        process: ProcRef<T>,
        tmr: u64,
        local: Option<&Local<T>>,
        before_wake: &mut dyn FnMut(),
    ) -> bool {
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
        let prio = process.priority().index();
        if state & (psflg::ACTIVE | psflg::EXITING) == 0
            && let Some(kind) = process.run_state().wake(None, prio)
        {
            before_wake();
            self.place_runnable(Scheduled::at_prio(&process, kind, prio), local);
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
        if force || local.check_time_reds.get() >= self.config.reductions {
            local.last_monotonic_ms.set(self.clock.now_ms());
            local.check_time_reds.set(0);
        }
        local.last_monotonic_ms.get()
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
        service: &UnsafeCell<TimerService<T::Message>>,
        local: &Local<T>,
        force: bool,
        before_bump: &mut dyn FnMut(),
    ) {
        let now = self.scheduler_time(local, force);
        if now < with_scheduler_timer_service(service, |service| service.wheel.next_timeout_time())
        {
            return;
        }
        before_bump();
        with_scheduler_timer_service(service, |service| {
            service.wheel.bump_timers(now, &mut |id, event, tw, data| {
                let tmr = event.timer;
                let proc_handle_taken = {
                    let mut timer_insert = |_worker, ms, payload| {
                        let id = self.timer_id(&payload);
                        let deadline = self.clock.timer_position(ms).1;
                        data.insert_on(tw, id, deadline, payload);
                    };
                    self.fire_timer(
                        local.worker_id,
                        id,
                        event,
                        Some(local),
                        Some(&mut timer_insert),
                    )
                };
                if proc_handle_taken {
                    data.release_ptimer_handle(tmr);
                }
            });
        });
    }

    fn poll_timers(
        &self,
        service: &UnsafeCell<TimerService<T::Message>>,
        local: &Local<T>,
        force: bool,
    ) {
        self.poll_timers_with(service, local, force, &mut || {});
    }

    /// Returns `true` when a receive timer's timeout won `c_p->common.timer`: the handle's
    /// reference is then the timeout's to drop (`tw_proc_timeout`).
    // Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout), OTP-29.1.1: the
    // scheduler removes timer links before publishing the prepared message to the receiver.
    fn fire_timer<'a>(
        &'a self,
        worker: usize,
        id: u64,
        event: TimerEvent<T::Message>,
        local: Option<&'a Local<T>>,
        timer_insert: Option<&'a mut TimerInsert<'a, T::Message>>,
    ) -> bool {
        let TimerEvent {
            timer: tmr,
            payload: event,
            port_receiver,
        } = event;
        if let Some(receiver) = port_receiver {
            return receiver.timeout(tmr);
        }
        match event {
            TimerPayload::Message(pid, message, wrapped) => {
                let payload = if wrapped {
                    Payload::Timer {
                        reference: TimerId(id),
                        message: Box::new(message),
                    }
                } else {
                    // OTP calls erts_queue_message only after timer-side bookkeeping is retired.
                    Payload::Message(message)
                };
                let _ = self.deliver(
                    arinsal_term::Term::atom(arinsal_term::atoms::CLOCK_SERVICE),
                    pid,
                    payload,
                    local,
                );
            }
            TimerPayload::Callback(pid, callback) => {
                let mut ctx = CallbackCtx {
                    inner: self,
                    pid,
                    worker,
                    local,
                    timer_insert,
                };
                callback(&mut ctx);
            }
            TimerPayload::Port => unreachable!("ErtsTmrHead dispatches port receivers"),
            TimerPayload::AuxWorkTimeout => self.aux_work_timeout(worker, timer_insert),
            TimerPayload::ResolvedMessage(resolve, message, wrapped) => {
                if let Some(pid) = resolve() {
                    let payload = if wrapped {
                        Payload::Timer {
                            reference: TimerId(id),
                            message: Box::new(message),
                        }
                    } else {
                        Payload::Message(message)
                    };
                    let _ = self.deliver(
                        arinsal_term::Term::atom(arinsal_term::atoms::CLOCK_SERVICE),
                        pid,
                        payload,
                        local,
                    );
                }
            }
            TimerPayload::Wake(pid) => {
                return self
                    .table
                    .lookup(pid)
                    .is_some_and(|process| self.proc_timeout(process, tmr, local, &mut || {}));
            }
        }
        false
    }

    fn start_timer(
        &self,
        pid: Pid,
        ms: u64,
        payload: TimerPayload<T::Message>,
        local: Option<&Local<T>>,
    ) -> Result<TimerRef, Error> {
        self.start_timer_payload(pid, ms, payload, local, None)
            .map(|timer| timer.expect("a BIF timer is created on the calling scheduler"))
    }

    /// `erts_start_timer_callback`: no handle, as erts returns none.
    fn start_callback_timer(
        &self,
        pid: Pid,
        ms: u64,
        payload: TimerPayload<T::Message>,
        local: Option<&Local<T>>,
    ) -> Result<(), Error> {
        self.start_timer_payload(pid, ms, payload, local, None)
            .map(|_| ())
    }

    fn start_resolved_timer(
        &self,
        owner: Pid,
        ms: u64,
        resolve: Arc<dyn Fn() -> Option<Pid> + Send + Sync>,
        message: T::Message,
        wrapped: bool,
        local: Option<&Local<T>>,
    ) -> Result<TimerRef, Error> {
        self.start_timer_payload(
            owner,
            ms,
            TimerPayload::ResolvedMessage(resolve, message, wrapped),
            local,
            None,
        )
        .map(|timer| timer.expect("a BIF timer is created on the calling scheduler"))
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
        let (_, deadline) = self.clock.timer_position(ms);
        self.with_owner_timer_service(worker, |service| {
            service.wheel.insert_port(deadline, receiver)
        })
        .expect("the current scheduler owns its timer service")
    }

    /// `setup_bif_timer` / `erts_start_timer_callback`: the timer is created on the calling
    /// scheduler's service. Only a callback timer may be started off a normal scheduler; erts
    /// then asks scheduler 1 to create it and returns no handle.
    // Port of erts/emulator/beam/erl_hl_timer.c:1804 (setup_bif_timer: esdp =
    // erts_proc_sched_data(c_p)) and :2718 (erts_start_timer_callback), OTP-29.1.1.
    fn start_timer_payload(
        &self,
        pid: Pid,
        ms: u64,
        payload: TimerPayload<T::Message>,
        local: Option<&Local<T>>,
        caller: Option<&ProcShared<T::Message>>,
    ) -> Result<Option<TimerRef>, Error> {
        // erts_proc_lookup_raw in `setup_bif_timer`: a managed thread reads the slot alone.
        let managed = thr_progress::is_managed_thread_of(&self.progress);
        if caller.is_none() && self.table.lookup_from(pid, managed).is_none() {
            return Err(Error::NoProcess);
        }
        let Some(worker) = self.current_worker() else {
            assert!(
                matches!(
                    payload,
                    TimerPayload::Callback(..) | TimerPayload::AuxWorkTimeout
                ),
                "a BIF timer is set by a process on a normal scheduler (setup_bif_timer)"
            );
            self.start_callback_timer_request(ms, payload);
            return Ok(None);
        };
        let id = self.timer_id(&payload);
        // erts_sched_make_ref_in_buffer(esdp): the reference names the creating scheduler.
        debug_assert!(
            TimerId(id)
                .ref_key()
                .is_none_or(|key| { TimerRef::from_ref_key(key).worker == worker })
        );
        if ms == 0 {
            // A zero timeout creates no timer; no receive timer comes here.
            let _ = self.fire_timer(
                worker,
                id,
                TimerEvent {
                    timer: 0,
                    payload,
                    port_receiver: None,
                },
                local,
                None,
            );
            return Ok(Some(TimerRef { worker, id }));
        }
        Ok(Some(self.create_timer(id, payload, ms)))
    }

    /// `create_tw_timer` / `create_hl_timer` on `esdp->timer_wheel` of the calling scheduler.
    // Port of erts/emulator/beam/erl_hl_timer.c:877 (create_tw_timer) and :1219
    // (create_hl_timer), OTP-29.1.1.
    fn create_timer(&self, id: u64, payload: TimerPayload<T::Message>, ms: u64) -> TimerRef {
        let worker = self
            .current_worker()
            .expect("a timer is created on a normal scheduler");
        let (_, deadline) = self.clock.timer_position(ms);
        self.with_owner_timer_service(worker, |service| {
            self.insert_timer_on_wheel(&mut service.wheel, id, deadline, payload)
        })
        .expect("the current scheduler owns its timer service");
        TimerRef { worker, id }
    }

    /// `erts_start_timer_callback` off a normal scheduler: scheduler 1 creates the timer from
    /// its misc aux work.
    // Port of erts/emulator/beam/erl_hl_timer.c:2700-2750 (ErtsStartCallbackTimerRequest,
    // erts_schedule_misc_aux_work(1, scheduled_start_callback_timer)), OTP-29.1.1.
    fn start_callback_timer_request(&self, ms: u64, payload: TimerPayload<T::Message>) {
        let (_, timeout_pos) = self.clock.timer_position(ms);
        self.erts_schedule_misc_aux_work_raw(
            1,
            scheduled_start_callback_timer::<T>,
            misc_aux_work::boxed_arg(StartCallbackTimerRequest {
                timeout_pos,
                payload,
            }),
        );
    }

    /// The identity a new timer is created with: a BIF timer's is the `refn` of the reference
    /// it was started with, made on the calling scheduler when the message carries none. A
    /// receive, port or callback timer has none.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: `ref =
    // erts_sched_make_ref_in_buffer(esdp, hp)`; init_btm_specifics: `tmr->btm.refn`),
    // OTP-29.1.1.
    fn timer_id(&self, payload: &TimerPayload<T::Message>) -> u64 {
        match payload {
            TimerPayload::Message(_, message, _) | TimerPayload::ResolvedMessage(_, message, _) => {
                message
                    .timer_ref_key()
                    .map_or_else(|| self.btm_refn(), |key| key | timer::REF_KEY_TIMER_BIT)
            }
            TimerPayload::Wake(_)
            | TimerPayload::Callback(..)
            | TimerPayload::Port
            | TimerPayload::AuxWorkTimeout => 0,
        }
    }

    /// `erts_sched_make_ref_in_buffer(esdp, hp)`: a new reference of the calling scheduler,
    /// as the `refn` of a BIF timer it creates.
    // Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer,
    // erts_resume_paused_bif_timers: "Lifted from setup_bif_timer"), OTP-29.1.1.
    fn btm_refn(&self) -> u64 {
        erts_get_scheduler_data::<T, _>(|esdp| {
            unique::ordinary_ref_key(esdp.erts_sched_make_ref_in_array())
        })
        .expect("a BIF timer is created on a scheduler")
            | timer::REF_KEY_TIMER_BIT
    }

    fn insert_timer_on_wheel(
        &self,
        wheel: &mut Wheel<T::Message>,
        id: u64,
        deadline: u64,
        payload: TimerPayload<T::Message>,
    ) {
        let target = match &payload {
            TimerPayload::Message(target, _, _) => Some(*target),
            _ => None,
        };
        wheel.insert(id, deadline, payload);
        let Some(target) = target else {
            return;
        };
        let managed = thr_progress::is_managed_thread_of(&self.progress);
        let Some(process) = self.table.lookup_from(target, managed) else {
            let _ = wheel.cancel_at(id, self.clock.time_left_now_ms());
            return;
        };
        proc_flags::publish(&process.exit_flags, proc_flags::BIF_TIMERS);
        if wheel.link_bif_target(id, BifTimerOwner::from_process(&process))
            && let Some((remaining, payload)) = wheel.cancel_at(id, self.clock.time_left_now_ms())
        {
            self.stash_paused(wheel, id, target, remaining, payload);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:2237 (access_bif_timer) and :2161
    // (bif_timer_access_request), OTP-29.1.1: the owning scheduler accesses its wheel
    // directly; any other thread schedules the access as misc aux work on the owner, which
    // answers through `callback`.
    fn access_bif_timer(&self, reference: TimerRef, cancel: bool, reply: Option<TimerAccessReply>) {
        if reference.worker >= self.canceled_timers.len() {
            if let Some(reply) = reply {
                reply.send(None);
            }
            return;
        }
        if self.current_worker() == Some(reference.worker) {
            if let Some(reply) = reply {
                reply.send(self.try_access_timer_local(reference, cancel).flatten());
            } else {
                let _ = self.try_access_timer_local(reference, cancel);
            }
            return;
        }
        self.erts_schedule_misc_aux_work_raw(
            reference.worker + 1,
            bif_timer_access_request::<T>,
            misc_aux_work::boxed_arg(BifTimerAccessRequest {
                reference,
                cancel,
                reply,
            }),
        );
    }

    /// Cancels or reads a timer when the calling thread owns its wheel: the answer is immediate
    /// and nothing is allocated. `None` when another scheduler owns the wheel.
    // Port of erts/emulator/beam/erl_hl_timer.c:2237 (access_bif_timer -> access_sched_local_btm
    // when `sid == esdp->no`), OTP-29.1.1.
    fn try_access_timer_local(&self, reference: TimerRef, cancel: bool) -> Option<Option<u64>> {
        self.with_owner_timer_service(reference.worker, |service| {
            self.try_access_timer_service(service, reference, cancel)
        })
        .flatten()
    }

    fn try_access_timer_service(
        &self,
        service: &mut TimerService<T::Message>,
        reference: TimerRef,
        cancel: bool,
    ) -> Option<Option<u64>> {
        let now = self.clock.time_left_now_ms();
        Some(if cancel {
            let canceled = service.wheel.cancel_at(reference.id, now);
            canceled.map(|(remaining, _)| remaining)
        } else {
            service.wheel.remaining_at(reference.id, now)
        })
    }
}

/// `ErtsStartCallbackTimerRequest`: the timeout position is taken by the requester.
// Port of erts/emulator/beam/erl_hl_timer.c:2693 (ErtsStartCallbackTimerRequest), OTP-29.1.1.
struct StartCallbackTimerRequest<M: SignalMessage> {
    timeout_pos: u64,
    payload: TimerPayload<M>,
}

struct BifTimerAccessRequest {
    reference: TimerRef,
    cancel: bool,
    reply: Option<TimerAccessReply>,
}

enum TimerAccessReply {
    Channel(mpsc::Sender<Option<u64>>),
    Callback(Box<dyn FnOnce(Option<u64>) + Send>),
}

impl TimerAccessReply {
    fn send(self, remaining: Option<u64>) {
        match self {
            Self::Channel(sender) => {
                let _ = sender.send(remaining);
            }
            Self::Callback(callback) => callback(remaining),
        }
    }
}

/// `scheduled_start_callback_timer(req)`: scheduler 1 creates the requested callback timer on
/// its own service.
// Port of erts/emulator/beam/erl_hl_timer.c:2700 (scheduled_start_callback_timer), OTP-29.1.1.
fn scheduled_start_callback_timer<T: Task>(
    local: Option<&Local<T>>,
    worker: usize,
    arg: misc_aux_work::Argument,
) {
    let Some(local) = local else {
        return;
    };
    let request = misc_aux_work::take_boxed_arg::<StartCallbackTimerRequest<T::Message>>(arg);
    debug_assert_eq!(local.worker_id, worker);
    erts_get_scheduler_data::<T, _>(|esdp| {
        let service = esdp
            .timer_wheel
            .as_ref()
            .expect("scheduler 1 has a timer wheel");
        let rq = &*esdp.run_queue;
        let id = rq.timer_id(&request.payload);
        with_scheduler_timer_service(service, |service| {
            rq.insert_timer_on_wheel(&mut service.wheel, id, request.timeout_pos, request.payload);
        });
    })
    .expect("a callback timer request runs on scheduler 1");
}

/// `bif_timer_access_request(req)`: the owner scheduler performs the concrete timer access and
/// returns its result to the requester.
// Port of erts/emulator/beam/erl_hl_timer.c:2161 (bif_timer_access_request), OTP-29.1.1.
fn bif_timer_access_request<T: Task>(
    local: Option<&Local<T>>,
    worker: usize,
    arg: misc_aux_work::Argument,
) {
    let Some(local) = local else {
        return;
    };
    let request = misc_aux_work::take_boxed_arg::<BifTimerAccessRequest>(arg);
    debug_assert_eq!(local.worker_id, worker);
    erts_get_scheduler_data::<T, _>(|esdp| {
        let service = esdp
            .timer_wheel
            .as_ref()
            .expect("timer access request runs on a scheduler");
        let remaining = with_scheduler_timer_service(service, |service| {
            let now = esdp.run_queue.clock.time_left_now_ms();
            if request.cancel {
                service
                    .wheel
                    .cancel_at(request.reference.id, now)
                    .map(|(remaining, _)| remaining)
            } else {
                service.wheel.remaining_at(request.reference.id, now)
            }
        });
        if let Some(reply) = request.reply {
            reply.send(remaining);
        }
    })
    .expect("timer access request runs on a scheduler thread");
}

/// A reusable buffer of signal nodes for one delivery.
type MessageSlab<T> = Vec<OwnedSignal<Event<<T as Task>::Message>>>;

/// The `ErtsSchedulerData` fields of a normal scheduler that only its own thread touches.
/// erts reads them through the `esdp` pointer from anywhere on that thread, nested or not
/// (erts_schedule, check_activities_to_run, the signal sends of a BIF): each field is its own
/// cell, borrowed only inside one leaf method, so no reentry can find it borrowed.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_), OTP-29.1.1.
struct Local<T: Task> {
    worker_id: usize,
    message_slabs: RefCell<Vec<MessageSlab<T>>>,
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
    last_process: Cell<Option<Pid>>,
    /// Port of erts/emulator/beam/erl_process.h:501-502 (`wakeup_other`,
    /// `wakeup_other_reds`), OTP-29.1.1.
    wakeup_other: Cell<i64>,
    wakeup_other_reds: Cell<i64>,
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
/// A runtime timer callback; it runs on a scheduler thread when the timer expires.
pub type TimerCallback<M> = Box<dyn FnOnce(&mut dyn TimerCallbackCtx<M>) + Send>;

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

/// What a [`TimerCallback`] may do for the process that started it.
pub trait TimerCallbackCtx<M> {
    /// Start another callback timer for the same process.
    fn start_timer_callback(&mut self, ms: u64, callback: TimerCallback<M>);
    /// Queue a plain message to the process.
    fn send(&mut self, msg: M);
}

struct CallbackCtx<'a, T: Task> {
    inner: &'a Inner<T>,
    pid: Pid,
    worker: usize,
    local: Option<&'a Local<T>>,
    timer_insert: Option<&'a mut TimerInsert<'a, T::Message>>,
}

impl<T: Task> TimerCallbackCtx<T::Message> for CallbackCtx<'_, T> {
    fn start_timer_callback(&mut self, ms: u64, callback: TimerCallback<T::Message>) {
        if let Some(insert) = self.timer_insert.as_deref_mut() {
            insert(self.worker, ms, TimerPayload::Callback(self.pid, callback));
        } else {
            let _ = self.inner.start_callback_timer(
                self.pid,
                ms,
                TimerPayload::Callback(self.pid, callback),
                self.local,
            );
        }
    }
    fn send(&mut self, msg: T::Message) {
        let _ = self
            .inner
            .deliver(self.pid.into(), self.pid, Payload::Message(msg), self.local);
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
    /// The `c_p_have_locks` of erts_pid2proc_opt: `ERTS_PROC_LOCK_MAIN` when this thread holds
    /// `proc`'s main lock (a normal scheduler's slice, or a caller acting as `proc`), none on a
    /// dirty scheduler, which runs the process without it.
    c_p_have_locks: ErtsProcLocks,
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
    /// `pending_signal`.
    pending_signal: PendingSlot,
    /// `thr_id`, `unique`, `ref`.
    ref_unique: unique::SchedRefUnique,
    /// `match_pseudo_process`.
    match_pseudo_process: MatchPseudoProcess,
    /// `erts_no_schedulers`.
    worker_count: usize,
    /// `virtual_reds`: part of the consumed budget that is not work. `erts_schedule` reads it
    /// at schedule-out and resets it.
    virtual_reds: Cell<u32>,
    /// `sched_wall_time` of this scheduler.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.sched_wall_time), OTP-29.1.1.
    sched_wall_time: SchedulerWallTimeData,
    /// `timer_wheel` owned by this normal scheduler; `None` on a dirty scheduler. Its raw
    /// access is confined to `timer::raw`, and timeout callbacks re-enter through the wheel
    /// pointer supplied by `erts_bump_timers`.
    timer_wheel: Option<UnsafeCell<TimerService<T::Message>>>,
    /// `next_tmo_ref`, `timer_service` and `aux_work_data` of a normal
    /// scheduler: its local state, which this thread's signal sends also reach
    /// (`WorkerSender`). `None` on a dirty scheduler.
    local: Option<Rc<Local<T>>>,
    /// `thr_progress_data`: a normal scheduler is a managed thread.
    thr_progress_data: Option<thr_progress::ManagedThread>,
    /// Per-scheduler auxiliary work state (`esdp->aux_work_data`).
    aux_work_data: ErtsAuxWorkData,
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
            let pid =
                Pid::from_data(arinsal_term::ptab::process_table_layout().pixdata2data(word >> 4));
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

    pub(crate) fn schedule_later_op_args(&self, args: thr_progress::raw::LaterOpArgs) {
        enqueue_later_op_args(args, Some(&self.run_queue));
    }

    /// Next ordinary-reference words from `esdp->ref` (`esdp->ref++`, no lock).
    // Port of erts/emulator/beam/erl_bif_unique.h (`erts_sched_make_ref_in_array`), OTP-29.1.1.
    #[inline]
    pub fn erts_sched_make_ref_in_array(&self) -> [u32; 3] {
        self.ref_unique.erts_sched_make_ref_in_array()
    }

    /// The locks a process running on this scheduler holds: the main lock on a normal
    /// scheduler (erts_schedule returns `p` with ERTS_PROC_LOCK_MAIN), none on a dirty one.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule: a dirty scheduler executes the
    // process with its main lock released), OTP-29.1.1.
    fn c_p_have_locks(&self) -> ErtsProcLocks {
        if self.worker.is_some() {
            ERTS_PROC_LOCK_MAIN
        } else {
            0
        }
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
            c_p_have_locks: self.c_p_have_locks(),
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
            c_p_have_locks: self.c_p_have_locks(),
        };
        f(c_p, &mut ctx)
    }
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
        // erts: `esdp->current_process` is a `Process *` copied, not a lock held across the BIF.
        let process = (*esdp.current_process.borrow())?;
        let mut ctx = RunCtx {
            proc: &process,
            esdp,
            c_p_have_locks: esdp.c_p_have_locks(),
        };
        Some(f(&mut ctx))
    }
}

impl<T: Task> RunCtx<'_, T> {
    fn consumed_event(&self) {}
    /// Pid of the running task.
    pub fn pid(&self) -> Pid {
        self.proc.pid()
    }
    /// Process-local exit words (`p->flags`, `p->reg`, `p->bif_timers`, trace flags).
    pub fn exit_flags(&self) -> &AtomicU32 {
        &self.proc.exit_flags
    }
    /// `c_p->static_flags` (erl_process.h `ERTS_STC_FLG_*`), fixed at creation.
    pub fn static_flags(&self) -> u8 {
        self.proc.static_flags
    }
    /// The process state word (`c_p->state`, [`psflg`]).
    pub fn proc_state(&self) -> &AtomicU32 {
        self.proc.input.state()
    }
    /// Return the scheduler worker currently running this process.
    pub fn worker_id(&self) -> Option<usize> {
        self.esdp.worker
    }
    /// `c_p->common.timer`: the receive timer of the running process.
    // Port of erts/emulator/beam/erl_process.h (`Process.common.timer`), OTP-29.1.1.
    pub fn receive_timer(&self) -> &ReceiveTimer {
        &self.proc.rtimer
    }
    /// `erts_suspend(c_p, ERTS_PROC_LOCK_MAIN, NULL)` of the running process `task`:
    /// `p->rcount++` and `ERTS_PSFLG_SUSPENDED` in its own state word. Returns the pointer the
    /// caller stores for whoever resumes it ([`SuspendedProcess::erts_resume`]). A suspended
    /// process is not enqueued again until that resume, even while it stays active
    /// (check_enqueue_in_prio_queue).
    // Port of erts/emulator/beam/erl_process.c:9369 (erts_suspend) and :7235 (suspend_process
    // with `c_p == p`), OTP-29.1.1.
    pub fn erts_suspend(&mut self, task: &mut T) -> SuspendedProcess<T> {
        task.suspend_internal();
        let current = self
            .esdp
            .current_process
            .borrow()
            .expect("erts_suspend suspends the current process");
        debug_assert!(std::ptr::eq::<Process<T>>(&**current, self.proc));
        SuspendedProcess {
            process: current.inc_refc(),
            inner: Arc::downgrade(&self.esdp.run_queue),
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
    pub fn begin_exit(&mut self) {
        if !self.proc.ptab_deleted.swap(true, Ordering::SeqCst) {
            erts_ptab_delete_element(self.esdp, self.proc.pid());
            if let Some(args) = self.proc.input.close_free() {
                self.esdp.schedule_later_op_args(args);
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
    pub fn erts_proc_exit_free(&mut self, task: &mut T) {
        self.begin_exit();
        let current = self
            .esdp
            .current_process
            .borrow()
            .expect("erts_continue_exit_process runs the current process");
        debug_assert!(std::ptr::eq::<Process<T>>(&**current, self.proc));
        self.proc.run_state().exit_done(current);
        // Close the in-queue under the msgq lock and reap what it still holds; a later
        // enqueue fails and the sender sees the process gone.
        let mut remaining = SignalQueue::default();
        let (count, later_op) = self.proc.input.close_into(&mut remaining);
        if let Some(args) = later_op {
            self.esdp.schedule_later_op_args(args);
        }
        if count > 0 {
            let events = std::iter::from_fn(|| remaining.pop_front()).collect();
            task.reap_signals(self.proc.pid(), events);
        }
        // Port of erts/emulator/beam/erl_process.c:14762-14766 (ERTS_CONTINUE_EXIT_DONE:
        // erts_schedule_thr_prgr_later_cleanup_op(erts_proc_dec_refc, &p->common, ...)),
        // OTP-29.1.1: the reference the process table held until begin_exit is released
        // only after thread progress, so a lookup that loaded the slot before the delete, and
        // this scheduler while it schedules the process out, may still use the process.
        let block = current.into_raw();
        erts_schedule_thr_prgr_later_cleanup_op(
            self.esdp,
            proc_ref::raw::release_process::<T>,
            block,
            proc_ref::raw::later_op_node::<T>(block),
            ProcRef::<T>::element_size(),
        );
        task.delete_process();
    }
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
        self.esdp.worker_count
    }
    /// One-based id of the worker executing this process turn.
    pub fn scheduler_id(&self) -> Option<usize> {
        self.esdp.worker.map(|worker| worker + 1)
    }
    /// Identity of the normal scheduler thread running this slice, zero on a dirty
    /// scheduler. A task caches what it derived from the scheduler (its `esdp`) under this key
    /// and redoes it only when the process moves to another scheduler.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData: the per-scheduler values
    // process_main reads once per scheduler, not once per process switch), OTP-29.1.1.
    #[inline(always)]
    pub fn scheduler_key(&self) -> u64 {
        if self.esdp.sched_type != SchedulerType::Normal {
            return 0;
        }
        self.esdp.worker.map_or(0, |worker| worker as u64 + 1)
    }
    /// Whether the slice may skip the scheduling-in work a signal, a system task or a dirty
    /// scheduler would add: a plain slice on a normal scheduler (the `reds` test reads the
    /// task's own `c_p->fcalls`). Queued non-message signals are not part of this test: the scheduler handles them first and
    /// the slice is plain after that.
    // Port of erts/emulator/beam/erl_process.c (erts_schedule: `state & ERTS_PSFLG_RUNNING_SYS`,
    // the scheduler type and `reds` tests), OTP-29.1.1.
    #[inline(always)]
    pub fn fast_slice_ok_before_signals(&self, sys_task_run: bool) -> bool {
        // A normal scheduler never runs a dirty-running or dirty-queued process.
        self.scheduler_key() != 0 && !sys_task_run
    }
    /// Type of the scheduler executing this process turn.
    pub fn scheduler_type(&self) -> SchedulerType {
        self.esdp.sched_type
    }
    /// Publish messages and signals this turn has buffered so far. A long dirty job
    /// calls this so its sends do not wait for the job to return.
    pub fn flush_pending(&mut self) {
        erts_proc_sig_send_pending(self.esdp);
    }
    /// Whether events wait in this process's shared input queue.
    pub fn has_pending_input(&self) -> bool {
        self.proc.input.has_pending()
    }
    /// Whether non-message signals wait in this process's shared input queue. A process
    /// with only messages queued handles them in its receive, not at schedule-in.
    // Port of erts/emulator/beam/erl_process.c (schedule: signals are handled before Erlang
    // code only for ERTS_PSFLG_RUNNING_SYS, which a message does not set), OTP-29.1.1.
    pub fn has_pending_nmsg(&self) -> bool {
        self.proc.input.has_pending_nmsg()
    }
    /// A handle that tells, without this context, whether signals wait in this process's
    /// shared input queue.
    // The process reaches its own queue through its own struct, as erts code reaches
    // `c_p->sig_inq` through `c_p`: no table lookup and no reference count.
    pub fn signal_probe(&mut self) -> Option<SignalProbe<T::Message>> {
        Some(SignalProbe::of(
            self.proc,
            &self.esdp.run_queue.progress_domain,
        ))
    }
    /// Force installation of parallel sender buffers for runtime regression tests.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10700-10718, OTP-29.1.1.
    pub fn force_parallel_signal_buffers(&mut self) -> bool {
        self.proc.input.force_buffers_enabled()
    }
    /// Whether this context acts for a process executing on a dirty scheduler, on
    /// behalf of a dirty signal handler.
    ///
    /// Port of erts/emulator/beam/erl_process.h (`ERTS_PSFLG_DIRTY_RUNNING`), OTP-29.1.1.
    pub fn dirty_running(&self) -> bool {
        self.proc.input.state().load(Ordering::SeqCst) & psflg::DIRTY_RUNNING != 0
    }
    /// Whether a dirty signal handler acts for a process queued for a dirty scheduler and not
    /// executing. Port of erts/emulator/beam/erl_process.h (`ERTS_PSFLG_DIRTY_ACTIVE_SYS`).
    pub fn dirty_queued(&self) -> bool {
        let state = self.proc.input.state().load(Ordering::SeqCst);
        state & psflg::DIRTY_WORK != 0 && state & psflg::DIRTY_RUNNING == 0
    }
    /// Handle the queued signals of process `pid` while it is in a dirty state, with its
    /// task cell locked and a context acting as that process. `reds` is what the caller has
    /// left (`ERTS_BIF_REDS_LEFT`): the target context's budget.
    ///
    /// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
    /// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1.
    pub fn handle_dirty_signals(
        &mut self,
        pid: Pid,
        handle: &mut dyn FnMut(&mut dyn std::any::Any, &mut RunCtx<'_, T>) -> bool,
    ) -> DirtySignals {
        erts_internal_dirty_process_handle_signals_1(self.esdp, pid, handle)
    }
    /// Run one copy of `work` on every scheduler at its next scheduling point.
    pub fn erts_schedule_multi_misc_aux_work(
        &mut self,
        work: impl Fn(usize) + Send + Sync + 'static,
    ) {
        erts_schedule_multi_misc_aux_work(&self.esdp.run_queue, Arc::new(work));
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
        self.esdp.run_queue.erts_schedule_multi_misc_aux_work_tids(
            ignore_self,
            min_tid,
            max_tid,
            Arc::new(work),
        );
    }

    /// Stop scheduling processes, reap ports, and complete after every port has exited.
    ///
    /// Port of erts/emulator/beam/erl_process.c:15228-15279 (`erts_halt`), OTP-29.1.1.
    pub fn begin_halt(
        &mut self,
        code: i32,
        timeout: Option<(u64, TimerCallback<T::Message>)>,
        reap: impl Fn(HaltProgress) + Send + Sync + 'static,
        complete: impl FnOnce(i32) + Send + 'static,
    ) -> bool {
        self.begin_halt_with_start(code, timeout, || {}, reap, complete)
    }

    /// Start halt and run `start` only when this call wins the halt race.
    ///
    /// Port of erts/emulator/beam/erl_process.c:15239-15253, OTP-29.1.1.
    pub fn begin_halt_with_start(
        &mut self,
        code: i32,
        timeout: Option<(u64, TimerCallback<T::Message>)>,
        start: impl FnOnce() + Send + 'static,
        reap: impl Fn(HaltProgress) + Send + Sync + 'static,
        complete: impl FnOnce(i32) + Send + 'static,
    ) -> bool {
        erts_halt(
            self.esdp,
            self.proc.pid(),
            code,
            timeout,
            HaltActions {
                start: Box::new(start),
                reap: Arc::new(reap),
                complete: Box::new(complete),
            },
        )
    }

    /// Schedule a message timer on the scheduler currently running this process.
    pub fn schedule_timer(
        &mut self,
        target: Pid,
        ms: u64,
        message: T::Message,
        wrapped: bool,
    ) -> Result<TimerRef, Error> {
        setup_bif_timer(self.esdp, self.proc, target, ms, message, wrapped)
    }

    /// Access a timer without a request: directly on this scheduler's wheel when it owns the
    /// timer, else through this process's own BIF-timer tree when the timer is aimed at it.
    /// The outer `None` means the owning scheduler has to be asked.
    // Port of erts/emulator/beam/erl_hl_timer.c (access_bif_timer: `sid == esdp->no` ->
    // access_sched_local_btm, else try_access_sched_remote_btm), OTP-29.1.1.
    pub fn try_access_bif_timer(&self, key: u64, cancel: bool) -> Option<Option<u64>> {
        let reference = TimerRef::from_ref_key(key);
        if reference.worker >= self.esdp.worker_count {
            return Some(None);
        }
        if self.esdp.worker == Some(reference.worker) {
            let service = self.esdp.timer_wheel.as_ref()?;
            return with_scheduler_timer_service(service, |service| {
                self.esdp
                    .run_queue
                    .try_access_timer_service(service, reference, cancel)
            });
        }
        self.try_access_sched_remote_btm(reference, cancel)
    }

    /// `try_access_sched_remote_btm`: a timer on another scheduler's wheel that is aimed at the
    /// calling process is read or canceled by the caller itself, through its BIF-timer tree; a
    /// won cancel goes to the owner's canceled-timer queue.
    // Port of erts/emulator/beam/erl_hl_timer.c (try_access_sched_remote_btm, access_btm:
    // `sid != esdp->no` -> queue_canceled_timer), OTP-29.1.1.
    fn try_access_sched_remote_btm(
        &self,
        reference: TimerRef,
        cancel: bool,
    ) -> Option<Option<u64>> {
        let rq = &*self.esdp.run_queue;
        let now = rq.clock.time_left_now_ms();
        let access = self
            .proc
            .btm
            .lock()
            .tree
            .access_remote(reference.id, cancel, now)?;
        if let Some((timer, sid)) = access.queue {
            rq.canceled_timers[sid - 1].push(CanceledTimer { timer });
            rq.erts_notify_canceled_timer(sid);
        }
        Some(access.time_left)
    }

    /// Schedule a timer whose registered process name is resolved when it expires.
    pub fn schedule_resolved_timer(
        &mut self,
        ms: u64,
        message: T::Message,
        wrapped: bool,
        resolve: impl Fn() -> Option<Pid> + Send + Sync + 'static,
    ) -> Result<TimerRef, Error> {
        setup_bif_timer_resolved(
            self.esdp,
            self.proc.pid(),
            ms,
            Arc::new(resolve),
            message,
            wrapped,
        )
    }
    /// Change the process scheduler binding and return its previous scheduler id.
    /// Scheduler ids are one-based; zero clears the binding.
    pub fn bind_scheduler(&mut self, scheduler_id: usize) -> (usize, bool) {
        let target = scheduler_id.checked_sub(1).unwrap_or(UNBOUND_WORKER);
        let previous = self.proc.bound_worker.swap(target, Ordering::AcqRel);
        let previous_id = if previous == UNBOUND_WORKER {
            0
        } else {
            previous + 1
        };
        let should_yield =
            target != UNBOUND_WORKER && self.esdp.worker.is_some_and(|worker| worker != target);
        (previous_id, should_yield)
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
        erts_get_exact_total_reductions(&self.esdp.run_queue)
    }
    /// Read run-queue lengths, with optional active scheduler counts, directly from the
    /// scheduler and dirty run-queue counters.
    // Port of erts/emulator/beam/erl_process.c:9240-9300 (erts_run_queues_len), OTP-29.1.1.
    pub fn erts_run_queues_len(&self, include_active: bool, include_dirty_io: bool) -> Vec<u64> {
        self.esdp
            .run_queue
            .erts_run_queues_len(include_active, include_dirty_io)
    }
    /// Read cheap scheduler counters without taking a scheduler-local snapshot.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        self.esdp.run_queue.statistics_counters()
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
        // Port of erl_msacc.c:356-361: double enable/disable uses the requester's TSD,
        // not `erts_msacc_enabled`.
        let msacc = crate::msacc::erts_msacc_tsd();
        match action {
            MsAccAction::Enable if msacc => return None,
            MsAccAction::Disable if !msacc => return None,
            _ => {}
        }
        let requester = self.proc.pid();
        // `get_aux_work_tid()`: scheduler tids are 1..=N, the standard aux thread is 0.
        let self_tid = self.esdp.aux_work_data.sched_id;
        let inner = Arc::clone(&self.esdp.run_queue);
        let managed_threads = inner.config.workers + 1;
        let make_reply = Arc::new(make_reply);
        // `erts_schedule_multi_misc_aux_work(1, 0, erts_no_aux_work_threads-1, reply_msacc, …)`
        for tid in 0..managed_threads {
            if tid == self_tid {
                continue;
            }
            let inner = Arc::clone(&inner);
            let schedule_inner = Arc::clone(&inner);
            let make_reply = Arc::clone(&make_reply);
            schedule_inner.erts_schedule_misc_aux_work(tid, move |_| {
                crate::msacc::erts_msacc_apply_current_managed(action);
                let _ = inner.deliver(
                    requester.into(),
                    requester,
                    Payload::Message(make_reply()),
                    None,
                );
            });
        }
        crate::msacc::erts_msacc_request_unmanaged(action);
        // `reply_msacc` on the requesting scheduler (the ignore_self tid).
        crate::msacc::erts_msacc_apply_current_managed(action);
        let _ = self.send(requester, make_reply());
        match action {
            MsAccAction::Enable => crate::msacc::erts_msacc_set_enabled(true),
            MsAccAction::Disable => crate::msacc::erts_msacc_set_enabled(false),
            MsAccAction::Reset => {}
        }
        Some(managed_threads)
    }

    /// Gather counters and send one reply from each managed and unmanaged thread.
    // Port of erts/emulator/beam/erl_msacc.c:329 (erts_msacc_request, ERTS_MSACC_GATHER), OTP-29.1.1.
    pub fn erts_msacc_gather(
        &mut self,
        make_reply: impl Fn(MsAccSnapshot) -> T::Message + Send + Sync + 'static,
    ) -> usize {
        let requester = self.proc.pid();
        let self_tid = self.esdp.aux_work_data.sched_id;
        let inner = Arc::clone(&self.esdp.run_queue);
        let make_reply = Arc::new(make_reply);
        let managed_threads = inner.config.workers + 1;
        for tid in 0..managed_threads {
            if tid == self_tid {
                continue;
            }
            let inner = Arc::clone(&inner);
            let schedule_inner = Arc::clone(&inner);
            let make_reply = Arc::clone(&make_reply);
            schedule_inner.erts_schedule_misc_aux_work(tid, move |_| {
                let snapshot = crate::msacc::erts_msacc_gather_current_managed();
                let _ = inner.deliver(
                    requester.into(),
                    requester,
                    Payload::Message(make_reply(snapshot)),
                    None,
                );
            });
        }
        let unmanaged = crate::msacc::erts_msacc_gather_unmanaged();
        let thread_count = managed_threads + unmanaged.len();
        for snapshot in unmanaged {
            let _ = self.send(requester, make_reply(snapshot));
        }
        let _ = self.send(
            requester,
            make_reply(crate::msacc::erts_msacc_gather_current_managed()),
        );
        thread_count
    }
    /// Take the oldest signal from the outer signal queue, for a task without an inner
    /// queue of its own (and for an exiting process absorbing what is left).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7790 (erts_proc_sig_receive_helper
    // fetches from the outer queue), OTP-29.1.1.
    pub fn receive(&mut self) -> Option<Event<T::Message>> {
        let (signal, later_op) = self.proc.input.fetch_first_if(|_| true);
        if let Some(args) = later_op {
            self.esdp.schedule_later_op_args(args);
        }
        signal
    }
    /// Move every signal published to this process into `into`, after the signals it already
    /// holds: the process's inner signal queue receives the outer one. Each event taken out of
    /// `into` is accounted with [`Self::consume_fetched`].
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:1997 (erts_proc_sig_fetch: the outer
    // queue is appended to the inner one), OTP-29.1.1.
    ///
    /// `recv_traced`: receive tracing is on, so fetched messages stay in `into` as well
    /// (`ERTS_MSG_RECV_TRACED` in erts_proc_sig_fetch__).
    pub fn fetch_signals(&mut self, into: &mut SignalQueue<Event<T::Message>>, recv_traced: bool) {
        if let Some(args) = self.proc.input.take_all(into, recv_traced) {
            self.esdp.schedule_later_op_args(args);
        }
    }
    /// The receive helper's fetch, into an empty middle queue `into`: as
    /// [`Self::fetch_signals`], under the msgq lock taken unconditionally. When nothing was
    /// queued the lock stays held (`ERTS_PROC_LOCKS_MSG_RECEIVE`) and `true` is returned: the
    /// receive goes on to its wait instruction, which releases it
    /// ([`SignalProbe::release_receive_lock`]).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7767-7795 (erts_proc_sig_receive_helper),
    // OTP-29.1.1.
    pub fn fetch_signals_receive(
        &mut self,
        into: &mut SignalQueue<Event<T::Message>>,
        recv_traced: bool,
    ) -> bool {
        // erts_proc_sig_fetch does not send `esdp->pending_signal`: the held monitor goes out
        // before the next signal to its target (erl_proc_sig_queue.c:1146, erl_message.c:469) or
        // when the process schedules out (erl_process.c:9666).
        let (later_op, locked) = self.proc.input.take_all_or_keep_locked(into, recv_traced);
        if let Some(args) = later_op {
            self.esdp.schedule_later_op_args(args);
        }
        locked
    }
    /// A wait outside a receive (hibernate, suspend, an exit pending on spawn monitors): clear
    /// `ERTS_PSFLG_ACTIVE` under the msgq lock unless signals are queued. Returns whether it
    /// was cleared; when not, the process stays active and its next fetch takes them.
    // Port of erts/emulator/beam/beam_common.c:1584-1596 (erts_hibernate: `if
    // (!erts_proc_sig_fetch(c_p))` band ~ERTS_PSFLG_ACTIVE under ERTS_PROC_LOCK_MSGQ),
    // OTP-29.1.1.
    pub fn clear_active_unless_queued(&self) -> bool {
        self.proc.input.clear_active_unless_queued()
    }
    /// Record whether this process's middle signal queue holds unhandled signals
    /// (`ERTS_PSFLG_SIG_Q`).
    pub fn set_sig_q(&self, unhandled: bool) {
        self.proc.input.set_sig_q(unhandled);
    }
    /// Account one event taken from [`Self::fetch_signals`].
    pub fn consume_fetched(&self) {
        self.consumed_event();
    }
    /// `ERTS_PSFLG_RUNNING_SYS` to `ERTS_PSFLG_RUNNING` after the schedule-in system work:
    /// `Err` with the state read when the process has no Erlang work and is not exiting, so
    /// `erts_schedule` schedules it out.
    // Port of erts/emulator/beam/erl_process.c:10377-10404 (erts_schedule), OTP-29.1.1.
    pub fn running_sys_to_running(&self) -> Result<u32, u32> {
        self.proc.run_state().running_sys_to_running()
    }
    /// Schedule dirty system execution for the currently running process unless it is exiting.
    // Port of erts/emulator/beam/erl_process.h:2253 (`erts_schedule_dirty_sys_execution`),
    // OTP-29.1.1.
    pub fn set_dirty_active_sys(&self) {
        let state = self.proc.input.state();
        debug_assert_ne!(
            state.load(Ordering::Acquire) & (psflg::RUNNING | psflg::RUNNING_SYS),
            0
        );
        let _ = state.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |word| {
            (word & (psflg::DIRTY_ACTIVE_SYS | psflg::EXITING) == 0)
                .then_some(word | psflg::DIRTY_ACTIVE_SYS)
        });
    }
    /// Send an opaque envelope to another process.
    pub fn send(&mut self, to: Pid, msg: T::Message) -> Result<(), Error> {
        proc_queue_payload(self.esdp, self.proc.pid(), to, Payload::Message(msg))
    }
    /// `erts_send_message` for a receiver whose heap may take the message: the receiver is
    /// found without a reference count (`erts_proc_lookup_raw`), `prepare` builds the message
    /// on its heap under its main lock, and the same lookup queues it and wakes the receiver.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message ->
    // erts_try_alloc_message_on_heap under the receiver's main lock, then
    // erts_queue_proc_message), OTP-29.1.1: the scheduler data is the sender's
    // `c_p->scheduler_data`, so no thread-local read is made here.
    pub fn try_send_on_heap<E>(
        &mut self,
        to: Pid,
        prepare: impl FnOnce(&mut T) -> Result<Option<T::Message>, E>,
    ) -> Result<OnHeapSend, E> {
        let inner = &*self.esdp.run_queue;
        let local = self.esdp.local.as_deref();
        let from = self.proc.pid().into();
        let send = |process: &ProcRef<T>| {
            if receiver_off_heap_msgq(process) {
                return Ok(OnHeapSend::OffHeapMsgq);
            }
            let Some(mut cell) = process.cell.try_lock() else {
                return Ok(OnHeapSend::Unavailable);
            };
            if receiver_volatile_heap(process) {
                return Ok(OnHeapSend::Unavailable);
            }
            let Some(message) = prepare(cell.task_mut())? else {
                return Ok(OnHeapSend::Declined);
            };
            let local = local.filter(|_| process.bound_worker().is_none());
            inner.publish_held_monitor_for(to, local);
            Ok(
                match inner.deliver_live(process, from, Payload::Message(message), local) {
                    Ok(()) | Err(Error::NoProcess) => OnHeapSend::Queued,
                    Err(error) => OnHeapSend::Failed(error),
                },
            )
        };
        // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: a normal
        // scheduler is a managed thread; a dirty one delays thread progress for the lookup.
        let outcome = if thr_progress::is_managed_thread_of(&inner.progress) {
            inner.table.with_live_managed(to, send)
        } else {
            inner.table.with_live(to, send)
        };
        outcome.unwrap_or(Ok(OnHeapSend::Unavailable))
    }
    /// Send a message node this process allocated (erts queues the `ErtsMessage` it built).
    pub fn send_node(
        &mut self,
        to: Pid,
        signal: OwnedSignal<Event<T::Message>>,
    ) -> Result<(), Error> {
        proc_queue_signal(&self.esdp.run_queue, Some(self.esdp), to, signal).map_err(Into::into)
    }
    /// Send an opaque envelope to this process itself (see [`SignalProbe::send_self`]).
    pub fn send_self(&mut self, msg: T::Message) -> Result<(), Error> {
        let pid = self.proc.pid();
        self.send_self_node(OwnedSignal::new(Event {
            from: pid.into(),
            payload: Payload::Message(msg),
        }))
    }
    /// [`Self::send_self`] of a message node this process allocated.
    pub fn send_self_node(&mut self, signal: OwnedSignal<Event<T::Message>>) -> Result<(), Error> {
        let pid = self.proc.pid();
        self.proc.set_maybe_self_sigs();
        self.proc
            .input
            .push_routed_node(
                &self.esdp.run_queue.progress_domain,
                || signal_buffer_slot(pid.into()),
                signal,
            )
            .map_err(|_| Error::NoProcess)?;
        Ok(())
    }

    /// Insert `ERTS_SIG_Q_OP_FLUSH` into this process's outer queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3545-3547
    // (`proc_queue_signal(NULL, id, c_p->common.id, sig, force_flush, FLUSH)`), OTP-29.1.1.
    // Sender is NULL, so MAYBE_SELF_SIGS is not set. `c_p` is already running
    // (`erts_set_gc_state` asserts RUNNING|RUNNING_SYS); notify is `erts_proc_notify_new_sig`
    // with enable_flag 0 and must not make a run-queue entry for the running process.
    pub fn queue_self_flush(
        &mut self,
        from: arinsal_term::Term,
        force_flush: bool,
        slot: Option<usize>,
    ) -> Result<(), Error> {
        let signal = OwnedSignal::new(Event {
            from,
            payload: Payload::Signal(Signal::Flush),
        });
        let state = if force_flush {
            self.proc
                .input
                .push_after_flush_node(signal)
                .map_err(|_| Error::NoProcess)?
        } else {
            let slot = slot.unwrap_or_else(|| signal_buffer_slot(from));
            self.proc
                .input
                .push_routed_node(&self.esdp.run_queue.progress_domain, || slot, signal)
                .map_err(|_| Error::NoProcess)?
        };
        let prio = self.proc.priority().index();
        let _ = self.proc.run_state().sys_schedule(Some(state), prio, 0);
        Ok(())
    }

    /// `ERTS_PXSFLG_MAYBE_SELF_SIGS`.
    pub fn maybe_self_sigs(&self) -> bool {
        self.proc.maybe_self_sigs()
    }

    /// Clear `ERTS_PXSFLG_MAYBE_SELF_SIGS`.
    pub fn clear_maybe_self_sigs(&self) {
        self.proc.clear_maybe_self_sigs()
    }

    /// `ERTS_PROC_HAS_INCOMING_SIGNALS`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:396-400, OTP-29.1.1.
    pub fn has_incoming_signals(&self) -> bool {
        self.proc_state().load(Ordering::Acquire) & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0
    }

    /// Clear the active system-task priority after its queued work has drained.
    ///
    /// Port of erts/emulator/beam/erl_process.c:10737 (`fetch_sys_task`), OTP-29.1.1.
    pub fn clear_sys_task_priority(&self) {
        self.proc.reset_sys_task_prio();
    }
    /// Mark the process active for system tasks it holds but did not run in this slice: its
    /// actual priority is raised to `priority` and it is not parked when the slice ends.
    ///
    /// Port of erts/emulator/beam/erl_process.c:7028 (active_sys_enqueue sets
    /// `ERTS_PSFLG_ACTIVE_SYS | ERTS_PSFLG_SYS_TASKS` and the process stays in a run queue),
    /// OTP-29.1.1.
    pub fn set_active_sys(&self, priority: Priority) {
        self.proc.elevate_sys_task_prio(priority, psflg::ACTIVE_SYS);
    }
    /// Whether this run was scheduled for system tasks (erts `ERTS_PSFLG_RUNNING_SYS`).
    /// The task should handle its queued signals before executing code.
    pub fn sys_task_run(&self) -> bool {
        self.esdp.sched_type == SchedulerType::Normal
            && self.proc.input.state().load(Ordering::Acquire) & psflg::SYS_TASKS != 0
    }
    /// User priority of a live process.
    pub fn process_priority(&self, pid: Pid) -> Option<Priority> {
        erts_proc_priority(&self.esdp.run_queue, pid)
    }
    /// Send a control signal that carries a system task requested at `priority`.
    ///
    /// The target runs at least at `priority` until it has handled the signal, even
    /// when its own priority is lower. Port of erts/emulator/beam/erl_process.c:7221
    /// (schedule_process_sys_task) and :7028 (active_sys_enqueue), OTP-29.1.1.
    pub fn signal_sys_task(
        &mut self,
        to: Pid,
        signal: Signal<T::Message>,
        priority: Priority,
    ) -> Result<(), Error> {
        proc_queue_sys_task_signal(
            self.esdp,
            self.proc.pid(),
            to,
            Payload::Signal(signal),
            priority,
        )
    }
    /// Send an ordered control signal.
    pub fn signal(
        &mut self,
        to: Pid,
        signal: Signal<T::Message>,
    ) -> Result<(), SignalSendError<T::Message>> {
        let node = event_node(self.proc.pid().into(), Payload::Signal(signal));
        proc_queue_signal(&self.esdp.run_queue, Some(self.esdp), to, node)
            .map_err(SignalSendError::from_delivery)
    }
    /// Queue a control signal that is already its own queue node, as
    /// `erts_proc_sig_send_monitor` hands the `ErtsMonitor` itself to `proc_queue_signal`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor), OTP-29.1.1.
    pub fn signal_node(
        &mut self,
        to: Pid,
        node: OwnedSignal<Event<T::Message>>,
    ) -> Result<(), SignalSendError<T::Message>> {
        proc_queue_signal(&self.esdp.run_queue, Some(self.esdp), to, node)
            .map_err(SignalSendError::from_delivery)
    }
    /// Start an Erlang-style timer. The VM may wrap the received envelope as `{timeout, Ref, Msg}`.
    pub fn start_timer(&mut self, ms: u64, msg: T::Message) -> Result<TimerRef, Error> {
        erts_proc_sig_send_pending(self.esdp);
        setup_bif_timer(self.esdp, self.proc, self.proc.pid(), ms, msg, true)
    }
    /// Schedule a plain message without a timer-reference wrapper.
    pub fn send_after(&mut self, ms: u64, msg: T::Message) -> Result<TimerRef, Error> {
        erts_proc_sig_send_pending(self.esdp);
        setup_bif_timer(self.esdp, self.proc, self.proc.pid(), ms, msg, false)
    }
    /// Start a runtime timer callback owned by this process.
    /// Port of erts/emulator/beam/erl_hl_timer.c (erts_start_timer_callback), OTP-29.1.1.
    pub fn start_timer_callback(
        &mut self,
        ms: u64,
        callback: TimerCallback<T::Message>,
    ) -> Result<(), Error> {
        erts_proc_sig_send_pending(self.esdp);
        erts_start_timer_callback(self.esdp, self.proc.pid(), ms, callback)
    }
    /// Schedule a timer for a pid using this task's current scheduler worker.
    pub fn start_timer_to(
        &mut self,
        pid: Pid,
        ms: u64,
        msg: T::Message,
        wrapped: bool,
    ) -> Result<TimerRef, Error> {
        erts_proc_sig_send_pending(self.esdp);
        setup_bif_timer_self(self.esdp, pid, ms, msg, wrapped)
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
        erts_proc_sig_send_pending(self.esdp);
        erts_thr_progress_block_for(&self.esdp.run_queue, duration);
    }
}

/// The scheduler-data operations BIFs reach through `erts_proc_sched_data(c_p)`.
impl<T: Task> ErtsSchedulerData<T> {
    /// Scheduler-wide reductions committed before this process turn.
    pub fn total_reductions(&self) -> u64 {
        erts_get_total_reductions(self)
    }
    /// Read exact reductions while all other managed schedulers are paused at a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        erts_get_exact_total_reductions(&self.run_queue)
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
        erts_thr_progress_block_during(&self.run_queue, &mut || {
            op.take().expect("operation runs once")()
        });
    }
}

/// Messages, exits, and DOWNs require the receiver to run. Link, monitor, and
/// demonitor only update control state and are applied the next time the
/// receiver is scheduled, including on exit.
/// Set in the metadata of a lazy node that is a monitor signal, clear for a demonitor signal.
pub const LAZY_MONITOR: u64 = 1 << 62;
/// Metadata bit for an internal link half queued as the signal itself.
pub const LAZY_LINK: u64 = 1 << 61;
/// Metadata bit for an intrusive unlink operation, which is not a monitor half.
pub const LAZY_UNLINK: u64 = 1 << 60;
/// Metadata bits for a target monitor half sent as an immediate monitor-down signal.
pub const LAZY_MONITOR_DOWN: u64 = LAZY_MONITOR | LAZY_LINK;
/// Lazy-node meta of a receive, yield or priority-queue marker (`ERTS_RECV_MARKER_TAG`), a
/// node of the process's marker block: a combination no other lazy signal uses (an unlink
/// carries `LAZY_MONITOR` only as an acknowledgement, never `LAZY_LINK`). A marker has no
/// sender, so the data bits are 0.
pub const LAZY_RECV_MARKER: u64 = LAZY_MONITOR | LAZY_LINK | LAZY_UNLINK;

/// Whether lazy-node `meta` is that of a receive marker.
pub const fn is_recv_marker_meta(meta: u64) -> bool {
    meta & LAZY_RECV_MARKER == LAZY_RECV_MARKER
}

/// Whether lazy-node `meta` marks a target monitor half sent as an immediate DOWN.
pub const fn is_lazy_monitor_down_meta(meta: u64) -> bool {
    meta & LAZY_MONITOR_DOWN == LAZY_MONITOR_DOWN && meta & LAZY_UNLINK == 0
}
const _: () = assert!(PTAB_ID_DATA_MASK < LAZY_UNLINK);

/// The metadata of a lazy node (a monitor half queued as its own signal) sent by `from`: what
/// the delivery path needs without making the signal value.
pub fn lazy_meta(from: Pid, monitor: bool) -> u64 {
    from.data() | if monitor { LAZY_MONITOR } else { 0 }
}

/// Metadata for a local link half queued as a signal node.
pub fn lazy_link_meta(from: Pid) -> u64 {
    from.data() | LAZY_LINK
}

/// The sender of a node; a lazy node knows it without a value.
fn node_from<M: SignalMessage>(signal: &OwnedSignal<Event<M>>) -> arinsal_term::Term {
    match signal.lazy_meta() {
        Some(meta) => Pid::from_data(meta & !(LAZY_MONITOR | LAZY_LINK | LAZY_UNLINK)).into(),
        None => signal.from,
    }
}

fn take_lost_monitors<M: SignalMessage>(
    events: &mut Vec<OwnedSignal<Event<M>>>,
) -> Vec<(arinsal_term::Term, Signal<M>)> {
    events
        .drain(..)
        .filter_map(|event| {
            let event = event.into_value();
            let from = event.from;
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

fn process_peak_rss_bytes() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` points to writable storage for the `RUSAGE_SELF` result.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: getrusage initialized `usage` after returning success.
    let peak = unsafe { usage.assume_init() }.ru_maxrss as u64;
    #[cfg(target_os = "macos")]
    {
        Some(peak)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(peak.saturating_mul(1024))
    }
}

/// `esdp->` local state of a normal scheduler, read through the pointer as erts does.
fn esdp_local<T: Task>(esdp: Option<&ErtsSchedulerData<T>>) -> Option<&Local<T>> {
    esdp.and_then(|esdp| esdp.local.as_deref())
}

pub(crate) fn bounce_pending_monitors<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    dead: Pid,
    lost: Vec<(arinsal_term::Term, Signal<T::Message>)>,
) {
    let local = esdp_local(esdp);
    for (watcher, signal) in lost {
        // A non-pid watcher (am_system) has no process to tell, as in bounce_rejected_monitor.
        let Some(watcher) = Pid::from_term(watcher) else {
            continue;
        };
        let _ = rq.deliver(dead.into(), watcher, Payload::Signal(signal), local);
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
    process: ProcRef<T>,
) -> Result<(), Error> {
    let local = esdp.and_then(|esdp| esdp.local.as_deref());
    let prio = process.priority().index();
    let Some(kind) = process
        .run_state()
        .change_proc_schedule_state(0, psflg::ACTIVE, prio)
    else {
        return Ok(());
    };
    let bound = process.bound_worker().is_some();
    let item = Scheduled::at_prio(&process, kind, prio);
    if bound {
        rq.enqueue(item);
    } else if let Some(local) = local {
        // Port of erl_process.c:12525-12531 (`erl_create_process`) and
        // erl_process.c:3954 (`enqueue_process`), OTP-29.1.1: newly spawned
        // children join the caller's FIFO run queue behind earlier children.
        // The child joins the same local deque a woken process does (place_runnable), so
        // it runs before a process the parent wakes afterwards.
        item.process.set_scheduler_worker(local.worker_id);
        rq.run_queues[local.worker_id].push(item);
    } else {
        rq.enqueue_new(item);
    }
    Ok(())
}

pub(crate) fn erts_proc_lookup_raw<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    pid: Pid,
) -> Option<ProcRef<T>> {
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: a managed
    // thread (normal scheduler, which owns Local, or the aux thread) delays nothing.
    let managed = esdp.is_some_and(|esdp| esdp.local.is_some())
        || thr_progress::is_managed_thread_of(&rq.progress);
    if managed {
        rq.table.lookup_managed(pid)
    } else {
        rq.table.lookup(pid)
    }
}

/// Publish the held monitor of this scheduler, if any.
pub(crate) fn send_pending_signal<T: Task>(rq: &Inner<T>, esdp: Option<&ErtsSchedulerData<T>>) {
    if let Some(held) = sched_data_key::with_head(|esdp| esdp.pending_signal.take()).flatten() {
        send_held_monitor(rq, esdp, held);
    }
}

/// Publish the held monitor only when it is for `to`, so the signal to `to` goes after it.
pub(crate) fn send_pending_signal_to<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    to: Pid,
) {
    if let Some(held) = take_held_monitor_for(to) {
        send_held_monitor(rq, esdp, held);
    }
}

/// Hold `held` as the scheduler's pending monitor; the one it replaces goes out first.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1102-1125 (esdp->pending_signal), OTP-29.1.1.
pub(crate) fn hold_pending_signal<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    held: PendingProcMonitor,
) {
    let previous = sched_data_key::with_head(|esdp| esdp.pending_signal.replace(held))
        .expect("a process monitor is held only on a scheduler thread");
    if let Some(previous) = previous {
        send_held_monitor(rq, esdp, previous);
    }
}

/// Send a held process monitor now. The monitor BIF has already returned, so a dead
/// target must bounce DOWN (erl_proc_sig_queue.c:1131-1135, `noproc`).
pub(crate) fn send_held_monitor<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    held: PendingProcMonitor,
) {
    let from = held.from;
    let to = held.to;
    let node = restore_held_monitor::<T::Message>(held);
    let local = esdp_local(esdp);
    let Some(process) = erts_proc_lookup_raw(rq, esdp, to) else {
        bounce_rejected_monitor(rq, to, from, node.into_value(), local);
        return;
    };
    if let Err(error) = rq.deliver_process_node(&process, node, local, true, false) {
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
    let _ = rq.deliver(dead.into(), watcher, Payload::Signal(signal), local);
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
    // The caller holds the target's main lock through `cell`.
    let mut ctx = RunCtx {
        proc: process,
        esdp,
        c_p_have_locks: ERTS_PROC_LOCK_MAIN,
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

fn apply_later_op_on_normal<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    args: thr_progress::raw::LaterOpArgs,
) {
    let later = esdp.aux_work_data.later_mut();
    let tid = esdp.aux_work_data.sched_id;
    let aux_work = esdp.run_queue.aux_work_flags_tid(tid);
    // Port of erl_process.c:2344 (`set_aux_work_flags_wakeup_nob` in `enqueue_later_op`):
    // a nested schedule from `lop->func` must poke if the later-op flag was unset.
    thr_progress::enqueue_later_op_args(
        &esdp.run_queue.progress,
        later,
        aux_work,
        || {
            if tid == 0 {
                ssi::erts_sched_poke(&esdp.run_queue.aux_ssi, aux_poll_interrupt);
            } else {
                esdp.run_queue.wake_scheduler(tid - 1);
            }
        },
        args,
    );
}

fn enqueue_later_op_args<T: Task>(args: thr_progress::raw::LaterOpArgs, inner: Option<&Inner<T>>) {
    let mut args = Some(args);
    if erts_get_scheduler_data::<T, _>(|esdp| {
        if esdp.sched_type.is_dirty() || esdp.thr_progress_data.is_none() {
            false
        } else {
            apply_later_op_on_normal(esdp, args.take().expect("later op args"));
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
    inner.erts_schedule_misc_aux_work(1, move |_| {
        erts_get_scheduler_data::<T, _>(|esdp| {
            apply_later_op_on_normal(esdp, args);
        });
    });
}

pub(crate) fn erts_schedule_thr_prgr_later_op<T: Task>(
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

pub(crate) fn erts_schedule_thr_prgr_later_cleanup_op<T: Task>(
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

// Port of erts/emulator/beam/erl_bif_info.c:5079-5091 (block, wait, unblock),
// OTP-29.1.1: erts_thr_progress_block from a scheduler or an unmanaged thread.
pub(crate) fn erts_thr_progress_block_for<T: Task>(rq: &Inner<T>, duration: Duration) {
    thr_progress::block(&rq.progress);
    if !duration.is_zero() {
        thread::sleep(duration);
    }
    thr_progress::unblock(&rq.progress);
}
pub(crate) fn erts_thr_progress_block_during<T: Task>(rq: &Inner<T>, op: &mut dyn FnMut()) {
    thr_progress::block(&rq.progress);
    op();
    thr_progress::unblock(&rq.progress);
}
pub(crate) fn erts_proc_priority<T: Task>(rq: &Inner<T>, pid: Pid) -> Option<Priority> {
    let process = rq.table.lookup(pid)?;
    Some(process.user_priority())
}
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
// (erts_internal_dirty_process_handle_signals_1), OTP-29.1.1: the task cell is the
// main process lock, taken with a try-lock.
pub(crate) fn erts_internal_dirty_process_handle_signals_1<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    pid: Pid,
    handle: &mut dyn FnMut(&mut dyn std::any::Any, &mut RunCtx<'_, T>) -> bool,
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
    let mut cell = match process.cell.try_lock() {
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
/// Queue a system-task signal on `to` at `priority`, after a monitor held for `to`
/// (erts_proc_sig_send_* with a system task, erl_proc_sig_queue.c).
pub fn proc_queue_sys_task_signal<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    from: impl Into<arinsal_term::Term>,
    to: Pid,
    payload: Payload<T::Message>,
    priority: Priority,
) -> Result<(), Error> {
    let rq = &*esdp.run_queue;
    // Keep signal order: a monitor deferred for `to` goes first.
    send_pending_signal_to(rq, Some(esdp), to);
    rq.deliver_sys_task(from.into(), to, payload, priority)
}
/// Start a BIF timer whose receiver is resolved when it fires (a registered name;
/// `setup_bif_timer`, erl_hl_timer.c).
pub fn setup_bif_timer_resolved<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    owner: Pid,
    ms: u64,
    resolve: Arc<dyn Fn() -> Option<Pid> + Send + Sync>,
    msg: T::Message,
    wrapped: bool,
) -> Result<TimerRef, Error> {
    let rq = &*esdp.run_queue;
    let local = esdp.local.as_deref();
    rq.start_resolved_timer(owner, ms, resolve, msg, wrapped, local)
}

pub(crate) fn erts_schedule_multi_misc_aux_work<T: Task>(
    rq: &Inner<T>,
    work: Arc<dyn Fn(usize) + Send + Sync + 'static>,
) {
    rq.erts_schedule_multi_misc_aux_work(work);
}

pub(crate) fn erts_halt<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    pid: Pid,
    code: i32,
    timeout: Option<(u64, TimerCallback<T::Message>)>,
    actions: HaltActions,
) -> bool {
    let rq = &*esdp.run_queue;
    let local = esdp.local.as_deref();
    rq.begin_halt(pid, code, timeout, actions, local)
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
        let mut btm = process.btm.lock();
        btm.tree
            .foreach_destroy_yielding(&mut cursor, *reds, |mut node, _reds| {
                let (timer, sid, canceled) = node.as_mut().exit_cancel();
                if canceled {
                    // The process tree's reference goes with the timer to its owner's cleanup.
                    if esdp.worker == Some(sid - 1) {
                        rq.with_owner_timer_service(sid - 1, |service| {
                            service.wheel.cleanup_canceled(timer)
                        })
                        .expect("the current scheduler owns its timer service");
                    } else {
                        rq.canceled_timers[sid - 1].push(CanceledTimer { timer });
                        rq.erts_notify_canceled_timer(sid);
                    }
                } else if node.as_ref().get_ref().release_timer_btm_reference() {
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
/// Queue `payload` from `from` on `to` as one signal node (erts_proc_sig_send_* →
/// proc_queue_signal, erl_proc_sig_queue.c).
pub fn proc_queue_payload<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    from: impl Into<arinsal_term::Term>,
    to: Pid,
    payload: Payload<T::Message>,
) -> Result<(), Error> {
    let rq = &*esdp.run_queue;
    proc_queue_signal(rq, Some(esdp), to, event_node(from.into(), payload)).map_err(Into::into)
}
pub(crate) fn proc_queue_signal<T: Task>(
    rq: &Inner<T>,
    esdp: Option<&ErtsSchedulerData<T>>,
    to: Pid,
    signal: OwnedSignal<Event<T::Message>>,
) -> Result<(), DeliveryError<T::Message>> {
    let local = esdp.and_then(|esdp| esdp.local.as_deref());
    let from = node_from(&signal);
    let lazy = signal.lazy_meta();
    let monitor = match lazy {
        Some(meta) => meta & LAZY_MONITOR != 0 && meta & (LAZY_LINK | LAZY_UNLINK) == 0,
        None => matches!(
            signal.payload,
            Payload::Signal(Signal::Monitor { .. } | Signal::MonitorOpaque { .. })
        ),
    };
    // The held monitor remains its original half, as `esdp->pending_signal` does in erts.
    if lazy.is_some() && monitor && local.is_some() {
        hold_pending_signal(
            rq,
            esdp,
            PendingProcMonitor {
                from,
                to,
                node: sig_queue::HeldNode::new(signal),
            },
        );
        return Ok(());
    }
    let pending_monitor = if lazy.is_none() && local.is_some() {
        matches!(
            &signal.payload,
            Payload::Signal(Signal::Monitor { .. } | Signal::MonitorOpaque { .. })
        )
    } else {
        false
    };
    if pending_monitor {
        hold_pending_signal(
            rq,
            esdp,
            PendingProcMonitor {
                from,
                to,
                node: sig_queue::HeldNode::new(signal),
            },
        );
        return Ok(());
    }
    // Erts sends the held monitor first when the next signal goes to its target
    // (erl_proc_sig_queue.c:1141-1150); a signal to another target leaves it held.
    let mut deferred = take_held_monitor_for(to);
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: no
    // reference count is taken on the receiver.
    let inner = rq;
    // A normal scheduler (`local`) is a managed thread of thread progress; only another
    // thread is probed.
    let managed = local.is_some() || thr_progress::is_managed_thread_of(&rq.progress);
    let mut signal = Some(signal);
    let deliver = |process: &ProcRef<T>| -> Result<(), DeliveryError<T::Message>> {
        let signal = signal.take().expect("signal is delivered once");
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:1190-1192: `sender == rp`.
        if from == arinsal_term::Term::from(to) {
            process.set_maybe_self_sigs();
        }
        // A lazy link still takes the immediate path: erts queues the link half itself.
        let lazy = signal.is_lazy();
        // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal) and
        // erl_proc_sig_queue.h (erts_proc_notify_new_sig), OTP-29.1.1: every signal schedules
        // a receiver that is not active, links, monitors, demonitors and aliases included, so
        // a waiting target handles them as they arrive instead of in one burst at its end.
        let wakes = true;
        let force_enqueue =
            !lazy && matches!(&signal.payload, Payload::Signal(Signal::LiteralAreaCopy(_)));
        // A literal-copy request is never buffered: a request lost to an exiting target
        // would never be answered, so the sender must see `NoProcess` at once. Port of
        // erts/emulator/beam/erl_proc_sig_queue.c:3480 (erts_proc_sig_send_cla_request), OTP-29.1.1.
        // Neither is a link: erts enqueues it at once and `link/1` answers a target that is
        // already gone with a `noproc` link exit; a buffered link dropped at slice end would
        // lose the target's exit signal. Port of erts/emulator/beam/bif.c:180-183 (link_opt),
        // OTP-29.1.1.
        let link = matches!(signal.lazy_meta(), Some(meta) if meta & LAZY_LINK != 0)
            || (!lazy && matches!(&signal.payload, Payload::Signal(Signal::Link)));
        if monitor || link || deferred.is_some() || force_enqueue {
            if let Some(first) = deferred.take().map(restore_held_monitor::<T::Message>) {
                // The held monitor and this signal enter the queue together.
                let second = signal;
                let (first_kind, second_kind) = (signal_kind(&first), signal_kind(&second));
                let kind = (first_kind.0 || second_kind.0, first_kind.1 || second_kind.1);
                let (first, second) = match process.input.push_pair(first, second) {
                    Ok(()) => {
                        rq.fanin_delivery(process, 2);
                        if wakes {
                            rq.wake_after_publish(process, local, force_enqueue, None, kind);
                        }
                        return Ok(());
                    }
                    Err(pair) => pair,
                };
                let mut events = local
                    .and_then(|local| local.message_slabs.borrow_mut().pop())
                    .unwrap_or_else(|| Vec::with_capacity(2));
                events.push(first);
                events.push(second);
                let delivered = rq.deliver_block(process, &mut events, local, wakes, force_enqueue);
                let rejected = if delivered.is_err() {
                    events.pop().map(OwnedSignal::into_value)
                } else {
                    None
                };
                let lost = if delivered.is_err() {
                    take_lost_monitors(&mut events)
                } else {
                    Vec::new()
                };
                events.clear();
                if let Some(local) = local {
                    let mut slabs = local.message_slabs.borrow_mut();
                    if slabs.len() < 64 {
                        slabs.push(events);
                    }
                }
                if delivered.is_err() {
                    bounce_pending_monitors(rq, esdp, to, lost);
                    return Err(DeliveryError {
                        error: Error::NoProcess,
                        event: rejected.expect("a rejected pair retains its current signal"),
                    });
                }
            } else {
                rq.deliver_process_node(process, signal, local, wakes, force_enqueue)?;
            }
            // Port of erts/emulator/beam/erl_message.c:698 (erts_send_message), OTP-29.1.1.
            // Message queue depth does not create a scheduler event for the sender.
            return Ok(());
        }
        // Port of erts/emulator/beam/erl_message.c:698 (erts_send_message) and
        // erl_proc_sig_queue.c:712 (enqueue_signals), OTP-29.1.1: the signal is appended to
        // the receiver's in-queue now; erts keeps no per-sender buffer to publish later. A
        // receiver that turned FREE after the lookup rejects it and the sender sees it gone
        // (erl_proc_sig_queue.c:1221-1226, proc_queue_signal: `res = 0`), as for a receiver
        // the lookup did not find.
        rq.deliver_live_node(process, signal, local)
    };
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: a normal
    // scheduler is a managed thread of thread progress, so its lookup is the slot read alone;
    // only another thread delays progress for the lookup.
    let delivered = if managed {
        inner.table.with_live_managed(to, deliver)
    } else {
        inner.table.with_live(to, deliver)
    };
    match delivered {
        Some(result) => result,
        None => {
            if let Some(held) = deferred.take() {
                send_held_monitor(rq, esdp, held);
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
    send_pending_signal(rq, Some(esdp));
}
/// `erts_get_total_reductions` (erl_process.c).
pub fn erts_get_total_reductions<T: Task>(esdp: &ErtsSchedulerData<T>) -> u64 {
    esdp.run_queue.statistics_counters().1
}
pub(crate) fn erts_get_exact_total_reductions<T: Task>(rq: &Inner<T>) -> u64 {
    rq.exact_total_reductions()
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
/// Start a BIF timer of `owner` delivering `msg` to `target` (`setup_bif_timer`,
/// erl_hl_timer.c).
pub(crate) fn setup_bif_timer<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    caller: &Process<T>,
    target: Pid,
    ms: u64,
    msg: T::Message,
    wrapped: bool,
) -> Result<TimerRef, Error> {
    let rq = &*esdp.run_queue;
    let local = esdp.local.as_deref();
    // Message timers may belong to another worker; receive timeouts do not
    // use this path.
    rq.start_timer_payload(
        caller.pid(),
        ms,
        TimerPayload::Message(target, msg, wrapped),
        local,
        Some(caller),
    )
    .map(|timer| timer.expect("setup_bif_timer runs on the caller's scheduler"))
}
/// Start a timer that runs `callback` (`erts_start_timer_callback`, erl_hl_timer.c).
pub fn erts_start_timer_callback<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    pid: Pid,
    ms: u64,
    callback: TimerCallback<T::Message>,
) -> Result<(), Error> {
    let rq = &*esdp.run_queue;
    let local = esdp.local.as_deref();
    rq.start_callback_timer(pid, ms, TimerPayload::Callback(pid, callback), local)
}
/// Start a BIF timer of `pid` delivering to itself (`setup_bif_timer`, erl_hl_timer.c).
pub(crate) fn setup_bif_timer_self<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    pid: Pid,
    ms: u64,
    msg: T::Message,
    wrapped: bool,
) -> Result<TimerRef, Error> {
    let rq = &*esdp.run_queue;
    let local = esdp.local.as_deref();
    rq.start_timer(pid, ms, TimerPayload::Message(pid, msg, wrapped), local)
}

/// Scheduler facade. Dropping it stops and joins worker threads.
pub struct Scheduler<T: Task> {
    inner: Arc<Inner<T>>,
    /// `erts_aligned_scheduler_data` as `erts_init_scheduling` (erl_process.c) builds it: one
    /// entry per normal scheduler, handed to its thread by [`Scheduler::erts_start_schedulers`].
    sched_data: Mutex<Option<Vec<LocalInit<T>>>>,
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
    /// Number of reductions consumed by tasks since scheduler creation.
    pub reductions: u64,
    /// Workers currently executing a task.
    pub active_schedulers: u64,
    /// Nanoseconds since scheduler creation.
    pub elapsed_ns: u64,
    /// Processes waiting in the dirty CPU and dirty I/O run queues.
    pub dirty_run_queue_lengths: [u64; 2],
}

impl<T: Task> Scheduler<T> {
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
        mailbox::set_lock_spin_count(config.workers);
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
        // Port of erts/emulator/beam/erl_process.c (init_scheduler_data: `esdp->ssi`,
        // `ssi->event = erts_tse_fetch()`; aux_thread's own ssi), OTP-29.1.1.
        let ssi: Vec<Arc<ErtsSchedulerSleepInfo>> = (0..workers)
            .map(|_| Arc::new(ErtsSchedulerSleepInfo::new(0, sched_poll_interrupt)))
            .collect();
        let aux_ssi = Arc::new(ErtsSchedulerSleepInfo::new(0, aux_poll_interrupt));
        let progress = thr_progress::init(
            ssi.iter().chain([&aux_ssi]).cloned().collect(),
            dirty_cpu + dirty_io,
        );
        let balance = Arc::new(balance::Balance::new(
            workers,
            workers,
            config.compact_load,
            config.forced_wakeup_interval.is_some_and(|ms| ms > 0),
            Arc::clone(&progress),
        ));
        let now = clock.now_ms();
        let canceled_timers: Vec<_> = (0..workers)
            .map(|_| Arc::new(thr_queue::ThrQueue::new()))
            .collect();
        let mut locals = Vec::new();
        for worker_id in 0..workers {
            locals.push(LocalInit {
                worker_id,
                message_slabs: Vec::new(),
                check_time_reds: 0,
                last_monotonic_ms: now,
                profile_active: false,
                last_process: None,
            });
        }
        let inner = Arc::new(Inner {
            table: ProcessTable::new(config.max_processes, Arc::clone(&progress)),
            config,
            run_queues: Arc::clone(&balance.rqs),
            canceled_timers,
            clock,
            cpu_bind_targets: RwLock::new(vec![None; workers]),
            cpu_bind_actual: RwLock::new(vec![None; workers]),
            stopped: AtomicBool::new(false),
            stop_suspended: (Mutex::new(0), Condvar::new()),
            halt_started: AtomicBool::new(false),
            halt_requested: AtomicBool::new(false),
            runq_halting: (0..workers)
                .map(|_| AtomicBool::new(false))
                .collect::<Vec<_>>()
                .into(),
            active_schedulers: AtomicUsize::new(0),
            worker_stats: (0..workers)
                .map(|_| WorkerCounters {
                    context_switches: AtomicU64::new(0),
                    scheduler_reductions: AtomicU64::new(0),
                    reductions: AtomicU64::new(0),
                })
                .collect(),
            aux_ssi,
            misc_aux_work: (0..=workers).map(|_| thr_queue::ThrQueue::new()).collect(),
            ssi,
            online_schedulers: AtomicUsize::new(workers),
            next_queue: AtomicUsize::new(0),
            scheduling_blocked: AtomicBool::new(false),
            multi_scheduling_blocked: AtomicBool::new(false),
            scheduling_blocker: AtomicUsize::new(usize::MAX),
            scheduler_suspend: Mutex::new(SchedulerSuspend::new(
                workers,
                dirty_cpu,
                dirty_cpu_online,
                dirty_io,
            )),
            started_at: Instant::now(),
            work_epochs: (0..workers).map(|_| AtomicU64::new(0)).collect(),
            waiting_schedulers: AtomicUsize::new(0),
            fanin_stats: std::env::var_os("ARINSAL_FANIN_STATS").is_some(),
            fanin_delivered: AtomicU64::new(0),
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
        let inner = inner.clone();
        threads.push(
            arinsal_alloc::ethr::ethr_thr_create(
                Some("erts_aux_1".to_owned()),
                Some(inner.config.sched_thread_stack_sizes[0]),
                move || aux_thread_loop(inner),
            )
            .expect("spawn standard aux thread"),
        );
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
    /// Run `op` between `erts_thr_progress_block` and `erts_thr_progress_unblock`, from a
    /// scheduler thread outside a process (misc aux work).
    // Port of erts/emulator/beam/erl_thr_progress.c:1386,1441, OTP-29.1.1.
    pub fn with_thread_progress_blocked(&self, op: impl FnOnce()) {
        thr_progress::block(&self.inner.progress);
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
        let (process, main_lock) = self.inner.table.insert(task, priority, None, 0)?;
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
        let (process, main_lock) = self
            .inner
            .table
            .insert_try_init(make, init, priority, bound, 0)?;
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
        let (process, main_lock) = self.inner.table.insert(task, priority, Some(worker), 0)?;
        Ok(SpawnedProcess::new(process, main_lock))
    }
    /// Release the main lock of a child returned by `spawn_unscheduled_*` and schedule it, from
    /// a thread that is not a normal scheduler (erl_create_process's `schedule_process`).
    // Port of erts/emulator/beam/erl_process.c:13006-13121 (erl_create_process), OTP-29.1.1.
    pub fn schedule_spawned(&self, spawned: SpawnedProcess<T::Message>) -> Result<(), Error> {
        let process = spawned.unlock::<T>().ok_or(Error::NoProcess)?;
        erts_schedule_process(&self.inner, None, process)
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
        let (process, main_lock) = self
            .inner
            .table
            .insert(task, priority, None, static_flags)?;
        let pid = process.pid();
        // erl_create_process: `erts_proc_unlock(p, locks)`, then schedule_process with the
        // entry on run queue `worker`.
        drop(process.cell.resume_locked(main_lock));
        let prio = process.priority().index();
        if let Some(kind) = process
            .run_state()
            .change_proc_schedule_state(0, psflg::ACTIVE, prio)
        {
            process.set_scheduler_worker(worker);
            let item = Scheduled::at_prio(&process, kind, prio);
            let scheduler = self.inner.enqueue_run_queue(&item.process);
            self.inner.push_run_queue(scheduler, item);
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
        self.inner.publish_held_monitor_for(to, None);
        self.inner
            .deliver(from.into(), to, Payload::Message(msg), None)
            .map_err(Into::into)
    }
    /// [`Self::send`] of a message node the sender allocated.
    pub fn send_node(&self, to: Pid, signal: OwnedSignal<Event<T::Message>>) -> Result<(), Error> {
        self.inner.publish_held_monitor_for(to, None);
        self.inner
            .deliver_node(to, signal, None)
            .map_err(Into::into)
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
                .map(|message| {
                    OwnedSignal::new(Event {
                        from,
                        payload: Payload::Message(message),
                    })
                })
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
        self.inner.publish_held_monitor_for(to, None);
        let process = self.inner.table.lookup(to).ok_or(Error::NoProcess)?;
        self.inner
            .deliver_block(&process, &mut events, None, true, false)
    }
    /// [`Self::send`] for a sender running on one of this scheduler's normal threads: a woken
    /// receiver that belongs to that thread's run queue joins it directly. Any other thread
    /// takes the plain send.
    ///
    /// Port of erts/emulator/beam/erl_process.c (add2runq on the calling scheduler's own run
    /// queue, reached from erts_proc_notify_new_message), OTP-29.1.1.
    fn send_from_native(
        &self,
        from: arinsal_term::Term,
        to: Pid,
        msg: T::Message,
    ) -> Result<(), Error> {
        let inner = Arc::as_ptr(&self.inner) as usize;
        let mut msg = Some(msg);
        let mut sent = None;
        native_sender::with::<T::Message, _>(|handle| {
            if handle.belongs_to(inner) {
                match handle.send(from, to, msg.take().expect("message present")) {
                    Ok(result) => sent = Some(result),
                    Err(returned) => msg = Some(returned),
                }
            }
        });
        match sent {
            Some(result) => result,
            None => self.send(from, to, msg.take().expect("message not sent")),
        }
    }
    /// Queue a signal in the same ordered stream.
    pub fn signal(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        signal: Signal<T::Message>,
    ) -> Result<(), SignalSendError<T::Message>> {
        self.inner.publish_held_monitor_for(to, None);
        self.inner
            .deliver(from.into(), to, Payload::Signal(signal), None)
            .map_err(SignalSendError::from_delivery)
    }
    /// Queue a signal as `proc_queue_signal(NULL, from, to, sig, 0, op)`: there is no sender,
    /// so `ERTS_PXSFLG_MAYBE_SELF_SIGS` is not set, and `order_by_hash` (`erts_internal_hash`
    /// of `from`) selects the outer-queue buffer slot.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1830-1836 (send_gen_exit_signal:
    // `order_by = sender ? sender->id : from`) and :1190-1203 (proc_queue_signal: MAYBE_SELF_SIGS
    // only when `sender == rp`; buffer slot `erts_internal_hash(from)`), OTP-29.1.1.
    pub fn signal_null_sender(
        &self,
        order_by_hash: u64,
        to: Pid,
        signal: Signal<T::Message>,
    ) -> Result<(), SignalSendError<T::Message>> {
        self.inner.publish_held_monitor_for(to, None);
        self.inner
            .deliver_null_sender(
                to,
                order_by_hash,
                T::Message::signal_node(Pid::from_data(0).into(), signal),
                None,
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
            hold_pending_signal(
                &self.inner,
                None,
                PendingProcMonitor {
                    from,
                    to,
                    node: sig_queue::HeldNode::new(node),
                },
            );
            return Ok(());
        }
        proc_queue_signal(&self.inner, None, to, node).map_err(SignalSendError::from_delivery)
    }
    /// Queue a signal that is already its own queue node from a process running on this
    /// thread (`erts_proc_sig_send_unlink`: the `ErtsSigUnlinkOp` goes to `proc_queue_signal`).
    pub fn signal_ordered_node(
        &self,
        to: Pid,
        node: OwnedSignal<Event<T::Message>>,
    ) -> Result<(), SignalSendError<T::Message>> {
        proc_queue_signal(&self.inner, None, to, node).map_err(SignalSendError::from_delivery)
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
        self.inner
            .erts_schedule_misc_aux_work(sched_id, move |_| work());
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
    pub fn erts_proc_tracee(
        &self,
        pid: Pid,
    ) -> Option<Vec<ErtsTracerRef<<T::Message as SignalMessage>::Tracer>>> {
        self.inner
            .table
            .lookup(pid)
            .map(|process| process.tracee.lock().clone())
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
        change: impl FnOnce(&mut Vec<ErtsTracerRef<<T::Message as SignalMessage>::Tracer>>) -> R,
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
        let cell = lock_cell(&process);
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
                let cell = match process.cell.try_lock() {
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
        let mut cell = match process.cell.try_lock() {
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
        let mut cell = process.cell.try_lock()?;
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
        let Some(mut cell) = process.cell.try_lock() else {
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
    pub fn try_send_on_heap<E>(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        prepare: impl FnOnce(&mut T) -> Result<Option<T::Message>, E>,
    ) -> Result<OnHeapSend, E> {
        let from = from.into();
        let Some(process) = self.inner.table.lookup(to) else {
            return Ok(OnHeapSend::Unavailable);
        };
        if receiver_off_heap_msgq(&process) {
            return Ok(OnHeapSend::OffHeapMsgq);
        }
        if receiver_volatile_heap(&process) {
            return Ok(OnHeapSend::Unavailable);
        }
        let mut cell = match process.cell.try_lock() {
            Some(cell) => cell,
            None => return Ok(OnHeapSend::Unavailable),
        };
        if receiver_volatile_heap(&process) {
            return Ok(OnHeapSend::Unavailable);
        }
        let Some(message) = prepare(cell.task_mut())? else {
            return Ok(OnHeapSend::Declined);
        };
        let sent = if process.bound_worker().is_some() {
            self.send(from, to, message)
        } else {
            self.send_from_native(from, to, message)
        };
        match sent {
            Ok(()) | Err(Error::NoProcess) => Ok(OnHeapSend::Queued),
            Err(error) => Ok(OnHeapSend::Failed(error)),
        }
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
    pub fn cpu_bindings(&self) -> Vec<Option<usize>> {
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
    pub fn set_scheduling_blocked(&self, blocked: bool, caller: Option<usize>) {
        self.inner.scheduling_blocker.store(
            if blocked {
                caller.unwrap_or(0)
            } else {
                usize::MAX
            },
            Ordering::Release,
        );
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
        self.inner.continue_cancel_ptimer(tmr);
    }

    /// Schedule an opaque envelope for future delivery. Called on a normal scheduler of this
    /// runtime, whose wheel gets the timer (setup_bif_timer, erl_hl_timer.c).
    pub fn start_timer(&self, pid: Pid, ms: u64, msg: T::Message) -> Result<TimerRef, Error> {
        self.inner
            .start_timer(pid, ms, TimerPayload::Message(pid, msg, true), None)
    }
    /// Schedule a plain message, as `send_after` does in OTP; on a normal scheduler, as
    /// [`Scheduler::start_timer`].
    pub fn send_after(&self, pid: Pid, ms: u64, msg: T::Message) -> Result<TimerRef, Error> {
        self.inner
            .start_timer(pid, ms, TimerPayload::Message(pid, msg, false), None)
    }
    /// Maps the messages of every BIF timer through `f`, one result per timer.
    ///
    /// Each wheel belongs to its scheduler thread, so the other schedulers answer as aux work
    /// (erl_hl_timer.c reaches a foreign timer the same way); the wheel of the calling thread is
    /// read directly. Gives up on a scheduler that does not answer within two seconds.
    pub fn map_bif_timer_messages<R: Send + 'static>(
        &self,
        f: impl Fn(&T::Message) -> R + Send + Sync + 'static,
    ) -> Vec<R> {
        let f = Arc::new(f);
        let workers = self.inner.canceled_timers.len();
        let mut results = Vec::new();
        let (reply, receiver) = mpsc::channel();
        let mut pending = 0;
        for worker in 0..workers {
            if let Some(found) = self.inner.with_owner_timer_service(worker, |service| {
                service
                    .wheel
                    .bif_timer_messages()
                    .into_iter()
                    .map(&*f)
                    .collect::<Vec<_>>()
            }) {
                results.extend(found);
            } else {
                let f = Arc::clone(&f);
                let reply = reply.clone();
                let inner = Arc::clone(&self.inner);
                self.inner
                    .erts_schedule_misc_aux_work(worker + 1, move |running| {
                        let found = inner.with_owner_timer_service(running, |service| {
                            service
                                .wheel
                                .bif_timer_messages()
                                .into_iter()
                                .map(&*f)
                                .collect::<Vec<_>>()
                        });
                        let _ = reply.send(found.unwrap_or_default());
                    });
                pending += 1;
            }
        }
        drop(reply);
        for _ in 0..pending {
            match receiver.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(found) => results.extend(found),
                Err(_) => break,
            }
        }
        results
    }

    /// The number of BIF timers on the wheel of `worker`, read from that scheduler's thread.
    pub fn bif_timer_count(&self, worker: usize) -> usize {
        self.inner
            .with_owner_timer_service(worker, |service| service.wheel.bif_timer_messages().len())
            .unwrap_or(0)
    }

    /// The number of BIF timers in `pid`'s bif-timer tree (`p->bif_timers`).
    pub fn bif_timers_of(&self, pid: Pid) -> usize {
        self.inner
            .table
            .with_live(pid, |process| process.btm.lock().tree.len())
            .unwrap_or(0)
    }

    /// The BIF timer created with Erlang reference key `key`; see [`TimerRef::from_ref_key`].
    pub fn timer_for_ref_key(&self, key: u64) -> TimerRef {
        TimerRef::from_ref_key(key)
    }
    /// Hold every BIF timer aimed at `pid` until [`Scheduler::resume_target_timers`]; used
    /// while the process is suspended.
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:2874 (erts_pause_bif_timers), OTP-29.1.1.
    pub fn pause_target_timers(&self, pid: Pid) {
        self.inner.broadcast_target_timers(pid, true);
    }
    /// Re-arm the timers held by [`Scheduler::pause_target_timers`] with their remaining time.
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:2949 (erts_resume_paused_bif_timers), OTP-29.1.1.
    pub fn resume_target_timers(&self, pid: Pid) {
        self.inner.broadcast_target_timers(pid, false);
    }
    /// Cancel a timer and send its remaining time from the owning scheduler.
    pub fn cancel_timer_async(&self, reference: TimerRef, reply: mpsc::Sender<Option<u64>>) {
        self.inner
            .access_bif_timer(reference, true, Some(TimerAccessReply::Channel(reply)));
    }
    /// Read remaining time and send it from the owning scheduler.
    pub fn read_timer_async(&self, reference: TimerRef, reply: mpsc::Sender<Option<u64>>) {
        self.inner
            .access_bif_timer(reference, false, Some(TimerAccessReply::Channel(reply)));
    }

    /// Complete a runtime timer access on the timer owner.
    pub fn cancel_timer_with_callback(
        &self,
        reference: TimerRef,
        reply: impl FnOnce(Option<u64>) + Send + 'static,
    ) {
        self.inner.access_bif_timer(
            reference,
            true,
            Some(TimerAccessReply::Callback(Box::new(reply))),
        );
    }

    /// Complete a runtime timer read on the timer owner.
    pub fn read_timer_with_callback(
        &self,
        reference: TimerRef,
        reply: impl FnOnce(Option<u64>) + Send + 'static,
    ) {
        self.inner.access_bif_timer(
            reference,
            false,
            Some(TimerAccessReply::Callback(Box::new(reply))),
        );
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
        type MonitorHalf = ();

        fn monitor_reference(_: &Self::MonitorHalf) -> u64 {
            0
        }

        fn is_altact_msg(&self) -> bool {
            self.0
        }
    }

    #[test]
    fn priority_message_sets_nmsg_sig_in_q() {
        let input: Incoming<Event<Envelope>> = Incoming::default();
        let from = arinsal_term::Term::from(Pid::new(1, 0));
        input.push(Event {
            from,
            payload: Payload::Message(Envelope(false)),
        });
        assert_eq!(
            input.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q,
            psflg::MSG_SIG_IN_Q
        );
        input.push(Event {
            from,
            payload: Payload::Message(Envelope(true)),
        });
        assert_eq!(
            input.state().load(Ordering::SeqCst) & psflg::SIG_IN_Q,
            psflg::SIG_IN_Q
        );
        let mut inner = SignalQueue::default();
        assert_eq!(
            input
                .take_all_if(InSignal::is_message, |queue| inner.append(queue))
                .0,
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
                    if matches!(event.payload, Payload::Signal(Signal::Link)) {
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
        let mut word = psflg::ACTIVE;
        assert_eq!(check_enqueue(&mut word, low), Enqueue::Real);
        assert_eq!(word & psflg::IN_PRQ_MASK, psflg::IN_PRQ_LOW);
        assert_eq!(
            (word & psflg::PRQ_PRIO_MASK) >> psflg::PRQ_PRIO_OFFSET,
            low as u32
        );
        assert_eq!(check_enqueue(&mut word, low), Enqueue::Not);
        assert_eq!(check_enqueue(&mut word, normal), Enqueue::Proxy);
        assert_eq!(
            word & psflg::IN_PRQ_MASK,
            psflg::IN_PRQ_LOW | psflg::IN_PRQ_NORMAL
        );
        // The real entry keeps its own priority.
        assert_eq!(
            (word & psflg::PRQ_PRIO_MASK) >> psflg::PRQ_PRIO_OFFSET,
            low as u32
        );
        assert_eq!(check_enqueue(&mut word, normal), Enqueue::Not);
        assert_eq!(check_enqueue(&mut word, low), Enqueue::Not);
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
            scheduler
                .try_send_on_heap(from, to, |_| Ok::<_, ()>(Some(())))
                .unwrap(),
            OnHeapSend::Queued
        ));
        target
            .input
            .state()
            .fetch_and(!RUN_STATE_MASK, Ordering::Release);
        assert!(matches!(
            scheduler
                .try_send_on_heap(from, to, |_| Ok::<_, ()>(Some(())))
                .unwrap(),
            OnHeapSend::Queued
        ));
        // ERTS_PSFLGS_VOLATILE_HEAP: an exiting receiver's heap is not used.
        target
            .input
            .state()
            .fetch_or(psflg::EXITING, Ordering::Release);
        assert!(matches!(
            scheduler
                .try_send_on_heap(from, to, |_| Ok::<_, ()>(Some(())))
                .unwrap(),
            OnHeapSend::Unavailable
        ));
        target
            .input
            .state()
            .fetch_and(!psflg::EXITING, Ordering::Release);
        // A scheduler running the receiver holds its main lock: the trylock fails.
        let held = target.cell.try_lock().expect("main lock free");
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
            scheduler
                .try_send_on_heap(from, to, |_| Ok::<_, ()>(Some(())))
                .unwrap(),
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
        let _held = target.cell.lock();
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
                let armed =
                    with_scheduler_timer_service(wheel, |service| service.wheel.has_timers());
                crate::erts_cancel_proc_timer::<Self>(ctx.receive_timer());
                let left =
                    with_scheduler_timer_service(wheel, |service| service.wheel.has_timers());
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
                let armed =
                    with_scheduler_timer_service(wheel, |service| service.wheel.has_timers());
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
        std::thread::sleep(Duration::from_millis(20));

        assert!(scheduler.set_online_schedulers(1));
        std::thread::sleep(Duration::from_millis(20));

        let stats = scheduler.stats();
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
        let run_bits = |w: u32| {
            w & (RUN_STATE_MASK | psflg::IN_RUNQ | psflg::IN_PRQ_MASK | psflg::PRQ_PRIO_MASK)
        };
        let normal = Priority::Normal.index() as u32;
        assert_eq!(psflg::usr_prio(word()), normal);
        assert_eq!(psflg::act_prio(word()), normal);
        assert_eq!(word() & psflg::SYS_TASKS, 0);
        let queued = run_bits(word());

        let before = process.elevate_sys_task_prio(Priority::High, 0);
        assert_eq!(psflg::act_prio(before), normal);
        assert_eq!(psflg::act_prio(word()), 1);
        assert_eq!(psflg::usr_prio(word()), normal);
        assert_ne!(word() & psflg::SYS_TASKS, 0);
        assert_eq!(word() & psflg::ACTIVE_SYS, 0);
        assert_eq!(process.priority(), Priority::High);
        assert_eq!(process.user_priority(), Priority::Normal);

        // A lower task priority does not lower an elevated actual priority.
        process.elevate_sys_task_prio(Priority::Low, psflg::ACTIVE_SYS);
        assert_eq!(psflg::act_prio(word()), 1);
        assert_ne!(word() & psflg::ACTIVE_SYS, 0);

        // erts_set_process_priority: the user priority changes, the elevation stays.
        process.set_user_priority(Priority::Low);
        assert_eq!(psflg::usr_prio(word()), 3);
        assert_eq!(psflg::act_prio(word()), 1);
        process.set_user_priority(Priority::Max);
        assert_eq!(psflg::act_prio(word()), 0);
        process.set_user_priority(Priority::Low);
        assert_eq!(psflg::act_prio(word()), 1);

        // fetch_sys_task with an empty qmask: SYS_TASKS clears, ACT_PRIO = USR_PRIO.
        process.reset_sys_task_prio();
        assert_eq!(word() & psflg::SYS_TASKS, 0);
        assert_eq!(psflg::act_prio(word()), 3);
        assert_eq!(process.priority(), Priority::Low);
        process.set_user_priority(Priority::Normal);
        assert_eq!(psflg::act_prio(word()), normal);
        assert_eq!(run_bits(word()), queued);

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
        let task = std::ptr::from_ref::<Probe>(process.cell.lock().task()).addr();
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
        process.elevate_sys_task_prio(Priority::High, 0);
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
                        // The elevated priority an ordered system task gives.
                        let prio = queue_index(Priority::High.index());
                        if let Some(kind) = process.run_state().enqueue_higher(prio)
                            && kind != Enqueue::Not
                        {
                            let queue = inner.select_run_queue(process);
                            inner.run_queues[queue].push(Scheduled::at_prio(process, kind, prio));
                            inner.note_queued(queue);
                        }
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
            self.inner.config.workers
                + 1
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

/// Schedule the process `p` that just ran out: reductions executed (`calls`, less
/// `esdp->virtual_reds`), the state transition its `p->state` asks for and the enqueue
/// decision. Shared by the normal scheduler loop and by the dirty schedulers (no `Local`).
/// Also returns whether the process was left inactive in no run queue
/// (schedule_out_process `profile_runnable_proc(p, am_inactive)`).
// Port of erts/emulator/beam/erl_process.c (erts_schedule: schedule_out_process works from
// `state = erts_atomic32_read_nob(&p->state)`, and ERTS_PROC_REDUCTIONS_EXECUTED), OTP-29.1.1.
fn schedule_out<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    process: &ProcRef<T>,
    reds_used: u32,
    dirty: Option<DirtyKind>,
    p_flags: u32,
    fcalls: &mut u32,
) -> (Option<Scheduled<T>>, bool) {
    let inner: &Inner<T> = &esdp.run_queue;
    let local = esdp.local.as_deref();
    let worker = esdp.worker;
    let virtual_reds = esdp.virtual_reds.get();
    let worker_id = worker.unwrap_or(0);
    let mut own_enqueue = None;
    // Port of erts/emulator/beam/erl_process.c:6807-6818 (schedule_out_process: `!runq` and
    // `!(n & (ACTIVE_SYS|DIRTY_ACTIVE_SYS)) && (!(n & ACTIVE) || (n & SUSPENDED))`),
    // OTP-29.1.1.
    let left_inactive = |n: u32| {
        n & (psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) == 0
            && (n & psflg::ACTIVE == 0 || n & psflg::SUSPENDED != 0)
    };
    let mut inactive = false;
    // Port of erts/emulator/beam/erl_process.c:9678-9687 and erl_process.h:529
    // (ERTS_PROC_REDUCTIONS_EXECUTED), OTP-29.1.1: `actual` leaves out what the slice gave up
    // without working; `reds` is that with the minimum context switch cost.
    let actual = u64::from(reds_used.saturating_sub(virtual_reds));
    let consumed = actual.max(u64::from(inner.config.reductions / 10));
    if dirty.is_none() {
        // Port of erts/emulator/beam/erl_process.c:10200 (ERTS_PROC_REDUCTIONS_EXECUTED
        // with the user priority), OTP-29.1.1.
        let worker = local.map_or(worker_id, |local| local.worker_id);
        inner.balance.rqs[worker.min(inner.balance.rqs.len() - 1)]
            .reductions_executed(process.user_priority().index(), consumed as i64);
    }
    if dirty.is_some() {
        // Dirty schedulers keep no reduction or normal run queue counters.
    } else if let Some(local) = local {
        // Port of erts/emulator/beam/erl_process.h:529 (`rq->procs.reductions += actual_reds`).
        owner_add(
            &inner.worker_stats[local.worker_id].scheduler_reductions,
            actual,
        );
        owner_add(&inner.worker_stats[local.worker_id].reductions, actual);
        // Port of erts/emulator/beam/erl_process.c:9690-9694 (erts_schedule: `fcalls =
        // erts_atomic32_add_read_acqb(&function_calls, reds)` when erts_sched_poll_enabled()),
        // OTP-29.1.1.
        if erts_sched_poll_enabled().is_some() {
            let reds = u32::try_from(consumed).unwrap_or(u32::MAX);
            *fcalls = FUNCTION_CALLS
                .fetch_add(reds, Ordering::AcqRel)
                .wrapping_add(reds);
        }
    } else {
        owner_add(&inner.worker_stats[worker_id].reductions, actual);
    }
    if let Some(local) = local {
        local.reductions_executed(actual);
    }
    if dirty.is_some() {
        // Port of erts/emulator/beam/erl_process.c:6744-6747 (schedule_out_process: a dirty
        // scheduler unsets ERTS_PSFLG_DIRTY_RUNNING_SYS), OTP-29.1.1. A dirty system task
        // that ran is done; the DIRTY_CPU/IO_PROC bits were cleared when the slice started
        // (run_slice), so whatever is set now the slice asked for.
        process.input.state().fetch_and(
            !(psflg::DIRTY_ACTIVE_SYS | psflg::DIRTY_RUNNING_SYS),
            Ordering::AcqRel,
        );
    }
    // Port of erts/emulator/beam/erl_process.c:9742-9780 and :6695-6840 (erts_schedule:
    // schedule_out_process works from `state`: `ERTS_PSFLG_FREE` marks a process that finished
    // its exit, the dirty bits a dirty run queue, `ERTS_PSFLG_ACTIVE` a runnable process; a
    // process whose slice cleared ACTIVE waits), OTP-29.1.1.
    let state = process.input.state().load(Ordering::Acquire);
    let unset = schedule_out_unset_psflags(state, dirty.is_some(), p_flags);
    // The dirty run queue is chosen from the word the change stores (check_enqueue_in_prio_queue
    // reads `n`, after `n &= ~unset_psflags`).
    let to_dirty = if state & psflg::FREE != 0 {
        None
    } else if state & !unset & psflg::DIRTY_IO_PROC != 0 {
        Some(DirtyKind::Io)
    } else if state & !unset & (psflg::DIRTY_CPU_PROC | psflg::DIRTY_ACTIVE_SYS) != 0 {
        Some(DirtyKind::Cpu)
    } else {
        None
    };
    match to_dirty {
        _ if state & psflg::FREE != 0 => {
            // Port of erts/emulator/beam/erl_process.c:14209 (erts_do_exit_process cancels
            // the process timer), OTP-29.1.1.
            inner.cancel_proc_timer(process);
            // A freed process is in no run queue (erl_process.c:14716 inactivated it).
            inactive = left_inactive(state & !unset);
            if dirty.is_some() {
                // Already outside the normal run queue accounting; the dirty running bits go
                // (schedule_out_process unset_psflags).
                process.input.state().fetch_and(
                    !(psflg::RUNNING | psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS),
                    Ordering::SeqCst,
                );
            }
        }
        Some(kind) => {
            // Port of erts/emulator/beam/erl_process.c:9873 (schedule_out to a dirty run
            // queue), OTP-29.1.1.
            let prio = process.priority().index();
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
        }
        None => {
            // Port of erts/emulator/beam/erl_process.c:6695-6800 (schedule_out_process: one
            // cmpxchg clears the running bits, keeps or clears ERTS_PSFLG_ACTIVE_SYS and
            // decides the entry of a process still active), OTP-29.1.1. The receive timer,
            // if any, was set during the slice (erts_set_proc_timer_term), before the process
            // publishes that it waits: once it does, another scheduler may run it.
            let prio = process.priority().index();
            let (n, kind) = process.run_state().schedule_out_process(prio, unset);
            if n & ANY_ACTIVE == 0 {
                // A receive timer that fired while the process ran found it active and did
                // not schedule it; the SeqCst load after the SeqCst transition sees its mark.
                // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1192-1196
                // (beam_jit_wait_locked keeps ERTS_PSFLG_ACTIVE when ERTS_PTMR_IS_TIMED_OUT,
                // under the MSG_RECEIVE lock the timeout also takes), OTP-29.1.1.
                if process.rtimer.word.load(Ordering::SeqCst) == PTMR_TIMEDOUT
                    && let Some(kind) = process.run_state().wake(None, prio)
                {
                    let next = Scheduled::at_prio(process, kind, prio);
                    inner.place_runnable(next, local);
                } else {
                    inactive = left_inactive(n);
                }
            } else if kind == Enqueue::Not {
                // Already queued at this or a higher priority (a proxy entry, or the entry a
                // sender made for ERTS_PSFLG_ACTIVE_SYS): that entry runs it. A suspended
                // process is in no run queue.
                inactive = left_inactive(n);
            } else if dirty.is_some() {
                // Port of erts/emulator/beam/erl_process.c:10190 (a finished dirty job moves
                // the process back to a normal run queue), OTP-29.1.1.
                inner.enqueue(Scheduled::at_prio(process, kind, prio));
            } else {
                let next = Scheduled::at_prio(process, kind, prio);
                if process.bound_worker().is_some() {
                    inner.enqueue(next);
                } else if let Some(local) = local {
                    let online = inner.online_schedulers.load(Ordering::Acquire);
                    // Port of erts/emulator/beam/erl_process.c:6668 (schedule_out_process
                    // checks emigration), OTP-29.1.1: a single online scheduler has no path
                    // to emigrate to, so the process goes back on the run queue it ran from.
                    // A process that ran on a scheduler that went offline goes to the only
                    // online one.
                    let emigrate =
                        if online == 1 || inner.scheduling_blocked.load(Ordering::Acquire) {
                            None
                        } else {
                            inner
                                .balance
                                .check_emigration_need(local.worker_id, prio)
                                .filter(|&to| to < online)
                        };
                    if online == 1 && local.worker_id != 0 {
                        inner.enqueue(next);
                    } else if let Some(to) = emigrate {
                        inner.push_run_queue(to, next);
                    } else {
                        // Port of erts/emulator/beam/erl_process.c:9603 (one FIFO run queue
                        // per scheduler and priority), OTP-29.1.1: processes this slice
                        // enqueued on the run queue (spawned, woken) were queued before the
                        // yielding process, so they join the local deques ahead of it.
                        next.process.set_scheduler_worker(local.worker_id);
                        // The caller enqueues it under the run queue lock it takes next
                        // (schedule_out_process returns with c_rq locked).
                        own_enqueue = Some(next);
                    }
                } else {
                    inner.enqueue(next);
                }
            }
        }
    }
    (own_enqueue, inactive)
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

/// `check_canceled_queue(esdp, esdp->timer_service)`: drain this scheduler's canceled-timer
/// queue before creating a timer (`ERTS_TMR_CHECK_CANCEL_ON_CREATE`). The wheel borrow ends
/// before the caller inserts.
// Port of erts/emulator/beam/erl_hl_timer.c:1134-1142 (check_canceled_queue), OTP-29.1.1.
fn check_canceled_queue<T: Task>(esdp: &ErtsSchedulerData<T>) {
    let Some(service) = esdp.timer_wheel.as_ref() else {
        return;
    };
    // handle_canceled_queue -> cleanup_sched_local_canceled_timer: the queued timers are
    // already canceled (the receiver swapped its timer word, or a `btm.state` CAS was won by
    // the canceller), so the owner only cleans them up, as `erts_handle_canceled_timers`.
    with_scheduler_timer_service(service, |service| {
        let queue = Arc::clone(&service.canceled);
        while let Some(canceled) = queue.pop() {
            service.wheel.cleanup_canceled(canceled.timer);
        }
    });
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
    check_canceled_queue(esdp);
    // set_proc_timer_common: `esdp = erts_proc_sched_data(c_p)`, a normal scheduler; a
    // process never waits on a dirty scheduler.
    let Some(service) = esdp.timer_wheel.as_ref() else {
        panic!("a receive timer is set on a normal scheduler (set_proc_timer_common)");
    };
    // `erts_atomic_set_relb(&c_p->common.timer, tmr)`: the timer can fire only in this
    // scheduler's later bump, after the store.
    let tmr = with_scheduler_timer_service(service, |service| {
        service.wheel.insert_proc(timeout_pos, pid)
    });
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

/// Run one slice of a process on a dirty scheduler (no per-scheduler `Local`) and return the
/// reductions it used (`calls`); its outcome is in `p->state` for the next [`erts_schedule`].
// Port of erts/emulator/beam/beam_common.c:179 (erts_dirty_process_main: one dirty job),
// OTP-29.1.1.
fn run_slice<T: Task>(esdp: &ErtsSchedulerData<T>, process: &ProcRef<T>) -> u32 {
    let kind = esdp
        .dirty_no
        .map(|(kind, _)| kind)
        .expect("a dirty scheduler has its pool");
    // Port of erts/emulator/beam/erl_process.c:10183 (schedule: `reds = context_reds` for
    // every process scheduled in), OTP-29.1.1.
    let budget = esdp.run_queue.config.reductions;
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
    let mut cell = lock_cell(process);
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
            cell = lock_cell(process);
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
    let calls = {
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
        // Port of erts/emulator/beam/erl_process.c (erts_schedule: dirty schedulers account
        // their active time in `esdp->sched_wall_time` when the job ends), OTP-29.1.1.
        calls
    };
    erts_proc_sig_send_pending(esdp);
    drop(cell);
    calls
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
    let mut cell = lock_cell(process);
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
// (schedule_in_accounting): [`schedule_out`] still reads it for ERTS_PROC_REDUCTIONS_EXECUTED.
fn internal_sched_out_proc<T: Task>(c_p: &mut CP<'_, T>, esdp: &ErtsSchedulerData<T>, calls: u32) {
    let actual_reds = calls.saturating_sub(esdp.virtual_reds.get());
    c_p.task().add_reds(u64::from(actual_reds));
    T::trace_schedule_out(c_p, esdp);
}

/// The schedule-out half of a normal `erts_schedule` (`sched_out_proc:`) of the process `p`
/// that just ran, its main lock `held` since the slice: the reductions and the schedule-out
/// trace events ([`internal_sched_out_proc`]), the state transition and enqueue decision
/// ([`schedule_out`]), then the enqueue with this scheduler's run queue `rq` locked,
/// `esdp->current_process = NULL`, `p->scheduler_data = NULL` and the main lock released.
/// Returns with `rq` locked, as schedule_out_process does.
// Port of erts/emulator/beam/erl_process.c:9660-9790 (erts_schedule: `reds = actual_reds =
// calls - esdp->virtual_reds`, `p->reds += actual_reds`, trace_schedule_out,
// schedule_out_process "returns with rq locked", ERTS_PROC_REDUCTIONS_EXECUTED,
// `esdp->current_process = NULL; p->scheduler_data = NULL;` and
// `erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN | ...)`), OTP-29.1.1.
fn sched_out_proc<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    p: &ProcRef<T>,
    held: HeldMainLock,
    calls: u32,
    fcalls: &mut u32,
    rq: &mut run_queue::RqHold<'_, T>,
) {
    let mut cell = p.cell.resume_locked(held);
    let p_flags = {
        let mut c_p = CP::new(p, &mut cell);
        internal_sched_out_proc(&mut c_p, esdp, calls);
        c_p.task().p_flags()
    };
    let (own, inactive) = schedule_out(esdp, p, calls, None, p_flags, fcalls);
    if inactive {
        T::profile_runnable_proc(&mut CP::new(p, &mut cell), esdp, false);
    }
    // The lock covers the enqueue of the slice that just ended up to the dequeue, so a thief
    // (trylock EBUSY) cannot take the process between the two.
    rq.lock();
    if let Some(next) = own {
        rq.locked().push(next);
    }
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

/// One slice of `c_p` on a normal scheduler, its main lock `held` by `erts_schedule`; returns
/// the lock still held and the reductions the slice used (`calls`). Its outcome is in
/// `p->state` for the next `erts_schedule(esdp, p, calls)`.
// Port of erts/emulator/beam/jit/x86/process_main.cpp:200,277 and beam_emu.c:395,496
// (process_main: copy_in_registers after erts_schedule returns, copy_out_registers when the
// slice switches out), OTP-29.1.1.
fn run_process<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    process: &ProcRef<T>,
    held: HeldMainLock,
) -> (HeldMainLock, u32) {
    let budget = esdp.run_queue.config.reductions;
    let mut cell = process.cell.resume_locked(held);
    let mut calls = 0;
    {
        let mut c_p = CP::new(process, &mut cell);
        T::copy_in_registers(&mut c_p, &esdp.registers);
        T::run(&mut c_p, esdp, budget, &mut calls);
        T::copy_out_registers(&mut c_p, &esdp.registers);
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

/// Signal operations a task's native code performs on the normal scheduler it runs on.
trait NativeSend<M: SignalMessage> {
    /// Deliver `msg` from `from` to `to`; a receiver woken on this scheduler's run queue is
    /// enqueued there directly. Gives the message back when the scheduler-local state is
    /// not available.
    fn send(&self, from: arinsal_term::Term, to: Pid, msg: M) -> Result<Result<(), Error>, M>;
    /// [`NativeSend::send`] of a message node the sender allocated.
    #[allow(clippy::type_complexity)] // The node comes back unchanged when it was not sent.
    fn send_node(
        &self,
        to: Pid,
        signal: OwnedSignal<Event<M>>,
    ) -> Result<Result<(), Error>, OwnedSignal<Event<M>>>;
    /// Whether this handle belongs to the scheduler whose shared state sits at `inner`.
    fn belongs_to(&self, inner: usize) -> bool;
    /// Publish a child on this scheduler's own run queue. Gives the child back when the
    /// scheduler-local state is not available.
    #[allow(clippy::type_complexity)] // The child comes back unchanged when it was not queued.
    fn schedule_spawned(
        &self,
        spawned: SpawnedProcess<M>,
    ) -> Result<Result<(), Error>, SpawnedProcess<M>>;
    /// Start a message timer for `target` owned by `owner` on this scheduler's wheel.
    /// Gives the message back when the scheduler-local state is not available.
    fn start_timer(
        &self,
        owner: Pid,
        target: Pid,
        ms: u64,
        msg: M,
        wrapped: bool,
    ) -> Result<Result<TimerRef, Error>, M>;
    /// [`NativeSend::start_timer`] for a target resolved when the timer expires.
    fn start_resolved_timer(
        &self,
        owner: Pid,
        ms: u64,
        resolve: Arc<dyn Fn() -> Option<Pid> + Send + Sync>,
        msg: M,
        wrapped: bool,
    ) -> Result<Result<TimerRef, Error>, M>;
    /// Cancel or read the BIF timer with reference key `key` when this scheduler's wheel owns
    /// it. The outer `None` means another scheduler owns it, or no wheel is reachable here.
    fn access_bif_timer(&self, key: u64, cancel: bool) -> Option<Option<u64>>;
}

/// The handle a normal scheduler thread installs for native code: its own run queue state
/// and the scheduler it belongs to.
struct WorkerSender<T: Task> {
    inner: Arc<Inner<T>>,
}

impl<T: Task> NativeSend<T::Message> for WorkerSender<T> {
    fn belongs_to(&self, inner: usize) -> bool {
        Arc::as_ptr(&self.inner) as usize == inner
    }

    fn send(
        &self,
        from: arinsal_term::Term,
        to: Pid,
        msg: T::Message,
    ) -> Result<Result<(), Error>, T::Message> {
        // Port of erts/emulator/beam/erl_message.c:698 (erts_send_message) and
        // erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message -> erts_schedule_process),
        // OTP-29.1.1: the sender enqueues the woken receiver itself, on the run queue of the
        // scheduler it runs on (`erts_get_scheduler_data()`) when that is the receiver's.
        let mut msg = Some(msg);
        erts_get_scheduler_data::<T, _>(|esdp| {
            let local = esdp.local.as_deref()?;
            let msg = msg.take().expect("taken once");
            self.inner.publish_held_monitor_for(to, Some(local));
            Some(
                self.inner
                    .deliver(from, to, Payload::Message(msg), Some(local))
                    .map_err(Into::into),
            )
        })
        .flatten()
        .ok_or_else(|| msg.take().expect("not taken"))
    }

    // Port of erts/emulator/beam/erl_process.c:12525-12531 (erl_create_process: add2runq on the
    // calling scheduler's run queue, `esdp` from the thread), OTP-29.1.1.
    fn schedule_spawned(
        &self,
        spawned: SpawnedProcess<T::Message>,
    ) -> Result<Result<(), Error>, SpawnedProcess<T::Message>> {
        let mut spawned = Some(spawned);
        erts_get_scheduler_data::<T, _>(|esdp| {
            esdp.local.is_some().then(|| {
                let spawned = spawned.take().expect("taken once");
                erts_schedule_spawned(esdp, spawned)
            })
        })
        .flatten()
        .ok_or_else(|| spawned.take().expect("not taken"))
    }

    fn send_node(
        &self,
        to: Pid,
        signal: OwnedSignal<Event<T::Message>>,
    ) -> Result<Result<(), Error>, OwnedSignal<Event<T::Message>>> {
        let mut signal = Some(signal);
        erts_get_scheduler_data::<T, _>(|esdp| {
            let local = esdp.local.as_deref()?;
            let signal = signal.take().expect("taken once");
            self.inner.publish_held_monitor_for(to, Some(local));
            Some(
                self.inner
                    .deliver_node(to, signal, Some(local))
                    .map_err(Into::into),
            )
        })
        .flatten()
        .ok_or_else(|| signal.take().expect("not taken"))
    }

    fn start_timer(
        &self,
        owner: Pid,
        target: Pid,
        ms: u64,
        msg: T::Message,
        wrapped: bool,
    ) -> Result<Result<TimerRef, Error>, T::Message> {
        // Port of erts/emulator/beam/erl_hl_timer.c (erts_create_bif_timer on the calling
        // scheduler's timer wheel, `esdp` from the thread), OTP-29.1.1.
        let mut msg = Some(msg);
        erts_get_scheduler_data::<T, _>(|esdp| {
            let local = esdp.local.as_deref()?;
            let msg = msg.take().expect("taken once");
            Some(self.inner.start_timer(
                owner,
                ms,
                TimerPayload::Message(target, msg, wrapped),
                Some(local),
            ))
        })
        .flatten()
        .ok_or_else(|| msg.take().expect("not taken"))
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:2237 (access_bif_timer): the reference carries
    // the scheduler id; when it is the calling scheduler, its own btm tree answers.
    fn access_bif_timer(&self, key: u64, cancel: bool) -> Option<Option<u64>> {
        let reference = TimerRef::from_ref_key(key);
        self.inner.try_access_timer_local(reference, cancel)
    }

    fn start_resolved_timer(
        &self,
        owner: Pid,
        ms: u64,
        resolve: Arc<dyn Fn() -> Option<Pid> + Send + Sync>,
        msg: T::Message,
        wrapped: bool,
    ) -> Result<Result<TimerRef, Error>, T::Message> {
        let mut msg = Some(msg);
        erts_get_scheduler_data::<T, _>(|esdp| {
            let local = esdp.local.as_deref()?;
            let msg = msg.take().expect("taken once");
            Some(self.inner.start_resolved_timer(
                owner,
                ms,
                Arc::clone(&resolve),
                msg,
                wrapped,
                Some(local),
            ))
        })
        .flatten()
        .ok_or_else(|| msg.take().expect("not taken"))
    }
}

/// The current normal scheduler thread's [`NativeSend`] handle.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data: the scheduler data of
// the calling scheduler thread, which BIFs called from JIT code reach through `esdp`),
// OTP-29.1.1.
mod native_sender {
    use super::{NativeSend, NativeSlot, SignalMessage};
    use std::any::Any;
    use std::cell::RefCell;
    use std::rc::Rc;

    thread_local! {
        static CURRENT: RefCell<Option<Box<dyn Any>>> = const { RefCell::new(None) };
    }

    pub(super) fn install<M: SignalMessage>(handle: Rc<dyn NativeSend<M>>) {
        let slot = Rc::new(NativeSlot { send: handle });
        CURRENT.with(|current| *current.borrow_mut() = Some(Box::new(slot)));
    }

    pub(super) fn with<M: SignalMessage, R>(
        f: impl FnOnce(&Rc<dyn NativeSend<M>>) -> R,
    ) -> Option<R> {
        CURRENT.with(|current| {
            let current = current.try_borrow().ok()?;
            let slot = current.as_ref()?.downcast_ref::<Rc<NativeSlot<M>>>()?;
            Some(f(&slot.send))
        })
    }
}

/// The scheduler thread's native sender behind one thin pointer, so a handle fits a word of
/// the process struct (erts keeps `scheduler_data` there).
pub struct NativeSlot<M: SignalMessage> {
    send: std::rc::Rc<dyn NativeSend<M>>,
}

/// Publish a child created by a task's native code on the normal scheduler thread it runs on
/// (`RunCtx::schedule_spawned` without the context). Gives the child back when this thread is
/// no normal scheduler.
#[allow(clippy::type_complexity)] // The child comes back unchanged when it was not queued.
pub fn native_schedule_spawned<M: SignalMessage>(
    spawned: SpawnedProcess<M>,
) -> Result<Result<(), Error>, SpawnedProcess<M>> {
    let mut spawned = Some(spawned);
    let queued = native_sender::with::<M, _>(|handle| {
        handle.schedule_spawned(spawned.take().expect("child present"))
    });
    match queued {
        Some(Ok(result)) => Ok(result),
        Some(Err(child)) => Err(child),
        None => Err(spawned.take().expect("child not queued")),
    }
}

/// [`native_send`] of a message node the sender allocated.
#[allow(clippy::type_complexity)] // The node comes back unchanged when it was not sent.
pub fn native_send_node<M: SignalMessage>(
    to: Pid,
    signal: OwnedSignal<Event<M>>,
) -> Result<Result<(), Error>, OwnedSignal<Event<M>>> {
    let mut signal = Some(signal);
    let sent = native_sender::with::<M, _>(|handle| {
        handle.send_node(to, signal.take().expect("message present"))
    });
    match sent {
        Some(Ok(result)) => Ok(result),
        Some(Err(signal)) => Err(signal),
        None => Err(signal.take().expect("message not sent")),
    }
}

/// Send a message from a task's native code through the normal scheduler thread it runs on.
///
/// Returns the message when this thread is no normal scheduler (dirty schedulers, other
/// threads); the caller then sends it through [`Scheduler::send`].
pub fn native_send<M: SignalMessage>(
    from: impl Into<arinsal_term::Term>,
    to: Pid,
    msg: M,
) -> Result<Result<(), Error>, M> {
    let from = from.into();
    let mut msg = Some(msg);
    let sent = native_sender::with::<M, _>(|handle| {
        handle.send(from, to, msg.take().expect("message present"))
    });
    match sent {
        Some(Ok(result)) => Ok(result),
        Some(Err(msg)) => Err(msg),
        None => Err(msg.take().expect("message not sent")),
    }
}

/// Start a message timer from native code on the calling scheduler's timer wheel.
///
/// Gives the message back when this thread is no normal scheduler (dirty schedulers, other
/// threads); the caller then goes through the scheduler context instead.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_create_bif_timer reaches the timer wheel
// through the calling scheduler's `esdp`), OTP-29.1.1.
pub fn native_start_timer<M: SignalMessage>(
    owner: Pid,
    target: Pid,
    ms: u64,
    msg: M,
    wrapped: bool,
) -> Result<Result<TimerRef, Error>, M> {
    let mut msg = Some(msg);
    let started = native_sender::with::<M, _>(|handle| {
        handle.start_timer(
            owner,
            target,
            ms,
            msg.take().expect("message present"),
            wrapped,
        )
    });
    match started {
        Some(Ok(result)) => Ok(result),
        Some(Err(msg)) => Err(msg),
        None => Err(msg.take().expect("message not sent")),
    }
}

/// Cancels or reads the BIF timer with reference key `key` from native code, on the calling
/// scheduler's own wheel. `None` when another scheduler owns the timer or the thread is no
/// normal scheduler; the caller then goes through a request.
pub fn native_access_timer<M: SignalMessage>(key: u64, cancel: bool) -> Option<Option<u64>> {
    native_sender::with::<M, _>(|handle| handle.access_bif_timer(key, cancel)).flatten()
}

/// [`native_start_timer`] for a target resolved when the timer expires.
pub fn native_start_resolved_timer<M: SignalMessage>(
    owner: Pid,
    ms: u64,
    resolve: Arc<dyn Fn() -> Option<Pid> + Send + Sync>,
    msg: M,
    wrapped: bool,
) -> Result<Result<TimerRef, Error>, M> {
    let mut msg = Some(msg);
    let started = native_sender::with::<M, _>(|handle| {
        handle.start_resolved_timer(
            owner,
            ms,
            Arc::clone(&resolve),
            msg.take().expect("message present"),
            wrapped,
        )
    });
    match started {
        Some(Ok(result)) => Ok(result),
        Some(Err(msg)) => Err(msg),
        None => Err(msg.take().expect("message not sent")),
    }
}

/// Set once `erlang:halt/1,2` begins an orderly halt.
static HALTING: AtomicBool = AtomicBool::new(false);

/// Begin an orderly emulator halt: from now on no scheduler, normal or dirty, picks a
/// process to run.
///
/// Port of erts/emulator/beam/erl_process.c:15239 (erts_halt: ERTS_RUNQ_FLG_HALTING on all
/// run queues; "no processes will be scheduled, only ports"), OTP-29.1.1.
pub fn begin_halt() {
    HALTING.store(true, Ordering::Release);
}

fn halting() -> bool {
    HALTING.load(Ordering::Acquire)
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
        notify_alloc_owner_flags(1, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_SET_TMO);
    }
    old
}

/// Result of [`Task::erts_async_ready_clean`] (`ERTS_ASYNC_READY_CLEAN` /
/// `ERTS_ASYNC_READY_DIRTY`, erl_async.h).
///
/// erts also has `ERTS_ASYNC_READY_NEED_THR_PRGR`: its ready queue is a lock-free `ErtsThrQ`
/// whose dequeued elements wait for thread progress before they are freed. The ready queue
/// here takes a lock ([`ThrQueue`]), so a dequeued job is free at once and that state does
/// not arise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsyncReadyClean {
    Clean,
    Dirty,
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

/// Sleep info of the standard aux thread (`ERTS_SCHED_SLEEP_INFO_IX(-1)`, an element of the
/// static `aligned_sched_sleep_info` array in erts), published when the thread starts.
static AUX_THREAD_SSI: Mutex<std::sync::Weak<ErtsSchedulerSleepInfo>> =
    Mutex::new(std::sync::Weak::new());

/// Wake the standard aux thread.
// Port of erts/emulator/beam/erl_process.c (erts_aux_thread_poke), OTP-29.1.1.
pub fn erts_aux_thread_poke() {
    let ssi = AUX_THREAD_SSI
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .upgrade();
    if let Some(ssi) = ssi {
        ssi::erts_sched_poke(&ssi, aux_poll_interrupt);
    }
}

/// A finished async job was put on the ready queue of normal scheduler `no` (one-based):
/// `set_aux_work_flags_wakeup_nob(ERTS_SCHED_SLEEP_INFO_IX(no - 1), ASYNC_READY)`.
///
/// Port of erts/emulator/beam/erl_process.c:1992 (erts_notify_check_async_ready_queue),
/// OTP-29.1.1: the `notify` callback of each async ready queue.
pub fn erts_notify_check_async_ready_queue(no: usize) {
    notify_alloc_owner_flags(no, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY);
}

type OwnerWaker = Box<dyn Fn(u32) + Send + Sync>;

/// Wakers of the normal schedulers that own an allocator instance, by instance number.
static ALLOC_OWNER_WAKERS: Mutex<Vec<(usize, OwnerWaker)>> = Mutex::new(Vec::new());

/// Wakes the scheduler owning allocator instance `instance` to run its allocator owner work.
///
/// Port of `erts_alloc_notify_delayed_dealloc` (erl_alloc.c), OTP-29.1.1: the owner is woken
/// through its aux work (`ERTS_SSI_AUX_WORK_DD`).
fn notify_alloc_owner(instance: usize) {
    notify_alloc_owner_flags(instance, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD);
}

/// `set_aux_work_flags_wakeup_nob(ERTS_SCHED_SLEEP_INFO_IX(instance - 1), flags)` from a thread
/// that has no `esdp`: scheduler `instance` is the owner of allocator instance `instance`.
fn notify_alloc_owner_flags(instance: usize, flags: u32) {
    let wakers = ALLOC_OWNER_WAKERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, wake)) = wakers.iter().find(|(owner, _)| *owner == instance) {
        wake(flags);
    }
}

/// Registers a thread as the waker of the allocator instance it handles delayed frees for, for
/// the life of its thread: normal scheduler `no` for instance `no`, the standard aux thread for
/// instance 0 (`ERTS_SCHED_SLEEP_INFO_IX(ix - 1)` is the aux thread's SSI for `ix == 0`).
struct AllocOwnerWaker(usize);

impl AllocOwnerWaker {
    fn install<T: Task>(inner: &Arc<Inner<T>>, instance: usize) -> Self {
        let weak = Arc::downgrade(inner);
        let wake: OwnerWaker = Box::new(move |flags| {
            if let Some(inner) = weak.upgrade() {
                inner.set_aux_work_flags_wakeup_tid(instance, flags);
            }
        });
        ALLOC_OWNER_WAKERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((instance, wake));
        let _ = arinsal_alloc::set_owner_notifier(notify_alloc_owner);
        let _ = arinsal_alloc::set_aux_work_timeout_fn(erts_set_aux_work_timeout::<T>);
        Self(instance)
    }
}

impl Drop for AllocOwnerWaker {
    fn drop(&mut self) {
        ALLOC_OWNER_WAKERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(instance, _)| *instance != self.0);
    }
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

/// `erts_schedule(esdp, p, calls)` of a normal scheduler: schedules out `p` (the process
/// that ran last, its main lock held, `calls` its reductions), then repeats
/// `check_activities_to_run` (CPU binding, aux work, timers, balance, ports, the dequeue) until
/// a process is selected, and returns it with its main lock held. It never returns without
/// one: on a stopped runtime the scheduler suspends inside it for good.
// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule) and :9853-9866
// (continue_check_activities_to_run: ERTS_RUNQ_FLG_CHK_CPU_BIND -> erts_sched_check_cpu_bind;
// every path without a process to run goes back to check_activities_to_run), OTP-29.1.1.
fn erts_schedule<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    mut p: Option<(ProcPtr<T>, HeldMainLock)>,
    mut calls: u32,
) -> (ProcPtr<T>, HeldMainLock) {
    // erl_process.c:9612 (`int fcalls = 0`): the function_calls total this call's
    // schedule-out read, checked by every pass of this call.
    let mut fcalls = 0;
    loop {
        // Port of erts/emulator/beam/erl_process.c:9666-9668 (erts_schedule: `if
        // (esdp->pending_signal.sig) erts_proc_sig_send_pending(p, esdp)` first, with only the
        // main lock of `p` held), OTP-29.1.1: the send may look the receiver up, which needs
        // this scheduler's local state, not yet borrowed here. A schedule-in that went to
        // sched_out_proc comes back here with what its signal handling left pending.
        if p.is_some() {
            erts_proc_sig_send_pending(esdp);
        }
        if esdp.run_queue.stopped.load(Ordering::Acquire) {
            // A stop never drops a finished slice.
            if let Some((p, held)) = p.take() {
                let id = esdp.worker.expect("a normal scheduler has its number");
                let mut rq = run_queue::RqHold::new(&esdp.run_queue.run_queues[id]);
                sched_out_proc(esdp, &p, held, calls, &mut fcalls, &mut rq);
            }
            stop_suspended_scheduler(esdp);
        }
        // Port of erts/emulator/beam/erl_process.c:9841-9854 (continue_check_activities_to_run:
        // `if (flags & ERTS_RUNQ_FLG_CHK_CPU_BIND) { ERTS_RUNQ_FLGS_UNSET(rq,
        // ERTS_RUNQ_FLG_CHK_CPU_BIND); erts_sched_check_cpu_bind(esdp); }`), OTP-29.1.1: the
        // binding is looked at only when erts_sched_notify_check_cpu_bind or a resume from
        // suspend asked for it, never on every pass.
        erts_sched_chk_cpu_bind_flag(esdp);
        match check_activities_to_run(esdp, p.take(), calls, &mut fcalls) {
            Some(selected) if selected.execute => return (selected.process, selected.held),
            // erl_process.c:10370-10427 (`goto sched_out_proc`): the schedule-in work used the
            // process's reductions or left it dirty work; it is scheduled out without running.
            Some(selected) => {
                calls = selected.calls;
                p = Some((selected.process, selected.held));
            }
            None => calls = 0,
        }
    }
}

/// The process `check_activities_to_run` selected and scheduled in, its main lock held:
/// `execute` false is erts' `goto sched_out_proc` after the schedule-in work, which used
/// `calls` reductions.
struct Selected<T: Task> {
    process: ProcPtr<T>,
    held: HeldMainLock,
    execute: bool,
    calls: u32,
}

/// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)` as the generated
/// `process_main` calls it: `esdp` is NULL (a normal scheduler, found with
/// `erts_get_scheduler_data()`), `p` the process whose slice just ended with its main lock
/// held (NULL in the first call), `calls` its reductions. Returns the next process with its
/// main lock held; never NULL.
// Port of erts/emulator/beam/erl_process.c:9607-9660 (erts_schedule: `is_normal_sched =
// !esdp`, `esdp = p->scheduler_data` or erts_get_scheduler_data(), `ASSERT(esdp->current_process
// == p)`), OTP-29.1.1.
pub fn erts_schedule_c_abi<T: Task>(p: *mut T, calls: i32) -> *mut T {
    sched_data_key::erts_get_scheduler_data::<T, _>(|esdp| {
        let previous = (!p.is_null()).then(|| proc_ref::raw::current_process_held(esdp, p));
        let calls = u32::try_from(calls).expect("erts_schedule: calls >= 0");
        let (next, held) = erts_schedule(esdp, previous, calls);
        let mut cell = next.cell.resume_locked(held);
        let task: *mut T = CP::new(&next, &mut cell).task();
        // `esdp->current_process` keeps the process; its main lock stays held.
        let _ = cell.keep_locked();
        task
    })
    .expect("erts_schedule runs on a normal scheduler thread")
}

/// One pass of `erts_schedule`: the schedule-out of `p` when there is one, then on a normal
/// scheduler the progress point, aux work, timers, balance, ports and the dequeue. `Some` is
/// the process to run; `None` means the pass ran a port, slept, stole nothing, or must be
/// repeated (`goto check_activities_to_run`).
// Port of erts/emulator/beam/erl_process.c:9607-10230 (erts_schedule), OTP-29.1.1.
fn check_activities_to_run<T: Task>(
    esdp: &ErtsSchedulerData<T>,
    p: Option<(ProcPtr<T>, HeldMainLock)>,
    calls: u32,
    fcalls: &mut u32,
) -> Option<Selected<T>> {
    debug_assert!(
        esdp.dirty_no.is_none(),
        "erts_schedule_dirty serves dirty schedulers"
    );
    let inner = &esdp.run_queue;
    let id = esdp.worker.expect("a normal scheduler has its number");
    let local = esdp
        .local
        .as_deref()
        .expect("a normal scheduler has its local state");
    let managed_thread = esdp
        .thr_progress_data
        .as_ref()
        .expect("a normal scheduler is a managed thread");
    let spin_count = esdp.ssi_spin_count;
    let timer_service = esdp
        .timer_wheel
        .as_ref()
        .expect("a normal scheduler has its timer wheel");
    // `rq->mtx` of this scheduler: held from the enqueue of the slice that just ended up to the
    // dequeue, given up where erts calls erts_runq_unlock, released by every return.
    let mut rq = run_queue::RqHold::new(&inner.run_queues[id]);
    // The schedule-out half of the slice that just ran comes first; every `None` below
    // happens after it.
    match p {
        Some((p, held)) => sched_out_proc(esdp, &p, held, calls, fcalls, &mut rq),
        // erts_schedule(NULL, ...) and scheduler_wait both continue with rq locked.
        None => rq.lock(),
    }
    // Port of erts/emulator/beam/erl_process.c:9857-9866 (schedule: the progress point
    // between two scheduled processes), OTP-29.1.1.
    thr_progress::scheduler_progress(managed_thread, &mut rq);
    if thr_progress::later_op_ready(
        esdp.aux_work_data.later_ref(),
        inner.progress.current_value(),
    ) {
        inner
            .set_aux_work_flags_wakeup(id, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP);
    }
    if esdp.aux_work_data.dd_thr_prgr_ready(&inner.progress) {
        inner.set_aux_work_flags_wakeup(id, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR);
    }
    if halting() {
        rq.unlock();
        // The halting scheduler terminates the OS process; the others stay idle.
        inner.balance.rqs[id].set_executing(false);
        let ssi = &*inner.ssi[id];
        ssi::sched_prep_spin_wait(ssi);
        let flgs = scheduler_wait_sleep(inner, id, local, 0, None, false, &mut 0);
        ssi::sched_wait_clear(ssi, flgs);
        return None;
    }
    // The run queue stays locked from here: erts unlocks only around work that can enqueue
    // (erl_process.c:9880-9890 handle_aux_work, :9814 erts_bump_timers), and only when there is any.
    erts_sched_wall_time_change(esdp, true);
    local.set_msacc_state(MsaccState::Other);
    let aux_work = inner.ssi[id].aux_work.load(Ordering::Acquire);
    if aux_work != 0
        || inner.halt_requested.load(Ordering::Acquire)
        || !inner.misc_aux_work[id + 1].is_empty()
    {
        // Port of erts/emulator/beam/erl_process.c:9880-9890 (erts_runq_unlock; handle_aux_work;
        // erts_runq_lock), OTP-29.1.1.
        rq.unlock();
        let halting = inner.halt_requested.load(Ordering::Acquire);
        local.set_msacc_state(MsaccState::Aux);
        inner.handle_aux_work(&esdp.aux_work_data, managed_thread, Some(local), false);
        inner.poll_timers(timer_service, local, halting);
        local.set_msacc_state(MsaccState::Other);
        rq.lock();
    }
    if inner.runq_halting[id].load(Ordering::Acquire) {
        rq.unlock();
        if inner.execute_port(local) {
            return None;
        }
        let observed = inner.work_epochs[id].load(Ordering::SeqCst);
        inner.balance.empty_runq(id);
        let ssi = &*inner.ssi[id];
        ssi::sched_prep_spin_wait(ssi);
        local.set_msacc_state(MsaccState::Aux);
        inner.poll_timers(timer_service, local, true);
        inner.handle_aux_work(&esdp.aux_work_data, managed_thread, Some(local), true);
        local.set_msacc_state(MsaccState::Other);
        if !inner.run_queues[id].ports_is_empty()
            || inner.run_queues[id].misc_ops_pending()
            || !inner.misc_aux_work[id + 1].is_empty()
            || inner.ssi[id].aux_work.load(Ordering::Acquire) != 0
            || inner.work_epochs[id].load(Ordering::SeqCst) != observed
            // The sleeping flag is published: look at the thread progress value again
            // (scheduler_wait re-reads its aux work after ERTS_SSI_FLG_SLEEPING is set).
            || thr_progress::later_op_ready(
                esdp.aux_work_data.later_ref(),
                inner.progress.current_value(),
            )
            || esdp.aux_work_data.dd_thr_prgr_ready(&inner.progress)
        {
            ssi::sched_wait_clear(ssi, ssi.flags.load(Ordering::Acquire));
            return None;
        }
        let deadline = with_scheduler_timer_service(timer_service, |service| {
            service.wheel.has_timers().then(|| {
                let next = service
                    .wheel
                    .check_next_timeout_time(|| inner.clock.now_ms());
                Instant::now() + Duration::from_nanos(inner.clock.ns_until_pos(next))
            })
        });
        erts_sched_wall_time_change(esdp, false);
        inner.balance.rqs[id].set_executing(false);
        let flgs = scheduler_wait_sleep(inner, id, local, 0, deadline, false, &mut 0);
        ssi::sched_wait_clear(ssi, flgs);
        inner.balance.rqs[id].set_executing(true);
        return None;
    }
    // Port of erts/emulator/beam/erl_process.c:9841-9848 (check_activities_to_run:
    // ERTS_RUNQ_FLG_SUSPENDED or ERTS_RUNQ_FLG_MSB_EXEC → unset EXEC, suspend_scheduler, set
    // EXEC), OTP-29.1.1. Under blocked multi-scheduling scheduler 1 passes here on every pass;
    // msb_scheduler_type_switch keeps it running unless dirty work takes over.
    if inner.balance.rqs[id].flags.load(Ordering::Acquire)
        & (balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC)
        != 0
    {
        inner.balance.rqs[id].set_executing(false);
        suspend_scheduler(esdp, local, managed_thread, timer_service, &mut rq);
        inner.balance.rqs[id].set_executing(true);
        // A stopped runtime suspends this scheduler for good at the top of erts_schedule;
        // otherwise erts continues check_activities_to_run with the run queue locked, so a
        // scheduler 1 that dirty work handed back to executes before it can switch again.
        if inner.stopped.load(Ordering::Acquire) {
            return None;
        }
    }
    // Port of erts/emulator/beam/erl_process.c:9803 (check_time_reds) and
    // erl_time_sup.c (erts_get_monotonic_time resets check_time_reds), OTP-29.1.1: a
    // busy scheduler reads the clock once per ERTS_CHECK_TIME_REDS reductions.
    let check_time = local.check_time_reds.get() >= inner.config.reductions;
    // erts_bump_timers runs with the run queue unlocked, and only once a timer is due.
    inner.poll_timers_with(timer_service, local, check_time, &mut || rq.unlock());
    rq.lock();
    if check_time {
        local.check_time_reds.set(0);
    }
    // Port of erts/emulator/beam/erl_process.c:9812-9822 (check_activities_to_run:
    // check_balance and immigrate), OTP-29.1.1.
    rq.lock();
    // Port of erts/emulator/beam/erl_process.c:9805 (check_balance unlocks the run queue
    // while it computes), OTP-29.1.1.
    if inner.balance.rqs[id]
        .check_balance_reds
        .load(Ordering::Relaxed)
        <= 0
    {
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
    // Port of erts/emulator/beam/erl_process.c:9915 (`runq_got_work_to_execute_flags(flags)`
    // read before the sys-schedule, misc-op, port and process steps), OTP-29.1.1: a run queue
    // that had work but yields no process goes back to check_activities_to_run
    // (erl_process.c:10014-10018), never to scheduler_wait.
    let had_work = inner.balance.rqs[id].has_runnable_work();
    // Port of erts/emulator/beam/erl_process.c:9947-9949 (`is_normal_sched && fcalls > (2 *
    // context_reds) && prepare_for_sys_schedule(esdp)`), OTP-29.1.1.
    if *fcalls > 2 * CONTEXT_REDS_SYS
        && let Some(set) = prepare_for_sys_schedule()
    {
        // Port of erts/emulator/beam/erl_process.c:9953-9971 (erts_runq_unlock around
        // erts_check_io), OTP-29.1.1.
        rq.unlock();
        local.set_msacc_state(MsaccState::CheckIo);
        set.poll.poll(Some(Duration::ZERO));
        local.set_msacc_state(MsaccState::Other);
        *fcalls = 0;
        clear_sys_scheduling();
        rq.lock();
    }
    if inner.run_queues[id].misc_ops_pending() {
        let ops = rq.locked().detach_misc_ops(run_queue::MISC_OPS_PER_PASS);
        if ops.is_some() {
            rq.unlock();
            run_queue::raw::execute_misc_ops(ops);
            rq.lock();
        }
    }
    // Hold the run-queue lock across the wakeup check. A scheduler woken here
    // must not steal the process this scheduler is about to run.
    // Port of erts/emulator/beam/erl_process.c:4631 (trylock EBUSY), OTP-29.1.1.
    // Port of erts/emulator/beam/erl_process.c:9976 (wakeup_other check), OTP-29.1.1.
    wakeup_other_check(inner, local);
    // Port execution releases the run queue, so another scheduler can steal a
    // port while this one is inside erts_port_task_execute. Without a queued port
    // the run queue stays held up to the dequeue below.
    let port_queued = inner.balance.rqs[id].len(balance::PORT_PRIO_LEVEL) > 0;
    if port_queued {
        rq.unlock();
    }
    // Port of erts/emulator/beam/erl_process.c:9977-9986 (find a new port to run),
    // OTP-29.1.1.
    let ran_port = port_queued && {
        if !local.profile_active.get() {
            let count = inner.active_schedulers.fetch_add(1, Ordering::Relaxed) + 1;
            local.profile_active.set(true);
            profile_scheduler_transition::<T>(id, true, count);
        }
        inner.execute_port(local)
    };
    // Dequeue holds the run queue again so a concurrent steal cannot take the
    // process this scheduler is about to run.
    rq.lock();
    // Port of erts/emulator/beam/erl_process.c:9988-10020 (pick_next_process), OTP-29.1.1: one
    // list per priority; bound processes sit in it like any other.
    // Port of erts/emulator/beam/erl_process.c:10046-10170 (execute_process: a stale entry
    // is dropped and `goto pick_next_process` with rq still locked), OTP-29.1.1.
    let mut item = loop {
        match rq.locked().pop_next() {
            Some(mut found) => {
                if execute_process(&mut found, None) {
                    break Some(found);
                }
            }
            None => break None,
        }
    };
    if item.is_none() {
        // Port of erts/emulator/beam/erl_process.c:4646 (try_steal_task:
        // empty_runq_get_old_flags), OTP-29.1.1.
        inner.balance.empty_runq(id);
    }
    if item.is_none() {
        // Port of erts/emulator/beam/erl_process.c:4640 (try_steal_task: erts_runq_unlock(rq)),
        // OTP-29.1.1.
        rq.unlock();
    }
    if item.is_none() {
        // Port of erts/emulator/beam/erl_process.c:9922 (erts_schedule: try_steal_task on an
        // empty run queue before scheduler_wait), OTP-29.1.1.
        // A stolen entry goes through execute_process like a local one; a stale one sends
        // erts back to check_activities_to_run, which the caller's next pass does.
        match inner.try_steal_task(local) {
            Some(Stolen::Process(mut found)) => {
                if !execute_process(&mut found, None) {
                    return None;
                }
                item = Some(found);
            }
            Some(Stolen::Port) => return None,
            None => {}
        }
    }
    if item.is_none() {
        item = inner.run_queues[id]
            .pop_next()
            .and_then(|mut found| execute_process(&mut found, None).then_some(found));
    }
    if let Some(item) = item {
        // The chosen process is off the run queue. Release the lock for the slice so another
        // scheduler can steal work that is still queued (erts_runq_unlock after
        // execute_process).
        rq.unlock();
        let process = item.process;
        // Port of erts/emulator/beam/erl_process.c:10170-10180 and :10208-10224 (erts_schedule:
        // `rq->procs.context_switches++`, `esdp->current_process = p`, the sched_stat
        // record), OTP-29.1.1.
        record_sched_stat(&process, id);
        process.set_scheduler_worker(id);
        owner_add(&inner.worker_stats[local.worker_id].context_switches, 1);
        if !local.profile_active.get() {
            let count = inner.active_schedulers.fetch_add(1, Ordering::Relaxed) + 1;
            local.profile_active.set(true);
            profile_scheduler_transition::<T>(id, true, count);
        }
        local.last_process.set(Some(process.pid()));
        *esdp.current_process.borrow_mut() = Some(process);
        let mut calls = 0;
        let (held, execute) = schedule_in(esdp, &process, &mut calls);
        return Some(Selected {
            process,
            held,
            execute,
            calls,
        });
    }
    if ran_port || had_work {
        // erl_process.c:10014-10018 and :10047 (no process to run after a port, or in a run
        // queue that had work: check activities again).
        return None;
    }
    // Port of erts/emulator/beam/erl_process.c:9889 and :9915-9930 (the suspend check after
    // try_steal_task: suspended, or blocked multi-scheduling with dirty work and no halt;
    // non_empty_runq, then "Go suspend..."), OTP-29.1.1.
    let flags = inner.balance.rqs[id].flags.load(Ordering::Acquire);
    if flags & balance::FLG_SUSPENDED != 0
        || (flags & balance::FLG_MSB_EXEC != 0
            && !inner.runq_halting[id].load(Ordering::Acquire)
            && inner.have_dirty_work())
    {
        inner.balance.non_empty_runq(id);
        return None;
    }
    // Port of erts/emulator/beam/erl_process.c:3452 (scheduler_wait: sched_prep_spin_wait
    // with the run queue still locked, sched_waiting, then erts_runq_unlock), OTP-29.1.1.
    // An enqueue that misses SLEEPING|WAITING advanced this run queue's epoch before it
    // looked, so the look below sees it; one that sees the flags calls ssi_wake.
    let observed = inner.work_epochs[id].load(Ordering::SeqCst);
    let ssi = &*inner.ssi[id];
    if ssi::sched_prep_spin_wait(ssi) & ssi::ERTS_SSI_FLG_SUSPENDED != 0 {
        // Go suspend instead (stop_suspended_scheduler at the top of erts_schedule).
        rq.unlock();
        return None;
    }
    rq.unlock();
    local.wakeup_other.set(0);
    local.wakeup_other_reds.set(0);
    // Port of erts/emulator/beam/erl_process.c:3452-3615 (scheduler_wait: `while (1)` until
    // ERTS_SSI_FLG_WAITING is cleared), OTP-29.1.1. Only `ssi_wake` (wake_scheduler: work for
    // this run queue, or wakeup_other) clears WAITING and sends the scheduler back to
    // erts_schedule and try_steal_task. An `erts_sched_poke` (aux work, thread progress) or a
    // timeout clears only the sleep flags: the scheduler handles its aux work and timers here,
    // re-publishes SLEEPING with sched_prep_cont_spin_wait and waits again.
    let mut spincount = spin_count;
    let mut sleeping = false;
    let flgs = loop {
        local.set_msacc_state(MsaccState::Aux);
        if sleeping {
            erts_sched_wall_time_change(esdp, true);
        }
        // erl_process.c:3533-3541 and :3612-3613 (erts_bump_timers once the timeout time is
        // reached).
        inner.poll_timers(timer_service, local, true);
        // Port of erl_process.c:3504-3515 (scheduler_wait: handle_aux_work with waiting=1).
        if ssi.aux_work.load(Ordering::Acquire) != 0 || !inner.misc_aux_work[id + 1].is_empty() {
            inner.handle_aux_work(&esdp.aux_work_data, managed_thread, Some(local), true);
            // erl_process.c:3511-3513 (`if (aux_work && erts_thr_progress_update(tpd))
            // erts_thr_progress_leader_update(tpd)`): aux work left waits for thread progress,
            // which this scheduler, still active, has to make.
            if ssi.aux_work.load(Ordering::Acquire) != 0 {
                thr_progress::scheduler_progress(managed_thread, &mut rq);
            }
        }
        local.set_msacc_state(MsaccState::Other);
        if inner.run_queues[id].has_runnable_work()
            || inner.work_epochs[id].load(Ordering::SeqCst) != observed
            // The sleeping flag is published: look at the thread progress value again
            // (scheduler_wait re-reads its aux work after ERTS_SSI_FLG_SLEEPING is set).
            || thr_progress::later_op_ready(
                esdp.aux_work_data.later_ref(),
                inner.progress.current_value(),
            )
            || esdp.aux_work_data.dd_thr_prgr_ready(&inner.progress)
        {
            break ssi.flags.load(Ordering::Acquire);
        }
        let flgs = if ssi.aux_work.load(Ordering::Acquire) != 0
            || !inner.misc_aux_work[id + 1].is_empty()
        {
            // erl_process.c:3517-3530: aux work is left, read the flags and go round again.
            ssi.flags.load(Ordering::Acquire)
        } else {
            if !sleeping {
                sleeping = true;
                if local.profile_active.get() {
                    let count = inner.active_schedulers.fetch_sub(1, Ordering::Relaxed) - 1;
                    local.profile_active.set(false);
                    profile_scheduler_transition::<T>(id, false, count);
                }
                inner.waiting_schedulers.fetch_add(1, Ordering::Relaxed);
                inner.balance.set_waiting(id, true);
                // Port of erts/emulator/beam/erl_process.c:9938-9941 (clear EXEC before
                // scheduler_wait, restore it after return), OTP-29.1.1.
                inner.balance.rqs[id].set_executing(false);
            }
            erts_sched_wall_time_change(esdp, false);
            // Port of erts/emulator/beam/erl_process.c:3404 (scheduler_wait: sleep until the
            // next timeout, erts_check_next_timeout_time), OTP-29.1.1.
            let deadline = with_scheduler_timer_service(timer_service, |service| {
                service.wheel.has_timers().then(|| {
                    let next = service
                        .wheel
                        .check_next_timeout_time(|| inner.clock.now_ms());
                    Instant::now() + Duration::from_nanos(inner.clock.ns_until_pos(next))
                })
            });
            scheduler_wait_sleep(inner, id, local, spincount, deadline, true, fcalls)
        };
        // erl_process.c:3592-3605.
        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break flgs;
        }
        let flgs = ssi::sched_prep_cont_spin_wait(ssi);
        spincount = esdp.ssi_aux_work_spin_count;
        if flgs & ssi::ERTS_SSI_FLG_WAITING == 0 {
            break flgs;
        }
    };
    ssi::sched_wait_clear(ssi, flgs);
    if sleeping {
        inner.balance.rqs[id].set_executing(true);
        inner.waiting_schedulers.fetch_sub(1, Ordering::Relaxed);
        inner.balance.set_waiting(id, false);
    }
    // Port of erts/emulator/beam/erl_process.c:9943 (erts_schedule: non_empty_runq right after
    // scheduler_wait returns), OTP-29.1.1.
    inner.balance.non_empty_runq(id);
    None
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
    timer_service: &UnsafeCell<TimerService<T::Message>>,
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
    // evacuate_run_queue takes the run-queue lock itself here.
    rq.unlock();
    if id != 0 {
        inner.evacuate_offline_local(local);
    }
    // Port of erts/emulator/beam/erl_process.c:7860 (suspend_scheduler:
    // erts_sched_check_cpu_bind_prep_suspend after evacuate_run_queue), OTP-29.1.1.
    #[cfg(target_os = "linux")]
    erts_sched_check_cpu_bind(esdp, true);
    // Port of erts/emulator/beam/erl_process.c:3490 (profile_scheduler am_inactive).
    if local.profile_active.get() {
        let count = inner.active_schedulers.fetch_sub(1, Ordering::Relaxed) - 1;
        local.profile_active.set(false);
        profile_scheduler_transition::<T>(id, false, count);
    }
    erts_sched_wall_time_change(esdp, false);
    inner.balance.empty_runq(id);
    // schdlr_sspnd_dec_nscheds(&schdlr_sspnd.active) and the online accounting.
    inner.normal_scheduler_transition(local, id, false);
    let mut flgs = ssi::sched_prep_spin_suspended(ssi, ERTS_SSI_FLG_SUSPENDED);
    while flgs & ERTS_SSI_FLG_SUSPENDED != 0 {
        let aux_work =
            ssi.aux_work.load(Ordering::Acquire) != 0 || !inner.misc_aux_work[id + 1].is_empty();
        let evacuate = id != 0 && inner.run_queues[id].has_runnable_work();
        if aux_work {
            local.set_msacc_state(MsaccState::Aux);
            inner.handle_aux_work(&esdp.aux_work_data, managed_thread, Some(local), true);
            local.set_msacc_state(MsaccState::Other);
            // Port of erts/emulator/beam/erl_process.c:8016-8017 (suspend_scheduler: `if
            // (aux_work && erts_thr_progress_update(tpd)) erts_thr_progress_leader_update(tpd)`),
            // OTP-29.1.1: aux work left waits for thread progress, which this scheduler, active
            // while it handles aux work, has to confirm; otherwise no later op ever runs.
            if ssi.aux_work.load(Ordering::Acquire) != 0 {
                thr_progress::scheduler_progress(managed_thread, rq);
            }
        }
        if evacuate {
            inner.evacuate_offline_local(local);
        }
        let aux_work =
            ssi.aux_work.load(Ordering::Acquire) != 0 || !inner.misc_aux_work[id + 1].is_empty();
        if !aux_work {
            // erts_check_next_timeout_time: sleep until the next timer of this scheduler.
            let timeout_time = with_scheduler_timer_service(timer_service, |service| {
                service.wheel.has_timers().then(|| {
                    let next = service
                        .wheel
                        .check_next_timeout_time(|| inner.clock.now_ms());
                    Instant::now() + Duration::from_nanos(inner.clock.ns_until_pos(next))
                })
            });
            thr_progress::scheduler_prepare_wait();
            local.set_msacc_state(MsaccState::Sleep);
            ssi::suspend_scheduler_sleep(ssi, timeout_time);
            local.set_msacc_state(MsaccState::Other);
            thr_progress::scheduler_finalize_wait();
        }
        // erts_bump_timers once the timeout time is reached.
        inner.poll_timers(timer_service, local, true);
        // A stopped runtime suspends this scheduler for good at the top of erts_schedule.
        if inner.stopped.load(Ordering::Acquire) {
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
    rq.lock();
    // Port of erts/emulator/beam/erl_process.c:8118 (suspend_scheduler:
    // erts_sched_check_cpu_bind_post_suspend with the run queue locked), OTP-29.1.1.
    erts_sched_check_cpu_bind_post_suspend(esdp);
}

/// The spin and the sleep of a normal scheduler that published SLEEPING|WAITING
/// (`sched_prep_spin_wait`), until it is woken or `deadline` passes. Returns the flags it
/// ended with; the caller clears them.
// Port of erts/emulator/beam/erl_process.c:3540-3640 (scheduler_wait: prepare_for_sys_schedule
// -> sched_spin_wait(ssi, 0), sched_set_sleeptype(POLL_SLEEPING), erts_check_io; otherwise
// erts_thr_progress_prepare_wait, sched_spin_wait(ssi, spincount),
// sched_set_sleeptype(TSE_SLEEPING), erts_tse_twait, erts_thr_progress_finalize_wait),
// OTP-29.1.1.
fn scheduler_wait_sleep<T: Task>(
    inner: &Inner<T>,
    id: usize,
    local: &Local<T>,
    spincount: u32,
    deadline: Option<Instant>,
    allow_poll: bool,
    fcalls: &mut u32,
) -> u32 {
    let ssi = &*inner.ssi[id];
    let mut flgs;
    if let Some(set) = allow_poll.then(prepare_for_sys_schedule).flatten() {
        // "We sleep in check_io, only for normal schedulers".
        flgs = ssi::sched_spin_wait(ssi, 0);
        if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
            flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING, || {});
            if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                // erts_check_io: erts_thr_progress_active(0), and erl_poll.c check_fd_events
                // brackets the blocking poll with erts_thr_progress_prepare_wait /
                // finalize_wait, so a scheduler asleep in the pollset does not hold thread
                // progress back (erl_check_io.c:1951-1965, erl_poll.c:1955).
                thr_progress::scheduler_prepare_wait();
                local.set_msacc_state(MsaccState::Sleep);
                set.poll.poll(
                    deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())),
                );
                local.set_msacc_state(MsaccState::Other);
                thr_progress::scheduler_finalize_wait();
            }
        }
        // erl_process.c:3571-3572 (`*fcalls = 0; clear_sys_scheduling()`).
        *fcalls = 0;
        clear_sys_scheduling();
    } else {
        thr_progress::scheduler_prepare_wait();
        flgs = ssi::sched_spin_wait(ssi, spincount);
        if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
            flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING, || {});
            if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                // The sleep state wraps only the blocking wait; the spin counts as `other`.
                local.set_msacc_state(MsaccState::Sleep);
                match deadline {
                    Some(deadline) => ssi::tse_twait_until(ssi, deadline),
                    None => ssi.event.wait(),
                }
                local.set_msacc_state(MsaccState::Other);
            }
        }
        thr_progress::scheduler_finalize_wait();
    }
    flgs
}

/// Start function of a normal scheduler thread: builds its `esdp`, runs [`process_main`],
/// then leaves thread progress.
// Port of erts/emulator/beam/erl_process.c:8840 (sched_thread_func) and :5994
// (init_scheduler_data), OTP-29.1.1.
fn worker_loop<T: Task>(inner: Arc<Inner<T>>, id: usize, local: Local<T>) {
    // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_scheduler), OTP-29.1.1:
    // scheduler `no` owns allocator instance `no`. A refused registration leaves the thread on
    // instance 0, which is correct for a second runtime in the same process.
    let _owner_waker =
        match arinsal_alloc::register_thread(arinsal_alloc::ThreadKind::Scheduler(id + 1)) {
            Ok(instance) if instance == id + 1 => Some(AllocOwnerWaker::install(&inner, instance)),
            _ => None,
        };
    arinsal_term::set_reader_group(id);
    // Port of erts/emulator/beam/erl_process.c:8861 (sched_thread_func registers the
    // scheduler as a managed thread), OTP-29.1.1.
    // Port of erts/emulator/beam/erl_process.c:8750 (sched_thread_func sets
    // ERTS_RUNQ_FLG_EXEC before entering the scheduler loop), OTP-29.1.1.
    inner.balance.rqs[id].set_executing(true);
    erts_msacc_init_thread("scheduler", id + 1, true);
    let aux_work_data = ErtsAuxWorkData::new(id + 1);
    let managed_thread = thr_progress::register_managed_thread(&inner.progress, id);
    // Port of erts/emulator/beam/erl_process.c (sched_thread_func: erts_sched_init_time_sup
    // creates the timer wheel and the timer service on the scheduler thread), OTP-29.1.1.
    let timer_wheel = UnsafeCell::new(TimerService {
        wheel: Wheel::new(
            inner.clock.now_ms(),
            erts_schedule_thr_prgr_later_cleanup_op_current::<T>,
        )
        .for_worker(id),
        canceled: Arc::clone(&inner.canceled_timers[id]),
    });
    let local_cell = Rc::new(local);
    native_sender::install(Rc::new(WorkerSender {
        inner: Arc::clone(&inner),
    }) as Rc<dyn NativeSend<T::Message>>);
    let ssi_spin_count = scheduler_spin_count(&inner.config.busy_wait_thresholds, 0, "medium");
    let ssi_aux_work_spin_count =
        scheduler_aux_work_spin_count(&inner.config.busy_wait_thresholds, 0, "medium");
    let esdp = ErtsSchedulerData {
        worker: Some(id),
        sched_type: SchedulerType::Normal,
        pending_signal: PendingSlot::default(),
        ref_unique: unique::SchedRefUnique::new_normal(id as u32 + 1),
        match_pseudo_process: MatchPseudoProcess::default(),
        worker_count: inner.config.workers,
        virtual_reds: Cell::new(0),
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
    // Read the start affinity before this scheduler binds itself (erts_cpu_info_update).
    #[cfg(target_os = "linux")]
    CPUINFO_AFFINITY.get_or_init(|| rustix::thread::sched_getaffinity(None).ok());
    // erts seeds the scheduler-local random state from the `esdp` address.
    arinsal_term::initialize_scheduler_random(std::ptr::from_ref(&esdp).cast());
    let _sched_data_key = sched_data_key::SchedDataKey::set(&esdp);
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

/// `cpuinfo->affinity`: the CPU set the runtime was started with, read before any scheduler
/// binds itself; unbinding a scheduler restores it.
// Port of erts/emulator/beam/erl_cpu_topology.c (`static erts_cpu_info_t *cpuinfo`,
// erts_cpu_info_update), OTP-29.1.1.
#[cfg(target_os = "linux")]
static CPUINFO_AFFINITY: OnceLock<Option<rustix::thread::CpuSet>> = OnceLock::new();

/// `cpuinfo_rwmtx`: scheduler binding and topology changes take the write lock; fork
/// preparation takes the read lock.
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

/// The standard auxiliary thread handles work tid 0 from its own SSI and thread-progress
/// registration, as `aux_thread` does in erts.
// Port of erts/emulator/beam/erl_process.c:3177 (aux_thread), OTP-29.1.1.
fn aux_thread_loop<T: Task>(inner: Arc<Inner<T>>) -> ! {
    // Port of erl_process.c:3180,3207 (aux_thread: id = ix==0 ? 1 : …).
    erts_msacc_init_thread("aux", 1, true);
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_register_delayed_dealloc_handler_thread
    // with ix 0, called from aux_thread): the aux thread handles the delayed frees of instance 0.
    let _owner_waker = AllocOwnerWaker::install(&inner, 0);
    let ssi = &*inner.aux_ssi;
    *AUX_THREAD_SSI.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&inner.aux_ssi);
    let aux_work_data = ErtsAuxWorkData::new(0);
    let managed = thr_progress::register_managed_thread(&inner.progress, inner.config.workers);

    // Port of erl_process.c:3232 (aux_thread: sched_prep_spin_wait before the loop and at
    // the end of each turn).
    ssi::sched_prep_spin_wait(ssi);
    loop {
        if thr_progress::later_op_ready(aux_work_data.later_ref(), inner.progress.current_value()) {
            inner.set_aux_work_flags_wakeup_tid(
                0,
                ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP,
            );
        }
        // The delayed frees of instance 0 wait for the thread progress value
        // `handle_delayed_dealloc` asked for (erl_process.c, ERTS_SSI_AUX_WORK_DD_THR_PRGR); the
        // flag is raised again once it is reached, as a normal scheduler does between processes.
        if aux_work_data.dd_thr_prgr_ready(&inner.progress) {
            inner.set_aux_work_flags_wakeup_tid(
                0,
                ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR,
            );
        }
        // Port of erl_process.c:3239 (aux_thread: handle_aux_work when ssi->aux_work is
        // set, including ERTS_SSI_AUX_WORK_MISC re-armed by misc_aux_work_clean DIRTY).
        if inner.aux_ssi.aux_work.load(Ordering::Acquire) != 0 || !inner.misc_aux_work[0].is_empty()
        {
            crate::msacc::erts_msacc_set_state(MsaccState::Aux);
            inner.handle_aux_work(&aux_work_data, &managed, None, true);
            crate::msacc::erts_msacc_set_state(MsaccState::Other);
            if inner.aux_ssi.aux_work.load(Ordering::Acquire) != 0 {
                thr_progress::scheduler_progress(&managed, &mut ());
            }
        }
        if inner.stopped.load(Ordering::Acquire) {
            stop_suspended_aux_thread(&inner);
        }
        if inner.aux_ssi.aux_work.load(Ordering::Acquire) != 0 || !inner.misc_aux_work[0].is_empty()
        {
            continue;
        }
        // Port of erl_process.c:3251 (aux_thread: `ix == 0 && ERTS_BREAK_REQUESTED`).
        if erts_break_requested() {
            T::erts_do_break_handling();
        }

        // Port of erl_process.c:3277-3297 (aux_thread: erts_thr_progress_prepare_wait,
        // sched_spin_wait(ssi, 0), sched_set_sleeptype(TSE_SLEEPING), erts_tse_wait,
        // erts_thr_progress_finalize_wait).
        thr_progress::scheduler_prepare_wait();
        let mut flgs = ssi::sched_spin_wait(ssi, 0);
        if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
            match AUX_POLL.get() {
                // Port of erl_process.c:3262-3275 (aux_thread, ERTS_POLL_USE_FALLBACK, ix == 0):
                // sleep in erts_check_io on the fallback pollset.
                Some(poll) => {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING, || {});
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

fn stop_suspended_aux_thread<T: Task>(inner: &Inner<T>) -> ! {
    thr_progress::scheduler_prepare_wait();
    let (count, all_suspended) = &inner.stop_suspended;
    *count.lock().unwrap_or_else(|error| error.into_inner()) += 1;
    all_suspended.notify_all();
    loop {
        inner.aux_ssi.event.wait();
    }
}

/// What the receiver's BTM lock (`ERTS_PROC_LOCK_BTM`) protects: `p->bif_timers`, the BIF
/// timers aimed at the process (timer id to the scheduler whose wheel holds it), inserted when
/// the timer is created, removed when it fires or is canceled and walked on exit
/// (erts_cancel_bif_timers); and `p->paused_bif_timers`, set while a suspend holds them, with the
/// timers taken off the wheels and the time each had left.
struct ProcBtm<M: SignalMessage> {
    tree: BifTimerTree<M>,
    paused: Option<PausedBifTimers<M>>,
}

/// Port of erts/emulator/beam/erl_process.h (`ErtsPausedBifTimers`), OTP-29.1.1.
struct PausedBifTimers<M> {
    count: u32,
    list: Vec<(u64, TimerPayload<M>)>,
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
        pending_signal: PendingSlot::default(),
        ref_unique: unique::SchedRefUnique::new_dirty(thr_id),
        match_pseudo_process: MatchPseudoProcess::default(),
        worker_count: inner.config.workers,
        virtual_reds: Cell::new(0),
        sched_wall_time: SchedulerWallTimeData::Dirty(wall_time),
        timer_wheel: None,
        local: None,
        thr_progress_data: None,
        aux_work_data: ErtsAuxWorkData::new(thr_id as usize),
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
    arinsal_term::initialize_scheduler_random(std::ptr::from_ref(&esdp).cast());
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
    let mut reds_used = 0;
    let (kind, index) = esdp.dirty_no.expect("a dirty scheduler has its pool");
    loop {
        let item = erts_schedule_dirty(esdp, kind, index, c_p.take(), reds_used);
        reds_used = run_slice(esdp, &item);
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
    calls: u32,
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
        let _ = schedule_out(esdp, &process, calls, Some(kind), 0, &mut 0);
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
        if inner.stopped.load(Ordering::Acquire) || inner.halt_requested.load(Ordering::Acquire) {
            return;
        }
        let flgs = ssi::sched_prep_spin_suspended(ssi, ERTS_SSI_FLG_SUSPENDED);
        if flgs & ERTS_SSI_FLG_SUSPENDED == 0 {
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
