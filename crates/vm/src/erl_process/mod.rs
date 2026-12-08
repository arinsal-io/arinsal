//! Process scheduling and ordered signal delivery.
// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.
//!
//! Written over the one VM process struct (`struct process`), as erl_process.c is over
//! `Process *`; the scheduler data, run queues and timers link `Process *` directly.
//! Process-table lookups index `erts_proc`. Thread progress protects the published
//! process, and its tagged identifier distinguishes incarnations of the same slot.
//! The listing lock orders inserts, deletes, and scans. Producers publish both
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
mod aux_work_raw;
pub(crate) mod balance;
mod debug_wait_raw;
pub mod erl_process_psd;
pub mod erl_time_sup;
mod erl_trace;
mod msacc_request_raw;
use erl_trace::TraceMessageQueues;
pub use erl_trace::{
    ErtsTracee, ErtsTracerRef, F_SENSITIVE, F_TRACE_RECEIVE, F_TRACE_SOL, F_TRACE_SOL1, TraceInfo,
    TracerRefSnapshot,
};
pub(crate) mod mailbox;
pub use arinsal_term::monitor_link;
pub(crate) mod proc_ref;
pub(crate) mod process_lock;
pub(crate) mod ptab_slot;
pub use process_lock::{
    ERTS_P2P_FLG_ALLOW_OTHER_X, ERTS_P2P_FLG_TRY_LOCK, ERTS_PROC_LOCK_BTM, ERTS_PROC_LOCK_MAIN,
    ERTS_PROC_LOCK_MSGQ, ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCK_TRACE, ERTS_PROC_LOCKS_ALL,
    ErtsProcLocks, Pid2ProcError,
};
pub(crate) use process_lock::{erts_pid2proc, erts_pid2proc_opt};
pub(crate) mod proc_list;
pub mod raw;
pub(crate) mod run_queue;
pub(crate) mod sched_data_key;
pub(crate) mod sig_queue;
use arinsal_drv::thr_queue;
pub(crate) use arinsal_thr_progress as thr_progress;
pub use sig_queue::group_leader::{GroupLeaderRequest, GroupLeaderSender, erts_sig_group_leader};
pub use thr_queue::{CleanState, ThrQueue};
pub(crate) mod timer;
use crate::drv::check_io::{
    erts_check_io, erts_io_clear_nif_select_handles, erts_sched_poll_enabled,
};
use crate::drv::port_task::erts_port_task_outstanding_io_tasks;
pub(crate) use arinsal_drv::misc_aux_work;
pub use arinsal_drv::misc_aux_work::{
    ErtsMiscAuxWorkFunction, erts_schedule_misc_aux_work, erts_schedule_multi_misc_aux_work,
    schedule_owned,
};
use arinsal_erts_process::erl_poll::{
    ERTS_POLL_INF_TIMEOUT, ERTS_POLL_NO_TIMEOUT, erts_create_pollset_thread,
};
pub use arinsal_erts_process::twheel;
use arinsal_erts_process::{CONTEXT_REDS_SYS, DebugWaitCompleted, aux_work_tmo, erts_time2reds};
pub(crate) use arinsal_erts_process::{ErtsAuxWorkData, msacc, ssi};
pub use arinsal_erts_process::{MSACC_STATE_COUNT, MsaccState, sys_time, unique};

pub use crate::drv::{AsyncReadyClean, erts_msacc_init_thread, sched_stat};
pub use arinsal_term::NativeAbi;
pub use arinsal_term::erl_process_sys_task::{
    DirtySysTasks, ERTS_MAX_PROC_SYS_TASK_ARGS, ErtsProcSysTask, ErtsProcSysTaskQs, HIGH_BIT,
    LOW_BIT, MAX_BIT, NORMAL_BIT, SysTask, SysTaskQsRef,
};
pub use mailbox::{InSignal, SigNotify, psflg, pxsflg};
pub use msacc::{
    MsAccAction, MsAccSnapshot, MsAccStateGuard, erts_msacc_enabled, erts_msacc_push_and_set_state,
    erts_msacc_set_state,
};
pub use ptab_slot::Progress;
use run_queue::raw::port_ref;
use run_queue::{dirty_run_queue, normal_run_queues, runq};
pub use sig_queue::{
    ErtsSignalInQueue, MessageQueueList, NextField, NodePtr, OwnedSignal,
    RECV_MARKER_TYPE_PRIO_Q_CONT, RECV_MARKER_TYPE_PRIO_Q_END, RECV_MARKER_TYPE_RECV,
    RECV_MARKER_TYPE_YIELD, RecvMarker, SavedNMSignals, SigCont, SigContRef, YieldAdjMsgQ,
    YieldAdjMsgQOwner,
};
pub use thr_progress::{
    ErtsThrPrgrCallbacks, ErtsThrPrgrLaterOp, UnmanagedDelay, UnmanagedRegistration,
    erts_code_ix_finalize_wait, erts_thr_instruction_barrier, erts_thr_progress_active,
    erts_thr_progress_finalize_wait, erts_thr_progress_prepare_wait,
    erts_thr_progress_register_managed_thread, erts_thr_progress_register_unmanaged_thread,
    erts_thr_progress_unmanaged_delay, erts_thr_progress_update,
    outstanding_blocking_code_barriers,
};
use timer::BifTimerYieldCursor;
pub use timer::{BifTimerYieldState, PortTimerReceiver, TimeoutPos};

use crate::Process;
use arinsal_alloc::ethread::{ETHR_THR_NAME_MAX, ErtsTid, EthrThrOpts, ethr_thr_create};
use arinsal_term::ptab::PtabIdRing;
use arinsal_term::{Term, atoms, message::sigtag};
use arinsal_thr_progress::ethread::{
    erts_tse_fetch, erts_tse_prepare_timed, erts_tse_return, erts_tse_wait,
};
pub use proc_list::{
    ErtsProcList, ErtsProcListEntry, ErtsProcListU, PortProcList, PortProcListEntry, ProcListP,
    ProcPtr as ErtsProcPtr, erts_proclist_create, erts_proclist_pid, erts_proclist_same,
    erts_proclist_to_port,
};
pub(crate) use proc_ref::ProcPtr;
use proc_ref::raw::HeldMainLock;
pub use proc_ref::raw::{BtmLock, ErtsProcLockGuard, MainLock, MsgqLock, StatusLock, TraceLock};
pub use proc_ref::{CP, EmptyProcess, ProcRef};
use raw::schdlr_sspnd;
pub use sched_data_key::{
    ProcSchedData, SchedDataAddr, current_normal_scheduler, current_normal_scheduler_count,
    current_scheduler_type, erts_alloc_ensure_handle_delayed_dealloc_call,
    erts_alloc_notify_delayed_dealloc, erts_get_scheduler_data, erts_get_scheduler_id,
    erts_make_ref_in_array, erts_proc_sched_data, erts_proc_sched_data_addr,
    erts_proc_sched_data_ref, erts_sched_local_random, erts_unique_integer,
};
use sched_data_key::{
    erts_dirty_cpu_scheduler_ix, erts_dirty_cpu_schedulers, erts_dirty_io_scheduler_ix,
    erts_dirty_io_schedulers, erts_init_scheduler_data, erts_normal_schedulers, erts_scheduler_ix,
};
use ssi::{ERTS_SSI_FLG_SUSPENDED, ErtsSchedulerSleepInfo};
use std::cell::{Cell, OnceCell};
use std::collections::VecDeque;
use std::ffi::{CString, c_int, c_void};
use std::fmt;
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence,
};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

pub(crate) use timer::{BifTimerTree, PausedBifTimersPtr, TimerPtr, TimerService};

/// `doing_sys_schedule`: one scheduler at a time owns the scheduler pollset.
static DOING_SYS_SCHEDULE: AtomicBool = AtomicBool::new(false);
/// `function_calls`: reductions since the last system-level check.
static FUNCTION_CALLS: AtomicU32 = AtomicU32::new(0);

// Port of erts/emulator/beam/erl_process.c (erts_default_spo_flags), OTP-29.1.1.
pub(crate) const SPO_OFF_HEAP_MSGQ: u32 = 1 << 3;
const SPO_ON_HEAP_MSGQ: u32 = 1 << 4;
pub(crate) const SPO_ASYNC_DIST: u32 = 1 << 14;
pub(crate) static ERTS_DEFAULT_SPO_FLAGS: AtomicU32 = AtomicU32::new(SPO_ON_HEAP_MSGQ);

/// Apply the boot flags before the first process is created.
// Port of erts/emulator/beam/erl_init.c (erl_start, -pad and -hmqd), OTP-29.1.1.
pub(crate) fn init_default_spo_flags(flags: &arinsal_args::EmulatorFlags) {
    let mut defaults = if flags.spawn_off_heap_msgq == Some(true) {
        SPO_OFF_HEAP_MSGQ
    } else {
        SPO_ON_HEAP_MSGQ
    };
    if flags.async_dist == Some(true) {
        defaults |= SPO_ASYNC_DIST;
    }
    ERTS_DEFAULT_SPO_FLAGS.store(defaults, Ordering::Relaxed);
}

/// Port of erts/emulator/beam/erl_process.c:3392-3405 (prepare_for_sys_schedule,
/// try_set_sys_scheduling) and erl_port_task.h (erts_port_task_have_outstanding_io_tasks),
/// OTP-29.1.1: claim the scheduler pollset unless an I/O task already waits for a scheduler.
#[inline(always)]
fn prepare_for_sys_schedule() -> bool {
    if !erts_sched_poll_enabled() {
        return false;
    }
    let have_outstanding_io_tasks =
        || erts_port_task_outstanding_io_tasks().load(Ordering::Acquire) != 0;
    while !have_outstanding_io_tasks()
        && DOING_SYS_SCHEDULE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        if !have_outstanding_io_tasks() {
            return true;
        }
        clear_sys_scheduling();
    }
    false
}

fn clear_sys_scheduling() {
    FUNCTION_CALLS.store(0, Ordering::Release);
    DOING_SYS_SCHEDULE.store(false, Ordering::SeqCst);
}

/// The SSI flag positions from OTP-29.1.1, erl_process.h:299-316.
#[allow(dead_code)]
mod ssi_aux_work_flags {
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

const QUEUED: u8 = 0;
/// `ERTS_PTMR_TIMEDOUT`: the receive timer fired; the receiver takes the timeout branch.
pub(crate) const PTMR_TIMEDOUT: u64 = 1;
const RUNNING: u8 = 1;
const WAITING: u8 = 2;
const EXITED: u8 = 3;

/// The `ERTS_PSFLG_*` bits that hold the scheduler's run state. `IN_RUNQ` and the `IN_PRQ_*` bits
/// are not part of it: they say which queue entries of the process exist, and outlive the
/// state (a process that ran from a proxy entry may wait while its own entry is still queued).
#[cfg(test)]
const RUN_STATE_MASK: u32 = psflg::ACTIVE | psflg::RUNNING | psflg::RUNNING_SYS | psflg::FREE;

/// `ERTS_PSFLG_RUNNING | ERTS_PSFLG_RUNNING_SYS | ERTS_PSFLG_DIRTY_RUNNING |
/// ERTS_PSFLG_DIRTY_RUNNING_SYS`: executing on some scheduler (erl_process.c `is_running`).
const ANY_RUNNING: u32 =
    psflg::RUNNING | psflg::RUNNING_SYS | psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS;

/// `ERTS_PSFLG_ACTIVE | ERTS_PSFLG_ACTIVE_SYS`: has Erlang work or system work (signals,
/// system tasks) to do on a normal scheduler (erl_process.c `is_active`).
const ANY_ACTIVE: u32 = psflg::ACTIVE | psflg::ACTIVE_SYS;

// `ERTS_PSFLG_RUNNING_SYS` is running and `ERTS_PSFLG_ACTIVE_SYS` active, as erts_schedule's
// `is_running` / `is_active` tests read them (erl_process.c:10070-10090), OTP-29.1.1.
const fn run_state_of(word: u32) -> u8 {
    if word & (psflg::ACTIVE | psflg::FREE) == psflg::FREE {
        EXITED
    } else if word & ANY_RUNNING != 0 {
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

/// Port of erts/emulator/beam/erl_process.c:6569 (normal check_enqueue_in_prio_queue), OTP-29.1.1:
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
    if *word & (psflg::IN_RUNQ | psflg::USR_PRIO_MASK) != prio << psflg::USR_PRIO_OFFSET {
        return Enqueue::Proxy;
    }
    *word = (*word & !psflg::PRQ_PRIO_MASK) | psflg::IN_RUNQ | (prio << psflg::PRQ_PRIO_OFFSET);
    Enqueue::Real
}

// Port of erts/emulator/beam/erl_process.c:6489 (check_dirty_enqueue_in_prio_queue),
// OTP-29.1.1. The dirty priority-queue bit is reserved in xstate after the state CAS.
fn check_dirty_enqueue(word: &mut u32, actual: u32) -> (Enqueue, DirtyKind) {
    let kind = if *word & (psflg::DIRTY_ACTIVE_SYS | psflg::DIRTY_CPU_PROC) != 0 {
        DirtyKind::Cpu
    } else {
        DirtyKind::Io
    };
    let prio = psflg::act_prio(*word);
    if actual & (psflg::IN_RUNQ | psflg::USR_PRIO_MASK) != prio << psflg::USR_PRIO_OFFSET {
        return (Enqueue::Proxy, kind);
    }
    *word = (*word & !psflg::PRQ_PRIO_MASK) | psflg::IN_RUNQ | (prio << psflg::PRQ_PRIO_OFFSET);
    (Enqueue::Real, kind)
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
pub struct SysTaskRefused {
    /// The refusing bits of the state word.
    pub fail_state: u32,
    /// The task, not queued.
    pub task: SysTask,
}

/// What `active_sys_enqueue` returns: the state word it ended with (`n`) and, when the process
/// refused the change, the failing bits and the task it did not link.
struct SysEnqueued {
    state: u32,
    refused: Option<(u32, Option<SysTask>)>,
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
    fn exit_done(&self, process: ProcPtr) -> u32 {
        let mut refc_inced: Option<ProcRef> = None;
        let mut a = self.0.load(Ordering::SeqCst);
        let state = loop {
            debug_assert_ne!(a & psflg::FREE, 0);
            let n = a & !(ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS);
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
                    break n;
                }
                Err(current) => a = current,
            }
        };
        // An entry dequeued between the first read and the cmpxchg: the reference goes.
        drop(refc_inced);
        state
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

    /// The schedule-out state transition: the scheduler's running bits are cleared,
    /// `ERTS_PSFLG_ACTIVE_SYS` is set while
    /// signals or system tasks are left (`SIG_Q`, `NMSG_SIG_IN_Q`, `SYS_TASKS`) and cleared
    /// once none are, and an entry at `prio` decided for a process still active
    /// (`ACTIVE` or `ACTIVE_SYS`). Returns the new state word and the entry; a process with
    /// neither bit waits.
    // Port of erts/emulator/beam/erl_process.c:6695-6800 (schedule_out_process:
    // set_psflags / unset_psflags, the one place ERTS_PSFLG_ACTIVE_SYS is cleared,
    // check_enqueue_in_prio_queue), OTP-29.1.1.
    ///
    /// `unset` is erts' `unset_psflags` ([`schedule_out_unset_psflags`]), applied in the same
    /// change, so a normal scheduler that takes the entry finds the process no longer running.
    /// `a` is the caller's read of the word (erts `a = *statep`).
    #[inline(always)]
    fn schedule_out_process(&self, mut a: u32, unset: u32) -> (u32, Enqueue, Option<DirtyKind>) {
        const SYS_WORK: u32 = psflg::SIG_Q | psflg::NMSG_SIG_IN_Q | psflg::SYS_TASKS;
        let set = if a & SYS_WORK != 0 && a & (psflg::ACTIVE_SYS | psflg::FREE) == 0 {
            psflg::ACTIVE_SYS
        } else {
            0
        };
        loop {
            let mut n = a;
            if a & (psflg::ACTIVE_SYS | SYS_WORK) == psflg::ACTIVE_SYS {
                n &= !psflg::ACTIVE_SYS;
            }
            n = (n | set) & !unset;
            let (enqueue, dirty) = if n & (ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS) == 0
                || n & (psflg::SUSPENDED | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS)
                    == psflg::SUSPENDED
            {
                (Enqueue::Not, None)
            } else if n & psflg::SYS_TASKS == 0 && n & psflg::DIRTY_WORK != 0 {
                if n & psflg::EXITING != 0 {
                    n &= !psflg::DIRTY_WORK;
                    (check_enqueue(&mut n), None)
                } else {
                    let (enqueue, kind) = check_dirty_enqueue(&mut n, a);
                    (enqueue, Some(kind))
                }
            } else {
                (check_enqueue(&mut n), None)
            };
            match self
                .0
                .compare_exchange_weak(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return (n, enqueue, dirty),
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

    /// Attempt the schedule-in transition using the state already read by the caller.
    // Port of erts/emulator/beam/erl_process.c:10070-10137 (erts_schedule), OTP-29.1.1.
    fn claim(&self, mut state: u32, band_mask: u32, dirty: Option<DirtyKind>) -> (bool, u32) {
        loop {
            let suspended = state
                & (psflg::SUSPENDED | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS)
                == psflg::SUSPENDED;
            // MAIN remains available while the dirty native call runs on its shadow process.
            let need_forced_exit = dirty.is_none()
                && state & (ANY_RUNNING | psflg::EXITING)
                    == (psflg::DIRTY_RUNNING | psflg::EXITING);
            let runs = state & (ANY_ACTIVE | psflg::DIRTY_ACTIVE_SYS) != 0
                && !suspended
                && (state & ANY_RUNNING == 0 || need_forced_exit);
            let mut new = state & band_mask;
            if runs {
                new |= match dirty {
                    Some(DirtyKind::Cpu) if state & psflg::DIRTY_ACTIVE_SYS != 0 => {
                        psflg::DIRTY_RUNNING_SYS
                    }
                    Some(_) => psflg::DIRTY_RUNNING,
                    None if state & psflg::ACTIVE_SYS != 0 => psflg::RUNNING_SYS,
                    None => psflg::RUNNING,
                };
            }
            match self
                .0
                .compare_exchange(state, new, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => return (runs, if runs { new } else { state }),
                Err(actual) => state = actual,
            }
        }
    }
}

const PID_LIMIT: u32 = 1 << 28;
/// `ERTS_RUNQ_BOUND_FLAG`: bit 0 of `p->run_queue`, set while the process is bound to the run
/// queue the rest of the word names.
// Port of erts/emulator/beam/erl_process.h:246 (ERTS_RUNQ_BOUND_FLAG), OTP-29.1.1.
const RUNQ_BOUND_FLAG: usize = 1;

/// `p->run_queue` of a process on run queue `rq`, bound to it when `bound`.
fn runq_word(rq: &run_queue::ErtsRunQueue, bound: bool) -> *mut () {
    std::ptr::from_ref(rq)
        .cast_mut()
        .cast::<()>()
        .map_addr(|addr| addr | bound as usize)
}

/// The run queue and the bound flag of a `p->run_queue` word.
fn runq_of(word: *mut ()) -> (*mut (), bool) {
    (
        word.map_addr(|addr| addr & !RUNQ_BOUND_FLAG),
        word.addr() & RUNQ_BOUND_FLAG != 0,
    )
}

// Port of erts/emulator/beam/erl_process.h:2711 (erts_try_change_runq_proc), OTP-29.1.1.
#[inline]
fn try_change_runq_proc(run_queue: &AtomicPtr<()>, rq: &run_queue::ErtsRunQueue) -> bool {
    let new = runq_word(rq, false);
    let mut old = run_queue.load(Ordering::Relaxed);
    loop {
        if old.addr() & RUNQ_BOUND_FLAG != 0 {
            return false;
        }
        match run_queue.compare_exchange(old, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => old = actual,
        }
    }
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

    /// Decode the priority index in an `ERTS_PSFLGS_*_PRIO` field.
    pub fn from_index(index: u8) -> Self {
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
pub enum Signal {
    /// Link half queued as the signal itself, as `erts_proc_sig_send_link` does. The half
    /// the receiver keeps carries no option flags: `link/2` options (`priority`) apply to the
    /// linker's own half only (bif.c link_opt: `rlnk = erts_link_internal_create(.., c_p)`).
    Link,
    /// Apply trace flags ahead of the link signal that carries the same ordered update.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sig_enqueue_trace,
    // ERTS_SIG_Q_OP_TRACE_CHANGE_STATE), OTP-29.1.1.
    TraceChangeState(erl_trace::TraceInfo),
    /// Unlink request carrying its acknowledgement id.
    Unlink { from: arinsal_term::Term, id: u64 },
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
    /// `process_info/1,2` request for another process: the receiver answers `{Ref, Info}` to
    /// the sender. The request owns its signal header and trailing selectors.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_PROCESS_INFO), OTP-29.1.1.
    ProcessInfo(ProcessInfoRequest),
    /// `erts_internal:group_leader/3` request: the receiver sets its group leader and answers
    /// `{Ref, true}` to the sender.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_GROUP_LEADER), OTP-29.1.1.
    GroupLeader(GroupLeaderRequest),
    /// `ErtsPersistMonMsg` attached to an `ERTS_MON_TYPE_NODES` or `ERTS_MON_TYPE_TIME_OFFSET`
    /// signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_persistent_monitor_msg).
    PersistentMonitorMessage {
        kind: u32,
        key: arinsal_term::Term,
        message: arinsal_term::Term,
    },
    /// `erts_proc_sig_send_rpc_request`: the receiver runs `func(arg)` and answers
    /// `{Ref, Result}` to the sender when a reply was asked for.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_RPC), OTP-29.1.1.
    Rpc(ProcSigRpc),
    /// Acknowledgement for the link protocol's unlink operation.
    UnlinkAckSignal { from: arinsal_term::Term, id: u64 },
    /// Monitor request carrying its target half as the signal node.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor), OTP-29.1.1.
    Monitor {
        half: crate::proc_create::ProcessMonitor,
    },
    /// The prepared reply and request data are in the signal's inline heap fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_sync_suspend), OTP-29.1.1.
    SyncSuspend,
    /// An immediate DOWN carried by the target half of the monitor.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down), OTP-29.1.1.
    MonitorDownHalf {
        half: crate::proc_create::ProcessMonitor,
        reason: arinsal_term::Term,
    },
    /// A remote process demonitors the receiver (`DOP_DEMONITOR_P`): the reference of the
    /// target half in the receiver's monitor tree.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_demonitor,
    // ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR), OTP-29.1.1.
    DistDemonitor(arinsal_term::Term),
    /// Demonitor request carrying its origin half, as erts queues the `ErtsMonitor` node.
    DemonitorOrigin(crate::proc_create::ProcessMonitor),
    /// A port links the receiver: the receiver inserts its half of the link, keyed by the port
    /// id (`prt->common.id`). A port has no pid to send `Link` from.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_LINK with a port origin),
    // OTP-29.1.1.
    PortLink(arinsal_term::Term),
    /// Ask a process to copy terms from a retiring literal area.
    /// Boxed: the request is rare and would otherwise widen every queued event.
    LiteralAreaCopy(Box<LiteralAreaCopyRequest>),
    /// `ERTS_SIG_Q_OP_ADJ_MSGQ / ERTS_SIG_Q_TYPE_OFF_HEAP` and its yield markers.
    MoveMsgqOffHeap(Option<YieldAdjMsgQOwner>),
    /// Execute the process-signal blocking callback on the target process.
    ProcSigBlock(i64),
    /// A prepared NIF select message with `ErtsNifSelectSignalData` in its fragment.
    NifSelect,
    /// `ERTS_SIG_Q_OP_FLUSH`: a non-message marker the process inserts in its own outer
    /// queue so `handle_incoming` stops once every signal that preceded it is handled.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3533-3538 (`ERTS_SIG_Q_OP_FLUSH`),
    // OTP-29.1.1.
    Flush,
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

pub use crate::process::sig_queue::raw::ProcSigRpc;

#[path = "process_info/raw.rs"]
mod process_info_raw;
pub use process_info_raw::ProcessInfoRequest;

/// The fields of [`Signal::LiteralAreaCopy`] (`ErtsCLAData`), kept after the words of the
/// signal's combined heap fragment, which holds the request id.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsCLAData,
// erts_proc_sig_send_cla_request), OTP-29.1.1.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiteralAreaCopyRequest {
    /// `ErtsCLAData.request_id`, in the signal's heap fragment.
    pub request_id: arinsal_term::Term,
    /// `ErtsCLAData.requester`.
    pub requester: Pid,
    /// `ErtsCLAData.yield`, allocated only after a normal signal-handler yield.
    pub yield_data: Option<YieldAdjMsgQOwner>,
}

/// The value of one signal node: the signal its tag names, with the data erts keeps in the
/// signal's specific structure (`ErtsSigDistProcDemonitor`, `ErtsCLAData`, ...). A message
/// node has no value: it is built in its node after [`erts_alloc_message`]. The sender
/// (`Eterm from` of the erts signal or message: a pid, a port id, `am_system` or
/// `am_undefined`, erl_message.c erts_queue_message) and the kind (`ErtsSignalCommon.tag`)
/// are in the node header, not here.
pub struct Event {
    /// The typed control signal.
    pub payload: Signal,
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_incoming), OTP-29.1.1.
impl monitor_link::HalfSignal<crate::proc_create::MonitorInfo, crate::proc_create::OriginMonitor>
    for Event
{
    fn from_half(half: crate::proc_create::ProcessMonitor, down: bool) -> Self {
        let signal = if down {
            let reason = half.view().other();
            Signal::MonitorDownHalf { half, reason }
        } else if half.view().is_target() {
            Signal::Monitor { half }
        } else {
            Signal::DemonitorOrigin(half)
        };
        Self { payload: signal }
    }

    fn from_link_signal(header: std::ptr::NonNull<u8>) -> Self {
        drop(monitor_link::Link::from_signal_header(header));
        Self {
            payload: Signal::Link,
        }
    }

    fn from_unlink_signal(from: arinsal_term::Term, id: u64, ack: bool) -> Self {
        let signal = if ack {
            Signal::UnlinkAckSignal { from, id }
        } else {
            Signal::Unlink { from, id }
        };
        Self { payload: signal }
    }
}

impl Signal {
    /// The tag word of the signal node that carries this signal (`ERTS_PROC_SIG_MAKE_TAG`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_PROC_SIG_MAKE_TAG), OTP-29.1.1.
    #[inline]
    pub fn signal_tag(&self) -> usize {
        let (op, ty) = self.op_type();
        arinsal_term::message::sigtag::make_tag(op, ty, 0)
    }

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
            Self::TraceChangeState(_) => (OP_TRACE_CHANGE_STATE, TYPE_ADJUST_TRACE_INFO),
            Self::Unlink { from, .. } => (
                OP_UNLINK,
                if from.is_port() {
                    TYPE_LNK_PORT
                } else {
                    TYPE_LNK_PROC
                },
            ),
            Self::DistUnlink(_) => (OP_UNLINK, TYPE_DIST_LINK),
            Self::UnlinkAckSignal { from, .. } => (
                OP_UNLINK_ACK,
                if from.is_port() {
                    TYPE_LNK_PORT
                } else {
                    TYPE_LNK_PROC
                },
            ),
            Self::DistUnlinkAck(_) => (OP_UNLINK_ACK, TYPE_DIST_LINK),
            Self::Rpc(_) | Self::ProcSigBlock(_) => (OP_RPC, TYPE_UNDEFINED),
            Self::ProcessInfo(_) => (OP_PROCESS_INFO, TYPE_UNDEFINED),
            Self::GroupLeader(_) => (OP_GROUP_LEADER, TYPE_UNDEFINED),
            Self::PersistentMonitorMessage { kind, .. } => (OP_PERSISTENT_MON_MSG, *kind),
            // erl_proc_sig_queue.c (erts_proc_sig_send_monitor, erts_proc_sig_send_demonitor,
            // erts_proc_sig_send_monitor_down): the signal type is the monitor's own
            // `ERTS_ML_GET_TYPE(mon)`, so only an ERTS_MON_TYPE_PROC monitor can be held as
            // esdp->pending_signal.
            Self::Monitor { half } => (OP_MONITOR, half.view().kind()),
            Self::DemonitorOrigin(half) => (OP_DEMONITOR, half.view().kind()),
            Self::DistDemonitor(_) => (OP_DEMONITOR, TYPE_DIST_PROC_DEMONITOR),
            Self::MonitorDownHalf { half, .. } => (OP_MONITOR_DOWN, half.view().kind()),
            Self::SyncSuspend => (OP_SYNC_SUSPEND, TYPE_UNDEFINED),
            Self::LiteralAreaCopy(_) => (OP_ADJ_MSGQ, TYPE_CLA),
            Self::MoveMsgqOffHeap(_) => (OP_ADJ_MSGQ, TYPE_OFF_HEAP),
            Self::NifSelect => (OP_NIF_SELECT, TYPE_UNDEFINED),
            Self::Flush => (OP_FLUSH, TYPE_UNDEFINED),
        }
    }
}

/// The `ErtsTracerRef` list of a process (`p->common.tracee`).
pub type ErtsTracerRefs = ErtsTracee<crate::trace::ErtsTracer, crate::TraceSessionPointer>;

/// An owning snapshot of a task's `ErtsTracerRef` list.
pub type ErtsTracerRefOwners =
    Vec<TracerRefSnapshot<crate::trace::ErtsTracer, crate::TraceSessionRef>>;

/// The queue node of `signal` sent by `from`.
fn event_node(from: arinsal_term::Term, signal: Signal) -> OwnedSignal<Event> {
    crate::process::Message::signal_node(from, signal)
}

/// The ordinary node of `signal`, with an inline heap fragment of `words`
/// (`erts_alloc_message(sz, &hp)` of a signal of its tag).
pub fn plain_event_node_with_fragment(signal: Signal, words: usize) -> OwnedSignal<Event> {
    OwnedSignal::with_heap_fragment(signal.signal_tag(), Event { payload: signal }, words)
}

/// A message node (`ErtsMessage *`) of message type `M`.
pub type MessageNode = OwnedSignal<Event>;

/// `erts_alloc_message(sz, &hp)`: a message node with `ERL_MESSAGE_TERM = NIL`; with `sz`
/// words its data is `ERTS_MSG_COMBINED_HFRAG` and the term is built in the node's own
/// fragment ([`OwnedSignal::heap_fragment`]), else it is a message reference with
/// `data.attached = NULL`, which may get a `data.heap_frag` of its own.
// Port of erts/emulator/beam/erl_message.h (erts_alloc_message), OTP-29.1.1.
#[inline]
pub fn erts_alloc_message(sz: usize) -> MessageNode {
    OwnedSignal::new_message(
        arinsal_term::message::MessageWords {
            data: (sz != 0).then(arinsal_term::message::MessageData::combined),
            term: arinsal_term::Term::NIL,
            token: arinsal_term::Term::atom(arinsal_term::atoms::UNDEFINED),
        },
        sz,
    )
}

/// `erts_alloc_message(0, NULL)` with `ERL_MESSAGE_TERM(mp) = term`: the node of an
/// immediate or literal message.
#[inline]
pub fn erts_alloc_message_term(term: arinsal_term::Term) -> MessageNode {
    let mut mp = erts_alloc_message(0);
    mp.message_words_mut().term = term;
    mp
}

/// The signal node of tag `tag` whose value is `signal`, with an inline heap fragment of
/// `words`: a prepared signal builds its message there.
pub fn signal_event_node_with_fragment(
    tag: usize,
    signal: Signal,
    words: usize,
) -> OwnedSignal<Event> {
    OwnedSignal::with_heap_fragment(tag, Event { payload: signal }, words)
}

/// The ordinary (allocated, value-carrying) node of `signal`.
pub fn plain_event_node(signal: Signal) -> OwnedSignal<Event> {
    plain_event_node_with_fragment(signal, 0)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_MSG: messages, including
// timer timeouts, versus non-message signals), OTP-29.1.1.
impl InSignal for Event {
    fn tag(&self) -> usize {
        self.payload.signal_tag()
    }

    fn into_node(self) -> OwnedSignal<Self> {
        plain_event_node(self.payload)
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

    fn index(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Io => 1,
        }
    }
}

pub use arinsal_erts_process::SchedulerType;

impl From<DirtyKind> for SchedulerType {
    fn from(kind: DirtyKind) -> Self {
        match kind {
            DirtyKind::Cpu => Self::DirtyCpu,
            DirtyKind::Io => Self::DirtyIo,
        }
    }
}

/// `erts_is_scheduler_bound(esdp)`: `esdp->cpu_id >= 0`.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_is_scheduler_bound), OTP-29.1.1.
fn erts_is_scheduler_bound(esdp: &ErtsSchedulerData) -> bool {
    esdp.cpu_id.get().is_some_and(|cpu| cpu.is_some())
}

/// `erts_unbind_from_cpu(cpuinfo)`: give the calling thread the CPU set the runtime started
/// with. Returns zero or a negated errno.
// Port of erts/lib_src/common/erl_misc_utils.c (erts_unbind_from_cpu), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn erts_unbind_from_cpu() -> i32 {
    match CPUINFO_AFFINITY.get().and_then(Option::as_ref) {
        Some(inherited) => match rustix::thread::sched_setaffinity(None, inherited) {
            Ok(()) => 0,
            Err(errno) => -errno.raw_os_error(),
        },
        None => -libc::EINVAL,
    }
}

/// Without thread affinity there is no binding to undo.
#[cfg(not(target_os = "linux"))]
fn erts_unbind_from_cpu() -> i32 {
    -libc::ENOTSUP
}

/// Whether a thread created now must unbind itself: the creator is a bound scheduler.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_bind_atthrcreate_prepare),
// OTP-29.1.1.
pub(crate) fn erts_sched_bind_atthrcreate_prepare() -> bool {
    erts_get_scheduler_data(erts_is_scheduler_bound).unwrap_or(false)
}

/// Unbind the new thread from the CPU of the bound scheduler that created it.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_bind_atthrcreate_child),
// OTP-29.1.1.
pub(crate) fn erts_sched_bind_atthrcreate_child(unbind: bool) -> i32 {
    if unbind {
        let _cpuinfo = crate::natives::erl_cpu_topology::read_topology();
        erts_unbind_from_cpu()
    } else {
        0
    }
}

/// Nothing to do in the creating thread.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_bind_atthrcreate_parent),
// OTP-29.1.1.
pub(crate) fn erts_sched_bind_atthrcreate_parent(_unbind: bool) {}

/// The binding state held across `fork()` by `erts_sched_bind_atfork_prepare`.
pub struct AtForkBinding {
    #[cfg(target_os = "linux")]
    unbind: bool,
    #[cfg(target_os = "linux")]
    _cpuinfo_lock: Option<crate::natives::erl_cpu_topology::TopologyReadGuard>,
}

/// Prepare a fork by holding `cpuinfo_rwmtx` when the calling scheduler is CPU-bound.
// Port of erts/emulator/beam/erl_cpu_topology.c:812-819 (erts_sched_bind_atfork_prepare), OTP-29.1.1.
pub fn erts_sched_bind_atfork_prepare() -> AtForkBinding {
    #[cfg(target_os = "linux")]
    {
        let unbind = erts_get_scheduler_data(erts_is_scheduler_bound).unwrap_or(false);
        let lock = unbind.then(crate::natives::erl_cpu_topology::read_topology);
        AtForkBinding {
            unbind,
            _cpuinfo_lock: lock,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = std::marker::PhantomData::<crate::Process>;
        AtForkBinding {}
    }
}

/// Restore the forked child's scheduler thread to the affinity inherited at VM startup.
// Port of erts/emulator/beam/erl_cpu_topology.c:822-830 (erts_sched_bind_atfork_child), OTP-29.1.1.
pub fn erts_sched_bind_atfork_child(binding: &AtForkBinding) {
    #[cfg(target_os = "linux")]
    if binding.unbind {
        erts_unbind_from_cpu();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = binding;
}

/// Release the parent side of the fork's CPU topology read lock.
// Port of erts/emulator/beam/erl_cpu_topology.c:833-839 (erts_sched_bind_atfork_parent), OTP-29.1.1.
pub fn erts_sched_bind_atfork_parent(binding: AtForkBinding) {
    #[cfg(target_os = "linux")]
    drop(binding);
    #[cfg(not(target_os = "linux"))]
    let _ = binding;
}

/// Run `f` on the pending signal slot of the normal scheduler running the caller: `esdp` when
/// the caller has it (`is_normal_sched`), else the calling thread's (`erts_get_scheduler_data()`,
/// then `is_normal_sched`). `None` off a normal scheduler, which holds no pending signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1081-1082 (proc_queue_signal: `esdp =
// erts_get_scheduler_data(); is_normal_sched = ...`), OTP-29.1.1.
#[inline(always)]
fn with_pending_slot<R>(
    esdp: Option<&ErtsSchedulerData>,
    f: impl FnOnce(&PendingSlot) -> R,
) -> Option<R> {
    match esdp {
        Some(esdp) => esdp.as_normal().map(|esdp| f(&esdp.pending_signal)),
        None => sched_data_key::erts_get_scheduler_data(|esdp| {
            esdp.as_normal().map(|esdp| f(&esdp.pending_signal))
        })
        .flatten(),
    }
}

/// `esdp->pending_signal`: the held process monitor signal (`ErtsSignal *`) and its target's
/// tagged id word (`Eterm`). `to` is [`Self::NO_TARGET`] exactly while `sig` is empty, so the
/// check every send makes is one load.
// Port of erts/emulator/beam/erl_process.h:729-735 (ErtsSchedulerData_.pending_signal: `sig`,
// `to`), OTP-29.1.1.
pub(crate) struct PendingSlot {
    sig: arinsal_term::message::PendingSignal<Event>,
    /// `Eterm to`.
    to: Cell<u64>,
}

const _: () = assert!(std::mem::size_of::<PendingSlot>() == 16);

impl Default for PendingSlot {
    fn default() -> Self {
        Self {
            sig: arinsal_term::message::PendingSignal::default(),
            to: Cell::new(Self::NO_TARGET),
        }
    }
}

impl PendingSlot {
    /// `THE_NON_VALUE`: no pid word is zero.
    const NO_TARGET: u64 = 0;

    /// Take the held signal and its target (`sig = NULL; to = THE_NON_VALUE`).
    #[inline(always)]
    fn take(&self) -> Option<(Pid, OwnedSignal<Event>)> {
        let to = self.to.replace(Self::NO_TARGET);
        if to == Self::NO_TARGET {
            return None;
        }
        self.sig.take().map(|sig| (Pid::from_pixdata(to >> 4), sig))
    }

    /// Take the held signal when it is for `to` (`esdp->pending_signal.to != receiver->common.id`).
    // Port of erts/emulator/beam/erl_message.c:469-476 (prepend_pending_sig_maybe), OTP-29.1.1.
    #[inline(always)]
    fn take_for(&self, to: u64) -> Option<OwnedSignal<Event>> {
        if self.to.get() != to {
            return None;
        }
        self.to.set(Self::NO_TARGET);
        self.sig.take()
    }

    /// Hold `sig` for `to`, returning the signal it replaces with its target.
    #[inline(always)]
    fn replace(&self, to: Pid, sig: OwnedSignal<Event>) -> Option<(Pid, OwnedSignal<Event>)> {
        let previous = self.to.replace(to.word());
        let sig = self.sig.replace(sig)?;
        Some((Pid::from_pixdata(previous >> 4), sig))
    }
}

/// A dirty job executed without the main process lock, on the dirty scheduler thread that
/// took it; see `executor_run::take_dirty_job`.
pub type DirtyJob = Box<dyn FnOnce(&ErtsSchedulerData) -> Box<dyn std::any::Any>>;

/// Outcome of [`erts_internal_dirty_process_handle_signals_1`], mirroring the results of
/// `erts_internal:dirty_process_handle_signals/1`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirtySignals {
    /// The pid identifies no live process.
    NoProc,
    /// The process is not in a dirty state; it handles its own signals.
    Normal,
    /// Nothing was queued.
    Idle,
    /// Another thread holds the main process lock while the process is still dirty, or the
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
    /// `+sws legacy` selects the legacy wakeup strategy for normal schedulers.
    pub legacy_wakeup: bool,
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
            legacy_wakeup: false,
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
pub struct SignalSendError {
    error: Error,
    node: OwnedSignal<Event>,
}

impl SignalSendError {
    /// The scheduler error that rejected the signal.
    pub fn error(&self) -> Error {
        self.error
    }

    /// Recover the rejected signal and its owned payload.
    pub fn into_parts(self) -> (Error, Signal) {
        (self.error, self.node.into_value().payload)
    }

    /// Recover the rejected node, including an inline fragment that will be requeued.
    pub fn into_node(self) -> OwnedSignal<Event> {
        self.node
    }

    fn from_delivery(error: DeliveryError) -> Self {
        Self {
            error: error.error,
            node: error.node,
        }
    }
}

/// A control signal that could not be published to the receiver.
pub struct DeliveryError {
    error: Error,
    node: OwnedSignal<Event>,
}

impl DeliveryError {
    fn from_node(error: Error, node: OwnedSignal<Event>) -> Self {
        Self { error, node }
    }

    /// Recover the queue node and the reason it did not reach the receiver.
    pub fn into_parts(self) -> (Error, OwnedSignal<Event>) {
        (self.error, self.node)
    }
}

impl From<DeliveryError> for Error {
    fn from(error: DeliveryError) -> Self {
        error.error
    }
}

impl From<SignalSendError> for Error {
    fn from(error: SignalSendError) -> Self {
        error.error
    }
}

impl fmt::Display for SignalSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl fmt::Debug for SignalSendError {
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

/// Wheel position of a receive timeout of `ms` milliseconds on a scheduler: one
/// monotonic clock read via `erts_get_monotonic_time(esdp)`, turned into the wheel
/// position by `get_timeout_pos`.
///
/// Port of erts/emulator/beam/erl_hl_timer.c:670-678 (`get_timeout_pos`) and :2823
/// (`erts_set_proc_timer_uword`), OTP-29.1.1.
pub fn receive_timeout_pos(esdp: &ErtsSchedulerData, ms: u64) -> TimeoutPos {
    let nanos = erl_time_sup::erts_get_monotonic_time(esdp);
    let pos = if ms == 0 {
        nanos / 1_000_000
    } else {
        (nanos.saturating_sub(1) / 1_000_000)
            .saturating_add(ms)
            .saturating_add(1)
    };
    TimeoutPos {
        pos,
        hlt: ms >= twheel::TIMER_WHEEL_MSEC as u64,
        short_time: ms < timer::BIF_TIMER_SHORT_TIME as u64,
    }
}

/// Lock-free view of whether signals wait in one process's outer signal queue, for code that
/// runs the process from its native process pointer. It does not keep the process
/// alive; a probe of an exited process reports nothing pending.
// Port of erts/emulator/beam/erl_process.h:1291 (ERTS_PSFLG_MSG_SIG_IN_Q), OTP-29.1.1.
/// A child inserted by `spawn_unscheduled_*` and not yet scheduled, with its main lock held
/// by the creator. The spawner keeps the process it created, as `erl_create_process` keeps its
/// `Process *`, so scheduling needs no process table lookup.
///
/// The child is in the process table, so signals may reach it before it is scheduled; they
/// enqueue it as any inactive process (`active_sys_enqueue`), and the scheduler that dequeues
/// it waits in `erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)` until the creator releases the lock in
/// [`erts_schedule_spawned`] or [`Scheduler::schedule_spawned`]. Dropping the handle without
/// scheduling releases the lock and leaves the child inactive.
// Port of erts/emulator/beam/erl_process.c:12535 (erl_create_process: `alloc_process` returns
// the process with ERTS_PROC_LOCKS_ALL held by the creating thread) and :13121
// (`schedule_process` after the locks are released), OTP-29.1.1.
pub struct SpawnedProcess {
    pid: Pid,
    /// `Process *p` of `erl_create_process`: no reference of its own. The process table's
    /// reference (`refc` 1 of `erts_ptab_new_element`) keeps the struct alive, and the child
    /// cannot exit before the creator releases its main lock.
    process: ProcPtr,
    /// The child's main lock, held since `erts_proc_lock_init`.
    main_lock: Option<HeldMainLock>,
    /// The minor lock bits of `ErtsProcLocks locks` the creator still holds, without a
    /// guard: `ERTS_PROC_LOCKS_ALL_MINOR` from `erts_proc_lock_init` until released.
    minor_locks: process_lock::ErtsProcLocks,
}

impl SpawnedProcess {
    /// The new process while its creator still holds MAIN.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
    pub fn with_process<R>(&self, body: impl FnOnce(&Process) -> R) -> R {
        body(&self.process)
    }

    fn new(process: ProcPtr, main_lock: HeldMainLock) -> Self {
        Self {
            pid: process.pid(),
            process,
            main_lock: Some(main_lock),
            minor_locks: process_lock::ERTS_PROC_LOCKS_ALL_MINOR,
        }
    }

    /// Queue the undecoded distributed spawn argument list followed by `dist_spawn_init` and
    /// fetch them into the child's private queue while `MAIN` and `MSGQ` are held.
    // Port of erts/emulator/beam/erl_process.c:13025-13058 (erl_create_process, distributed spawn),
    // OTP-29.1.1.
    pub(crate) fn queue_dist_spawn_messages(
        &mut self,
        dist_msg: MessageNode,
        init_msg: MessageNode,
    ) {
        debug_assert_ne!(
            self.minor_locks & process_lock::ERTS_PROC_LOCK_MSGQ,
            0,
            "erl_create_process holds MSGQ while queueing distributed spawn messages"
        );
        self.with_task(|child| {
            crate::proc_create::raw::queue_dist_spawn_messages_locked(child, dist_msg, init_msg);
        });
    }

    /// `locks &= ~unlock; erts_proc_unlock(p, unlock)` for minor bits the creator still
    /// holds; bits already released are skipped, as erl_create_process tests `locks` first.
    // Port of erts/emulator/beam/erl_process.c:12813-12814, 12879-12897 and 13059
    // (erl_create_process), OTP-29.1.1.
    pub(crate) fn unlock_minor(&mut self, unlock: process_lock::ErtsProcLocks) {
        let unlock = unlock & self.minor_locks;
        self.minor_locks &= !unlock;
        self.process.unlock_creator_locks(unlock);
    }

    /// The child's pid.
    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// Run `f` on the not yet scheduled child under the main lock the creator holds.
    pub fn with_task<R>(&mut self, f: impl FnOnce(&mut CP<'_>) -> R) -> R {
        let held = self
            .main_lock
            .take()
            .expect("the creator holds the child's main lock");
        let mut cell = self.process.resume_main(held);
        let result = f(&mut CP::new(&self.process, &mut cell));
        self.main_lock = Some(cell.keep_locked());
        result
    }

    /// Change the tracer references of the not yet scheduled child and publish its summary
    /// word, under the locks the creator holds on it. erl_create_process writes
    /// `p->common.tracee` of the process it still holds with ERTS_PROC_LOCKS_ALL; looking the
    /// pid up with `erts_pid2proc_opt` would wait for the main lock the creator itself holds.
    // Port of erts/emulator/beam/erl_process.c:12666-12719 (erl_create_process: new_tracer_ref,
    // erts_tracer_update on the new process) and erl_trace.c (erts_sum_all_trace_flags),
    // OTP-29.1.1.
    pub fn erts_change_tracee<R>(
        &mut self,
        sensitive: u32,
        change: impl FnOnce(&mut ErtsTracerRefs) -> R,
    ) -> R {
        debug_assert_eq!(self.minor_locks, process_lock::ERTS_PROC_LOCKS_ALL_MINOR);
        self.process.change_tracee_locked(sensitive, change)
    }

    /// `ERTS_P_ALL_TRACE_FLAGS(p)` of the child the creator holds: read through its `Process *`,
    /// without a table lookup.
    // Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS), OTP-29.1.1.
    pub fn erts_trace_flags(&self) -> u32 {
        self.process.trace_flags_word().load(Ordering::Acquire)
    }

    /// The process with its main lock released: `erts_proc_unlock(p, locks)` before
    /// `schedule_process(p, state, 0)`.
    fn unlock(mut self) -> ProcPtr {
        self.release();
        self.process
    }

    /// `erts_proc_unlock(p, locks)`: every lock bit the creator still holds.
    fn release(&mut self) {
        self.unlock_minor(self.minor_locks);
        if let Some(held) = self.main_lock.take() {
            drop(self.process.resume_main(held));
        }
    }
}

impl Drop for SpawnedProcess {
    fn drop(&mut self) {
        self.release();
    }
}

impl ProcRef {
    /// Retain the process executing the caller, even if its table entry is removed later.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_inc_refc), OTP-29.1.1.
    pub fn erts_proc_inc_refc(&self) -> ProcRef {
        self.ptr().inc_refc()
    }
}

impl Process {
    /// Whether a retained process is this caller.
    pub fn is_process(&self, process: &ProcRef) -> bool {
        std::ptr::eq(self, &**process)
    }

    /// `erts_suspend(c_p, locks, busy_port)`: under the caller's STATUS lock, run
    /// `erts_save_suspend_process_on_port` (`save_on_port`) and suspend the caller when it was
    /// stored. A resume of the port's list takes the STATUS lock, so it cannot run between the
    /// store and the suspend.
    // Port of erts/emulator/beam/erl_process.c:9369 (erts_suspend), OTP-29.1.1.
    pub fn erts_suspend_on_busy_port(&self, save_on_port: impl FnOnce() -> bool) -> bool {
        let mut status = self.lock_status();
        let suspend = save_on_port();
        if suspend {
            suspend_process_self(self.proc_state(), self.rcount_mut(&mut status));
        }
        suspend
    }

    /// Suspend the running caller under STATUS.
    // Port of erts/emulator/beam/erl_process.c:7235 (suspend_process), OTP-29.1.1.
    pub fn erts_suspend_self(&self) {
        let mut status = self.lock_status();
        suspend_process_self(self.proc_state(), self.rcount_mut(&mut status));
    }

    /// Resume the running caller under STATUS. Schedule-out handles any requeue.
    // Port of erts/emulator/beam/erl_process.c:7306 (resume_process), OTP-29.1.1.
    pub fn erts_resume_self(&self) -> bool {
        let mut status = self.lock_status();
        let rcount = self.rcount_mut(&mut status);
        if *rcount == 0 {
            return false;
        }
        *rcount -= 1;
        if *rcount == 0 {
            self.proc_state()
                .fetch_and(!psflg::SUSPENDED, Ordering::Release);
            return true;
        }
        false
    }

    /// Whether the outer signal queue holds unfetched signals.
    pub fn has_pending(&self) -> bool {
        self.proc_state().load(Ordering::SeqCst) & psflg::SIG_IN_Q != 0
    }

    /// Whether the process is not exiting and has no signal waiting: the state word has none of
    /// `ERTS_PSFLG_EXITING | SIG_Q | MSG_SIG_IN_Q | NMSG_SIG_IN_Q`, read without a table lookup
    /// (`ERTS_PROC_HAS_INCOMING_SIGNALS(c_p)`).
    pub fn is_quiet(&self) -> bool {
        self.proc_state().load(Ordering::Acquire)
            & (psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
            == 0
    }
}

/// Everything of a process the scheduler and a running task's context reach without the task
/// cell. Port of erts/emulator/beam/erl_process.h (`struct process`: the scheduling fields
/// next to the pointer the emulator passes around as `c_p`), OTP-29.1.1.
/// `p->sys_task_qs`: the queue set, allocated with the first task and freed with the last.
/// The task `fetch_sys_task` unlinked with its priority, and the mask of the queues left.
pub type FetchedSysTask = (Option<(Priority, SysTask)>, u32);

/// The system task queues, present while the process has tasks queued.
pub type ProcSysTaskQs = Option<SysTaskQsRef>;

// Port of erts/emulator/beam/erl_process.c (suspend_process, c_p == p), OTP-29.1.1.
fn suspend_process_self(state: &AtomicU32, rcount: &mut u32) {
    if state.load(Ordering::Acquire) & psflg::SUSPENDED == 0 {
        state.fetch_or(psflg::SUSPENDED, Ordering::Release);
    }
    *rcount += 1;
}

impl Process {
    /// `sizeof(Process)` for the process table entry and everything embedded in it.
    // Port of erts/emulator/beam/erl_process.c (alloc_process), OTP-29.1.1.
    pub(crate) const ALLOCATION_SIZE: usize = std::mem::size_of::<Self>();

    /// Offset of the state word (`p->state`) from the start of the process struct, which is
    /// the start of the task.
    // Port of erts/emulator/beam/erl_process.h (`erts_atomic32_t state` in `struct process`),
    // OTP-29.1.1.
    const STATE_OFFSET: usize = Self::COMMON_ID_OFFSET + std::mem::offset_of!(NativeAbi, state);

    /// `p->common.id`: the tagged pid word in the task prefix.
    #[inline(always)]
    fn id(&self) -> u64 {
        proc_ref::raw::common_id(self)
    }

    /// The tagged process identifier in `p->common.id`.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.id), OTP-29.1.1.
    #[inline(always)]
    pub fn pid(&self) -> Pid {
        Pid::from_internal(arinsal_term::raw::term_from_bits(self.id()))
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)`: the fields MAIN protects are plain members
    /// of the process, reached mutably through [`CP::new`] given the guard.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn lock_main(&self) -> MainLock<'_> {
        MainLock::lock(self.native_abi())
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS)` at schedule-in.
    // Port of erts/emulator/beam/erl_process.c:10193 (erts_schedule), OTP-29.1.1.
    #[inline]
    fn lock_main_status(&self) -> (MainLock<'_>, StatusLock<'_>) {
        let lock = self.native_abi();
        process_lock::flags::erts_proc_lock(lock, ERTS_PROC_LOCK_MAIN | ERTS_PROC_LOCK_STATUS);
        (MainLock::locked(lock), StatusLock::locked(lock))
    }

    /// `erts_proc_trylock(p, ERTS_PROC_LOCK_MAIN)`.
    #[inline(always)]
    pub(crate) fn try_lock_main(&self) -> Option<MainLock<'_>> {
        MainLock::try_lock(self.native_abi())
    }

    /// The guard of the main lock `held` keeps.
    #[inline(always)]
    pub(crate) fn resume_main(&self, held: HeldMainLock) -> MainLock<'_> {
        MainLock::resume(self.native_abi(), held)
    }
}

/// Offset of the process state word (`p->state`, [`psflg`]) from `c_p`, where generated
/// code's `c_p` points (`offsetof(Process, state)` in erts).
pub const fn process_state_offset() -> usize {
    Process::STATE_OFFSET
}

impl Process {
    /// `erts_get_runq_proc(p, &bound)`: the process's run queue and whether it is bound.
    // Port of erts/emulator/beam/erl_process.h (erts_get_runq_proc), OTP-29.1.1.
    #[inline]
    fn get_runq_proc(&self) -> (*mut (), bool) {
        runq_of(self.run_queue_word().load(Ordering::Relaxed))
    }

    /// `erts_set_runq_proc(p, rq, &bound)`: move the process to `rq`, bound to it when `bound`;
    /// the previous run queue and whether the process was bound to it.
    // Port of erts/emulator/beam/erl_process.h (erts_set_runq_proc), OTP-29.1.1.
    fn set_runq_proc(&self, rq: &run_queue::ErtsRunQueue, bound: bool) -> (*mut (), bool) {
        runq_of(
            self.run_queue_word()
                .swap(runq_word(rq, bound), Ordering::Relaxed),
        )
    }

    /// `erts_try_change_runq_proc(p, rq)`: move an unbound process to `rq`; `false` when the
    /// process is bound.
    // Port of erts/emulator/beam/erl_process.h (erts_try_change_runq_proc), OTP-29.1.1.
    #[inline]
    fn try_change_runq_proc(&self, rq: &run_queue::ErtsRunQueue) -> bool {
        try_change_runq_proc(self.run_queue_word(), rq)
    }

    /// `erts_bind_runq_proc(p, bind)`: bind the process to, or unbind it from, the run queue it
    /// is on; the run queue it was bound to, if any.
    // Port of erts/emulator/beam/erl_process.h (erts_bind_runq_proc), OTP-29.1.1.
    fn bind_runq_proc(&self, bind: bool) -> Option<*mut ()> {
        let old = if bind {
            self.run_queue_word()
                .fetch_or(RUNQ_BOUND_FLAG, Ordering::Relaxed)
        } else {
            self.run_queue_word()
                .fetch_and(!RUNQ_BOUND_FLAG, Ordering::Relaxed)
        };
        let (rq, bound) = runq_of(old);
        bound.then_some(rq)
    }

    /// `process_flag(scheduler, Id)` on the process itself: bind it to the one-based scheduler
    /// `scheduler_id` (`erts_set_runq_proc`), or unbind it when zero (`erts_bind_runq_proc(p,
    /// 0)`). Returns the one-based scheduler it was bound to (zero when none) and whether to
    /// yield: bound to another run queue than `curr`, the one it runs on.
    // Port of erts/emulator/beam/bif.c:2068-2100 (process_flag_2, am_scheduler), OTP-29.1.1.
    pub fn bind_scheduler(&self, esdp: &ErtsSchedulerData, scheduler_id: usize) -> (usize, bool) {
        let (old, new) = match scheduler_id.checked_sub(1) {
            None => (self.bind_runq_proc(false), None),
            Some(new) => {
                let (old, bound) = self.set_runq_proc(&normal_run_queues()[new], true);
                (bound.then_some(old), Some(new))
            }
        };
        let old_value = old.map_or(0, |rq| run_queue::raw::runq_from_ptr(rq).ix + 1);
        (old_value, new.is_some_and(|new| Some(new) != esdp.worker))
    }

    /// Claim priority queue `queue` of the dirty run queue of `kind` for a new entry; `false`
    /// when the process already has one there. A process struct reserved for the entry
    /// (`IN_RUNQ` set by the caller's state change) is released again then.
    // Port of erts/emulator/beam/erl_process.c:6532-6565 (fin_dirty_enq_s_change),
    // OTP-29.1.1. The reference count erts drops for a free process belongs to its own
    // refcounting of queued structs; a `ProcRef` entry holds its own reference.
    fn fin_dirty_enq_s_change(&self, pstruct_reserved: bool, prio: usize, kind: DirtyKind) -> bool {
        let qbit = 1_u32 << (prio as u32 + kind.xstate_prq_offset());
        if self.proc_xstate().fetch_or(qbit, Ordering::SeqCst) & qbit != 0 {
            if pstruct_reserved {
                let state = self
                    .proc_state()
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
        let old = self.proc_xstate().fetch_and(!qbit, Ordering::SeqCst);
        debug_assert!(old & qbit != 0);
    }

    /// `ERTS_PXSFLG_MAYBE_SELF_SIGS`: this process may have signals outstanding to itself.
    // Port of erts/emulator/beam/erl_process.h:1404-1406, OTP-29.1.1.
    fn set_maybe_self_sigs(&self) {
        self.proc_xstate()
            .fetch_or(pxsflg::MAYBE_SELF_SIGS, Ordering::Relaxed);
    }

    /// The scheduling bits of the process state word (`p->state`).
    fn run_state(&self) -> RunStateWord<'_> {
        RunStateWord(self.proc_state())
    }
    /// User priority (`ERTS_PSFLGS_GET_USR_PRIO(state)`).
    fn user_priority(&self) -> Priority {
        Priority::from_index(psflg::usr_prio(self.proc_state().load(Ordering::Acquire)) as u8)
    }

    /// `fetch_sys_task(c_p, state, &qmask, &prio)`: unlink the next system task under
    /// `ERTS_PROC_LOCK_STATUS`, unless the process has exclusively higher priority user work,
    /// and recompute the actual priority and `ERTS_PSFLG_SYS_TASKS` from what is left.
    /// `state` is the caller's last read of the state word; `delayed_qmask` is the `qmask` of
    /// `ERTS_PSD_DELAYED_GC_TASK_QS`, which only the process itself (main lock) reads. Returns
    /// the task with its priority, and the mask of the queues that still hold tasks.
    // Port of erts/emulator/beam/erl_process.c:10646-10786 (fetch_sys_task), OTP-29.1.1.
    pub fn fetch_sys_task(&self, state: u32, delayed_qmask: u32) -> FetchedSysTask {
        let mut slot = self.lock_status();
        let mut qmask = 0;
        let mut found = None;
        if let Some(queues) = self.sys_task_qs(&mut slot).as_mut() {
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
        let st_prio = ErtsProcSysTaskQs::highest_priority(qmask2).unwrap_or(3) as u32;
        // `unused_qs`: the queue set is freed with its last task, once STATUS is released.
        let unused_qs = if qmask == 0 {
            self.sys_task_qs(&mut slot).take()
        } else {
            None
        };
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
                .proc_state()
                .compare_exchange(a, n, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(current) => a = current,
            }
        }
        drop(slot);
        drop(unused_qs);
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
                .proc_state()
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
    pub fn set_user_priority(&self, nprio: Priority, delayed_qmask: u32) -> Priority {
        let nprio = nprio.index() as u32;
        let mut a = self.proc_state().load(Ordering::Relaxed);
        if psflg::usr_prio(a) == nprio {
            return Priority::from_index(nprio as u8);
        }
        let mut status = (a & psflg::ACTIVE_SYS != 0).then(|| self.lock_status());
        loop {
            let aprio = if a & (psflg::ACTIVE_SYS | psflg::DELAYED_SYS) == 0 {
                nprio
            } else {
                let status = status.get_or_insert_with(|| self.lock_status());
                let mut qmask = 0;
                if a & psflg::SYS_TASKS != 0 {
                    qmask |= self
                        .sys_task_qs(status)
                        .as_ref()
                        .map_or(0, |queues| queues.qmask());
                }
                if a & psflg::DELAYED_SYS != 0 {
                    qmask |= delayed_qmask;
                }
                ErtsProcSysTaskQs::highest_priority(qmask)
                    .map_or(nprio, |prio| nprio.min(prio as u32))
            };
            let n = (a & !(psflg::USR_PRIO_MASK | psflg::ACT_PRIO_MASK))
                | (nprio << psflg::USR_PRIO_OFFSET)
                | (aprio << psflg::ACT_PRIO_OFFSET);
            match self
                .proc_state()
                .compare_exchange(a, n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(previous) => return Priority::from_index(psflg::usr_prio(previous) as u8),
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

// Port of erts/emulator/beam/erl_ptab.h (ErtsPTab), OTP-29.1.1.
#[repr(align(64))]
pub(crate) struct ErtsPTab {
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
    /// One shared ordered list of invocation markers and deleted elements.
    list_deleted: parking_lot::Mutex<PtabListLog<Pid>>,
    /// `ptab->list.data.deleted.end != NULL`: a table-list BIF owns a marker in the list.
    /// Changed only under the write lock, so a remover holding it shared reads it without
    /// taking the list's mutex.
    list_active: AtomicBool,
}

// Port of erts/emulator/beam/erl_process.c (erts_proc), OTP-29.1.1.
static ERTS_PROC: OnceLock<ErtsPTab> = OnceLock::new();

#[inline(always)]
pub(crate) fn erts_proc() -> &'static ErtsPTab {
    ERTS_PROC.get().expect("erts_init_process has run")
}

// Port of erts/emulator/beam/erl_process.c (erts_init_process), OTP-29.1.1.
pub(crate) fn erts_init_process(capacity: u32, no_schedulers: usize) {
    assert!(capacity > 0 && capacity <= PID_LIMIT);
    // ethr_mutex_lib_late_init's reader groups (erts_thr_late_init), not the scheduler count.
    arinsal_term::set_reader_groups(crate::natives::erl_cpu_topology::reader_groups(
        no_schedulers,
    ));
    let ncpu = std::thread::available_parallelism().ok().map(usize::from);
    process_lock::flags::erts_init_proc_lock(ncpu, no_schedulers);
    assert!(ERTS_PROC.set(ErtsPTab::init_table(capacity)).is_ok());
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

impl ErtsPTab {
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_init_table), OTP-29.1.1.
    fn init_table(capacity: u32) -> Self {
        let lock = arinsal_term::FrequentReadRwLock::new(());
        let ids = PtabIdRing::new_table(arinsal_alloc::typed::ErtsAlcType::PROC_TABLE, capacity);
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
            lock,
            interval: AtomicU64::new(0),
            list_deleted: parking_lot::Mutex::new(PtabListLog::default()),
            list_active: AtomicBool::new(false),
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

    #[cfg(test)]
    /// Create a process with no code to run yet, the fields written into the allocated
    /// block (erl_create_process: alloc_process, then the fields in place).
    fn insert(
        &self,
        priority: Priority,
        run_queue: *mut (),
        static_flags: u32,
    ) -> Result<SpawnedProcess, Error> {
        self.insert_init(
            |slot| crate::Process::erl_create_process_fields(slot),
            |_, _| Ok::<(), std::convert::Infallible>(()),
            priority,
            run_queue,
            static_flags,
        )
        .map_err(|error| match error {
            SpawnInitError::Table(error) => error,
            SpawnInitError::Init(never) => match never {},
        })
    }

    /// Allocate a process struct, let `build` write its fields into the block and `init` set
    /// them up in place, then publish it in the table.
    ///
    /// Port of erts/emulator/beam/erl_process.c (erl_create_process: alloc_process takes the
    /// struct and its table entry, then the fields are initialized in place) and erl_ptab.c
    /// (erts_ptab_new_element), OTP-29.1.1. A failing `init` gives the identifier back.
    #[inline(always)]
    fn insert_init<E>(
        &self,
        build: impl for<'a> FnOnce(
            &'a mut std::mem::MaybeUninit<crate::Process>,
        ) -> &'a mut crate::Process,
        init: impl FnOnce(Pid, &mut CP<'_>) -> Result<(), E>,
        priority: Priority,
        run_queue: *mut (),
        static_flags: u32,
    ) -> Result<SpawnedProcess, SpawnInitError<E>> {
        self.insert_with_init(
            |slot| Ok(build(slot)),
            init,
            priority,
            run_queue,
            static_flags,
        )
    }

    /// Allocate the process block, prepare fallible inputs, then construct the fields directly
    /// in the process struct before the optional fallible in-place initialization.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process/alloc_process), OTP-29.1.1.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)] // The ErlSpawnOpts fields erl_create_process reads.
    fn insert_try_prepare_init<P, E>(
        &self,
        prepare: impl FnOnce() -> Result<P, E>,
        build: impl FnOnce(P, &mut std::mem::MaybeUninit<crate::Process>) -> &mut crate::Process,
        init: impl FnOnce(Pid, &mut CP<'_>) -> Result<(), E>,
        priority: Priority,
        run_queue: *mut (),
        static_flags: u32,
    ) -> Result<SpawnedProcess, SpawnInitError<E>> {
        self.insert_with_init(
            |slot| Ok(build(prepare()?, slot)),
            init,
            priority,
            run_queue,
            static_flags,
        )
    }

    #[inline(always)]
    fn insert_with_init<E>(
        &self,
        build: impl for<'a> FnOnce(
            &'a mut std::mem::MaybeUninit<crate::Process>,
        ) -> Result<&'a mut crate::Process, E>,
        init: impl FnOnce(Pid, &mut CP<'_>) -> Result<(), E>,
        priority: Priority,
        run_queue: *mut (),
        static_flags: u32,
    ) -> Result<SpawnedProcess, SpawnInitError<E>> {
        // Port of erts/emulator/beam/erl_process.c (alloc_process), OTP-29.1.1: allocate the
        // Process block before erts_ptab_new_element takes the table lock.
        let Some((process, context)) = ProcRef::new_with(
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
            |context| context.pid,
            // alloc_process: the fields are written straight into the allocated struct.
            build,
            |c_p, context| {
                init(context.pid, c_p)?;
                let abi = &mut c_p.heap_mut().abi;
                // erl_process.c (erl_create_process): static flags are set before publication.
                abi.static_flags = static_flags;
                abi.run_queue.store(run_queue, Ordering::Relaxed);
                *abi.state.get_mut() |= psflg::initial(priority.index() as u32);
                // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element), OTP-29.1.1:
                // `u.alive.started_interval` and `refc` 1 are set after `init_ptab_el`, just
                // before the element is published.
                proc_ref::raw::init_ptab_interval(abi, context.started_interval);
                *abi.refc.get_mut() = 1;
                Ok(())
            },
        ) else {
            return Err(SpawnInitError::Table(Error::Capacity));
        };
        let (process, main_lock) = match process {
            Ok(process) => process,
            Err(error) => {
                self.ids.release(context.data);
                return Err(SpawnInitError::Init(error));
            }
        };
        // Port of erts/emulator/beam/erl_process.c:12535 (alloc_process: "All proc locks are
        // locked by this thread" before the process is published), OTP-29.1.1: the creator
        // holds every lock `erts_proc_lock_init` took (early_init_process_struct) until
        // erl_create_process releases them and schedules the process.
        let mut main_lock = process.resume_main(main_lock);
        CP::new(&process, &mut main_lock).erl_create_process_group_leader();
        let main_lock = main_lock.keep_locked();
        // The table's reference is the `refc` 1 `alloc_process` set (erl_ptab.c
        // erts_ptab_new_element); the creator keeps `Process *` without a reference.
        let child = process.ptr();
        self.ids
            .process_slot_store(context.pix as u32, process.into_raw(), Ordering::Release);
        drop(context);
        Ok(SpawnedProcess::new(child, main_lock))
    }

    /// Run `f` on the process in slot `pix`. Thread progress keeps it alive: a managed thread
    /// passes no progress point meanwhile, and another thread delays progress.
    ///
    /// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw and the
    /// erts_thr_progress_unmanaged_delay of erts_proc_lookup_inc_refc), OTP-29.1.1.
    fn with_slot<R>(&self, pix: u32, f: impl FnOnce(&ProcRef) -> R) -> Option<R> {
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
    fn with_slot_range(&self, first: u32, limit: u32, mut f: impl FnMut(&ProcRef)) {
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
        mut f: impl FnMut(&ProcRef),
    ) -> u32 {
        self.with_slot_range_inner(first, limit, false, Some(max), &mut f)
    }

    /// Scan while the caller holds the table write lock, which prevents slot removal.
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    #[inline(never)]
    fn with_slot_range_ptab_locked(&self, first: u32, limit: u32, mut f: impl FnMut(&ProcRef)) {
        self.with_slot_range_inner(first, limit, true, None, &mut f);
    }

    #[inline(never)]
    fn with_slot_range_inner(
        &self,
        first: u32,
        limit: u32,
        ptab_locked: bool,
        max: Option<usize>,
        f: &mut impl FnMut(&ProcRef),
    ) -> u32 {
        let delay = (!ptab_locked).then(erts_thr_progress_unmanaged_delay);
        let limit = limit.min(self.ids.process_slot_count());
        let max = max.unwrap_or(usize::MAX);
        let mut pix = first.min(limit);
        let mut visited = 0;
        // Port of erts/emulator/beam/erl_ptab.c:1515 (erts_ptab_processes_next scan loop),
        // OTP-29.1.1: one load and compare per slot.
        'scan: for chunk in self.ids.process_slot_chunks(pix) {
            for slot in chunk {
                if pix >= limit || visited >= max {
                    break 'scan;
                }
                let raw = slot.load(Ordering::Acquire);
                if !raw.is_null() {
                    let _lookup = (!ptab_locked).then(thr_progress::LookupScope::enter);
                    // SAFETY: `raw` remains table-owned during the delay, and a later operation
                    // cannot release it until thread progress has passed this chunk, or until
                    // the caller releases the process-table write lock for a ptab list scan.
                    unsafe { ProcRef::with_borrowed(raw, &mut *f) };
                    visited += 1;
                }
                pix += 1;
            }
        }
        drop(delay);
        pix
    }

    /// Initialize a list invocation and scan its first chunk under one table lock.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_list / ptab_list_bif_engine), OTP-29.1.1.
    pub(crate) fn begin_ptab_list_chunk(
        &'static self,
        limit: u32,
        track_deletions: bool,
        reserve_ids: impl FnOnce(usize),
        mut append_pid: impl FnMut(Pid),
    ) -> (PtabListSnapshot, u64, usize) {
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
            if !track_deletions || process.started_interval() < interval {
                append_pid(process.pid());
            }
        });
        (
            PtabListSnapshot {
                table: self,
                marker,
                invocation_interval: interval,
            },
            interval,
            count,
        )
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
            if process.started_interval() < invocation_interval {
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

    fn load_slot(&self, pix: u32) -> Option<ProcRef> {
        if pix >= self.ids.process_slot_count() {
            return None;
        }
        self.with_slot(pix, ProcRef::clone)
    }

    fn lookup(&self, pid: Pid) -> Option<ProcRef> {
        self.load_slot(self.index(pid))
            .filter(|process| process.pid() == pid)
    }

    /// Move the table interval past `ic`, so an element created later never shares it.
    // Port of erts/emulator/beam/utils.c:3324 (ensure_later_interval_nob), OTP-29.1.1.
    fn ensure_later_interval_nob(&self, ic: u64) -> u64 {
        let curr = self.interval.load(Ordering::Relaxed);
        if curr > ic {
            return curr;
        }
        self.interval.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Run `f` on a live process without touching its reference count.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: thread
    // progress keeps the process struct alive during the lookup.
    fn with_live<R>(&self, pid: Pid, f: impl FnOnce(&ProcRef) -> R) -> Option<R> {
        self.with_slot(self.index(pid), |process| {
            (process.pid() == pid).then(|| f(process))
        })
        .flatten()
    }

    /// [`ErtsPTab::with_live`] for a caller that is a managed thread of this scheduler (a
    /// process running on a normal scheduler): it passes no progress point during `f`, so
    /// the lookup delays nothing and reads no thread-local, as `erts_proc_lookup_raw` does.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
    pub(crate) fn with_live_managed<R>(
        &self,
        pid: Pid,
        f: impl FnOnce(&ProcRef) -> R,
    ) -> Option<R> {
        debug_assert!(
            thr_progress::is_managed_thread(),
            "a managed lookup runs on a managed thread"
        );
        self.with_live_raw_word(pid.word(), f)
    }

    /// [`ErtsPTab::with_live_managed`] by the tagged pid word: `internal_pid_index` is the
    /// mask of the payload (`erts_ptab_id2pix`) and the element's `common.id` is compared with
    /// the word, as `erts_proc_lookup_raw` does.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1.
    fn with_live_raw_word<R>(&self, word: u64, f: impl FnOnce(&ProcRef) -> R) -> Option<R> {
        let pix = ((word >> 4) as usize) & self.pix_mask;
        ProcRef::with_slot_managed(self.process_slots, pix, word, f)
    }

    // Port of erts/emulator/beam/erl_process_lock.c (erts_proc_lookup_raw_inc_refc), OTP-29.1.1.
    fn lookup_raw_inc_refc(&self, pid: Pid) -> Option<ProcRef> {
        let _delay = erts_thr_progress_unmanaged_delay();
        self.with_live_raw_word(pid.word(), ProcRef::clone)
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
        let removed = log_active.then(|| self.load_slot(pix)).flatten();
        // `erts_atomic_set_relb(&ptab->r.o.tab[pix], ERTS_AINT_NULL)`: a plain release store.
        self.ids
            .process_slot_store(pix, std::ptr::null_mut(), Ordering::Release);
        if let Some(process) = removed {
            // save_deleted_element: the deletion is stamped with the current interval
            // (erts_current_interval_nob); only the list BIF steps it, never a delete.
            let entry = PtabListDeleted {
                index: self.index(pid),
                id: pid,
                started_interval: process.started_interval(),
                deleted_interval: self.interval.load(Ordering::Acquire),
            };
            self.list_deleted.lock().record(entry);
        }
        self.ids.release(pid.data());
        // The process table has no `release_element` (erl_process.c:765 erts_ptab_init_table
        // with NULL): the slot's reference is the process's own, which stays with the exiting
        // process through every later exit phase, yields and suspends included, and is
        // released at ERTS_CONTINUE_EXIT_DONE (Process::erts_proc_exit_free).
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

    fn test_next_id(&self, set: bool, next: u64) -> u64 {
        // Port of erts/emulator/beam/erl_ptab.c:1356 (erts_ptab_test_next_id), OTP-29.1.1.
        let _exclusive = self.lock.write();
        self.ids
            .test_next_id(set, next, |pix| self.slot_occupied(pix))
    }
}

/// Port of erts/emulator/beam/erl_process.c:3961 (enqueue_process), OTP-29.1.1: the low
/// priority level has no queue of its own.
fn queue_index(priority: usize) -> usize {
    priority.min(balance::PRIORITY_NORMAL)
}

pub use thr_progress::{
    debug_print_state as thread_progress_debug_print_state, thread_progress_wait,
};

/// `ERTS_PSFLGS_VOLATILE_HEAP` in the receiver's state: it is exiting, or a dirty scheduler
/// runs it or one of its system tasks, so its heap may be inconsistent whatever the main lock.
/// A sender tests it before and after `erts_proc_trylock(pp, ERTS_PROC_LOCK_MAIN)`; the main
/// lock itself excludes a scheduler running the process (it holds the lock for the slice).
// Port of erts/emulator/beam/erl_message.c:622-660 (erts_try_alloc_message_on_heap) and
// erl_process.h:1352 (ERTS_PSFLGS_VOLATILE_HEAP), OTP-29.1.1.
fn receiver_volatile_heap(process: &Process) -> bool {
    process.proc_state().load(Ordering::Acquire) & psflg::VOLATILE_HEAP != 0
}

// Emulator-wide scheduling statics initialized once in `erts_init_scheduling`.
// Port of erts/emulator/beam/erl_process.c (`erts_sched_thread_suggested_stack_size`,
// `sched_wakeup_other_params`), erl_vm.h (`CONTEXT_REDS`),
// and erl_thr_progress.c (`erts_thr_progress`), OTP-29.1.1.
static ERTS_CONTEXT_REDS: AtomicU32 = AtomicU32::new(CONTEXT_REDS_SYS);
static ERTS_SCHED_THREAD_SUGGESTED_STACK_SIZE: [AtomicUsize; 3] =
    [const { AtomicUsize::new(0) }; 3];
static SCHED_WAKEUP_OTHER_PARAMS: OnceLock<[WakeupOtherParams; 3]> = OnceLock::new();
static ERTS_THR_PROGRESS: OnceLock<Arc<thr_progress::ThrProgress>> = OnceLock::new();

#[inline(always)]
fn context_reds() -> u32 {
    ERTS_CONTEXT_REDS.load(Ordering::Relaxed)
}

/// `sched_wall_time_ts` from `erl_process.c:845-857` (native OS monotonic nanoseconds).
// Port of erts/emulator/beam/erl_process.c:845 (`sched_wall_time_ts`), OTP-29.1.1.
#[inline(always)]
fn sched_wall_time_ts() -> u64 {
    erl_time_sup::erts_os_monotonic_time() as u64
}

#[inline(always)]
pub(crate) fn erts_thr_progress() -> &'static Arc<thr_progress::ThrProgress> {
    ERTS_THR_PROGRESS
        .get()
        .expect("thread progress initialized")
}

/// Result of `try_steal_task(rq, &p)` when work was stolen or arrived on `rq`.
enum Stolen {
    /// A process to run now (`*result_proc` of `try_steal_task_from_victim`).
    Process(ProcPtr),
    /// Runnable work on `rq` (a stolen port or work enqueued on `rq` before `end_try_steal_task`).
    Work,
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

    fn is_empty(&self) -> bool {
        self.len == 0 && self.overflow.as_ref().is_none_or(VecDeque::is_empty)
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
struct DirtySignalHandlers {
    normal: ProcRef,
    high: ProcRef,
    max: ProcRef,
}

impl DirtySignalHandlers {
    fn for_priority(&self, priority: Priority) -> &ProcRef {
        match priority {
            Priority::Max => &self.max,
            Priority::High => &self.high,
            Priority::Normal | Priority::Low => &self.normal,
        }
    }
}

// Port of erts/emulator/beam/erl_init.c:2570-2597 (erl_start), OTP-29.1.1.
pub(crate) fn init_dirty_signal_handlers(normal: ProcRef, high: ProcRef, max: ProcRef) {
    raw::init_dirty_signal_handlers(DirtySignalHandlers { normal, high, max });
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
    /// The caller must yield and return its result.
    YieldDone,
    /// The requested scheduler count is invalid.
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
    blockers: ErtsProcList,
    change_queue: ErtsProcList,
}

// Port of erts/emulator/beam/erl_process.c (`schdlr_sspnd`), OTP-29.1.1.
struct ErtsSchedSuspend {
    mtx: raw::SchdlrSspndMtx,
    changing: AtomicU32,
    /// The SSI handoff orders accesses by schedulers holding `ERTS_SSI_FLG_MSB_EXEC`.
    last_msb_dirty_type: AtomicU8,
}

// Port of erts/emulator/beam/erl_init.c:1207 (erts_no_dirty_cpu_schedulers), OTP-29.1.1.
static ERTS_NO_DIRTY_CPU_SCHEDULERS: AtomicUsize = AtomicUsize::new(0);

struct SchedulerSuspend {
    online: SchedulerTypeCounts,
    current_online: SchedulerTypeCounts,
    active: SchedulerTypeCounts,
    chngq: ErtsProcList,
    changer: Term,
    normal_block: MultiSchedulingBlock,
    full_block: MultiSchedulingBlock,
}

impl SchedulerTypeCounts {
    const ZERO: Self = Self {
        normal: 0,
        dirty_cpu: 0,
        dirty_io: 0,
    };
}

impl MultiSchedulingBlock {
    const fn new() -> Self {
        Self {
            ongoing: false,
            blockers: ErtsProcList::new(),
            change_queue: ErtsProcList::new(),
        }
    }
}

impl ErtsSchedSuspend {
    /// The zero-initialized `static schdlr_sspnd` before erts_init_scheduling fills it in.
    const fn new() -> Self {
        Self {
            mtx: raw::SchdlrSspndMtx::new(SchedulerSuspend {
                online: SchedulerTypeCounts::ZERO,
                current_online: SchedulerTypeCounts::ZERO,
                active: SchedulerTypeCounts::ZERO,
                chngq: ErtsProcList::new(),
                changer: Term::atom(atoms::FALSE),
                normal_block: MultiSchedulingBlock::new(),
                full_block: MultiSchedulingBlock::new(),
            }),
            changing: AtomicU32::new(0),
            last_msb_dirty_type: AtomicU8::new(SchedulerType::DirtyIo as u8),
        }
    }

    /// Set the scheduler counts in `schdlr_sspnd`.
    // Port of erts/emulator/beam/erl_process.c (erts_init_scheduling: schdlr_sspnd
    // initialization), OTP-29.1.1.
    fn init(
        &'static self,
        workers: usize,
        online: usize,
        dirty_cpu: usize,
        dirty_cpu_online: usize,
        dirty_io: usize,
    ) {
        let mut changing = 0;
        if online != workers {
            changing |= SCHDLR_SSPND_CHNG_ONLN;
        }
        if dirty_cpu_online != dirty_cpu {
            changing |= SCHDLR_SSPND_CHNG_DCPU_ONLN;
        }
        let mut state = self.mtx.lock();
        state.online = SchedulerTypeCounts {
            normal: online,
            dirty_cpu: dirty_cpu_online,
            dirty_io,
        };
        state.current_online = SchedulerTypeCounts {
            normal: workers,
            dirty_cpu,
            dirty_io,
        };
        state.active = state.current_online;
        state.changer = Term::atom(if online == workers {
            atoms::FALSE
        } else {
            atoms::INIT
        });
        drop(state);
        self.changing.store(changing, Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_process.c (ErtsSchdlrSspndResume), OTP-29.1.1.
struct ErtsSchdlrSspndResume {
    changer: Option<Pid>,
    next: Option<Pid>,
    msb: ErtsProcList,
}

impl SchedulerSuspend {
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

// Port of erts/emulator/beam/erl_process.c:352-390 (dirty_count, dirty_active), OTP-29.1.1.
#[repr(align(64))]
struct DirtySchedulerCount {
    active: AtomicU32,
}

static DIRTY_COUNT: [DirtySchedulerCount; 2] = [const {
    DirtySchedulerCount {
        active: AtomicU32::new(0),
    }
}; 2];

fn dirty_active(kind: DirtyKind, add: i32) {
    let active = &DIRTY_COUNT[kind.index()].active;
    // The dirty run queue lock serializes changes to its active count.
    active.store(
        active.load(Ordering::Relaxed).wrapping_add_signed(add),
        Ordering::Relaxed,
    );
}

/// Resume and wake one dirty scheduler (`dcpu_sched_ix_resume_wake` / `dio_sched_ix_resume_wake`).
// Port of erts/emulator/beam/erl_process.c (`dcpu_sched_ix_resume_wake`,
// `dio_sched_ix_resume_wake`), OTP-29.1.1.
fn dirty_sched_ix_resume_wake(kind: DirtyKind, index: usize) {
    let esdp = match kind {
        DirtyKind::Cpu => erts_dirty_cpu_scheduler_ix(index),
        DirtyKind::Io => erts_dirty_io_scheduler_ix(index),
    };
    ssi::sched_resume_wake(esdp.ssi);
}

/// Suspend and wake one dirty scheduler (`dcpu_sched_ix_suspend_wake` / `dio_sched_ix_suspend_wake`).
// Port of erts/emulator/beam/erl_process.c (`dcpu_sched_ix_suspend_wake`,
// `dio_sched_ix_suspend_wake`), OTP-29.1.1.
fn dirty_sched_ix_suspend_wake(kind: DirtyKind, index: usize) {
    let esdp = match kind {
        DirtyKind::Cpu => erts_dirty_cpu_scheduler_ix(index),
        DirtyKind::Io => erts_dirty_io_scheduler_ix(index),
    };
    esdp.ssi
        .flags
        .fetch_or(ERTS_SSI_FLG_SUSPENDED, Ordering::AcqRel);
    ssi::ssi_wake(esdp.ssi);
}

/// `dcpu_sched_ix_wake`.
// Port of erts/emulator/beam/erl_process.c (dcpu_sched_ix_wake), OTP-29.1.1.
fn dirty_sched_ix_wake(kind: DirtyKind, index: usize) {
    let esdp = match kind {
        DirtyKind::Cpu => erts_dirty_cpu_scheduler_ix(index),
        DirtyKind::Io => erts_dirty_io_scheduler_ix(index),
    };
    ssi::ssi_wake(esdp.ssi);
}

fn alloc_dirty_sleep_info(threads: usize, online: usize) -> &'static [ErtsSchedulerSleepInfo] {
    // erl_process.c (erts_init_scheduling): permanent, aligned SSI array per dirty pool.
    Box::leak(
        (0..threads)
            .map(|index| {
                let flags = if index >= online {
                    ERTS_SSI_FLG_SUSPENDED
                } else {
                    0
                };
                ErtsSchedulerSleepInfo::new(flags)
            })
            .collect(),
    )
}

#[derive(Clone, Default)]
struct SchedulerAccountingSnapshot {
    active_ns: u64,
    total_ns: u64,
}

/// One normal scheduler's `sched_wall_time` fields.
// Port of erts/emulator/beam/erl_process.h (sched_wall_time) and erl_process.c:826,1227,
// OTP-29.1.1.
#[derive(Clone, Copy, Default)]
struct SchedWallTime {
    /// `u.need`: wall time or run queue utilization requires a timestamp at transitions.
    need: bool,
    enabled: bool,
    start: u64,
    working_total_ns: u64,
    working_start_ns: u64,
}

enum SchedulerWallTimeData {
    Normal(Cell<SchedWallTime>),
    Dirty(DirtySchedulerWallTime),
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
    // Port of erts/emulator/beam/erl_process.c:1227 (reply_sched_wall_time), OTP-29.1.1.
    fn set_enabled(&mut self, enabled: bool, utilization_balancing: bool) {
        if self.enabled == enabled {
            return;
        }
        if enabled {
            let ts = sched_wall_time_ts();
            *self = Self {
                need: true,
                enabled: true,
                start: ts,
                working_total_ns: 0,
                working_start_ns: 0,
            };
        } else {
            self.need = utilization_balancing;
            self.enabled = false;
        }
    }

    fn change_working(&mut self, ts: u64, working: bool) {
        if !self.enabled || (self.working_start_ns != SCHED_WTIME_IDLE) == working {
            return;
        }
        let rel = ts.wrapping_sub(self.start);
        if working {
            self.working_start_ns = rel;
        } else {
            self.working_total_ns = self
                .working_total_ns
                .wrapping_add(rel.saturating_sub(self.working_start_ns));
            self.working_start_ns = SCHED_WTIME_IDLE;
        }
    }

    fn snapshot(self) -> SchedulerAccountingSnapshot {
        if !self.enabled {
            return SchedulerAccountingSnapshot::default();
        }
        let total_ns = sched_wall_time_ts().wrapping_sub(self.start);
        let active_ns = if self.working_start_ns == SCHED_WTIME_IDLE {
            self.working_total_ns
        } else {
            self.working_total_ns
                .wrapping_add(total_ns.saturating_sub(self.working_start_ns))
        };
        SchedulerAccountingSnapshot {
            active_ns: active_ns.min(total_ns),
            total_ns,
        }
    }
}

/// Dirty scheduler wall time, read remotely using the `sched_wall_time.u.mod` seqlock.
// Port of erts/emulator/beam/erl_process.c (init_sched_wall_time, dirty_sched_wall_time_change,
// read_dirty_sched_wall_time), OTP-29.1.1.
pub(crate) struct DirtySchedulerWallTime {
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
            start_ns: sched_wall_time_ts(),
            working_total_ns: AtomicU64::new(0),
            working_start_ns: AtomicU64::new(SCHED_WTIME_IDLE),
        }
    }

    fn change_working(&self, now_ts: u64, working: bool) {
        let mut mod_seq = self.mod_seq.load(Ordering::Relaxed);
        debug_assert_eq!(mod_seq & 1, 0);
        mod_seq = mod_seq.wrapping_add(1);
        self.mod_seq.store(mod_seq, Ordering::Relaxed);
        fence(Ordering::Release);
        let ts = now_ts.wrapping_sub(self.start_ns);
        let started = self.working_start_ns.load(Ordering::Relaxed);
        if working {
            debug_assert_eq!(started, SCHED_WTIME_IDLE);
            self.working_start_ns.store(ts, Ordering::Relaxed);
        } else {
            debug_assert_ne!(started, SCHED_WTIME_IDLE);
            self.working_total_ns.store(
                self.working_total_ns
                    .load(Ordering::Relaxed)
                    .wrapping_add(ts.saturating_sub(started)),
                Ordering::Relaxed,
            );
            self.working_start_ns
                .store(SCHED_WTIME_IDLE, Ordering::Relaxed);
        }
        fence(Ordering::Release);
        self.mod_seq
            .store(mod_seq.wrapping_add(1), Ordering::Relaxed);
    }

    fn snapshot(&self, now_ts: u64) -> SchedulerAccountingSnapshot {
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
            let total_ns = now_ts.wrapping_sub(self.start_ns);
            let working_ns = if working_start == SCHED_WTIME_IDLE || total_ns < working_start {
                total
            } else {
                total.wrapping_add(total_ns.saturating_sub(working_start))
            };
            return SchedulerAccountingSnapshot {
                active_ns: working_ns.min(total_ns),
                total_ns,
            };
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:2400-2401 (debug wait globals), OTP-29.1.1.
static DEBUG_WAIT_COMPLETED_COUNT: AtomicU32 = AtomicU32::new(0);
static DEBUG_WAIT_COMPLETED_FLAGS: AtomicU32 = AtomicU32::new(0);

/// `struct debug_lop`: the later-op node and the `proc` it carries.
#[repr(C)]
struct DebugWaitLaterOp {
    later_op: ErtsThrPrgrLaterOp,
    proc: *mut (),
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
fn init_thr_debug_wait_completed(arg: *mut std::ffi::c_void) {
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
        let lop = debug_wait_raw::alloc_later_op(vproc);
        erts_schedule_thr_prgr_later_op(
            later_thr_debug_wait_completed,
            lop.as_ptr().cast(),
            debug_wait_raw::later_op_node(lop),
        );
    }
}

/// `setup_thr_debug_wait_completed`, run as misc aux work on every aux-work thread.
// Port of erts/emulator/beam/erl_process.c:2412-2457, OTP-29.1.1.
fn setup_thr_debug_wait_completed(arg: *mut std::ffi::c_void) {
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

// Port of erts/emulator/beam/erl_process.c:7868-8093 (suspend_scheduler), OTP-29.1.1.
fn scheduler_suspend_check(
    esdp: &ErtsSchedulerData,
    curr_online: &mut bool,
    entering: bool,
) -> u32 {
    let mut state = schdlr_sspnd().mtx.lock();
    if entering {
        let flags = ssi::sched_prep_spin_suspended(esdp.ssi, ERTS_SSI_FLG_SUSPENDED);
        if flags & ERTS_SSI_FLG_SUSPENDED == 0 {
            return flags;
        }
        *state.active.get_mut(esdp.sched_type) -= 1;
    }
    let resume = finish_scheduler_changes(&mut state, esdp, curr_online);
    let flags = esdp.ssi.flags.load(Ordering::Acquire);
    if *curr_online && flags & ERTS_SSI_FLG_SUSPENDED == 0 {
        scheduler_suspend_leave(&mut state, esdp.sched_type);
    }
    drop(state);
    schdlr_sspnd_resume_procs(resume);
    flags
}

// Port of erts/emulator/beam/erl_process.c:7877-7988 (suspend_scheduler), OTP-29.1.1.
fn finish_scheduler_changes(
    state: &mut SchedulerSuspend,
    esdp: &ErtsSchedulerData,
    curr_online: &mut bool,
) -> ErtsSchdlrSspndResume {
    let mut resume = ErtsSchdlrSspndResume {
        changer: None,
        next: None,
        msb: ErtsProcList::default(),
    };
    let changes = &schdlr_sspnd().changing;
    let changing = changes.load(Ordering::Relaxed);
    if changing & SCHDLR_SSPND_CHNG_NMSB != 0
        && state.normal_block.ongoing
        && state.active.normal == 1
    {
        changes.fetch_and(!SCHDLR_SSPND_CHNG_NMSB, Ordering::Relaxed);
        let mut pending = std::mem::take(&mut state.normal_block.change_queue);
        for plp in pending.iter() {
            state.normal_block.blockers.store_last(plp.proclist_copy());
        }
        resume.msb.append(&mut pending);
    }
    if changing & SCHDLR_SSPND_CHNG_MSB != 0
        && state.full_block.ongoing
        && state.active.normal == 1
        && state.active.dirty_cpu == 0
        && state.active.dirty_io == 0
    {
        changes.fetch_and(!SCHDLR_SSPND_CHNG_MSB, Ordering::Relaxed);
        // erl_process.c:7908-7912: begin switching between the scheduler types executing.
        let rq = runq(0);
        rq.set_rq_flag(balance::FLG_MSB_EXEC);
        rq.scheduler()
            .ssi
            .flags
            .fetch_or(ssi::ERTS_SSI_FLG_MSB_EXEC, Ordering::Relaxed);
        let mut pending = std::mem::take(&mut state.full_block.change_queue);
        for plp in pending.iter() {
            state.full_block.blockers.store_last(plp.proclist_copy());
        }
        pending.append(&mut resume.msb);
        resume.msb = pending;
    }
    let (online_flag, no) = match esdp.sched_type {
        SchedulerType::Normal => (SCHDLR_SSPND_CHNG_ONLN, esdp.no()),
        SchedulerType::DirtyCpu => (SCHDLR_SSPND_CHNG_DCPU_ONLN, esdp.dirty_no.unwrap().1 + 1),
        SchedulerType::DirtyIo => (0, 0),
    };
    if changing & online_flag != 0 {
        let online = *state.online.get_mut(esdp.sched_type);
        let now_online = no <= online;
        if now_online != *curr_online {
            *curr_online = now_online;
            let count = state.current_online.get_mut(esdp.sched_type);
            if now_online {
                *count += 1;
            } else {
                *count -= 1;
            }
            if *count == online {
                changes.fetch_and(!online_flag, Ordering::Relaxed);
                if esdp.sched_type == SchedulerType::Normal {
                    resume.changer = state.changer.as_pid_data().map(Pid::from_data);
                    resume.next = state.chngq.iter().next().map(erts_proclist_pid);
                    state.changer = Term::atom(if resume.next.is_some() {
                        atoms::TRUE
                    } else {
                        atoms::FALSE
                    });
                }
            }
        }
    }
    resume
}

// Port of erts/emulator/beam/erl_process.c:8068-8093 (suspend_scheduler), OTP-29.1.1.
fn scheduler_suspend_leave(state: &mut SchedulerSuspend, kind: SchedulerType) {
    *state.active.get_mut(kind) += 1;
    let changes = &schdlr_sspnd().changing;
    let changing = changes.load(Ordering::Relaxed);
    if changing & SCHDLR_SSPND_CHNG_MSB != 0
        && !state.full_block.ongoing
        && state.online.normal == state.active.normal
        && state.online.dirty_cpu == state.active.dirty_cpu
        && state.online.dirty_io == state.active.dirty_io
    {
        changes.fetch_and(!SCHDLR_SSPND_CHNG_MSB, Ordering::Relaxed);
    }
    if changing & SCHDLR_SSPND_CHNG_NMSB != 0
        && !state.normal_block.ongoing
        && state.online.normal == state.active.normal
    {
        changes.fetch_and(!SCHDLR_SSPND_CHNG_NMSB, Ordering::Relaxed);
    }
}

/// `schdlr_sspnd_resume_procs`: release one internal suspend and enqueue each process.
// Port of erts/emulator/beam/erl_process.c:7498 (`schdlr_sspnd_resume_procs`) and
// :7306 (`resume_process`: `--p->rcount`, then `change_proc_schedule_state` clearing
// `ERTS_PSFLG_SUSPENDED` and `add2runq`), OTP-29.1.1.
fn schdlr_sspnd_resume_procs(mut resume: ErtsSchdlrSspndResume) {
    for pid in [resume.changer, resume.next].into_iter().flatten() {
        schdlr_sspnd_resume_proc(pid);
    }
    while let Some(plp) = resume.msb.fetch_first() {
        schdlr_sspnd_resume_proc(erts_proclist_pid(&plp));
    }
}

// Port of erts/emulator/beam/erl_process.c:7483 (schdlr_sspnd_resume_proc), OTP-29.1.1.
fn schdlr_sspnd_resume_proc(pid: Pid) {
    if let Some(process) = erts_proc().lookup(pid) {
        resume_process(&process);
    }
}

/// `erts_resume(p, 0)`: release one suspend of `process` (`--p->rcount` under its lock)
/// and, when it was the last, clear `ERTS_PSFLG_SUSPENDED` and enqueue it if it is active
/// and not executing. A process still running when resumed is enqueued by its own
/// schedule-out, which finds it active and no longer suspended.
// Port of erts/emulator/beam/erl_process.c:9402 (erts_resume) and :7306 (resume_process:
// `--p->rcount`, change_proc_schedule_state(p, ERTS_PSFLG_SUSPENDED, 0, ...), add2runq),
// OTP-29.1.1.
fn resume_process(process: &ProcRef) {
    let mut status = process.lock_status();
    process.erts_resume_locked(&mut status);
}

/// `msb_runq_prio_bits`: the highest-priority work of normal run queue 0 and of the two
/// dirty run queues as one bit each (`ERTS_MSB_NONE_PRIO_BIT` when empty). A halting
/// emulator only runs port jobs on the normal scheduler, so it always selects it.
// Port of erts/emulator/beam/erl_process.c:7558 (msb_runq_prio_bits), OTP-29.1.1.
fn msb_runq_prio_bits() -> (u32, u32, u32) {
    if runq(0).flags.load(Ordering::Acquire) & balance::FLG_HALTING != 0 {
        return (MSB_HIGH_BIT, ERTS_MSB_NONE_PRIO_BIT, ERTS_MSB_NONE_PRIO_BIT);
    }
    let rq_flags = |rq: &run_queue::ErtsRunQueue| rq.flags.load(Ordering::Acquire);
    (
        msb_runq_prio_bit(rq_flags(runq(0))),
        msb_runq_prio_bit(rq_flags(dirty_run_queue(DirtyKind::Cpu))),
        msb_runq_prio_bit(rq_flags(dirty_run_queue(DirtyKind::Io))),
    )
}

/// `have_dirty_work`: both dirty run queues hold work (erts tests
/// `!(ERTS_EMPTY_RUNQ(cpu) || ERTS_EMPTY_RUNQ(io))`).
// Port of erts/emulator/beam/erl_process.c:7521 (have_dirty_work), OTP-29.1.1.
fn have_dirty_work() -> bool {
    let empty = |kind: DirtyKind| {
        dirty_run_queue(kind).flags.load(Ordering::Acquire)
            & (balance::RUNQ_QMASK | balance::FLG_MISC_OP)
            == 0
    };
    !(empty(DirtyKind::Cpu) || empty(DirtyKind::Io))
}

/// Run queue of scheduler 1 of `sched_type` (`exec_rq`).
fn msb_exec_runq(sched_type: SchedulerType) -> &'static run_queue::ErtsRunQueue {
    match sched_type {
        SchedulerType::Normal => runq(0),
        SchedulerType::DirtyCpu => dirty_run_queue(DirtyKind::Cpu),
        SchedulerType::DirtyIo => dirty_run_queue(DirtyKind::Io),
    }
}

/// While multi-scheduling is blocked, decide whether scheduler 1 of `sched_type` (which
/// holds `ERTS_SSI_FLG_MSB_EXEC`) hands execution to scheduler 1 of another type: a normal
/// scheduler hands over when dirty work of at least its priority is queued, a dirty
/// scheduler always hands back to the normal one (which must check I/O). On a hand-over
/// this scheduler's ssi goes from MSB_EXEC to SUSPENDED, the target's from SUSPENDED to
/// MSB_EXEC, and the target is woken. Returns whether this scheduler must suspend.
// Port of erts/emulator/beam/erl_process.c:7580 (msb_scheduler_type_switch), OTP-29.1.1.
fn msb_scheduler_type_switch(esdp: &ErtsSchedulerData) -> bool {
    let sched_type = esdp.sched_type;
    let last_msb_dirty_type = &schdlr_sspnd().last_msb_dirty_type;
    let (nrml_prio, dcpu_prio, dio_prio) = msb_runq_prio_bits();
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
            exec_type =
                if last_msb_dirty_type.load(Ordering::Relaxed) == SchedulerType::DirtyIo as u8 {
                    SchedulerType::DirtyCpu
                } else {
                    SchedulerType::DirtyIo
                };
        }
    }
    debug_assert_ne!(sched_type, exec_type);
    if exec_type != SchedulerType::Normal {
        last_msb_dirty_type.store(exec_type as u8, Ordering::Relaxed);
    } else if (nrml_prio == ERTS_MSB_NONE_PRIO_BIT)
        & ((dcpu_prio != ERTS_MSB_NONE_PRIO_BIT) | (dio_prio != ERTS_MSB_NONE_PRIO_BIT))
    {
        // Dirty work but an empty normal run queue: the normal scheduler must only check
        // I/O and come back here, so it is tricked into believing it has work to do.
        runq(0).set_rq_flag(balance::FLG_MISC_OP);
    }
    // Suspend this scheduler and wake scheduler 1 of the other type.
    let dbg_val = ssi::ssi_flags_read_bset(
        esdp.ssi,
        ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC,
        ERTS_SSI_FLG_SUSPENDED,
    );
    debug_assert!(dbg_val & ssi::ERTS_SSI_FLG_MSB_EXEC != 0);
    let exec_rq = msb_exec_runq(exec_type);
    let exec_ssi = exec_rq.scheduler().ssi;
    let dbg_val = ssi::ssi_flags_read_bset(
        exec_ssi,
        ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC,
        ssi::ERTS_SSI_FLG_MSB_EXEC,
    );
    debug_assert!(dbg_val & ERTS_SSI_FLG_SUSPENDED != 0);
    // wake_scheduler(exec_rq): ssi_wake of the run queue's scheduler.
    exec_rq.wake_scheduler();
    true
}

/// Port of erts/emulator/beam/erl_process.h:1367 (`ERTS_PROC_IN_DIRTY_STATE`), OTP-29.1.1:
/// queued on or executing on a dirty scheduler, and not running a system task or on a
/// normal scheduler.
fn in_dirty_state(process: &Process) -> bool {
    in_dirty_state_word(process.proc_state().load(Ordering::SeqCst))
}

/// `ERTS_PROC_IN_DIRTY_STATE(state)` of a state word the caller already read.
fn in_dirty_state_word(state: u32) -> bool {
    state & (psflg::DIRTY_WORK | psflg::DIRTY_RUNNING) != 0
        && state & (psflg::DIRTY_RUNNING_SYS | psflg::RUNNING_SYS | psflg::RUNNING) == 0
}

/// Port of erts/emulator/beam/erl_process.h:1378 (`ERTS_PROC_NEED_DIRTY_SIG_HANDLING`),
/// OTP-29.1.1: unhandled signals and a dirty state.
fn need_dirty_sig_handling(state: u32) -> bool {
    state & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0 && in_dirty_state_word(state)
}

/// Send the target pid to the dirty sys process for its priority.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:979 (notify_dirty_signal_handler), OTP-29.1.1.
fn notify_dirty_signal_handler(pid: Pid, state: u32, priority: Option<Priority>) {
    debug_assert_ne!(state & (psflg::DIRTY_WORK | psflg::DIRTY_RUNNING), 0);
    let Some(handlers) = raw::dirty_signal_handlers() else {
        return;
    };
    let priority = priority.unwrap_or_else(|| Priority::from_index(psflg::usr_prio(state) as u8));
    let handler = handlers.for_priority(priority);
    let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
    let mut message = erts_alloc_message_term(pid.into());
    message.set_from(from);
    let _ = handler.erts_queue_proc_message(0, from, message, None);
}

impl ProcRef {
    /// Queue the dispatcher's `am_system` message while holding the receiver's MSGQ lock.
    // Port of erts/emulator/beam/erl_trace.c (sys_msg_dispatcher_func, queue_proc_msg) and
    // erl_message.c (erts_queue_message), OTP-29.1.1.
    pub(crate) fn queue_dispatched_system_message(
        &self,
        new_message: impl FnOnce() -> MessageNode,
    ) -> bool {
        let msgq = self.lock_msgq();
        if self.proc_state().load(Ordering::Relaxed) & (psflg::FREE | psflg::EXITING) != 0 {
            return false;
        }
        let from = Term::atom(atoms::SYSTEM);
        let mut message = new_message();
        message.set_from(from);
        let mut chain = ErtsSignalInQueue::new_unbound();
        chain.init();
        chain.push_back_node(message);
        if self
            .queue_messages(self.proc_state(), from, &mut chain, 1, Some(msgq))
            .is_some()
        {
            self.erts_proc_notify_new_message(0);
        } else {
            // erl_message.c:425 (queue_messages): the run an exiting receiver drops.
            chain.erts_cleanup_messages::<Event>();
        }
        true
    }
}

impl Process {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1039
    // (erts_ensure_dirty_proc_signals_handled), OTP-29.1.1.
    fn erts_ensure_dirty_proc_signals_handled(
        &self,
        state: u32,
        priority: Option<Priority>,
        locks: ErtsProcLocks,
    ) {
        let pid = self.pid();
        if locks & process_lock::ERTS_PROC_LOCKS_ALL_MINOR == 0 {
            notify_dirty_signal_handler(pid, state, priority);
        } else {
            let tid = sched_data_key::erts_get_scheduler_id().max(1);
            misc_aux_work::schedule_owned(tid, move || {
                delayed_notify_dirty_signal_handler(ErtsDirtySignalHandlerNotification {
                    pid,
                    priority,
                });
            });
        }
    }
}

fn dirty_run_queue_lengths() -> [u64; 2] {
    [DirtyKind::Cpu, DirtyKind::Io].map(|kind| dirty_run_queue(kind).total_len().max(0) as u64)
}

/// Reads the dirty scheduler counters from the requester's scheduler, as
/// `reply_sched_wall_time` does for its one aggregate reply.
// Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time and
// read_dirty_sched_wall_time), OTP-29.1.1.
fn dirty_scheduler_wall_time_snapshots(include_dirty_io: bool) -> Vec<SchedulerWallTimeSnapshot> {
    let now_ts = sched_wall_time_ts();
    let mut scheduler = erts_no_schedulers() + 1;
    let mut snapshots = Vec::new();
    for esdp in erts_dirty_cpu_schedulers() {
        let snapshot = esdp.dirty_wall_time().snapshot(now_ts);
        snapshots.push(SchedulerWallTimeSnapshot {
            scheduler: u32::try_from(scheduler).unwrap_or(u32::MAX),
            working_ns: snapshot.active_ns,
            total_ns: snapshot.total_ns,
        });
        scheduler += 1;
    }
    if include_dirty_io {
        for esdp in erts_dirty_io_schedulers() {
            let snapshot = esdp.dirty_wall_time().snapshot(now_ts);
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
fn set_aux_work_flags_wakeup_tid(tid: usize, flags: u32) {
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

/// Queue one callback for `tid` and poke its SSI after the queue publication.
// Port of erts/emulator/beam/erl_process.c:1922-1944, OTP-29.1.1.
fn schedule_misc_aux_work_fn<F>(tid: usize, callback: F)
where
    F: FnOnce() + Send + 'static,
{
    misc_aux_work::schedule_owned(tid, callback);
}

/// Start the aux-work timer if there were requests before scheduler 1 created its wheel.
// Port of erts/emulator/beam/erl_process.c (erts_aux_work_timeout_late_init), OTP-29.1.1.
fn erts_aux_work_timeout_late_init(esdp: &ErtsSchedulerData) {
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
fn aux_work_timeout(esdp: &ErtsSchedulerData) {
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
fn erts_create_timer_wheel(esdp: &ErtsSchedulerData) -> &'static twheel::TimerWheel {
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
fn erts_notify_canceled_timer(esdp: &ErtsSchedulerData, rsid: usize) {
    debug_assert!(rsid != 0);
    let flags = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
    if esdp.sched_type == SchedulerType::Normal {
        esdp.schedule_aux_work_wakeup(rsid, flags);
    } else {
        ssi::set_aux_work_flags_wakeup_relb(&ssi::aligned_sched_sleep_info()[rsid], flags);
    }
}

/// `queue_canceled_timer(esdp, rsched_id, tmr)`: link into the owning scheduler's service.
// Port of erts/emulator/beam/erl_hl_timer.c:1769-1775, OTP-29.1.1.
fn queue_canceled_timer(esdp: &ErtsSchedulerData, rsched_id: usize, timer: TimerPtr) {
    // erl_process.c (init_scheduler_data): dirty schedulers have esdp->no == 0.
    let source_scheduler_no = esdp.scheduler_id().unwrap_or(0);
    if timer::queue_canceled_timer(
        erts_scheduler_ix(rsched_id - 1),
        source_scheduler_no,
        rsched_id,
        timer,
    ) {
        erts_notify_canceled_timer(esdp, rsched_id);
    }
}

// Port of erts/emulator/beam/erl_process.c:15240 (erts_halt), OTP-29.1.1.
fn begin_halt(code: i32, timeout: Option<(u64, TimerCallback)>) {
    if !crate::drv::halt::begin(erts_no_schedulers()) {
        return;
    }
    // erts_halt: erts_start_timer_callback(tmo, erts_halt_flush_timeout_callback, NULL).
    if let Some((ms, callback)) = timeout {
        start_timer_callback_global(ms, callback, 0);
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
        crate::port::erts_port().for_each(|handle| {
            let port = handle;
            if port.can_reap() {
                port.serialized(|| {
                    if handle.registered_atom() != Some(arinsal_term::atoms::HEART_PORT)
                        && port.set_halt()
                    {
                        crate::port::erts_deliver_port_exit(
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

/// Dispatch queued work in the OTP SSI flag order. Returns the work that can continue at
/// once; work waiting for thread progress keeps its SSI flag but is not returned, so the
/// caller sleeps until the progress wakeup its handler requested.
// Port of erts/emulator/beam/erl_process.c:2665 (handle_aux_work), OTP-29.1.1.
#[must_use]
fn handle_aux_work(
    esdp: Option<&ErtsSchedulerData>,
    aux_work_data: &ErtsAuxWorkData,
    alloc_data: &arinsal_alloc::ErtsThrAllocData,
    alcu_blockscan: &crate::natives::erts_debug::ErtsAlcuBlockscanYieldData,
    managed: &thr_progress::ManagedThread,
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
        aux_work = handle_allocator_dd(aux_work_data, alloc_data, managed, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_DD_THR_PRGR != 0 {
        aux_work = handle_allocator_dd_thr_progress(aux_work_data, alloc_data, managed, aux_work);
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
    // Only normal schedulers own a timer service (erts sets CNCLD_TMRS on rsid >= 1).
    if tid != 0 && aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS != 0 {
        aux_work = handle_canceled_timers(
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
        aux_work = handle_canceled_timers_thr_prgr(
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
        aux_work = handle_async_ready(aux_work_data, tid, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    // ASYNC_READY must be before ASYNC_READY_CLEAN.
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_ASYNC_READY_CLEAN != 0 {
        aux_work = handle_async_ready_clean(aux_work_data, managed, tid, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR != 0 {
        aux_work = handle_misc_aux_work_thr_prgr(aux_work_data, managed, aux_work);
        if aux_work & !ignore == 0 {
            return aux_work;
        }
    }
    ignore |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
    if aux_work & ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC != 0 {
        let (state, progress) = aux_work_raw::handle_misc_aux_work(aux_work_data);
        aux_work = misc_aux_work_clean(
            aux_work_data,
            managed,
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
        aux_work = handle_mseg_cache_check(tid, aux_work);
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
fn handle_misc_aux_work_thr_prgr(
    aux_work_data: &ErtsAuxWorkData,
    managed: &thr_progress::ManagedThread,
    aux_work: u32,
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
    unset_aux_work_flags_tid(tid, flag);
    aux_work_data.misc_thr_prgr.set(None);
    let (state, progress) = aux_work_raw::misc_aux_work_clean(aux_work_data);
    misc_aux_work_clean(aux_work_data, managed, aux_work & !flag, state, progress)
}

/// Applies the `misc_aux_work_clean` result to SSI flags and thread-progress wakeups.
// Port of erts/emulator/beam/erl_process.c:1845-1861 (misc_aux_work_clean), OTP-29.1.1.
fn misc_aux_work_clean(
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
            set_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC);
            aux_work |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;
        }
        thr_queue::CleanState::NeedThrProgress => {
            let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC_THR_PRGR;
            set_aux_work_flags_tid(tid, flag);
            aux_work_data.misc_thr_prgr.set(Some(thr_progress));
            thr_progress::haw_thr_prgr_soft_wakeup(
                thr_progress::raw::aux_work_later_mut(aux_work_data.later_cell()),
                managed,
                thr_progress,
            );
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
fn handle_async_ready_clean(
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
    match crate::drv::erts_async_ready_clean(aux_work_data.async_ready_queue.get()) {
        AsyncReadyClean::Clean => {
            unset_aux_work_flags_tid(tid, flag);
            aux_work & !flag
        }
        AsyncReadyClean::Dirty => aux_work,
        AsyncReadyClean::NeedThrProgress(target) => {
            aux_work_data.async_ready_thr_prgr.set(Some(target));
            thr_progress::haw_thr_prgr_soft_wakeup(
                thr_progress::raw::aux_work_later_mut(aux_work_data.later_cell()),
                managed,
                target,
            );
            aux_work & !flag
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:2057 (handle_fix_alloc), OTP-29.1.1.
fn handle_fix_alloc(tid: usize, mut aux_work: u32) -> u32 {
    let fix_alloc = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM
        | ssi_aux_work_flags::ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
    ssi::unset_aux_work_flags_mb(&ssi::aligned_sched_sleep_info()[tid], fix_alloc);
    aux_work &= !fix_alloc;
    let res = arinsal_alloc::typed::erts_alloc_fix_alloc_shrink(tid, aux_work);
    if res != 0 {
        set_aux_work_flags_tid(tid, res);
        aux_work |= res;
    }
    aux_work
}

// Port of erts/emulator/beam/erl_process.c (handle_mseg_cache_check), OTP-29.1.1.
fn handle_mseg_cache_check(tid: usize, aux_work: u32) -> u32 {
    let flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MSEG_CACHE_CHECK;
    ssi::unset_aux_work_flags_mb(&ssi::aligned_sched_sleep_info()[tid], flag);
    arinsal_alloc::mseg::erts_mseg_cache_check();
    aux_work & !flag
}

// Port of erts/emulator/beam/erl_process.c:2200-2230 (handle_canceled_timers) and
// erl_hl_timer.c:1753-1766 (erts_handle_canceled_timers), OTP-29.1.1.
fn handle_canceled_timers(
    esdp: &ErtsSchedulerData,
    aux_work_data: &ErtsAuxWorkData,
    managed: &thr_progress::ManagedThread,
    mut aux_work: u32,
) -> u32 {
    const CANCELED_TIMER_LIMIT: usize = 100;
    let tid = aux_work_data.sched_id;
    let canceled_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS;
    let thr_progress_flag = ssi_aux_work_flags::ERTS_SSI_AUX_WORK_CNCLD_TMRS_THR_PRGR;
    ssi::unset_aux_work_flags_mb(aux_work_data.ssi, canceled_flag);
    aux_work &= !canceled_flag;
    let service = esdp
        .timer_service()
        .expect("normal scheduler canceled-timer work has a timer service");
    let work = timer::handle_canceled_queue(
        &service.canceled_queue,
        service,
        erts_thr_progress(),
        managed,
        true,
        CANCELED_TIMER_LIMIT,
        |timer| service.cleanup_canceled(esdp, timer),
    );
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
        let wakeup = work
            .earliest_thr_progress
            .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
        aux_work_data.cncld_tmrs_thr_prgr.set(Some(wakeup));
        set_aux_work_flags_tid(tid, thr_progress_flag);
        thr_progress::haw_thr_prgr_soft_wakeup(
            thr_progress::raw::aux_work_later_mut(aux_work_data.later_cell()),
            managed,
            wakeup,
        );
    }
    aux_work
}

// Port of erts/emulator/beam/erl_process.c:2234-2270
// (handle_canceled_timers_thr_prgr), OTP-29.1.1.
fn handle_canceled_timers_thr_prgr(
    esdp: &ErtsSchedulerData,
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
        .timer_service()
        .expect("normal scheduler canceled-timer progress has a timer service");
    let work = timer::handle_canceled_queue(
        &service.canceled_queue,
        service,
        erts_thr_progress(),
        managed,
        true,
        CANCELED_TIMER_LIMIT,
        |timer| service.cleanup_canceled(esdp, timer),
    );
    if work.more_work {
        set_aux_work_flags_tid(tid, canceled_flag);
        unset_aux_work_flags_tid(tid, thr_progress_flag);
        return (aux_work & !thr_progress_flag) | canceled_flag;
    }
    if work.need_thr_progress {
        let wakeup = work
            .earliest_thr_progress
            .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
        aux_work_data.cncld_tmrs_thr_prgr.set(Some(wakeup));
        thr_progress::haw_thr_prgr_soft_wakeup(
            thr_progress::raw::aux_work_later_mut(aux_work_data.later_cell()),
            managed,
            wakeup,
        );
    } else {
        unset_aux_work_flags_tid(tid, thr_progress_flag);
        aux_work_data.cncld_tmrs_thr_prgr.set(None);
    }
    aux_work & !thr_progress_flag
}

// Port of erts/emulator/beam/erl_process.c:2101-2135 (handle_delayed_dealloc), OTP-29.1.1.
fn handle_allocator_dd(
    aux_work_data: &ErtsAuxWorkData,
    alloc_data: &arinsal_alloc::ErtsThrAllocData,
    managed: &thr_progress::ManagedThread,
    mut aux_work: u32,
) -> u32 {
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
        let wakeup = status
            .earliest_thr_progress
            .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
        aux_work_data.dd_thr_prgr.set(Some(wakeup));
        flags.fetch_or(thr_progress_flag, Ordering::Relaxed);
        thr_progress::haw_thr_prgr_soft_wakeup(
            thr_progress::raw::aux_work_later_mut(aux_work_data.later_cell()),
            managed,
            wakeup,
        );
    }
    aux_work & !dd_flag
}

// Port of erts/emulator/beam/erl_process.c:2141-2182 (handle_delayed_dealloc_thr_prgr),
// OTP-29.1.1.
fn handle_allocator_dd_thr_progress(
    aux_work_data: &ErtsAuxWorkData,
    alloc_data: &arinsal_alloc::ErtsThrAllocData,
    managed: &thr_progress::ManagedThread,
    aux_work: u32,
) -> u32 {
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
        let wakeup = status
            .earliest_thr_progress
            .unwrap_or_else(|| thr_progress::erts_thr_progress_later(managed));
        aux_work_data.dd_thr_prgr.set(Some(wakeup));
        thr_progress::haw_thr_prgr_soft_wakeup(
            thr_progress::raw::aux_work_later_mut(aux_work_data.later_cell()),
            managed,
            wakeup,
        );
    } else {
        flags.fetch_and(!thr_progress_flag, Ordering::Relaxed);
    }
    aux_work & !thr_progress_flag
}

fn wake_waiting(pid: Pid) -> bool {
    let Some(process) = erts_proc().lookup(pid) else {
        return false;
    };
    process.schedule_process(None, 0)
}

impl Process {
    /// `profile_runnable_proc(p, status)` of `process`: reads `p->current` and `p->i` without
    /// the main lock, as the callers hold at most `ERTS_PROC_LOCK_STATUS`.
    // Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc), OTP-29.1.1.
    pub(crate) fn profile_runnable_proc(&self, active: bool) {
        let delay = erts_thr_progress_unmanaged_delay();
        let exiting = self.proc_state().load(Ordering::Relaxed) & psflg::EXITING != 0;
        let (current, i) = proc_ref::raw::code_location(self);
        crate::natives::misc::profile_runnable_proc(self.pid(), exiting, current, i, active, delay);
    }

    /// `change_proc_schedule_state(p, clear, set, ...)`: the state change, with the runnable
    /// process profile of a process it made runnable sent under `ERTS_PROC_LOCK_STATUS`, which
    /// keeps the events of one process in order. `status_locked`: the caller holds it.
    // Port of erts/emulator/beam/erl_process.c:6899-7005 (change_proc_schedule_state:
    // `lock_status = prof_runnable_procs && !(locks & ERTS_PROC_LOCK_STATUS)`), OTP-29.1.1.
    #[inline]
    fn change_proc_schedule_state(&self, clear: u32, set: u32, status_locked: bool) -> StateChange {
        let profiled = crate::natives::misc::profile_runnable_procs();
        let _status = (profiled && !status_locked).then(|| self.lock_status());
        let change = self.run_state().change_proc_schedule_state(clear, set);
        if profiled && change.activated() {
            self.profile_runnable_proc(true);
        }
        change
    }
}

impl ProcRef {
    /// `schedule_process(p, in_state, locks)`: `change_proc_schedule_state(p, 0,
    /// ERTS_PSFLG_ACTIVE, ...)` starting from `in_state` (the word the caller read, `None`
    /// when it read none), then `add2runq` of the entry it decided at the priority it decided.
    /// Whether an entry was made.
    // Port of erts/emulator/beam/erl_process.c:7006-7024 (schedule_process,
    // erts_schedule_process), OTP-29.1.1. Out of line as erts_schedule_process is; the
    // state change and add2runq are inline in it.
    #[inline(never)]
    fn schedule_process(&self, in_state: Option<u32>, locks: ErtsProcLocks) -> bool {
        let profiled = crate::natives::misc::profile_runnable_procs();
        let status = (profiled && locks & ERTS_PROC_LOCK_STATUS == 0).then(|| self.lock_status());
        let change = self.run_state().wake(in_state);
        if profiled && change.activated() {
            self.profile_runnable_proc(true);
        }
        drop(status);
        let queued = change.enqueue.is_some();
        self.add2runq(change.enqueue, change.enq_prio());
        queued
    }
}

impl Process {
    /// Run queue a process with a normal-queue entry joins: its own run queue
    /// (`p->run_queue`), unless it is unbound and the migration paths tell that run queue to
    /// emigrate; the paths also carry the evacuation of offline run queues and of the run
    /// queues a multi-scheduling block suspends (change_no_used_runqs).
    // Port of erts/emulator/beam/erl_process.c:6631-6684 (select_enqueue_run_queue, the
    // ERTS_ENQUEUE_NORMAL_QUEUE case: erts_get_runq_proc, erts_check_emigration_need,
    // erts_try_change_runq_proc), OTP-29.1.1.
    #[inline]
    fn select_enqueue_run_queue(
        &self,
        enq_prio: usize,
        managed: bool,
    ) -> &'static run_queue::ErtsRunQueue {
        let (runq, bound) = self.get_runq_proc();
        let runq = run_queue::raw::runq_from_ptr(runq);
        if bound {
            return runq;
        }
        let target = if managed {
            balance::erts_check_emigration_need_managed(runq, enq_prio)
        } else {
            balance::erts_check_emigration_need(runq, enq_prio)
        };
        match target {
            Some(target) if self.try_change_runq_proc(target) => target,
            Some(_) => run_queue::raw::runq_from_ptr(self.get_runq_proc().0),
            None => runq,
        }
    }
}

/// Normal scheduler running on the current thread, if any: `esdp->no - 1` of
/// `erts_get_scheduler_data()`.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data), OTP-29.1.1.
fn current_worker() -> Option<usize> {
    erts_get_scheduler_data(|esdp| esdp.worker).flatten()
}

/// Transfer one entry per flagged priority using the scheduler's published path.
/// The destination is locked on entry and return.
// Port of erts/emulator/beam/erl_process.c:4115 (immigrate), OTP-29.1.1.
// Out of line, as immigrate is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn immigrate(rq: &mut run_queue::RqHold<'_>, path: &balance::MigrationPath) {
    rq.unlock();
    let mut priorities = (path.flags & balance::IMMIGRATE_QMASK) >> balance::IMMIGRATE_SHFT;
    while priorities != 0 {
        let prio = priorities.trailing_zeros() as usize;
        priorities &= priorities - 1;
        let Some(from) = balance::check_immigration_need(rq.run_queue(), path, prio) else {
            continue;
        };
        let mut source = from.lock();
        if prio == balance::PORT_PRIO_LEVEL {
            let Some(port) = source.pop_port() else {
                continue;
            };
            let pp = port_ref(&port);
            pp.run_queue().set(rq.run_queue());
            drop(source);
            let destination = run_queue::erts_port_runq(pp);
            rq.set_locked(destination);
            rq.locked().enqueue_port(port);
        } else {
            // Low and normal share a list; move the first eligible entry of this priority.
            let Some(process) = source.immigrate(prio, rq.run_queue()) else {
                continue;
            };
            drop(source);
            rq.lock();
            rq.locked().enqueue_process(prio, process);
        }
        if priorities == 0 {
            return;
        }
        rq.unlock();
    }
    rq.lock();
}

/// Queue a one-shot operation on the current run queue, redirected during evacuation.
// Port of erts/emulator/beam/erl_process.c:12018-12052 (erts_schedule_misc_op), OTP-29.1.1.
fn schedule_misc_op_global(callback: run_queue::raw::MiscCallback, arg: usize) {
    let op = run_queue::raw::MiscOp::new(callback, arg);
    let rq = balance::misc_op_run_queue(current_worker());
    rq.schedule_misc_op(op);
    rq.erts_notify_inc_runq();
}

/// Execute the first port of this scheduler's run queue, if any.
///
/// Port of erts/emulator/beam/erl_port_task.c:1677 (erts_port_task_execute: pop_port,
/// re-enqueue and ERTS_PORT_REDUCTIONS_EXECUTED), OTP-29.1.1.
// Out of line, as erts_port_task_execute is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn execute_port(esdp: &ErtsSchedulerData, rq: &mut run_queue::RqHold<'_>) {
    let id = rq.run_queue().ix;
    let Some(port) = rq.locked().pop_port() else {
        return;
    };
    rq.unlock();
    // Port of erts/emulator/beam/erl_port_task.c:1704 (`*curr_port_pp = pp`), OTP-29.1.1.
    let pp = port_ref(&port);
    debug_assert!(esdp.current_port.get().is_null());
    esdp.current_port.set(pp.as_port_head());
    crate::msacc::erts_msacc_set_state(MsaccState::Port);
    let crate::drv::ports::PortExecution { active, reds } = pp.execute(id);
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    // Port of erts/emulator/beam/erl_port_task.c:1881 (`*curr_port_pp = NULL`), OTP-29.1.1.
    debug_assert_eq!(esdp.current_port.get(), pp.as_port_head());
    esdp.current_port.set(std::ptr::null());
    rq.lock();
    if active {
        if let Some(target) =
            balance::erts_check_emigration_need_managed(rq.run_queue(), balance::PORT_PRIO_LEVEL)
        {
            pp.run_queue().set(target);
            rq.unlock();
            let mut destination = run_queue::erts_port_runq(pp);
            destination.enqueue_port(port);
            let target = destination.run_queue();
            drop(destination);
            // Emigrate port; no need to notify ourselves about an increase in our own
            // run queue.
            target.erts_notify_inc_runq();
            rq.lock();
        } else {
            rq.locked().enqueue_port(port);
        }
    }
    let reds = reds.max(0);
    // Port of erts/emulator/beam/erl_port_task.c:1917 (`scheduler->reductions += reds`).
    esdp.add_reductions(reds as u64);
    let rq = rq.run_queue();
    rq.reductions_executed(balance::PORT_PRIO_LEVEL, i64::from(reds));
    rq.add_wakeup_other_reds(reds as u32);
    esdp.add_check_time_reds(reds as u32);
}

/// Move the first port of run queue `from` to run queue `to`.
///
/// Port of erts/emulator/beam/erl_process.c:4351-4372
/// (evacuate_run_queue) port parts, OTP-29.1.1.
fn move_port(from: &run_queue::ErtsRunQueue, to: &run_queue::ErtsRunQueue) -> bool {
    let mut source = from.lock();
    let Some(port) = source.pop_port() else {
        return false;
    };
    port_ref(&port).run_queue().set(to);
    drop(source);
    to.lock().enqueue_port(port);
    true
}

/// Port of erts/emulator/beam/erl_process.c:4640-4715 (try_steal_task), OTP-29.1.1:
/// entered and returned with `own_rq` locked. Marks `own_rq` empty, unlocks it, searches
/// inactive then active victims via [`check_possible_steal_victim`], retries contended
/// victims while non-empty queues exist, and at `end_try_steal_task` relocks `own_rq` and
/// checks whether work arrived in the meantime.
// Out of line, as try_steal_task is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn try_steal_task(own_rq: &mut run_queue::RqHold<'_>) -> Option<Stolen> {
    let rq = own_rq.run_queue();
    let old = rq.empty_runq();
    if old & balance::FLG_SUSPENDED != 0 {
        return None;
    }
    own_rq.unlock();
    let id = rq.ix;
    let (active, used) = balance::no_runqs();
    let active = active.min(used);
    // Port of erts/emulator/beam/erl_process.c:4658-4662, OTP-29.1.1: no victim when every
    // run queue is out of work or this queue is inactive.
    if balance::no_empty_run_queues() >= used as i32 || id >= active {
        own_rq.lock();
        return rq.has_runnable_work().then_some(Stolen::Work);
    }
    // Victims skipped because their scheduler was in schedule() (erts: trylock EBUSY).
    let mut contended = ContendedRunQueues::new();
    if active < used {
        let no = used - active;
        let stop = active + id % no;
        let mut vix = stop;
        loop {
            if let Some(found) = check_possible_steal_victim(own_rq, vix, &mut contended) {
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
        if let Some(found) = check_possible_steal_victim(own_rq, vix, &mut contended) {
            return Some(found);
        }
    }
    // Port of erts/emulator/beam/erl_process.c:4701-4709: check `!EQUEUE_ISEMPTY` before
    // loading `no_empty_run_queues` so empty steals avoid an extra global atomic load.
    while !contended.is_empty() && balance::no_empty_run_queues() < used as i32 {
        let vix = contended.pop_front().expect("contended victim");
        if let Some(found) = check_possible_steal_victim(own_rq, vix, &mut contended) {
            return Some(found);
        }
    }
    // `end_try_steal_task`: relock `rq` and return `runq_got_work_to_execute(rq)`.
    own_rq.lock();
    rq.has_runnable_work().then_some(Stolen::Work)
}

/// Port of erts/emulator/beam/erl_process.c:4623-4637 (check_possible_steal_victim),
/// OTP-29.1.1: read `vrq->flags` once, skip idle victims, queue contended victims on
/// `trylock` failure, and pass `flags` directly to [`try_steal_task_from_victim`].
#[inline]
fn check_possible_steal_victim(
    own_rq: &mut run_queue::RqHold<'_>,
    vix: usize,
    contended: &mut ContendedRunQueues,
) -> Option<Stolen> {
    let vrq = runq(vix);
    let flags = vrq.flags.load(Ordering::Acquire);
    if !balance::runq_got_work_to_execute_flags(flags) {
        return None;
    }
    let Some(victim) = vrq.try_lock() else {
        contended.push_back(vix);
        return None;
    };
    try_steal_task_from_victim(own_rq, victim, flags)
}

/// Port of erts/emulator/beam/erl_process.c:4468-4618 (try_steal_task_from_victim),
/// OTP-29.1.1: steal half of the highest priority queue of the victim, at least one
/// and at most 100 processes, run the first and queue the rest here. A victim without
/// processes gives up its first runnable port instead.
fn try_steal_task_from_victim(
    own_rq: &mut run_queue::RqHold<'_>,
    mut victim: run_queue::LockedRunQueue<'_>,
    flags: u32,
) -> Option<Stolen> {
    let own = own_rq.run_queue();
    let vrq = victim.run_queue();
    let mut procs_qmask = if own.flags.load(Ordering::Relaxed) & balance::FLG_HALTING != 0 {
        0
    } else {
        flags & balance::PROC_QMASK
    };
    while let Some((queue, qbit)) = first_process_queue(procs_qmask) {
        procs_qmask &= !qbit;
        let mut len = vrq.len(queue);
        if queue == balance::PRIORITY_NORMAL {
            len += vrq.len(balance::PRIORITY_LOW);
        }
        if len == 0 {
            continue;
        }
        let max = (len as usize).div_ceil(2).min(100);
        // Bound processes stay (erts_try_change_runq_proc refuses them).
        let mut chain = victim.take_chain(queue, max, own);
        if chain.is_empty() {
            continue;
        }
        drop(victim);
        let first = chain.pop_first().expect("stolen run-queue process");
        own_rq.lock();
        if !chain.is_empty() {
            // One lock of the thief's queue for the whole chain (erts_runq_lock(rq) after the
            // victim is unlocked).
            own_rq.locked().append_chain(chain);
        }
        return Some(Stolen::Process(first));
    }
    // Port of erts/emulator/beam/erl_process.c:4603-4614 (check for a runnable port to
    // steal), OTP-29.1.1.
    if let Some(port) = victim.pop_port() {
        port_ref(&port).run_queue().set(own);
        drop(victim);
        own_rq.lock();
        own_rq.locked().enqueue_port(port);
        return Some(Stolen::Work);
    }
    drop(victim);
    None
}

/// Run queue for a child created without a local parent: the creating normal scheduler's
/// run queue, or `ERTS_RUNQ_IX(0)` from a non-scheduler thread.
// Port of erts/emulator/beam/erl_process.c:12525-12531 (erl_create_process) and
// erl_process.h:2803-2809 (erts_get_runq_current), OTP-29.1.1.
fn creator_run_queue() -> &'static run_queue::ErtsRunQueue {
    erts_get_scheduler_data(|esdp| esdp.worker.map(|_| esdp.run_queue))
        .flatten()
        .unwrap_or_else(|| runq(0))
}

// Port of erts/emulator/beam/erl_process.c:5476-5510 (change_no_used_runqs), OTP-29.1.1.
fn evacuate_run_queue(source: &run_queue::ErtsRunQueue, sbp: &mut run_queue::RunPrioQueue) {
    // Port of erts/emulator/beam/erl_process.c:4305 (evacuate_run_queue), OTP-29.1.1: each
    // entry goes to the run queue the migration path of its priority names
    // (`mp->misc_evac_runq` for misc ops, `mp->prio[prio].runq` for ports/procs).
    let worker = source.ix;
    // Port of erts/emulator/beam/erl_process.c:4320-4349 (evacuate scheduled misc ops),
    // OTP-29.1.1.
    {
        let mut locked = source.lock();
        if locked.has_misc_ops() {
            let Some(to_rq) = balance::misc_evac_run_queue_managed(worker) else {
                return;
            };
            if let Some(ops) = locked.take_all_misc_ops() {
                drop(locked);
                to_rq.lock().append_misc_ops(ops);
                to_rq.erts_notify_inc_runq();
            }
        }
    }
    // Port of erts/emulator/beam/erl_process.c:4351-4372 (evacuate scheduled ports),
    // OTP-29.1.1.
    if let Some(target) = balance::evacuation_run_queue(worker, balance::PORT_PRIO_LEVEL) {
        let mut evacuated = false;
        while move_port(source, target) {
            evacuated = true;
        }
        if evacuated {
            target.wake_scheduler();
        }
    }
    let mut locked = source.lock();
    for queue in 0..PROC_QUEUES {
        if balance::evacuation_run_queue(worker, queue).is_none()
            || (queue == balance::PRIORITY_NORMAL
                && balance::evacuation_run_queue(worker, balance::PRIORITY_LOW).is_none())
        {
            return;
        }
        let mut state = 0;
        while let Some(p) = locked.dequeue_process(queue, &mut state) {
            let prio = psflg::prq_prio(state) as usize;
            let qbit = 1 << prio;
            let mask = ((state & psflg::IN_PRQ_MASK) >> psflg::IN_PRQ_OFFSET)
                | (1 << balance::PROC_PRIO_LEVELS);
            if qbit > mask.isolate_lowest_one() {
                let mut clear = psflg::IN_PRQ_OFFSET_BIT << prio;
                let real = if state & psflg::PROXY != 0 {
                    let real = p.proxy_real_proc();
                    run_queue::free_proxy_proc(p);
                    real
                } else {
                    clear |= psflg::IN_RUNQ;
                    p
                };
                let old = real.run_state().0.fetch_and(!clear, Ordering::SeqCst);
                debug_assert_eq!(old & clear, clear);
                if (old & (psflg::ACTIVE | psflg::FREE)) | (clear & psflg::IN_RUNQ)
                    == psflg::FREE | psflg::IN_RUNQ
                {
                    drop(real.adopt_exit_refc());
                }
                continue;
            }
            let Some(target) = balance::evacuation_run_queue(worker, prio) else {
                continue;
            };
            if p.try_change_runq_proc(target) {
                drop(locked);
                target.enqueue_process(prio, p);
                target.wake_scheduler();
                locked = source.lock();
            } else {
                sbp.push_back(p);
            }
        }
    }
}

/// `rq->len` of each normal run queue: the process entries and ports it holds.
///
/// Port of erts/emulator/beam/erl_process.c:9240 (run_queues_len_aux), OTP-29.1.1.
fn run_queue_lengths() -> Vec<u64> {
    normal_run_queue_counts(false)
}

fn scheduler_stats(current_reductions: u64) -> SchedulerStats {
    let dirty_run_queue_lengths = dirty_run_queue_lengths();
    let context_switches = erts_get_total_context_switches();
    let reductions = erts_normal_schedulers()
        .iter()
        .map(ErtsSchedulerData::reductions)
        .sum::<u64>()
        .saturating_add(current_reductions);
    SchedulerStats {
        run_queue_lengths: run_queue_lengths(),
        active_tasks: normal_run_queue_counts(true),
        context_switches,
        reductions,
        active_schedulers: erts_active_schedulers() as u64,
        elapsed_ns: (erl_time_sup::erts_get_monotonic_time_opt(None)
            - erl_time_sup::ERTS_MONOTONIC_BEGIN)
            .max(0) as u64,
        dirty_run_queue_lengths,
    }
}

/// Read the counters used by the scheduler's `statistics/1` selectors.
// Port of erts/emulator/beam/erl_process.c:erts_get_total_context_switches,
// erts_get_total_reductions, and run_queues_len_aux, OTP-29.1.1.
fn statistics_counters() -> (u64, u64, u64) {
    let reductions = collect_total_reductions(std::convert::identity);
    let context_switches = erts_get_total_context_switches();
    let run_queue = erts_run_queues_len(false, false).into_iter().sum();
    (run_queue, reductions, context_switches)
}

// Port of erts/emulator/beam/erl_process.c (erts_get_total_reductions), OTP-29.1.1.
fn collect_total_reductions<R>(finish: impl FnOnce(u64) -> R) -> R {
    run_queue::raw::atomic_foreach_runq(
        run_queue::raw::aligned_run_queues().iter(),
        0u64,
        |total, rq| total.wrapping_add(rq.procs_reductions()),
        finish,
    )
}

fn exact_total_reductions() -> (u64, u64) {
    let progress = erts_thr_progress();
    thr_progress::block(progress);
    let total = normal_run_queues()
        .iter()
        .fold(0u64, |total, rq| total.wrapping_add(rq.procs_reductions()));
    let delta = total.wrapping_sub(LAST_EXACT_REDUCTIONS.swap(total, Ordering::Relaxed));
    thr_progress::unblock(progress);
    (total, delta)
}

/// Mark run queue `ix` suspended: `ERTS_SSI_FLG_SUSPENDED` on its scheduler, then
/// `ERTS_RUNQ_FLG_SUSPENDED`, then the wake that sends the scheduler to `suspend_scheduler`.
// Port of erts/emulator/beam/erl_process.c:4213 (suspend_run_queue), OTP-29.1.1.
fn suspend_run_queue(ix: usize) {
    let rq = runq(ix);
    rq.scheduler()
        .ssi
        .flags
        .fetch_or(ERTS_SSI_FLG_SUSPENDED, Ordering::SeqCst);
    rq.flags.fetch_or(balance::FLG_SUSPENDED, Ordering::SeqCst);
    rq.wake_scheduler();
}

/// Clear `ERTS_RUNQ_FLG_SUSPENDED`/`ERTS_RUNQ_FLG_MSB_EXEC` (and the out-of-work flags) of run queue `ix` under its
/// lock, reset its balance statistics when it was suspended, then clear the scheduler's
/// `ERTS_SSI_FLG_SUSPENDED` and wake it (`nrml_sched_ix_resume_wake`).
// Port of erts/emulator/beam/erl_process.c:4224 (resume_run_queue) and :7348
// (nrml_sched_ix_resume_wake), OTP-29.1.1.
fn resume_run_queue(ix: usize) {
    let rq = runq(ix);
    let locked = rq.lock();
    let flags = &rq.flags;
    let oflgs = flags.fetch_and(
        !(balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC),
        Ordering::SeqCst,
    );
    flags.fetch_or(
        balance::FLG_OUT_OF_WORK | balance::FLG_HALFTIME_OUT_OF_WORK,
        Ordering::SeqCst,
    );
    if oflgs & (balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC) != 0 {
        rq.reset_statistics();
    }
    drop(locked);
    ssi::sched_resume_wake(rq.scheduler().ssi);
}

/// Port of erts/emulator/beam/erl_process.c:3879 (wake_scheduler_on_empty_runq) and
/// erl_process.c:3859 (chk_wake_sched), OTP-29.1.1: wake one sleeping scheduler of an
/// online run queue other than `current`, searching downwards from `current`.
fn wake_scheduler_on_empty_runq(current: &run_queue::ErtsRunQueue) {
    let (active, used) = balance::no_runqs();
    let active = active.min(used) as isize;
    let mut index = current.ix as isize;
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
        if chk_wake_sched(current, index as usize, false) {
            return;
        }
    }
    if (active as usize) < used {
        // Try to activate a new run queue and wake its scheduler.
        chk_wake_sched(current, active as usize, true);
    }
}

/// Port of erts/emulator/beam/erl_process.c:3858 (chk_wake_sched), OTP-29.1.1.
fn chk_wake_sched(current: &run_queue::ErtsRunQueue, ix: usize, activate: bool) -> bool {
    if current.ix == ix {
        return false;
    }
    let rq = runq(ix);
    let flags = rq.flags.load(Ordering::Acquire);
    let suspended = flags & balance::FLG_SUSPENDED != 0;
    if activate && !suspended && balance::try_inc_no_active_runqs(ix + 1) {
        rq.flags.fetch_and(!balance::FLG_INACTIVE, Ordering::AcqRel);
    }
    // A run queue whose scheduler declared itself out of work counts as woken even when
    // that scheduler is still spinning: `ssi_wake` only acts on a sleeping one.
    if !suspended && flags & balance::FLG_NONEMPTY == 0 {
        rq.wake_scheduler();
        return true;
    }
    false
}

/// One pass of the run queue supervisor over `no_rqs` run queues: a forced wake-up of an
/// empty-run-queue scheduler for every run queue that still has work, so it steals; this
/// covers a scheduler stuck in a call that never yields.
// Port of erts/emulator/beam/erl_process.c:5782-5790 (runq_supervisor), OTP-29.1.1.
fn runq_supervise(no_rqs: usize) {
    for rq in &normal_run_queues()[..no_rqs] {
        if rq.flags.load(Ordering::Relaxed) & balance::FLG_NONEMPTY != 0 {
            let _locked = rq.lock();
            if rq.total_len() != 0 {
                wake_scheduler_on_empty_runq(rq);
            }
        }
    }
}

// Port of erts/emulator/beam/erl_process.c:3858 (wake_all_schedulers: ssi_wake of
// every scheduler), OTP-29.1.1.
fn wake_all_workers() {
    for rq in normal_run_queues() {
        rq.wake_scheduler();
    }
}

/// `erts_active_schedulers`: normal schedulers not currently in `scheduler_wait`.
// Port of erts/emulator/beam/erl_process.c:2923-2930 (erts_active_schedulers), OTP-29.1.1.
pub(crate) fn erts_active_schedulers() -> usize {
    run_queue::raw::atomic_foreach_runq(
        normal_run_queues().iter(),
        erts_no_schedulers(),
        |active, rq| active.saturating_sub(rq.waiting.load(Ordering::Relaxed) as usize),
        |active| active,
    )
}

// Port of erts/emulator/beam/erl_process.c:2933-2943 (sched_waiting), OTP-29.1.1.
// The caller holds rq->mtx while publishing the flags and updating the queue count.
fn sched_waiting(no: u32, rq: &run_queue::ErtsRunQueue) {
    rq.flags.fetch_or(
        balance::FLG_OUT_OF_WORK | balance::FLG_HALFTIME_OUT_OF_WORK,
        Ordering::AcqRel,
    );
    balance::inc_waiting_scheds();
    rq.waiting
        .store(rq.waiting.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    rq.woken.store(0, Ordering::Relaxed);
    if !balance::runq_ix_is_dirty(rq.ix) && crate::natives::misc::profile_scheduler_enabled() {
        crate::natives::misc::profile_scheduler_event(no, false);
    }
}

// Port of erts/emulator/beam/erl_process.c:2946-2953 (sched_active), OTP-29.1.1.
fn sched_active(no: u32, rq: &run_queue::ErtsRunQueue) {
    balance::dec_waiting_scheds();
    rq.waiting
        .store(rq.waiting.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
    if !balance::runq_ix_is_dirty(rq.ix) && crate::natives::misc::profile_scheduler_enabled() {
        crate::natives::misc::profile_scheduler_event(no, true);
    }
}

/// Pause (`erts_pause_bif_timers`) or resume (`erts_resume_paused_bif_timers`) the BIF
/// timers aimed at `pid`. The pause cancels each timer through the receiver's own tree
/// under its BTM lock, whichever scheduler's wheel holds it, and keeps its message and time
/// left in the receiver's paused list; nested pauses only count.
// Port of erts/emulator/beam/erl_hl_timer.c:2874 (erts_pause_bif_timers) and :2949
// (erts_resume_paused_bif_timers), OTP-29.1.1.
pub(crate) fn pause_bif_timers(esdp: &ErtsSchedulerData, p: &Process, btm: &mut BtmLock<'_>) {
    let (mut tree, mut paused) = p.btm_fields(btm);
    if let Some(paused) = paused.get() {
        paused.inc();
        return;
    }
    let paused = paused.create();
    for timer in tree.pause_all(time_left_now_ms(esdp)) {
        paused.push(timer.paused);
        // access_btm after a won cancel: the owner removes the timer from its service at
        // once (`sid == esdp->no`), any other scheduler's timer goes on its owner's
        // canceled-timer queue (queue_canceled_timer).
        if esdp.worker == Some(timer.sid - 1) {
            let service = esdp
                .timer_service()
                .expect("the current scheduler owns a timer service");
            service.cleanup_canceled(esdp, timer.timer);
        } else {
            queue_canceled_timer(esdp, timer.sid, timer.timer);
        }
    }
}

/// The last resume re-arms the held timers with the time they had left, each with a fresh
/// identity, on the resuming scheduler's wheel.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_resume_paused_bif_timers), OTP-29.1.1.
pub(crate) fn resume_bif_timers(esdp: &ErtsSchedulerData, process: ProcPtr) {
    let mut btm = process.lock_btm();
    let (mut tree, mut paused) = process.btm_fields(&mut btm);
    let held = paused.get().expect("BIF timers were paused");
    if held.dec() > 0 {
        return;
    }
    // OTP prepends paused timers and consumes the list from its head.
    while let Some(timer::PausedBifTimer {
        remaining,
        message,
        bp,
    }) = held.pop()
    {
        let service = esdp
            .timer_service()
            .expect("normal scheduler timer service");
        let pos = relative_bif_timeout(esdp, remaining);
        let timer = service.insert_bif_timer(esdp, pos, None, btm_refn(esdp), message);
        TimerService::link_bif_target(timer, process.inc_refc(), &mut tree);
        drop(bp);
    }
    paused.destroy();
}

impl ProcRef {
    /// Append to the receiver's outer queue or a sender buffer, then notify the receiver.
    /// Local process messages can carry the sender scheduler's pending monitor ahead of them.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message,
    // prepend_pending_sig_maybe, queue_messages), OTP-29.1.1.
    pub(crate) fn erts_queue_proc_message(
        &self,
        locks: ErtsProcLocks,
        from: arinsal_term::Term,
        signal: OwnedSignal<Event>,
        esdp: Option<&ErtsSchedulerData>,
    ) -> Result<(), Error> {
        let to = self.id();
        debug_assert_eq!(from, signal.from());
        // erl_message.c:463 (prepend_pending_sig_maybe): the monitor and message share one
        // append. An altact message is a non-message signal on this queue.
        let num_msgs = usize::from(!mailbox::non_message_signal(&signal));
        let pending = with_pending_slot(esdp, |slot| slot.take_for(to)).flatten();
        let (first, last) = match pending {
            Some(held) => (held, Some(signal)),
            None => (signal, None),
        };
        let nonmsg = num_msgs == 0 || last.is_some();
        match self.push_routed_chain(
            self.proc_state(),
            || signal_buffer_slot(from),
            first,
            last,
            num_msgs,
            false,
        ) {
            Ok(state) => {
                if nonmsg {
                    let enable = if num_msgs != 0 { psflg::ACTIVE } else { 0 };
                    self.erts_proc_notify_new_sig(state, enable);
                } else {
                    self.erts_proc_notify_new_message(locks);
                }
                Ok(())
            }
            Err((first, last)) => {
                if last.is_some() {
                    // erl_message.c:420-427: the pending monitor is restored on rejection.
                    let old = with_pending_slot(esdp, |slot| {
                        slot.replace(Pid::from_pixdata(to >> 4), first)
                    });
                    debug_assert!(matches!(old, Some(None)));
                }
                Err(Error::NoProcess)
            }
        }
    }
}

/// `erts_send_message` / `erts_queue_message` by receiver pid: the receiver is found
/// without a reference count (`erts_proc_lookup_raw`) and the message node is queued by
/// [`Process::queue_messages`]. `Err(NoProcess)`: no live receiver; the message is
/// dropped, as erts drops a message to a dead pid.
// Port of erts/emulator/beam/erl_message.c (erts_send_message, erts_queue_message),
// OTP-29.1.1: a managed thread (a normal scheduler, `esdp` is Some, or the aux thread)
// reads the slot alone; any other thread delays thread progress for the lookup.
pub(crate) fn erts_queue_message_pid(
    to: Pid,
    signal: OwnedSignal<Event>,
    esdp: Option<&ErtsSchedulerData>,
) -> Result<(), Error> {
    let managed = esdp.is_some() || thr_progress::is_managed_thread_of(erts_thr_progress());
    let mut signal = Some(signal);
    let queue = |process: &ProcRef| {
        let signal = signal.take().expect("message is queued once");
        let from = signal.from();
        if from.word() == process.id() {
            process.set_maybe_self_sigs();
        }
        process.erts_queue_proc_message(0, from, signal, esdp)
    };
    let queued = if managed {
        erts_proc().with_live_managed(to, queue)
    } else {
        erts_proc().with_live(to, queue)
    };
    queued.unwrap_or(Err(Error::NoProcess))
}

impl ProcRef {
    /// `queue_messages` of a chain of messages from one sender: one enqueue, then one
    /// `erts_proc_notify_new_message`.
    // Port of erts/emulator/beam/erl_message.c (queue_messages with `first..last`), OTP-29.1.1.
    fn erts_queue_proc_messages(&self, events: &mut Vec<OwnedSignal<Event>>) -> Result<(), Error> {
        if self.run_state().load(Ordering::Acquire) == EXITED {
            return Err(Error::NoProcess);
        }
        let count = events.len();
        let nmsgs = events
            .iter()
            .filter(|event| mailbox::non_message_signal(event))
            .count();
        if self
            .push_block_routed(self.proc_state(), events, |event| {
                signal_buffer_slot(event.from())
            })
            .is_err()
        {
            return Err(Error::NoProcess);
        }
        if nmsgs == 0 {
            self.erts_proc_notify_new_message(0);
        } else {
            let state = self.proc_state().load(Ordering::Relaxed);
            let enable = if nmsgs != count { psflg::ACTIVE } else { 0 };
            self.erts_proc_notify_new_sig(state, enable);
        }
        Ok(())
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2063 (erts_proc_notify_new_sig), OTP-29.1.1.
    #[inline]
    fn erts_proc_notify_new_sig(&self, mut state: u32, enable: u32) {
        if state & (psflg::EXITING | psflg::ACTIVE_SYS) == 0 || !state & enable != 0 {
            state = self
                .active_sys_enqueue(None, enable, Some(state), psflg::FREE)
                .state;
        }
        if in_dirty_state_word(state) {
            self.erts_ensure_dirty_proc_signals_handled(state, None, 0);
        }
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message),
    // OTP-29.1.1. MSGQ orders the state load after a receiver that cleared ACTIVE to wait.
    #[inline]
    pub(crate) fn erts_proc_notify_new_message(&self, locks: ErtsProcLocks) {
        let state = self.proc_state().load(Ordering::Relaxed);
        if state & psflg::ACTIVE == 0 {
            self.schedule_process(Some(state), locks);
        }
        if need_dirty_sig_handling(state) {
            self.erts_ensure_dirty_proc_signals_handled(state, None, locks);
        }
    }

    /// `active_sys_enqueue(p, sys_task, task_prio, enable_flags, state, &fail_state)`: mark the
    /// process as having system work, link `sys_task` into its `sys_task_qs` under
    /// `ERTS_PROC_LOCK_STATUS` and hand the run queue entry the change decided to `add2runq`.
    /// `sys_task` is the task with its priority; the actual priority is elevated to it.
    // Port of erts/emulator/beam/erl_process.c:7028-7158 (active_sys_enqueue), OTP-29.1.1.
    fn active_sys_enqueue(
        &self,
        sys_task: Option<(Priority, SysTask)>,
        enable_flags: u32,
        state: Option<u32>,
        fail_state: u32,
    ) -> SysEnqueued {
        let runnable_procs = crate::natives::misc::profile_runnable_procs();
        // When runnable_procs is enabled, we need to take the status lock to prevent trace
        // messages from being sent in the wrong order. The lock must be held over the call to
        // add2runq. Otherwise, we only need to take it when we're enqueuing a task and can
        // safely release it before add2runq.
        let mut status = (sys_task.is_some() || runnable_procs).then(|| self.lock_status());
        let task_prio = sys_task.as_ref().map(|(prio, _)| prio.index() as u32);
        let change = self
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
            self.profile_runnable_proc(true);
        }
        if let Some((prio, task)) = sys_task {
            let stqs = self.sys_task_qs(
                status
                    .as_mut()
                    .expect("the status lock is held to link a task"),
            );
            match stqs {
                Some(stqs) => stqs.enqueue(prio.index(), task),
                None => *stqs = Some(SysTaskQsRef::alloc(prio.index(), task)),
            }
        }
        if !runnable_procs {
            status = None;
        }
        let enq_prio = psflg::act_prio(change.after) as usize;
        self.add2runq(change.enqueue, enq_prio);
        drop(status);
        SysEnqueued {
            state: change.after,
            refused: None,
        }
    }

    /// `schedule_process_sys_task(p, prio, st, &fail_state)`: queue `task` on `process` unless its
    /// state has a bit of `fail_state`.
    // Port of erts/emulator/beam/erl_process.c:7221 (schedule_process_sys_task), OTP-29.1.1.
    pub fn schedule_process_sys_task(
        &self,
        prio: Priority,
        task: SysTask,
        fail_state: u32,
    ) -> Result<(), SysTaskRefused> {
        let state = self.proc_state().load(Ordering::Acquire);
        if state & fail_state != 0 {
            return Err(SysTaskRefused {
                fail_state: state & fail_state,
                task,
            });
        }
        let queued = self.active_sys_enqueue(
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
}

// Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
pub(crate) fn schedule_generic_sys_task_inner(
    pid: Pid,
    priority: Option<Priority>,
    new: impl FnOnce() -> SysTask,
) -> bool {
    let queue = |rp: &ProcRef| {
        let task = new();
        let (prio, fail_state) = match priority {
            Some(prio) => (prio, psflg::FREE),
            None => (rp.user_priority(), psflg::EXITING),
        };
        rp.schedule_process_sys_task(prio, task, fail_state).is_ok()
    };
    if thr_progress::is_managed_thread_of(erts_thr_progress()) {
        erts_proc().with_live_managed(pid, queue)
    } else {
        erts_proc().with_live(pid, queue)
    }
    .unwrap_or(false)
}

impl ProcRef {
    /// Release one suspension with STATUS held and enqueue the process on its own run queue.
    // Port of erts/emulator/beam/erl_process.c:7306,9402 (resume_process, erts_resume), OTP-29.1.1.
    pub(crate) fn erts_resume_locked(&self, status: &mut StatusLock<'_>) {
        let rcount = self.rcount_mut(status);
        debug_assert_ne!(*rcount, 0);
        *rcount -= 1;
        if *rcount == 0 {
            let change = self.change_proc_schedule_state(psflg::SUSPENDED, 0, true);
            self.add2runq(change.enqueue, change.enq_prio());
        }
    }

    /// `add2runq(enqueue, prio, proc, state)`: the entry a state change decided joins the run
    /// queue `select_enqueue_run_queue` picks, under that run queue's lock
    /// (`enqueue_process`), then `smp_notify_inc_runq` wakes its scheduler if it sleeps.
    // Port of erts/emulator/beam/erl_process.c:6868 (add2runq), OTP-29.1.1.
    #[inline]
    fn add2runq(&self, enqueue: Option<Enqueue>, prio: usize) {
        let Some(kind) = enqueue else {
            return;
        };
        let rq = self.select_enqueue_run_queue(prio, false);
        // `enqueue > 0` the process itself, else `make_proxy_proc(NULL, proc, prio)`.
        let process = self.ptr();
        let sched_p = if kind == Enqueue::Proxy {
            run_queue::make_proxy_proc(None, process, prio)
        } else {
            process
        };
        rq.enqueue_process(prio, sched_p);
        rq.erts_notify_inc_runq();
    }
}

/// The receiver swapped its receive timer `tmr` out of `c_p->common.timer`; its reference
/// goes with the timer to the owner, the scheduler in `roflgs & ERTS_TMR_ROFLG_SID_MASK`.
// Port of erts/emulator/beam/erl_hl_timer.c:1778 (continue_cancel_ptimer), OTP-29.1.1:
// the owner cleans the timer up at once (cleanup_sched_local_canceled_timer); any other
// thread queues it on the owner's canceled-timer queue (queue_canceled_timer).
fn continue_cancel_ptimer(esdp: &ErtsSchedulerData, tmr: u64) {
    let timer = TimerPtr::from_word(tmr);
    if timer.is_paused() {
        timer.paused_proc_timer_dec_refc();
        return;
    }
    let sid = timer.sid();
    if esdp.worker == Some(sid - 1) {
        let service = esdp
            .timer_service()
            .expect("the current scheduler owns a timer service");
        service.cleanup_canceled(esdp, timer);
    } else {
        queue_canceled_timer(esdp, sid, timer);
    }
}

/// The scheduler's monotonic time for this pass.
///
/// Port of erts/emulator/beam/erl_process.c (schedule: check_activities_to_run) and
/// erl_time_sup.c (erts_get_monotonic_time), OTP-29.1.1: the clock is read once check_time_reds
/// reaches ERTS_CHECK_TIME_REDS, the read resets check_time_reds and is kept in
/// last_monotonic_time, and every other consumer in the pass uses that cached time.
fn scheduler_time(esdp: &ErtsSchedulerData, force: bool) -> u64 {
    if force || esdp.check_time_reds.get() >= CONTEXT_REDS_SYS {
        erl_time_sup::erts_get_monotonic_time(esdp)
    } else {
        esdp.last_monotonic_time.get()
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (get_time_left), OTP-29.1.1.
pub(crate) fn time_left_now_ms(esdp: &ErtsSchedulerData) -> u64 {
    erl_time_sup::erts_get_monotonic_time(esdp).div_ceil(1_000_000)
}

// Port of erts/emulator/beam/erl_hl_timer.c (get_timeout_pos), OTP-29.1.1.
fn relative_bif_timeout(esdp: &ErtsSchedulerData, ms: u64) -> TimeoutPos {
    TimeoutPos {
        pos: time_left_now_ms(esdp).saturating_add(ms),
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
fn poll_timers_with(esdp: &ErtsSchedulerData, force: bool, before_bump: &mut dyn FnMut()) {
    let now = scheduler_time(esdp, force);
    if now < esdp.next_timeout_time() {
        return;
    }
    before_bump();
    bump_timers(esdp, now);
}

// Port of erts/emulator/beam/time.c (erts_bump_timers), OTP-29.1.1.
// Out of line, as erts_bump_timers is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn bump_timers(esdp: &ErtsSchedulerData, now: u64) {
    esdp.timer_wheel()
        .expect("normal scheduler wheel")
        .bump_timers((now / 1_000_000) as i64);
}

fn poll_timers(esdp: &ErtsSchedulerData, force: bool) {
    poll_timers_with(esdp, force, &mut || {});
}

fn start_timer_global(pid: Pid, ms: u64, message: arinsal_term::Term) -> Result<u64, Error> {
    erts_get_scheduler_data(|esdp| setup_bif_timer_self(esdp, pid, ms, message))
        .expect("a BIF timer is set on the calling scheduler")
}

/// `erts_start_timer_callback(tmo, callback, arg)`: a callback timer on the calling
/// scheduler's wheel, or scheduler 1's when the caller is no normal scheduler. No handle
/// is returned, and a zero timeout is a timer too: the callback runs from the next bump.
// Port of erts/emulator/beam/erl_hl_timer.c:2718 (erts_start_timer_callback) and :2679
// (start_callback_timer), OTP-29.1.1.
fn start_timer_callback_global(ms: u64, callback: TimerCallback, arg: usize) {
    let nanos = erl_time_sup::erts_get_monotonic_time_opt(None) as u64;
    let timeout_pos = if ms == 0 {
        nanos / 1_000_000
    } else {
        (nanos.saturating_sub(1) / 1_000_000)
            .saturating_add(ms)
            .saturating_add(1)
    };
    let hlt = ms >= twheel::TIMER_WHEEL_MSEC as u64;
    if !erts_get_scheduler_data(|esdp| {
        if esdp.worker.is_some() {
            start_callback_timer(esdp, hlt, timeout_pos, callback, arg);
            true
        } else {
            false
        }
    })
    .unwrap_or(false)
    {
        misc_aux_work::schedule_owned(1, move || {
            scheduled_start_callback_timer(StartCallbackTimerRequest {
                hlt,
                timeout_pos,
                callback,
                arg,
            });
        });
    }
}

/// `erts_set_port_timer`: the timer goes on the wheel of the scheduler running the port.
// Port of erts/emulator/beam/erl_hl_timer.c:3031 (erts_set_port_timer ->
// create_tw_timer / create_hl_timer with erts_get_scheduler_data()), OTP-29.1.1.
/// Returns the `ErtsTimer *` word for `prt->common.timer`; its reference is the handle's.
fn start_port_timer_global(ms: i64, receiver: PortTimerReceiver) -> u64 {
    debug_assert_ne!(ms, 0, "a zero port timeout creates no timer");
    erts_get_scheduler_data(|esdp| {
        let now = erl_time_sup::erts_get_monotonic_time(esdp);
        let (deadline, hlt) = if ms < 0 {
            (now / 1_000_000, false)
        } else {
            (
                now.div_ceil(1_000_000) + ms as u64,
                ms >= twheel::TIMER_WHEEL_MSEC,
            )
        };
        esdp.timer_service()
            .expect("a port timer is created on a normal scheduler")
            .insert_port(esdp, hlt, deadline, receiver)
    })
    .expect("a port timer is set by the scheduler executing the port")
}

/// A callback timer on `esdp->timer_wheel` of the calling scheduler.
// Port of erts/emulator/beam/erl_hl_timer.c:2679 (start_callback_timer), OTP-29.1.1.
fn start_callback_timer(
    esdp: &ErtsSchedulerData,
    hlt: bool,
    timeout_pos: u64,
    callback: TimerCallback,
    arg: usize,
) {
    esdp.timer_service()
        .expect("normal scheduler timer service")
        .insert_callback(esdp, hlt, timeout_pos, callback, arg);
}

/// `erts_sched_make_ref_in_buffer(esdp, hp)`: a new reference of the calling scheduler,
/// as the `refn` of a BIF timer it creates.
// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer,
// erts_resume_paused_bif_timers: "Lifted from setup_bif_timer"), OTP-29.1.1.
fn btm_refn(esdp: &ErtsSchedulerData) -> [u32; 3] {
    let mut refn = [0; 3];
    esdp.erts_sched_make_ref_in_array(&mut refn);
    refn
}

/// `setup_bif_timer`: the timer of reference `refn` is created on this scheduler, then
/// linked into the receiving process' tree. `false` when a pid receiver does not exist:
/// the timer is destroyed again.
// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer), OTP-29.1.1.
fn setup_bif_timer(
    esdp: &ErtsSchedulerData,
    caller: Option<&ProcRef>,
    rcvr: arinsal_term::Term,
    position: TimeoutPos,
    message: arinsal_term::Term,
    refn: [u32; 3],
) -> bool {
    let service = esdp
        .timer_service()
        .expect("normal scheduler timer service");
    let pid = Pid::from_term(rcvr);
    let name = rcvr.as_atom();
    debug_assert!(pid.is_some() || name.is_some());
    {
        let timer = service.insert_bif_timer(esdp, position, name, refn, message);
        let Some(pid) = pid else {
            return true;
        };
        let linked = process_lock::pid2proc_btm(esdp, caller, pid, |receiver, btm| {
            let (mut tree, mut paused) = receiver.btm_fields(btm);
            if let Some(paused) = paused.get() {
                TimerService::create_paused_bif_timer(timer, paused, || time_left_now_ms(esdp));
                false
            } else {
                TimerService::link_bif_target(timer, receiver, &mut tree);
                true
            }
        });
        if linked != Ok(true) {
            service.discard_unlinked_bif_timer(esdp, timer);
        }
        linked.is_ok()
    }
}

/// `access_btm` of `srv->btm_tree`'s timer `refn` (`btm_rbt_lookup`).
// Port of erts/emulator/beam/erl_hl_timer.c (access_sched_local_btm), OTP-29.1.1.
fn access_sched_local_btm(esdp: &ErtsSchedulerData, refn: [u32; 3], cancel: bool) -> Option<u64> {
    let service = esdp
        .timer_service()
        .expect("normal scheduler timer service");
    service.access_btm(esdp, refn, cancel, || time_left_now_ms(esdp))
}

/// `ErtsStartCallbackTimerRequest`: the timeout position is taken by the requester.
// Port of erts/emulator/beam/erl_hl_timer.c:2693 (ErtsStartCallbackTimerRequest), OTP-29.1.1.
struct StartCallbackTimerRequest {
    hlt: bool,
    timeout_pos: u64,
    callback: TimerCallback,
    arg: usize,
}

/// `scheduled_start_callback_timer(req)`: scheduler 1 creates the requested callback timer on
/// its own service.
// Port of erts/emulator/beam/erl_hl_timer.c:2700 (scheduled_start_callback_timer), OTP-29.1.1.
fn scheduled_start_callback_timer(request: StartCallbackTimerRequest) {
    erts_get_scheduler_data(|esdp| {
        start_callback_timer(
            esdp,
            request.hlt,
            request.timeout_pos,
            request.callback,
            request.arg,
        );
    })
    .expect("a callback timer request runs on scheduler 1");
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
    let queue_mask = queue_mask & balance::PROC_QMASK;
    if queue_mask == 0 {
        return None;
    }
    let queue_bit = queue_mask.isolate_lowest_one();
    Some((queue_index(queue_bit.trailing_zeros() as usize), queue_bit))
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
        assert_eq!(first_process_queue(0b1000), Some((2, 0b1000)));
        assert!(first_process_queue(0b10000).is_none());
        assert!(first_process_queue(0).is_none());
    }
}

/// `void (*callback)(void *)` of `erts_start_timer_callback`: called with its `arg` on the
/// scheduler thread whose wheel the timer expires on.
pub type TimerCallback = fn(usize);

/// The `Process *` an erts structure stores for a process that suspended itself and is
/// resumed by whoever takes the pointer back: `mdp->u.target.other.ptr` of a pending-spawn
/// monitor (erts/emulator/beam/dist.c:758 erts_dist_pend_spawn_exit_parent_wait), OTP-29.1.1.
/// It outlives the process-table entry of an exiting process, as `c_p` does in erts after
/// ERTS_CONTINUE_EXIT_FREE. Dropping it only forgets the pointer (`other.ptr = NULL`); the one
/// resume that matches the suspend is [`SuspendedProcess::erts_resume`].
pub struct SuspendedProcess {
    process: ProcRef,
}

impl SuspendedProcess {
    /// Retain the suspended process while its owner waits to resume it.
    // Port of erts/emulator/beam/dist.c (erts_internal_create_dist_channel_3), OTP-29.1.1.
    pub(crate) fn retain(process: &ProcRef, _esdp: &ErtsSchedulerData) -> Self {
        Self {
            process: process.clone(),
        }
    }

    /// `erts_resume(proc, 0)` on the stored pointer.
    // Port of erts/emulator/beam/erl_process.c:9402 (erts_resume), OTP-29.1.1.
    pub fn erts_resume(self) {
        resume_process(&self.process);
    }

    /// Transfer the process reference into an ERTS structure that stores a `Process *`.
    pub fn into_process(self) -> ProcRef {
        self.process
    }
}

impl fmt::Debug for SuspendedProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuspendedProcess")
            .field("pid", &self.process.pid())
            .finish()
    }
}

// Port of erts/emulator/beam/erl_gc.h (ErtsGCInfo), OTP-29.1.1.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct ErtsGcInfo {
    reclaimed: u64,
    garbage_cols: u64,
}

/// One cache-line aligned scheduler's data (`ErtsAlignedSchedulerData` / `esdp`).
/// `erts_init_scheduling` allocates and initializes it permanently in
/// `erts_aligned_*scheduler_data`, and `process_main` / `erts_dirty_process_main` hand it
/// to every [`erts_schedule`] call for the thread's lifetime. Code without an `esdp` at hand
/// reaches it through [`erts_get_scheduler_data`].
// Port of erts/emulator/beam/erl_process.h:687-756 (`struct ErtsSchedulerData_`,
// `ErtsAlignedSchedulerData`), OTP-29.1.1.
#[repr(C, align(64))]
pub struct ErtsSchedulerData {
    /// `registers`: the scheduler's register block, allocated with the scheduler data
    /// (init_scheduler_data) and read by the slice through `esdp`.
    registers: crate::process::SchedulerData,
    /// `esdp->timer_wheel`: the normal scheduler's timer wheel. Dirty schedulers have no wheel.
    pub timer_wheel: Cell<Option<&'static twheel::TimerWheel>>,
    /// `esdp->next_tmo_ref`: reference into the wheel's cached native monotonic deadline.
    pub next_tmo_ref: Cell<Option<&'static Cell<i64>>>,
    /// `esdp->timer_service`, set before managed-thread registration on a normal scheduler.
    timer_service: Cell<Option<&'static TimerService>>,
    /// `match_pseudo_process`: the scheduler-local match-specification process, created by
    /// the first match program run on this scheduler; the thread's `match_pseudo_process_key`
    /// owns it.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.match_pseudo_process) and
    // erl_db_util.c (get_match_pseudo_process), OTP-29.1.1.
    match_pseudo_process: Cell<*mut crate::db::match_spec::ErtsMatchPseudoProcess>,
    /// `esdp->thr_progress_data`: set in `worker_loop` for managed (normal) schedulers.
    thr_progress_data: OnceCell<thr_progress::ManagedThread>,
    /// `esdp->ssi`: scheduler sleep info, shared with threads that wake this scheduler.
    pub ssi: &'static ssi::ErtsSchedulerSleepInfo,
    /// `esdp->current_process`: the process this scheduler runs (`NULL` when none).
    // Port of erts/emulator/beam/erl_process.h:698 (`ErtsSchedulerData_.current_process`), OTP-29.1.1.
    pub current_process: Cell<*mut Process>,
    /// `esdp->free_process`: the process that finished or yielded its exit after leaving the
    /// process table, until its schedule-out. Other threads read it under `rq`'s lock.
    // Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData_.free_process`), OTP-29.1.1.
    free_process: AtomicPtr<Process>,
    /// `esdp->type`: scheduler type.
    pub sched_type: SchedulerType,
    /// `esdp->no` minus one for normal schedulers.
    pub worker: Option<usize>,
    /// `dirty_no`: pool and index of a dirty scheduler.
    dirty_no: Option<(DirtyKind, usize)>,
    /// `esdp->flxctr_slot_no`, assigned by the decentralized counter group callback.
    pub flxctr_slot_no: Cell<u32>,
    /// `esdp->current_nif`: the NIF environment running on this scheduler (`NULL` when none).
    // Port of erts/emulator/beam/erl_process.h:703 (`ErtsSchedulerData_.current_nif`), OTP-29.1.1.
    pub current_nif: Cell<*const arinsal_erts_process::ErtsNifEnvHead>,
    /// `esdp->current_port`: the port executing on this scheduler (`NULL` when none).
    // Port of erts/emulator/beam/erl_process.h:705 (`ErtsSchedulerData_.current_port`), OTP-29.1.1.
    pub current_port: Cell<*const arinsal_erts_process::ErtsPortHead>,
    /// `esdp->run_queue`: this scheduler's own run queue in `erts_aligned_run_queues`.
    // Port of erts/emulator/beam/erl_process.h:706 (`ErtsSchedulerData_.run_queue`), OTP-29.1.1.
    run_queue: &'static run_queue::ErtsRunQueue,
    /// `esdp->virtual_reds`: reductions charged toward the context switch budget without
    /// executing work.
    pub virtual_reds: Cell<u32>,
    /// `cpu_id`: the CPU binding erts_sched_check_cpu_bind applied (`Some(None)` unbound),
    /// `None` before the first check.
    #[cfg(target_os = "linux")]
    cpu_id: Cell<Option<Option<usize>>>,
    /// `esdp->aux_work_data`: scheduler-owned auxiliary work.
    pub aux_work_data: ErtsAuxWorkData,
    /// `esdp->aux_work_data.alloc_data`: per-thread delayed-dealloc allocator table.
    // Port of erts/emulator/beam/erl_process.h:566 (`ErtsAuxWorkData.alloc_data`), OTP-29.1.1:
    // `ErtsAuxWorkData` is defined in `arinsal_erts_process`, below `arinsal_alloc`.
    alloc_data: arinsal_alloc::ErtsThrAllocData,
    /// `esdp->aux_work_data.yield.alcu_blockscan`: per-scheduler yielding blockscan queue.
    // Port of erts/emulator/beam/erl_process.h:600 (`ErtsAuxWorkData.yield.alcu_blockscan`),
    // OTP-29.1.1.
    alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData,
    /// `esdp->last_monotonic_time`, in the native nanosecond unit.
    pub last_monotonic_time: Cell<u64>,
    /// `esdp->last_os_monotonic_time`, in raw OS monotonic nanoseconds (`ERTS_CHECK_MONOTONIC_TIME`).
    pub last_os_monotonic_time: Cell<i64>,
    /// `esdp->check_time_reds`, reset by a monotonic clock read.
    pub check_time_reds: Cell<u32>,
    /// `esdp->thr_id`, `esdp->unique` and `esdp->ref`.
    pub ref_unique: unique::SchedRefUnique,
    /// `esdp->nif_select_fds`: descriptors whose NIF read signals this scheduler has converted
    /// to messages.
    pub nif_select_fds: [Cell<std::os::fd::RawFd>; 5],
    /// `esdp->pending_signal`: held process monitor on a normal scheduler.
    // Port of erts/emulator/beam/erl_process.h:729-735 (`ErtsSchedulerData_.pending_signal`), OTP-29.1.1.
    pending_signal: PendingSlot,
    /// `esdp->reductions`: cumulative reductions charged to the scheduler.
    pub reductions: AtomicU64,
    /// `esdp->rand_state`: the scheduler's local random state.
    pub rand_state: Cell<u64>,
    /// `sched_wall_time` of this scheduler.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.sched_wall_time), OTP-29.1.1.
    sched_wall_time: SchedulerWallTimeData,
    /// `gc_info` is owned by a normal scheduler. Dirty schedulers share `dirty_gc`.
    gc_info: Cell<ErtsGcInfo>,
    /// `esdp->u.dirty_nif_halt_info` is used by dirty CPU and I/O schedulers.
    pub(crate) dirty_nif_halt_info: AtomicU32,
    /// `erts_no_schedulers`, as each scheduler reads it.
    pub worker_count: usize,
    /// `esdp->atom_cache_map`: the atom cache map of the signal being encoded on this scheduler
    /// (`erts_get_atom_cache_map`).
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.atom_cache_map), OTP-29.1.1.
    pub(crate) atom_cache_map: arinsal_external::dist::ErtsAtomCacheMap,
    /// `sched_get_busy_wait_params(esdp)->tse`: the spin count `scheduler_wait` spins before
    /// it sleeps.
    ssi_spin_count: u32,
    /// `sched_get_busy_wait_params(esdp)->aux_work`: the spin count of a later round of the
    /// same wait.
    ssi_aux_work_spin_count: u32,
}

/// `esdp->registers`: the register block of the scheduler whose data is `esdp`.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.registers) and erl_process.c
// (init_scheduler_data: `esdp->registers = ...`), OTP-29.1.1.
#[inline(always)]
pub fn erts_sched_registers(esdp: &ErtsSchedulerData) -> &crate::process::SchedulerData {
    &esdp.registers
}

impl ErtsSchedulerData {
    /// Charge reductions to the owning scheduler (`esdp->reductions += reds`).
    #[inline]
    pub fn add_reductions(&self, reds: u64) {
        let old = self.reductions.load(Ordering::Relaxed);
        self.reductions
            .store(old.wrapping_add(reds), Ordering::Relaxed);
    }

    /// Charge reductions toward the next scheduler clock read.
    // Port of erts/emulator/beam/erl_process.h (ERTS_PROC_REDUCTIONS_EXECUTED and
    // ERTS_PORT_REDUCTIONS_EXECUTED), OTP-29.1.1.
    #[inline]
    pub fn add_check_time_reds(&self, reds: u32) {
        self.check_time_reds
            .set(self.check_time_reds.get().wrapping_add(reds));
    }

    /// `esdp->run_queue`.
    #[inline(always)]
    pub(crate) fn runq(&self) -> &'static run_queue::ErtsRunQueue {
        self.run_queue
    }

    /// `esdp->timer_wheel`, NULL (`None`) on a dirty scheduler.
    #[inline(always)]
    fn timer_wheel(&self) -> Option<&'static twheel::TimerWheel> {
        self.timer_wheel.get()
    }

    /// `esdp->timer_service`, NULL (`None`) on a dirty scheduler.
    #[inline(always)]
    fn timer_service(&self) -> Option<&'static TimerService> {
        self.timer_service.get()
    }

    /// `erts_next_timeout_time(esdp->next_tmo_ref)`.
    #[inline(always)]
    fn next_timeout_time(&self) -> u64 {
        self.next_tmo_ref
            .get()
            .expect("normal scheduler deadline")
            .get() as u64
    }

    /// `Some(self)` on a normal scheduler (`is_normal_sched`), `None` on a dirty scheduler.
    #[inline(always)]
    pub(crate) fn as_normal(&self) -> Option<&Self> {
        self.worker.is_some().then_some(self)
    }

    /// `read_dirty_sched_wall_time` reads only the dirty scheduler's atomic counters.
    fn dirty_wall_time(&self) -> &DirtySchedulerWallTime {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Dirty(wall_time) => wall_time,
            SchedulerWallTimeData::Normal(_) => unreachable!("dirty scheduler data"),
        }
    }

    /// Reductions executed by this scheduler, as read by `select_delete_on_loop_ended`.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.reductions), OTP-29.1.1.
    pub fn reductions(&self) -> u64 {
        self.reductions.load(Ordering::Relaxed)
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
        let check = |process: &ProcRef| {
            process.proc_state().load(Ordering::Acquire)
                & (psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
                == 0
        };
        if self.worker.is_some() {
            erts_proc().with_live_raw_word(word, check)
        } else {
            let pid = Pid::from_pixdata(word >> 4);
            erts_proc().with_live(pid, check)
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
        self.virtual_reds.set(self.virtual_reds.get() + reds);
    }

    /// Read and clear `esdp->virtual_reds` before recording actual reductions.
    // Port of erts/emulator/beam/erl_process.c:10437-10441 (erts_schedule), OTP-29.1.1.
    #[inline]
    pub fn take_virtual_reds(&self) -> u32 {
        self.virtual_reds.replace(0)
    }

    /// Charge the scheduler and its run queue for the process's executed reductions.
    // Port of erts/emulator/beam/erl_process.h:529-536 (ERTS_PROC_REDUCTIONS_EXECUTED),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn erts_proc_reductions_executed(&self, prio: usize, reds: u32, actual: u32) {
        self.runq().proc_reductions_executed(prio, reds, actual);
        self.add_check_time_reds(actual);
    }
    /// `esdp->no`: 1-based id of a normal scheduler; 0 on a dirty scheduler.
    // Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData_.no`), OTP-29.1.1.
    #[inline]
    pub fn no(&self) -> usize {
        self.worker.map(|worker| worker + 1).unwrap_or(0)
    }

    /// Number of normal scheduler workers in this runtime.
    // Port of erts/emulator/beam/erl_process.h (`erts_no_schedulers`), OTP-29.1.1.
    pub fn scheduler_count(&self) -> usize {
        self.worker_count
    }

    /// Count one completed ordinary GC and the words it reclaimed.
    // Port of erts/emulator/beam/erl_gc.c:922-932 (garbage_collect), OTP-29.1.1.
    #[inline]
    pub fn record_garbage_collection(&self, reclaimed: u64) {
        if self.sched_type.is_dirty() {
            raw::with_dirty_gc(|info| {
                info.garbage_cols = info.garbage_cols.wrapping_add(1);
                info.reclaimed = info.reclaimed.wrapping_add(reclaimed);
            });
        } else {
            let info = self.gc_info.get();
            self.gc_info.set(ErtsGcInfo {
                garbage_cols: info.garbage_cols.wrapping_add(1),
                reclaimed: info.reclaimed.wrapping_add(reclaimed),
            });
        }
    }

    /// `esdp->match_pseudo_process`.
    // Port of erts/emulator/beam/erl_db_util.c (get_match_pseudo_process), OTP-29.1.1.
    #[inline]
    pub(crate) fn match_pseudo_process(
        &self,
    ) -> &Cell<*mut crate::db::match_spec::ErtsMatchPseudoProcess> {
        &self.match_pseudo_process
    }

    /// `esdp->current_process`: the process this scheduler runs (`None` when none).
    #[inline(always)]
    pub(crate) fn current_process(&self) -> Option<ProcPtr> {
        ProcPtr::from_ptr(self.current_process.get())
    }

    /// Update `esdp->current_process`.
    #[inline(always)]
    pub(crate) fn set_current_process(&self, process: Option<ProcPtr>) {
        self.current_process.set(ProcPtr::into_ptr(process));
    }

    /// `esdp->free_process` (`None` when none).
    #[inline(always)]
    pub(crate) fn free_process(&self) -> Option<ProcPtr> {
        ProcPtr::from_ptr(self.free_process.load(Ordering::Relaxed))
    }

    /// Update `esdp->free_process`.
    #[inline(always)]
    pub(crate) fn set_free_process(&self, process: Option<ProcPtr>) {
        self.free_process
            .store(ProcPtr::into_ptr(process), Ordering::Relaxed);
    }

    /// The exiting process `c_p` is no longer the current process, only the one to free:
    /// `esdp->current_process = NULL; esdp->free_process = p;`.
    // Port of erts/emulator/beam/erl_process.c (erts_continue_exit_process: DONE and yield),
    // OTP-29.1.1.
    pub(crate) fn current_to_free_process(&self, c_p: ProcPtr) {
        debug_assert_eq!(self.current_process.get(), c_p.as_non_null().as_ptr());
        debug_assert!(self.free_process().is_none());
        self.set_current_process(None);
        self.set_free_process(Some(c_p));
    }

    /// `esdp->current_process`, which `db_prog_match` points at the match pseudo process while
    /// a program runs and restores afterwards.
    // Port of erts/emulator/beam/erl_db_util.c (db_prog_match), OTP-29.1.1.
    #[inline]
    pub(crate) fn current_process_cell(&self) -> &Cell<*mut Process> {
        &self.current_process
    }

    /// Read this scheduler's collection totals. Only the requesting scheduler adds dirty GC.
    // Port of erts/emulator/beam/erl_gc.c:3565-3576 (reply_gc_info), OTP-29.1.1.
    pub fn gc_info(&self, req_sched: usize) -> (u64, u64) {
        let mut info = self.gc_info.get();
        if self.no() == req_sched {
            raw::with_dirty_gc(|dirty| {
                info.garbage_cols = info.garbage_cols.wrapping_add(dirty.garbage_cols);
                info.reclaimed = info.reclaimed.wrapping_add(dirty.reclaimed);
            });
        }
        (info.garbage_cols, info.reclaimed)
    }

    /// Set `ERTS_SSI_AUX_WORK_YIELD` for work that must resume on this scheduler.
    // Port of erts/emulator/beam/erl_process.c (erts_more_yield_aux_work), OTP-29.1.1.
    pub fn erts_more_yield_aux_work(&self) {
        set_aux_work_flags_wakeup_tid(self.no(), ssi_aux_work_flags::ERTS_SSI_AUX_WORK_YIELD);
    }

    /// Type of this scheduler.
    // Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData_.type`), OTP-29.1.1.
    pub fn scheduler_type(&self) -> SchedulerType {
        self.sched_type
    }

    /// Write the next ordinary-reference numbers from `esdp->ref` (`esdp->ref++`, no lock) into
    /// `ref_n`.
    // Port of erts/emulator/beam/erl_bif_unique.h:170 (`erts_sched_make_ref_in_array`), OTP-29.1.1.
    #[inline]
    pub fn erts_sched_make_ref_in_array(&self, ref_n: &mut [u32; 3]) {
        self.ref_unique.erts_sched_make_ref_in_array(ref_n);
    }

    /// Write the next magic-reference numbers from `esdp->ref` (`esdp->ref++`, no lock) into
    /// `ref_n`.
    // Port of erts/emulator/beam/erl_bif_unique.h:181 (`erts_sched_make_magic_ref_in_array`),
    // OTP-29.1.1.
    #[inline]
    pub fn erts_sched_make_magic_ref_in_array(&self, ref_n: &mut [u32; 3]) {
        self.ref_unique.erts_sched_make_magic_ref_in_array(ref_n);
    }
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

impl Process {
    /// `erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN)` around a runtime callback.
    // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor), OTP-29.1.1.
    pub fn erts_proc_unlock_main(&self) {
        unlock_current_main(Some(self));
    }

    /// Reacquire the process's MAIN lock after the callback returns.
    // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor), OTP-29.1.1.
    pub fn erts_proc_lock_main(&self) {
        relock_current_main(Some(self));
    }

    /// Suspend `c_p` with MAIN held, publishing SUSPENDED under STATUS.
    // Port of erts/emulator/beam/erl_process.c (erts_suspend), OTP-29.1.1.
    pub(crate) fn erts_suspend(&self) {
        let mut status = self.lock_status();
        suspend_process_self(self.proc_state(), self.rcount_mut(&mut status));
    }
}

impl ProcRef {
    /// The end of the running process's exit, ERTS_CONTINUE_EXIT_DONE: FREE without ACTIVE in
    /// `p->state` (the inactivation), `esdp->free_process` instead of `esdp->current_process`,
    /// and the release of the process after thread progress. Marks in `p_flags` whether the
    /// dirty scheduler must defer deleting the process's resources.
    // Port of erts/emulator/beam/erl_process.c (erts_continue_exit_process,
    // ERTS_CONTINUE_EXIT_DONE), OTP-29.1.1.
    pub fn erts_proc_exit_done(&self, esdp: &ErtsSchedulerData, p_flags: &mut u32) {
        debug_assert_ne!(self.proc_state().load(Ordering::Relaxed) & psflg::FREE, 0);
        let process = self.ptr();
        let state = self.run_state().exit_done(process);
        esdp.current_to_free_process(process);
        if state & (psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS) != 0 {
            *p_flags |= arinsal_term::pflags::F_DELAYED_DEL_PROC;
        }
        // `erts_schedule_thr_prgr_later_cleanup_op(erts_proc_dec_refc, &p->common, ...)`: the
        // reference the process table held until the ptab delete is released only after thread
        // progress, so a lookup that loaded the slot before the delete, a reader of
        // `esdp->free_process`, and this scheduler while it schedules the process out, may
        // still use the process.
        erts_schedule_thr_prgr_later_cleanup_op(
            proc_ref::raw::release_process,
            process.into_raw(),
            self.release_op(),
            Process::ALLOCATION_SIZE,
        );
    }
}

impl Process {
    /// Whether events wait in this process's shared input queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_fetch__), OTP-29.1.1.
    pub fn has_pending_input(&self) -> bool {
        self.proc_state().load(Ordering::SeqCst) & psflg::SIG_IN_Q != 0
    }
    /// Force installation of parallel sender buffers for runtime regression tests.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:10700-10718, OTP-29.1.1.
    pub fn force_parallel_signal_buffers(&self) -> bool {
        self.force_buffers_enabled(self.proc_state())
    }
    /// Whether the process is executing on a dirty scheduler.
    ///
    /// Port of erts/emulator/beam/erl_process.h (`ERTS_PSFLG_DIRTY_RUNNING`), OTP-29.1.1.
    pub fn dirty_running(&self) -> bool {
        self.proc_state().load(Ordering::SeqCst) & psflg::DIRTY_RUNNING != 0
    }
    /// Whether a dirty signal handler acts for a process queued for a dirty scheduler and not
    /// executing. Port of erts/emulator/beam/erl_process.h (`ERTS_PSFLG_DIRTY_ACTIVE_SYS`).
    pub fn dirty_queued(&self) -> bool {
        let state = self.proc_state().load(Ordering::SeqCst);
        state & psflg::DIRTY_WORK != 0 && state & psflg::DIRTY_RUNNING == 0
    }

    /// Access a remote scheduler's timer through this process's BIF-timer tree.
    // Port of erts/emulator/beam/erl_hl_timer.c (try_access_sched_remote_btm, access_btm),
    // OTP-29.1.1.
    fn try_access_sched_remote_btm(
        &self,
        esdp: &ErtsSchedulerData,
        refn: [u32; 3],
        cancel: bool,
    ) -> Option<Option<u64>> {
        // Thread progress keeps the timer readable after releasing BTM.
        let mut btm = self.lock_btm();
        if self.proc_state().load(Ordering::Acquire) & psflg::EXITING != 0 {
            return None;
        }
        let timer = self.bif_timers(&mut btm).lookup_timer(refn)?;
        drop(btm);
        let Some((remaining, unlinked)) = timer.access_btm(cancel, || time_left_now_ms(esdp))
        else {
            return Some(None);
        };
        if unlinked {
            queue_canceled_timer(esdp, timer.sid(), timer);
        }
        Some(Some(remaining))
    }

    /// Take the oldest signal from the outer queue for a task without an inner queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_receive_helper),
    // OTP-29.1.1.
    pub fn receive(&self) -> Option<OwnedSignal<Event>> {
        let (signal, fetched) = self.fetch_first(self.proc_state());
        erts_schedule_sched_sig_notify(|| self.pid(), fetched.notify);
        signal
    }

    /// Change RUNNING_SYS to RUNNING after system work, or return the state for schedule-out.
    // Port of erts/emulator/beam/erl_process.c:10377-10404 (erts_schedule), OTP-29.1.1.
    pub fn running_sys_to_running(&self) -> Result<u32, u32> {
        self.run_state().running_sys_to_running()
    }

    /// Schedule dirty system execution for this running process unless it is exiting.
    // Port of erts/emulator/beam/erl_process.h (erts_schedule_dirty_sys_execution), OTP-29.1.1.
    pub fn set_dirty_active_sys(&self) {
        let state = self.proc_state();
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
    pub fn send_self(&self, mut msg: MessageNode) -> Result<(), Error> {
        msg.set_from(self.pid().into());
        self.send_self_node(msg)
    }

    /// Send an already allocated message node to this process's own outer queue.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message), OTP-29.1.1.
    pub fn send_self_node(&self, signal: OwnedSignal<Event>) -> Result<(), Error> {
        let pid = self.pid();
        self.set_maybe_self_sigs();
        self.push_routed_node(self.proc_state(), || signal_buffer_slot(pid.into()), signal)
            .map_err(|_| Error::NoProcess)?;
        Ok(())
    }

    /// Insert `ERTS_SIG_Q_OP_FLUSH` into the process's outer queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3545-3547 (proc_queue_signal),
    // OTP-29.1.1. The NULL sender leaves MAYBE_SELF_SIGS alone and the enable flag is zero
    // because the receiver is already running.
    pub fn queue_self_flush(
        &self,
        from: arinsal_term::Term,
        force_flush: bool,
        slot: Option<usize>,
    ) -> Result<(), Error> {
        let signal = plain_event_node(Signal::Flush);
        let state = if force_flush {
            self.push_after_flush_node(self.proc_state(), signal)
                .map_err(|_| Error::NoProcess)?
        } else {
            let slot = slot.unwrap_or_else(|| signal_buffer_slot(from));
            self.push_routed_node(self.proc_state(), || slot, signal)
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
        self.proc_xstate().load(Ordering::Relaxed) & pxsflg::MAYBE_SELF_SIGS != 0
    }

    /// Clear `ERTS_PXSFLG_MAYBE_SELF_SIGS`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7114-7122, OTP-29.1.1.
    pub fn clear_maybe_self_sigs(&self) {
        self.proc_xstate()
            .fetch_and(!pxsflg::MAYBE_SELF_SIGS, Ordering::Relaxed);
    }

    /// Whether `ERTS_PROC_HAS_INCOMING_SIGNALS` sees signals in either queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:396-400, OTP-29.1.1.
    pub fn has_incoming_signals(&self) -> bool {
        self.proc_state().load(Ordering::Acquire) & (psflg::SIG_Q | psflg::SIG_IN_Q) != 0
    }

    /// Preserve the signal task's priority after that task makes the process exit.
    // Port of erts/emulator/beam/erl_process.c (exit_permanent_prio_elevation), OTP-29.1.1.
    pub fn exit_permanent_sys_task_priority(&self, priority: Priority) {
        self.exit_permanent_sys_task_prio(self.proc_state().load(Ordering::Acquire), priority);
    }

    /// A task of priority `prio` joined the delayed GC queues: `ERTS_PSFLG_DELAYED_SYS` is set
    /// and the actual priority is elevated to the task's.
    // Port of erts/emulator/beam/erl_process.c:11780-11800 (save_gc_task, the state update at the
    // end), OTP-29.1.1.
    pub fn save_gc_task_state(&self, prio: Priority) {
        let prio = prio.index() as u32;
        let state = self.proc_state();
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
    pub fn move_delayed_gc_tasks(&self, mut delayed: SysTaskQsRef) {
        let mut slot = self.lock_status();
        // `proc_sys_task_queues_free(dgc_tsk_qs)` once STATUS is released.
        let stqs = self.sys_task_qs(&mut slot);
        let unused_qs = match stqs.as_mut() {
            None => {
                *stqs = Some(delayed);
                None
            }
            Some(queues) => {
                queues.push_delayed_front(&mut delayed);
                Some(delayed)
            }
        };
        let state = self.proc_state();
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
        drop(slot);
        drop(unused_qs);
    }
}

/// `erts_get_current_pid()`: the id of the process in `esdp->current_process`, else in
/// `esdp->free_process`, of the calling thread's scheduler; `None` (`THE_NON_VALUE`) while it
/// runs a port or nothing, and off a scheduler.
// Port of erts/emulator/beam/erl_process.h (erts_get_current_process, erts_get_current_pid),
// OTP-29.1.1.
pub(crate) fn erts_get_current_pid() -> Option<Term> {
    sched_data_key::erts_get_scheduler_data(|esdp| {
        let process = esdp.current_process().or_else(|| esdp.free_process())?;
        process.self_pid().and_then(Pid::to_term)
    })
    .flatten()
}

/// Take a reference to the process the scheduler is executing.
// Port of erts/emulator/beam/erl_process.h (erts_proc_inc_refc), OTP-29.1.1.
pub fn erts_current_proc_ref(esdp: &ErtsSchedulerData) -> ProcRef {
    esdp.current_process()
        .expect("a running BIF has a current process")
        .inc_refc()
}

/// Resume a retained process from scheduler aux work with STATUS held.
// Port of erts/emulator/beam/erl_process.c (erts_resume), OTP-29.1.1.
pub fn erts_resume_process_locked(
    _esdp: &ErtsSchedulerData,
    process: &ProcRef,
    status: &mut StatusLock<'_>,
) {
    process.erts_resume_locked(status);
}

/// The scheduler-data operations BIFs reach through `erts_proc_sched_data(c_p)`.
impl ErtsSchedulerData {
    /// Whether the current process is one of the retained dirty signal handlers.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_internal_dirty_process_handle_signals_1),
    // OTP-29.1.1.
    pub fn is_dirty_signal_handler(&self) -> bool {
        let Some(current) = self.current_process() else {
            return false;
        };
        let Some(handlers) = raw::dirty_signal_handlers() else {
            return false;
        };
        [&handlers.normal, &handlers.high, &handlers.max]
            .into_iter()
            .any(|handler| std::ptr::eq(&**handler, &**current))
    }

    /// Scheduler-wide reductions committed before this process turn.
    pub fn total_reductions(&self) -> u64 {
        erts_get_total_reductions(self)
    }
    /// Read exact reductions while all other managed schedulers are paused at a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        erts_get_exact_total_reductions(self)
    }
    /// Read cheap scheduler counters without taking a scheduler-local snapshot.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        statistics_counters()
    }
    /// `erts_sched_stats` plus the running slice's `current` reductions
    /// (`erts_current_reductions`: used so far, not yet reported).
    pub fn scheduler_stats(&self, current: u32) -> SchedulerStats {
        scheduler_stats(u64::from(current))
    }
    /// `esdp->sched_wall_time.enabled` changed by `reply_sched_wall_time`.
    // Port of erts/emulator/beam/erl_process.c (reply_sched_wall_time), OTP-29.1.1.
    pub fn set_wall_time_enabled(&self, enabled: bool) {
        if let SchedulerWallTimeData::Normal(state) = &self.sched_wall_time {
            let mut value = state.get();
            value.set_enabled(enabled, balance::utilization_balancing());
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
        dirty_scheduler_wall_time_snapshots(include_dirty_io)
    }
    /// Update `sched_wall_time.working` at a scheduler work/idle transition.
    // Port of erts/emulator/beam/erl_process.c (sched_wall_time_change), OTP-29.1.1.
    pub fn sched_wall_time_change(&self, working: bool) {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => {
                let mut value = state.get();
                if value.need {
                    let ts = sched_wall_time_ts();
                    self.runq().sched_util.update_avg_sched_util(ts, working);
                    value.change_working(ts, working);
                    state.set(value);
                }
            }
            SchedulerWallTimeData::Dirty(state) => {
                state.change_working(sched_wall_time_ts(), working);
            }
        }
    }
    fn wall_time_snapshot(&self) -> SchedulerAccountingSnapshot {
        match &self.sched_wall_time {
            SchedulerWallTimeData::Normal(state) => state.get().snapshot(),
            SchedulerWallTimeData::Dirty(state) => state.snapshot(sched_wall_time_ts()),
        }
    }
    /// Runs `op` with every other managed thread blocked (`erts_thr_progress_block`).
    // Port of erts/emulator/beam/erl_process.c (erts_sched_stat_modify), OTP-29.1.1.
    pub fn with_thread_progress_blocked(&self, op: impl FnOnce()) {
        let mut op = Some(op);
        erts_thr_progress_block_during(self, &mut || op.take().expect("operation runs once")());
    }
}

/// Publish the held monitor only when it is for `to`, so the signal to `to` goes after it.
/// `to` is the receiver's tagged id word (`receiver->common.id`).
#[inline(always)]
fn send_pending_signal_to(to: u64) {
    erts_get_scheduler_data(|esdp| {
        if let Some(normal) = esdp.as_normal()
            && let Some(sig) = normal.pending_signal.take_for(to)
        {
            let from = crate::process::Message::monitor_signal_origin(&sig);
            send_held_monitor(Some(normal), None, from, Pid::from_pixdata(to >> 4), sig);
        }
    });
}

/// Send a held process monitor now: `proc_queue_signal` of the monitor itself, from its
/// sender (`c_p->common.id`, the node's sender). The monitor BIF has already returned, so a
/// dead target must bounce DOWN (erl_proc_sig_queue.c:1131-1135 and
/// erts_proc_sig_send_pending, `erts_proc_sig_send_monitor_down(.., am_noproc)`).
pub(crate) fn send_held_monitor(
    esdp: Option<&ErtsSchedulerData>,
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    sig: OwnedSignal<Event>,
) {
    if let Err(error) =
        queue_signal_direct(esdp, sender, from, to, sig, None, false, sigtag::OP_MONITOR)
    {
        bounce_rejected_monitor(esdp, sender, from, to, error.node);
    }
}

/// Bounce `am_noproc` directly using the held monitor's target half (zero allocation), matching
/// `erts_proc_sig_send_monitor_down(sender, from, (ErtsMonitor*)pend_sig, am_noproc)`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1140,1153,1235,2814
// (proc_queue_signal, erts_proc_sig_send_monitor_down), OTP-29.1.1.
#[cold]
#[inline(never)]
fn bounce_rejected_monitor(
    esdp: Option<&ErtsSchedulerData>,
    sender: Option<&Process>,
    from: arinsal_term::Term,
    dead: Pid,
    held: OwnedSignal<Event>,
) {
    // Only an ERTS_MON_TYPE_PROC monitor is held (proc_queue_signal), and its origin is the
    // process that sent it (erts_proc_sig_send_monitor_down(sender, from, ..)).
    let half = crate::proc_create::ProcessMonitorData::take_signal_half(held);
    let watcher =
        Pid::from_term(half.view().other()).expect("a held process monitor has a process origin");
    let down = crate::proc_create::ProcessMonitorData::half_down_signal(
        half,
        arinsal_term::Term::atom(arinsal_term::atoms::NOPROC),
    );
    let order_from = if sender.is_some() { from } else { dead.into() };
    let _ = queue_signal_direct(
        esdp,
        sender,
        order_from,
        watcher,
        down,
        None,
        false,
        sigtag::OP_MONITOR_DOWN,
    );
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
}

/// [`erts_schedule_thr_prgr_later_op`] for a release of `size` bytes: the wakeup is asked
/// for only once the pending bytes pass the cleanup threshold.
// Port of erts/emulator/beam/erl_process.c:2361 (erts_schedule_thr_prgr_later_cleanup_op),
// OTP-29.1.1.
pub fn erts_schedule_thr_prgr_later_cleanup_op(
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
    size: usize,
) {
    let esdp = sched_data_key::erts_get_scheduler_data_ref()
        .expect("erts_schedule_thr_prgr_later_cleanup_op on a normal scheduler");
    let later = enqueue_later_op(esdp, later_func, later_data, lop);
    esdp.aux_work_data
        .haw_thr_prgr_later_cleanup_op_wakeup(later, size);
}

// Port of erts/emulator/beam/erl_process.c:2324 (enqueue_later_op), OTP-29.1.1.
#[inline]
fn enqueue_later_op(
    esdp: &ErtsSchedulerData,
    later_func: fn(*mut ()),
    later_data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
) -> u64 {
    debug_assert!(!esdp.sched_type.is_dirty());
    esdp.aux_work_data
        .enqueue_later_op(later_func, later_data, lop)
}

/// `esdp->current_process` of a normal scheduler, whose main lock the slice holds, or `None`
/// off a process. A process that blocks thread progress first releases that lock: a managed
/// thread waiting for it (`wait_for_locks` sleeps without a thread-progress wait) has to get
/// it to reach the progress point the block waits for.
// Port of the erts callers of erts_thr_progress_block running a process:
// beam_bif_load.c:467,713,857, bif.c:5056,5072,5096,5150, dist.c:5016,7175,
// erl_bif_info.c:2957,4456,5085,5375, erl_process.c:12122, erl_bif_trace.c:1089,3578,3711
// (`erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN); erts_thr_progress_block();`), OTP-29.1.1.
fn current_main_holder(esdp: &ErtsSchedulerData) -> Option<ProcPtr> {
    esdp.worker?;
    esdp.current_process()
}

/// `erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN)` of the main lock [`current_main_holder`]'s
/// slice holds without a guard.
fn unlock_current_main(c_p: Option<&Process>) {
    if let Some(c_p) = c_p {
        MainLock::safelock_unlock(c_p.native_abi());
    }
}

/// `erts_proc_lock(c_p, ERTS_PROC_LOCK_MAIN)`: retake what [`unlock_current_main`] released.
fn relock_current_main(c_p: Option<&Process>) {
    if let Some(c_p) = c_p {
        MainLock::safelock_relock(c_p.native_abi());
    }
}

/// Configured normal scheduler count, one per normal run queue.
// Port of erts/emulator/beam/erl_process.c (erts_no_schedulers, erts_no_run_queues), OTP-29.1.1.
pub(crate) fn erts_no_schedulers() -> usize {
    balance::no_run_queues()
}

fn normal_run_queue_counts(include_active: bool) -> Vec<u64> {
    normal_run_queues()
        .iter()
        .map(|rq| rq.total_len().max(0) as u64 + u64::from(include_active && rq.is_executing()))
        .collect()
}

/// Read queue lengths and, when requested, the executing schedulers.
// Port of erts/emulator/beam/erl_process.c:9240-9300 (run_queues_len_aux, erts_run_queues_len), OTP-29.1.1.
pub(crate) fn erts_run_queues_len(include_active: bool, include_dirty_io: bool) -> Vec<u64> {
    let mut lengths = normal_run_queue_counts(include_active);
    for kind in [DirtyKind::Cpu, DirtyKind::Io]
        .into_iter()
        .take(1 + usize::from(include_dirty_io))
    {
        let len = dirty_run_queue(kind).total_len().max(0) as u64;
        let active = if include_active {
            DIRTY_COUNT[kind.index()].active.load(Ordering::Relaxed) as u64
        } else {
            0
        };
        lengths.push(len + active);
    }
    lengths
}

/// Total, reached online and active counts in normal, dirty CPU and dirty I/O order.
// Port of erts/emulator/beam/erl_process.c:8130 (erts_schedulers_state), OTP-29.1.1.
pub(crate) fn erts_schedulers_state() -> [[usize; 3]; 3] {
    let state = schdlr_sspnd().mtx.lock();
    let dirty_io = state.online.dirty_io;
    [
        [
            erts_no_schedulers(),
            state.current_online.normal,
            state.active.normal,
        ],
        [
            ERTS_NO_DIRTY_CPU_SCHEDULERS.load(Ordering::Relaxed),
            state.current_online.dirty_cpu,
            state.active.dirty_cpu,
        ],
        [dirty_io, dirty_io, state.active.dirty_io],
    ]
}

/// CPU assignments from the scheduler-to-CPU map.
// Port of erts/emulator/beam/erl_cpu_topology.c:930 (erts_get_schedulers_binds), OTP-29.1.1.
pub(crate) fn erts_get_schedulers_binds(_esdp: &ErtsSchedulerData) -> Vec<Option<usize>> {
    crate::natives::erl_cpu_topology::read_topology()
        .scheduler2cpu_map
        .iter()
        .map(|relation| relation.bound_id)
        .collect()
}

/// Effective multi-scheduling block, as reported by the blocker lists.
// Port of erts/emulator/beam/erl_process.c:8677 (erts_is_multi_scheduling_blocked), OTP-29.1.1.
pub(crate) fn erts_is_multi_scheduling_blocked() -> &'static str {
    schdlr_sspnd().mtx.lock().blocker_state()
}

/// Visit each distinct blocker in list order while holding the suspend mutex.
// Port of erts/emulator/beam/erl_process.c:8692 (erts_multi_scheduling_blockers), OTP-29.1.1.
pub(crate) fn erts_multi_scheduling_blockers<R>(
    normal: bool,
    body: impl FnOnce(usize, &mut dyn Iterator<Item = Pid>) -> R,
) -> R {
    let state = schdlr_sspnd().mtx.lock();
    let blockers = if normal {
        &state.normal_block.blockers
    } else {
        &state.full_block.blockers
    };
    let mut unique = blockers.iter().enumerate().filter_map(|(index, entry)| {
        let pid = erts_proclist_pid(entry);
        blockers
            .iter()
            .take(index)
            .all(|previous| erts_proclist_pid(previous) != pid)
            .then_some(pid)
    });
    body(blockers.iter().count(), &mut unique)
}

/// Change the requested online scheduler counts, suspending normal changers until handoff.
// Port of erts/emulator/beam/erl_process.c:8228 (erts_set_schedulers_online), OTP-29.1.1.
pub fn erts_set_schedulers_online(
    c_p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    requested: i64,
    old_no: &mut usize,
    dirty_only: bool,
) -> SchedulerSuspendResult {
    use arinsal_term::pflags::F_SCHDLR_ONLN_WAITQ;

    let total = erts_no_schedulers();
    let dirty_total = erts_dirty_cpu_schedulers().len();
    if requested < 1
        || requested as u64 > total as u64
        || (dirty_only && requested as u64 > dirty_total as u64)
    {
        return SchedulerSuspendResult::Invalid;
    }
    let requested = requested as usize;
    let p = esdp
        .current_process()
        .expect("system_flag runs in a process");
    if !dirty_only {
        p.erts_suspend();
    }

    let sspnd = schdlr_sspnd();
    let mut state = sspnd.mtx.lock();
    if !dirty_only {
        let changing = sspnd.changing.load(Ordering::Relaxed) & SCHDLR_SSPND_CHNG_ONLN != 0;
        let first = state
            .chngq
            .iter()
            .next()
            .map(|plp| erts_proclist_same(plp, &p));
        if changing || first == Some(false) {
            c_p.heap_mut().abi.flags |= F_SCHDLR_ONLN_WAITQ;
            state.chngq.store_last(erts_proclist_create(&p));
            return SchedulerSuspendResult::YieldRestart;
        }
        if first == Some(true) {
            debug_assert_eq!(state.changer, Term::atom(atoms::TRUE));
            state.changer = Term::atom(atoms::FALSE);
            c_p.heap_mut().abi.flags &= !F_SCHDLR_ONLN_WAITQ;
            state.chngq.fetch_first();
        }
    }

    let online = state.online.normal;
    let dirty_online = state.online.dirty_cpu;
    *old_no = if dirty_only { dirty_online } else { online };
    let mut result = SchedulerSuspendResult::Done;
    let mut main_unlocked = false;
    let mut resume_next = None;
    if dirty_only && requested > online {
        result = SchedulerSuspendResult::Invalid;
    } else {
        let dirty_no = if dirty_only {
            requested
        } else {
            let total_pct = dirty_total * 100 / total;
            let onln_pct = requested * total_pct / online;
            (dirty_online * onln_pct / 100).max(1)
        };
        let change_normal = !dirty_only && requested != online;
        let change_dirty = dirty_no != dirty_online;
        let mut change_flags = 0;
        if change_dirty {
            change_flags |= SCHDLR_SSPND_CHNG_DCPU_ONLN;
            state.online.dirty_cpu = dirty_no;
        }
        if change_normal {
            change_flags |= SCHDLR_SSPND_CHNG_ONLN;
            state.online.normal = requested;
        }
        if change_flags != 0 {
            sspnd.changing.fetch_or(change_flags, Ordering::Relaxed);
        }

        let increase = if change_normal {
            requested > online
        } else {
            dirty_no > dirty_online
        };
        if change_dirty {
            if state.full_block.ongoing {
                for ix in dirty_no.min(dirty_online)..dirty_no.max(dirty_online) {
                    ssi::erts_sched_poke(erts_dirty_cpu_scheduler_ix(ix).ssi);
                }
            } else if increase {
                for ix in dirty_online..dirty_no {
                    dirty_sched_ix_resume_wake(DirtyKind::Cpu, ix);
                }
            } else {
                for ix in dirty_no..dirty_online {
                    dirty_sched_ix_suspend_wake(DirtyKind::Cpu, ix);
                }
                dirty_sched_ix_wake(DirtyKind::Cpu, 0);
            }
        }
        if change_normal {
            if state.full_block.ongoing || state.normal_block.ongoing {
                for ix in requested.min(online)..requested.max(online) {
                    ssi::erts_sched_poke(erts_scheduler_ix(ix).ssi);
                }
            } else {
                unlock_current_main(Some(p.process()));
                main_unlocked = true;
                balance::change_no_used_runqs(requested);
                for ix in online..requested {
                    resume_run_queue(ix);
                }
                for ix in requested..total {
                    suspend_run_queue(ix);
                }
                for ix in requested..online {
                    runq(ix).wake_scheduler();
                }
            }
            debug_assert_eq!(state.changer, Term::atom(atoms::FALSE));
            state.changer = p.pid().id;
            result = SchedulerSuspendResult::YieldDone;
        }
    }

    if result != SchedulerSuspendResult::YieldDone {
        resume_next = state.chngq.iter().next().map(erts_proclist_pid);
        if resume_next.is_some() {
            state.changer = Term::atom(atoms::TRUE);
        }
    }
    debug_assert!(state.online.dirty_cpu <= state.online.normal);
    drop(state);
    if main_unlocked {
        relock_current_main(Some(p.process()));
    }
    if !dirty_only && result != SchedulerSuspendResult::YieldDone {
        resume_process(&p);
    }
    if let Some(pid) = resume_next {
        schdlr_sspnd_resume_proc(pid);
    }
    result
}

/// Remove an exiting scheduler-online waiter and hand off its change right if it had one.
// Port of erts/emulator/beam/erl_process.c:8169 (abort_sched_onln_chng_waitq), OTP-29.1.1.
pub(crate) fn abort_sched_onln_chng_waitq(p: &mut CP<'_>, _esdp: &ErtsSchedulerData) {
    use arinsal_term::pflags::F_SCHDLR_ONLN_WAITQ;

    let mut state = schdlr_sspnd().mtx.lock();
    let head = state
        .chngq
        .iter()
        .next()
        .is_some_and(|plp| erts_proclist_same(plp, p.process()));
    let in_transit = head && state.changer == Term::atom(atoms::TRUE);
    state
        .chngq
        .remove(|plp| erts_proclist_same(plp, p.process()), false);
    p.heap_mut().abi.flags &= !F_SCHDLR_ONLN_WAITQ;
    if in_transit {
        let next = state.chngq.iter().next().map(erts_proclist_pid);
        if let Some(pid) = next {
            drop(state);
            schdlr_sspnd_resume_proc(pid);
        } else {
            state.changer = Term::atom(atoms::FALSE);
        }
    }
}

/// Apply a multi-scheduling block or unblock for the current process.
// Port of erts/emulator/beam/erl_process.c:8484 (erts_block_multi_scheduling), OTP-29.1.1.
pub fn erts_block_multi_scheduling(
    c_p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    on: bool,
    normal: bool,
    all: bool,
) -> SchedulerSuspendResult {
    use arinsal_term::pflags::{F_HAVE_BLCKD_MSCHED, F_HAVE_BLCKD_NMSCHED};

    let sspnd = schdlr_sspnd();
    let p = esdp
        .current_process()
        .expect("multi_scheduling runs in a process");
    let (have_block, change_flag) = if normal {
        (F_HAVE_BLCKD_NMSCHED, SCHDLR_SSPND_CHNG_NMSB)
    } else {
        (F_HAVE_BLCKD_MSCHED, SCHDLR_SSPND_CHNG_MSB)
    };
    if on {
        p.erts_suspend();
    }
    let mut resume_proc = on;
    let mut main_unlocked = false;
    let mut state = sspnd.mtx.lock();
    let online = state.online.normal;
    let block = if normal {
        &mut state.normal_block
    } else {
        &mut state.full_block
    };
    let result = if on {
        c_p.heap_mut().abi.flags |= have_block;
        if block.change_queue.is_empty()
            && (!block.blockers.is_empty() || (normal && erts_no_schedulers() == 1))
        {
            block.ongoing = true;
            block.blockers.store_last(erts_proclist_create(&p));
            state.change_result()
        } else {
            if block.change_queue.is_empty() {
                unlock_current_main(Some(p.process()));
                main_unlocked = true;
                block.ongoing = true;
                sspnd.changing.fetch_or(change_flag, Ordering::Relaxed);
                balance::change_no_used_runqs(1);
                for ix in 1..erts_no_schedulers() {
                    suspend_run_queue(ix);
                }
                for ix in 1..online {
                    runq(ix).wake_scheduler();
                }
                if !normal {
                    for ix in 0..erts_dirty_cpu_schedulers().len() {
                        dirty_sched_ix_suspend_wake(DirtyKind::Cpu, ix);
                    }
                    for ix in 0..erts_dirty_io_schedulers().len() {
                        dirty_sched_ix_suspend_wake(DirtyKind::Io, ix);
                    }
                }
            }
            block.change_queue.store_last(erts_proclist_create(&p));
            resume_proc = false;
            if state.full_block.ongoing {
                SchedulerSuspendResult::YieldDoneMschedBlocked
            } else {
                SchedulerSuspendResult::YieldDoneNmschedBlocked
            }
        }
    } else {
        if block.ongoing {
            if c_p.heap_mut().abi.flags & have_block != 0 {
                block
                    .blockers
                    .remove(|plp| erts_proclist_same(plp, &p), all);
                if all {
                    block
                        .change_queue
                        .remove(|plp| erts_proclist_same(plp, &p), true);
                }
            }
            if block.blockers.is_empty() && block.change_queue.is_empty() {
                sspnd.changing.fetch_or(change_flag, Ordering::Relaxed);
                c_p.heap_mut().abi.flags &= !have_block;
                block.ongoing = false;
                if !state.full_block.ongoing && !state.normal_block.ongoing {
                    unlock_current_main(Some(p.process()));
                    main_unlocked = true;
                    balance::change_no_used_runqs(online);
                    for ix in 1..online {
                        resume_run_queue(ix);
                    }
                    for ix in online..erts_no_schedulers() {
                        suspend_run_queue(ix);
                    }
                }
                if !state.full_block.ongoing {
                    resume_run_queue(0);
                    for ix in 0..state.online.dirty_cpu {
                        dirty_sched_ix_resume_wake(DirtyKind::Cpu, ix);
                    }
                    for ix in 0..erts_dirty_io_schedulers().len() {
                        dirty_sched_ix_resume_wake(DirtyKind::Io, ix);
                    }
                }
            }
        }
        state.change_result()
    };
    drop(state);
    if main_unlocked {
        relock_current_main(Some(p.process()));
    }
    if resume_proc {
        resume_process(&p);
    }
    result
}

/// Block thread progress for `duration` from this scheduler, the caller's main lock released
/// meanwhile.
// Port of erts/emulator/beam/erl_bif_info.c:5079-5091 (erts_debug:set_internal_state(block,
// Ms): unlock MAIN, erts_thr_progress_block, sleep, erts_thr_progress_unblock, lock MAIN),
// OTP-29.1.1.
pub fn erts_thr_progress_block_for(esdp: &ErtsSchedulerData, duration: Duration) {
    erts_thr_progress_block_with_main_released(esdp, || {
        if !duration.is_zero() {
            thread::sleep(duration);
        }
    });
}

/// Release the current process's MAIN lock throughout the thread progress block.
// Port of erts/emulator/beam/bif.c (system_flag_2, heap limits), OTP-29.1.1.
pub(crate) fn erts_thr_progress_block_with_main_released(
    esdp: &ErtsSchedulerData,
    op: impl FnOnce(),
) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    let progress = erts_thr_progress();
    thr_progress::block(progress);
    op();
    thr_progress::unblock(progress);
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
}

/// Apply a trace operation to the existing tracees with thread progress blocked.
// Port of erts/emulator/beam/erl_bif_trace.c:1100-1166 (trace), OTP-29.1.1.
pub fn erts_trace_existing(
    esdp: &ErtsSchedulerData,
    procs: bool,
    mut trace_process: impl FnMut(&ProcRef, ErtsProcLocks, &mut ErtsTracerRefs) -> bool,
    trace_ports_and_new: impl FnOnce() -> usize,
) -> usize {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    let progress = erts_thr_progress();
    thr_progress::block(progress);
    let mut matches = 0;
    if procs {
        let table = erts_proc();
        table.with_slot_range(0, table.ids.process_slot_count(), |process| {
            let _main = process.lock_main();
            matches += usize::from(process.change_own_tracee(F_SENSITIVE, |refs| {
                trace_process(process, ERTS_PROC_LOCKS_ALL, refs)
            }));
        });
    }
    matches += trace_ports_and_new();
    thr_progress::unblock(progress);
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
    matches
}

/// Run `op` with thread progress blocked and the caller's main lock held: released before
/// the block and retaken once every other managed thread is blocked.
// Port of erts/emulator/beam/beam_bif_load.c:465-469 (finish_loading: unlock MAIN,
// erts_thr_progress_block, lock MAIN) and :516 (erts_thr_progress_unblock), OTP-29.1.1.
pub(crate) fn erts_thr_progress_block_during(esdp: &ErtsSchedulerData, op: &mut dyn FnMut()) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    let progress = erts_thr_progress();
    thr_progress::block(progress);
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
    op();
    thr_progress::unblock(progress);
}

/// Reset sequential tracing for every process while thread progress is blocked.
// Port of erts/emulator/beam/bif.c (system_flag_2, am_reset_seq_trace), OTP-29.1.1.
pub fn erts_reset_seq_trace(
    esdp: &ErtsSchedulerData,
    mut reset: impl FnMut(&mut crate::CP<'_>),
    mut clear_private: impl FnMut(&mut crate::CP<'_>),
    mut clear_token: impl FnMut(std::ptr::NonNull<arinsal_term::message::SignalNode<Event>>),
) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    let progress = erts_thr_progress();
    thr_progress::block(progress);
    let table = erts_proc();
    table.with_slot_range(0, table.ids.process_slot_count(), |process| {
        let mut main = process.lock_main();
        reset(&mut CP::new(process, &mut main));
        process.erts_proc_sig_clear_seq_trace_tokens(
            || clear_private(&mut CP::new(process, &mut main)),
            &mut clear_token,
        );
    });
    thr_progress::unblock(progress);
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
}

/// Return the user priority of a live process.
// Port of erts/emulator/beam/erl_process.c:9444 (`erts_get_process_priority`), OTP-29.1.1.
pub fn erts_proc_priority(_esdp: &ErtsSchedulerData, pid: Pid) -> Option<Priority> {
    let process = erts_proc().lookup(pid)?;
    Some(process.user_priority())
}
/// Handle pending signals for a process running on a dirty scheduler.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:8893
// (`erts_internal_dirty_process_handle_signals_1`), OTP-29.1.1: the main process lock is
// taken with a try-lock.
pub fn erts_internal_dirty_process_handle_signals_1(
    pid: Pid,
    handle: impl FnOnce(&mut CP<'_>, u32) -> bool,
) -> DirtySignals {
    erts_proc()
        .with_live_managed(pid, |process| {
            let state = process.proc_state().load(Ordering::Acquire);
            if !in_dirty_state_word(state) {
                return DirtySignals::Normal;
            }
            if state & (psflg::SIG_Q | psflg::SIG_IN_Q) == 0 {
                return DirtySignals::Idle;
            }
            let cell = process.try_lock_main();
            let state = process.proc_state().load(Ordering::SeqCst);
            if state & psflg::FREE != 0 {
                return DirtySignals::NoProc;
            }
            if !need_dirty_sig_handling(state) {
                return DirtySignals::Normal;
            }
            let Some(mut cell) = cell else {
                return DirtySignals::More;
            };
            if handle(&mut CP::new(process, &mut cell), state) {
                DirtySignals::Handled
            } else {
                DirtySignals::More
            }
        })
        .unwrap_or(DirtySignals::NoProc)
}
/// Begin VM halt and publish the normal scheduler aux-work flags.
// Port of erts/emulator/beam/erl_process.c (`erts_halt`), OTP-29.1.1.
pub fn erts_halt(_esdp: &ErtsSchedulerData, code: i32, timeout: Option<(u64, TimerCallback)>) {
    begin_halt(code, timeout);
}

/// Request shared by `reply_msacc` across aux-work threads and unmanaged gather replies.
// Port of erts/emulator/beam/erl_msacc.c:214 (ErtsMSAccReq), OTP-29.1.1.
pub(super) struct ErtsMsAccReq {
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
    use crate::natives::sys::{flatmap_words, sint_words};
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
    let counters = crate::natives::sys::bld_flatmap(builder, counter_pairs);
    let id = builder.int_from_i64(snapshot.id);
    crate::natives::sys::bld_flatmap(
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
pub(super) fn send_msacc_reply(snapshot: Option<&MsAccSnapshot>, request: &ErtsMsAccReq) {
    const REF_WORDS: usize = 3; // ERTS_REF_THING_SIZE
    let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
    sched_data_key::with_scheduler_data(|esdp| {
        let current = esdp
            .filter(|esdp| esdp.scheduler_id() == Some(request.req_sched))
            .map(|_| request.proc.ptr().as_non_null().as_ptr());
        let queue = |node: MessageNode, locks: ErtsProcLocks| {
            let _ = request
                .proc
                .erts_queue_proc_message(locks, node.from(), node, None);
        };
        if let Some(snapshot) = snapshot {
            let counter_values: [i64; 7] = snapshot
                .counters
                .map(|value| value.min(i64::MAX as u64) as i64);
            let sz = REF_WORDS + 3 + msacc_gather_stats_words(snapshot, &counter_values);
            crate::process::Message::alloc_message_heap(
                &request.proc,
                current,
                from,
                sz,
                |hp| {
                    let reply_ref = arinsal_term::Term::local_ref(hp, request.ref_ids);
                    let mut builder = arinsal_term::TermBuilder::new(hp);
                    let map = erts_msacc_gather_stats(&mut builder, snapshot, &counter_values);
                    builder.tuple2(reply_ref, map)
                },
                queue,
            );
        } else {
            crate::process::Message::alloc_message_heap(
                &request.proc,
                current,
                from,
                REF_WORDS,
                |hp| arinsal_term::Term::local_ref(hp, request.ref_ids),
                queue,
            );
        }
    });
}

// Port of erts/emulator/beam/erl_msacc.c:276 (reply_msacc), OTP-29.1.1.
pub(super) fn reply_msacc(request: &ErtsMsAccReq) {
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
        req_sched: esdp
            .scheduler_id()
            .expect("msacc request runs on a normal scheduler"),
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

/// Cancel the exiting process's BIF timers by destroying its intrusive tree in place.
// Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer, erts_cancel_bif_timers),
// OTP-29.1.1.
fn erts_cancel_bif_timers(
    esdp: &ErtsSchedulerData,
    tree: &mut BifTimerTree,
    reds: &mut isize,
    yield_state: &mut Option<BifTimerYieldState>,
) -> bool {
    const BTM_CANCEL_REDS: isize = 80;
    let mut cursor = yield_state
        .as_ref()
        .map_or_else(BifTimerYieldCursor::default, BifTimerYieldState::cursor);
    *reds = tree.foreach_destroy_yielding(&mut cursor, *reds, |timer, _reds| {
        let sid = timer.sid();
        if timer.exit_cancel_bif_timer() {
            // The process tree's reference goes with the timer to its owner's cleanup.
            if esdp.worker == Some(sid - 1) {
                let service = esdp
                    .timer_service()
                    .expect("the current scheduler owns a timer service");
                service.cleanup_canceled(esdp, timer);
            } else {
                queue_canceled_timer(esdp, sid, timer);
            }
        } else {
            // The wheel already let the timer go (it timed out, or it left the wheel
            // after a cancel): `tw_timer_dec_refc` / `hl_timer_dec_refc` reaching zero
            // on this scheduler schedules the destroy on this scheduler.
            timer.release_exiting_bif_timer();
        }
        BTM_CANCEL_REDS
    });
    if *reds > 0 {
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

/// Release a spawned child's main lock and schedule it on its initialized run queue
/// (erl_create_process: `erts_proc_unlock(p, locks)`, then `schedule_process`).
// Port of erts/emulator/beam/erl_process.c:13006-13121 (erl_create_process), OTP-29.1.1.
pub fn erts_schedule_spawned(spawned: SpawnedProcess) {
    let process = spawned.unlock();
    process.schedule_process(None, 0);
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
pub fn erts_schedule_sched_sig_notify(pid: impl FnOnce() -> Pid, notify: SigNotify) {
    if !notify.any() {
        return;
    }
    // `esdp && esdp->type == ERTS_SCHED_NORMAL ? (int) esdp->no : 1`.
    let tid = match sched_data_key::erts_get_scheduler_id() {
        0 => 1,
        no => no,
    };
    let ssnp = ErtsSchedSignalNotify {
        pid: pid(),
        msig: notify.msig,
        nmsig: notify.nmsig,
    };
    misc_aux_work::schedule_owned(tid, move || sched_sig_notify(ssnp));
}

/// `sched_sig_notify`: notify the process unless the flags it was asked about are handled or
/// another thread set the active flag meanwhile.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1528-1564 (sched_sig_notify), OTP-29.1.1.
fn sched_sig_notify(ssnp: ErtsSchedSignalNotify) {
    sched_data_key::erts_get_scheduler_data(|esdp| {
        erts_proc_lookup_raw(esdp, ssnp.pid, |proc| {
            let state = proc.process.proc_state().load(Ordering::Acquire);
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
            if nmsig {
                let enable = if msig { psflg::ACTIVE } else { 0 };
                proc.process.erts_proc_notify_new_sig(state, enable);
            } else if msig {
                proc.process.erts_proc_notify_new_message(0);
            }
        })
    });
}

/// The `Process *` that `erts_proc_lookup_raw` returns: no reference count is taken, so it
/// is valid only inside the lookup (the managed thread passes no progress point meanwhile).
pub struct RawProc<'a> {
    process: &'a ProcRef,
}

impl RawProc<'_> {
    /// The process to which this lookup refers, valid for the duration of the lookup.
    pub fn proc_ref(&self) -> &ProcRef {
        self.process
    }

    /// The receiver's `p->state` while the raw process lookup is live.
    pub fn state(&self) -> u32 {
        self.process.proc_state().load(Ordering::Relaxed)
    }

    /// `ERTS_PROC_IN_DIRTY_STATE(p->state)`.
    // Port of erts/emulator/beam/erl_process.h:1367, OTP-29.1.1.
    pub fn in_dirty_state(&self) -> bool {
        in_dirty_state(self.process)
    }

    /// Try the target's MAIN lock without scheduling it or changing its scheduler data.
    // Port of erts/emulator/beam/beam_bif_load.c:634 (erts_internal_check_dirty_process_code_2).
    pub fn try_lock_main<R>(&self, body: impl FnOnce(&mut CP<'_>, u32) -> R) -> Option<R> {
        erts_proc_trylock_main(self.process, body)
    }
}

impl ErtsSchedulerData {
    /// The dirty process signal handler of the requested priority.
    // Port of erts/emulator/beam/erl_process.c (dispatch_system_task), OTP-29.1.1.
    pub fn dirty_signal_handler(&self, prio: Priority) -> Option<&ProcRef> {
        let handlers = raw::dirty_signal_handlers()?;
        Some(handlers.for_priority(prio))
    }

    /// Ensure incoming signals of a dirty process are handled at the raised priority.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (maybe_elevate_sig_handling_prio),
    // OTP-29.1.1.
    pub fn erts_ensure_dirty_proc_signals_handled(&self, rp: &RawProc<'_>, prio: Priority) {
        let state = rp.state();
        if need_dirty_sig_handling(state) {
            rp.process
                .erts_ensure_dirty_proc_signals_handled(state, Some(prio), 0);
        }
    }
}

/// Schedule a literal-area GC task at the recipient's user priority.
// Port of erts/emulator/beam/erl_process.c:11590 (erts_schedule_cla_gc), OTP-29.1.1.
pub fn erts_schedule_cla_gc(rp: &RawProc<'_>, task: SysTask) -> Result<(), SysTaskRefused> {
    rp.process
        .schedule_process_sys_task(rp.process.user_priority(), task, psflg::FREE)
}

/// `erts_proc_lookup_raw(pid)` by a thread with scheduler data `esdp`, and `f` on the found
/// process. `None`: no process with that id (`do_send` returns 0).
// Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw), OTP-29.1.1: a normal
// scheduler is a managed thread; a dirty one delays thread progress for the lookup.
pub fn erts_proc_lookup_raw<R>(
    _esdp: &ErtsSchedulerData,
    to: Pid,
    f: impl FnOnce(&RawProc<'_>) -> R,
) -> Option<R> {
    let found = |process: &ProcRef| f(&RawProc { process });
    if thr_progress::is_managed_thread_of(erts_thr_progress()) {
        erts_proc().with_live_managed(to, found)
    } else {
        erts_proc().with_live(to, found)
    }
}

/// Look up a process that has not entered exit, as `erts_proc_lookup` does.
// Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lookup), OTP-29.1.1.
pub fn erts_proc_lookup<R>(
    esdp: &ErtsSchedulerData,
    to: Pid,
    f: impl FnOnce(&RawProc<'_>) -> R,
) -> Option<R> {
    erts_proc_lookup_raw(esdp, to, |rp| {
        (rp.state() & psflg::EXITING == 0).then(|| f(rp))
    })
    .flatten()
}

/// Read the dirty running bits of a live process through the process table.
// Port of erts/emulator/beam/erl_process.c:9216 (erts_internal_is_process_executing_dirty_1),
// OTP-29.1.1.
pub fn erts_internal_is_process_executing_dirty_1(esdp: &ErtsSchedulerData, pid: Pid) -> bool {
    erts_proc_lookup(esdp, pid, |process| {
        process.state() & (psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS) != 0
    })
    .unwrap_or(false)
}

/// Queue a generic system task. An omitted priority uses the target's user priority.
// Port of erts/emulator/beam/erl_process.c:11634 (schedule_generic_sys_task), OTP-29.1.1.
pub fn schedule_generic_sys_task(
    _esdp: &ErtsSchedulerData,
    pid: Pid,
    priority: Option<Priority>,
    new: impl FnOnce() -> SysTask,
) -> bool {
    schedule_generic_sys_task_inner(pid, priority, new)
}

/// Notify a receiver with the process locks already held by the caller.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2080 (erts_proc_notify_new_message), OTP-29.1.1.
pub fn erts_proc_notify_new_message(process: &ProcRef, locks: ErtsProcLocks) {
    process.erts_proc_notify_new_message(locks);
}

/// Deferred notification when a held minor lock prevents sending to the dirty signal handler.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1009 (ErtsDirtySignalHandlerNotification),
// OTP-29.1.1.
struct ErtsDirtySignalHandlerNotification {
    pid: Pid,
    priority: Option<Priority>,
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:1016 (delayed_notify_dirty_signal_handler),
// OTP-29.1.1.
fn delayed_notify_dirty_signal_handler(notification: ErtsDirtySignalHandlerNotification) {
    sched_data_key::erts_get_scheduler_data(|esdp| {
        erts_proc_lookup(esdp, notification.pid, |proc| {
            let state = proc.process.proc_state().load(Ordering::Acquire);
            if need_dirty_sig_handling(state) {
                notify_dirty_signal_handler(notification.pid, state, notification.priority);
            }
        });
    });
}

/// Queue a port or system message on the receiver the caller found.
// Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
pub fn erts_queue_message(
    esdp: &ErtsSchedulerData,
    receiver: &ProcRef,
    receiver_locks: ErtsProcLocks,
    message: OwnedSignal<Event>,
) -> Result<(), Error> {
    receiver.erts_queue_proc_message(receiver_locks, message.from(), message, esdp.as_normal())
}

/// Queue a system message on a process already retained by the auxiliary request.
// Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
pub fn erts_queue_system_message(
    esdp: &ErtsSchedulerData,
    process: &ProcRef,
    mut message: MessageNode,
) -> Result<(), Error> {
    message.set_from(arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM));
    erts_queue_message(esdp, process, 0, message)
}

/// Queue a local process message on the receiver the caller found.
// Port of erts/emulator/beam/erl_message.c (erts_queue_proc_message), OTP-29.1.1.
pub fn erts_queue_proc_message(
    esdp: &ErtsSchedulerData,
    sender: &Process,
    receiver: &ProcRef,
    receiver_locks: ErtsProcLocks,
    mut message: MessageNode,
) -> Result<(), Error> {
    if std::ptr::eq(sender, &**receiver) {
        sender.set_maybe_self_sigs();
    }
    let from = sender.pid().into();
    message.set_from(from);
    // erl_message.c (prepend_pending_sig_maybe): use the sender's bound normal scheduler.
    let normal = if sender.scheduler_data().on_normal_scheduler() {
        esdp.as_normal()
    } else {
        None
    };
    receiver.erts_queue_proc_message(receiver_locks, from, message, normal)
}

/// Attempt `ERTS_PROC_LOCK_MAIN` on a retained process and read its state under the lock.
// Port of erts/emulator/beam/erl_message.c:662-666 (erts_try_alloc_message_on_heap), OTP-29.1.1.
pub fn erts_proc_trylock_main<R>(
    process: &ProcRef,
    body: impl FnOnce(&mut CP<'_>, u32) -> R,
) -> Option<R> {
    let mut cell = process.try_lock_main()?;
    let state = process.proc_state().load(Ordering::Relaxed);
    Some(body(&mut CP::new(process, &mut cell), state))
}
/// `erts_send_message` of `msg` from `from` to `to` by a thread with scheduler data `esdp`.
// Port of erts/emulator/beam/erl_message.c (erts_send_message -> erts_queue_proc_message),
// OTP-29.1.1.
pub fn erts_send_message(
    esdp: &ErtsSchedulerData,
    from: impl Into<arinsal_term::Term>,
    to: Pid,
    mut msg: MessageNode,
) -> Result<(), Error> {
    msg.set_from(from.into());
    erts_queue_message_pid(to, msg, esdp.as_normal())
}

/// Queue a control signal node sent by a process holding MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (`proc_queue_signal`), OTP-29.1.1.
pub fn erts_proc_sig_send_signal_node(
    sender: &Process,
    to: Pid,
    node: OwnedSignal<Event>,
    op: u32,
) -> Result<(), SignalSendError> {
    debug_assert_eq!(op, sigtag::op(node.tag()));
    proc_queue_signal(Some(sender), sender.pid().into(), to, node, false, op)
        .map_err(SignalSendError::from_delivery)
}

/// Queue a monitor target half directly (`erts_proc_sig_send_monitor`), returning the target
/// half untouched when the receiver is gone.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2954 (erts_proc_sig_send_monitor), OTP-29.1.1.
#[inline]
pub fn erts_proc_sig_send_monitor(
    sender: &Process,
    to: Pid,
    target: crate::proc_create::ProcessMonitor,
) -> Result<(), crate::proc_create::ProcessMonitor> {
    let node = crate::proc_create::ProcessMonitorData::target_monitor_signal(target);
    proc_queue_signal(
        Some(sender),
        sender.pid().into(),
        to,
        node,
        false,
        sigtag::OP_MONITOR,
    )
    .map_err(|error| crate::proc_create::ProcessMonitorData::take_signal_half(error.node))
}

/// Queue a prepared NIF select message as `OP_NIF_SELECT`. A dead recipient leaves ownership
/// of the node with the caller.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:2619 (erts_proc_sig_send_nif_select),
// OTP-29.1.1.
pub fn erts_proc_sig_send_nif_select(
    to: Pid,
    node: OwnedSignal<Event>,
) -> Result<(), OwnedSignal<Event>> {
    debug_assert_eq!(sigtag::op(node.tag()), sigtag::OP_NIF_SELECT);
    let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
    proc_queue_signal(None, from, to, node, false, sigtag::OP_NIF_SELECT)
        .map_err(|error| error.node)
}

/// Send the link half as its signal, returning that half if the process has gone.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_link), OTP-29.1.1.
pub fn erts_proc_sig_send_link(
    sender: &Process,
    to: Pid,
    node: OwnedSignal<Event>,
) -> Result<(), OwnedSignal<Event>> {
    debug_assert_eq!(sigtag::OP_LINK, sigtag::op(node.tag()));
    proc_queue_signal(
        Some(sender),
        sender.pid().into(),
        to,
        node,
        false,
        sigtag::OP_LINK,
    )
    .map_err(|error| error.node)
}

/// Allocate and queue a control signal from the process holding MAIN.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (`erts_proc_sig_send_*`), OTP-29.1.1.
pub fn erts_proc_sig_send_signal(
    sender: &Process,
    to: Pid,
    signal: Signal,
) -> Result<(), SignalSendError> {
    let (op, _) = signal.op_type();
    let node = event_node(sender.pid().into(), signal);
    erts_proc_sig_send_signal_node(sender, to, node, op)
}

/// Send a signal via the current scheduler data and the receiver's process table slot.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1076 (proc_queue_signal), OTP-29.1.1.
pub(crate) fn proc_queue_signal(
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    signal: OwnedSignal<Event>,
    force_flush: bool,
    op: u32,
) -> Result<(), DeliveryError> {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal:
    // `ASSERT(ERTS_SIG_IS_NON_MSG(sig))`), OTP-29.1.1: messages go through
    // erts_queue_proc_message.
    debug_assert!(mailbox::non_message_signal(&signal));
    debug_assert_eq!(op, sigtag::op(signal.tag()));
    debug_assert!(sender.is_none_or(|sender| sender.id() == from.word()));
    // erl_proc_sig_queue.c:1082-1083: `esdp = erts_get_scheduler_data()`, then
    // `is_normal_sched`.
    sched_data_key::with_scheduler_data(|esdp| {
        let normal = esdp.and_then(ErtsSchedulerData::as_normal);
        if let Some(normal_esdp) = normal {
            // erl_proc_sig_queue.c:1104-1145: a normal scheduler holds a process monitor
            // in esdp->pending_signal; a second monitor swaps and sends the previous one.
            if op == sigtag::OP_MONITOR && sigtag::ty(signal.tag()) == sigtag::TYPE_MON_PROC {
                let Some((previous_to, previous)) = normal_esdp.pending_signal.replace(to, signal)
                else {
                    return Ok(());
                };
                if let Err(error) = queue_signal_inner(
                    Some(normal_esdp),
                    sender,
                    from,
                    previous_to,
                    previous,
                    None,
                    false,
                    sigtag::OP_MONITOR,
                ) {
                    bounce_rejected_monitor(
                        Some(normal_esdp),
                        sender,
                        from,
                        previous_to,
                        error.node,
                    );
                }
                return Ok(());
            }
            // erl_proc_sig_queue.c:1146-1166: a subsequent signal to the same target carries
            // the held monitor ahead of it.
            let pending = normal_esdp.pending_signal.take_for(to.word());
            return queue_signal_inner(
                Some(normal_esdp),
                sender,
                from,
                to,
                signal,
                pending,
                force_flush,
                op,
            );
        }
        queue_signal_inner(None, sender, from, to, signal, None, force_flush, op)
    })
}

/// Send a signal whose order is determined by the supplied sender term.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal, proc_queue_signal),
// OTP-29.1.1.
pub(crate) fn erts_proc_sig_send_from(
    from: arinsal_term::Term,
    to: Pid,
    signal: Signal,
) -> Result<(), SignalSendError> {
    let (op, ty) = signal.op_type();
    let force_flush =
        op == sigtag::OP_PERSISTENT_MON_MSG && ty == monitor_link::node_type::MONITOR_NODES;
    proc_queue_signal(None, from, to, event_node(from, signal), force_flush, op)
        .map_err(SignalSendError::from_delivery)
}

#[cold]
#[inline(never)]
fn lookup_raw_unmanaged(to: Pid) -> Option<ProcRef> {
    erts_proc().lookup_raw_inc_refc(to)
}

#[cold]
#[inline(never)]
fn queue_traced_link(
    esdp: Option<&ErtsSchedulerData>,
    sender: &Process,
    from: arinsal_term::Term,
    to: Pid,
    process: &ProcPtr,
    signal: OwnedSignal<Event>,
    pending: Option<OwnedSignal<Event>>,
) -> Result<(), DeliveryError> {
    let mut run = ErtsSignalInQueue::new_unbound();
    run.init();
    run.push_back_node(signal);
    erl_trace::sig_enqueue_trace(sender, &mut run);
    let has_pending = pending.is_some();
    if let Some(pending) = pending {
        run.prepend_non_message(pending);
    }
    if let Some(state) = process.queue_messages(process.proc_state(), from, &mut run, 0, None) {
        process.erts_proc_notify_new_sig(state, 0);
        return Ok(());
    }
    if has_pending {
        let held = run.pop_front_signal().expect("pending monitor");
        bounce_rejected_monitor(esdp, Some(sender), from, to, held);
    }
    while let Some(node) = run.pop_front_signal() {
        if run.is_empty() {
            return Err(DeliveryError::from_node(Error::NoProcess, node));
        }
    }
    unreachable!("rejected signal run ends at the link")
}

/// Out-of-line entry into `queue_signal_inner` for cold paths (`send_held_monitor`,
/// `bounce_rejected_monitor`).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn queue_signal_direct(
    esdp: Option<&ErtsSchedulerData>,
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    signal: OwnedSignal<Event>,
    pending: Option<OwnedSignal<Event>>,
    force_flush: bool,
    op: u32,
) -> Result<(), DeliveryError> {
    queue_signal_inner(esdp, sender, from, to, signal, pending, force_flush, op)
}

/// `proc_queue_signal` from `first_last_done:` on: the receiver lookup, the buffer-or-queue
/// enqueue of `pending` (a held monitor for `to`, which goes in front) and `signal`, then
/// `erts_proc_notify_new_sig` with the state the enqueue returned. A receiver that is gone
/// answers the held monitor with `noproc` and hands `signal` back.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (proc_queue_signal, from `rp =
// erts_proc_lookup_raw(pid)` / `first_last_done`), OTP-29.1.1.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn queue_signal_inner(
    esdp: Option<&ErtsSchedulerData>,
    sender: Option<&Process>,
    from: arinsal_term::Term,
    to: Pid,
    signal: OwnedSignal<Event>,
    pending: Option<OwnedSignal<Event>>,
    force_flush: bool,
    op: u32,
) -> Result<(), DeliveryError> {
    // erl_proc_sig_queue.c:1181 and erl_process.h (erts_proc_lookup_raw): a normal
    // scheduler keeps the target alive through its thread-progress interval. Other
    // callers hold the counted result of erts_proc_lookup_raw_inc_refc.
    let retained;
    let process = if esdp.is_some() {
        erts_proc().with_live_raw_word(to.word(), |proc| proc.ptr())
    } else {
        retained = lookup_raw_unmanaged(to);
        retained.as_ref().map(ProcRef::ptr)
    };
    let Some(process) = process else {
        if let Some(held) = pending {
            bounce_rejected_monitor(esdp, sender, from, to, held);
        }
        return Err(DeliveryError::from_node(Error::NoProcess, signal));
    };

    // erl_proc_sig_queue.c:1190-1205 (proc_queue_signal): mark a self signal, then enqueue
    // first..last as one run, including any process monitor held for this receiver.
    if sender.is_some_and(|sender| std::ptr::eq(sender, &**process)) {
        process.set_maybe_self_sigs();
    }
    if op == sigtag::OP_LINK
        && let Some(sender) = sender
        && sender.erts_trace_flags() & (erl_trace::F_TRACE_SOL | erl_trace::F_TRACE_SOL1) != 0
    {
        return queue_traced_link(esdp, sender, from, to, &process, signal, pending);
    }
    let (first, last) = match pending {
        Some(held) => (held, Some(signal)),
        None => (signal, None),
    };
    match process.push_routed_chain(
        process.proc_state(),
        || signal_buffer_slot(from),
        first,
        last,
        0,
        force_flush,
    ) {
        Ok(state) => {
            process.erts_proc_notify_new_sig(state, 0);
            Ok(())
        }
        // erl_proc_sig_queue.c:1221-1241: FREE rejects the original signal and the held
        // monitor is answered with noproc.
        Err((first, None)) => Err(DeliveryError::from_node(Error::NoProcess, first)),
        Err((first, Some(last))) => {
            bounce_rejected_monitor(esdp, sender, from, to, first);
            Err(DeliveryError::from_node(Error::NoProcess, last))
        }
    }
}
/// Send the current process's pending monitor before scheduling it out.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1254 (erts_proc_sig_send_pending), OTP-29.1.1.
fn erts_proc_sig_send_pending(c_p: &Process, esdp: &ErtsSchedulerData) {
    let normal = esdp
        .as_normal()
        .expect("only a normal scheduler holds a pending monitor");
    let (to, sig) = normal.pending_signal.take().expect("pending monitor");
    let from = c_p.pid().into();
    debug_assert_eq!(from, crate::process::Message::monitor_signal_origin(&sig));
    send_held_monitor(Some(normal), Some(c_p), from, to, sig);
}
// Port of erts/emulator/beam/erl_process.c (last_reductions, last_exact_reductions), OTP-29.1.1.
static LAST_REDUCTIONS: AtomicU64 = AtomicU64::new(0);
static LAST_EXACT_REDUCTIONS: AtomicU64 = AtomicU64::new(0);

/// Sum normal and dirty context switches under the ascending run queue locks.
// Port of erts/emulator/beam/erl_process.c (erts_get_total_context_switches), OTP-29.1.1.
pub(crate) fn erts_get_total_context_switches() -> u64 {
    run_queue::raw::atomic_foreach_runq(
        run_queue::raw::aligned_run_queues().iter(),
        0u64,
        |total, rq| total.wrapping_add(rq.context_switches()),
        std::convert::identity,
    )
}

/// `erts_get_total_reductions` (erl_process.c).
pub fn erts_get_total_reductions(_esdp: &ErtsSchedulerData) -> u64 {
    erts_get_total_reductions_with_diff().0
}

/// Advance `last_reductions` before releasing the run queue locks.
// Port of erts/emulator/beam/erl_process.c (erts_get_total_reductions), OTP-29.1.1.
pub(crate) fn erts_get_total_reductions_with_diff() -> (u64, u64) {
    collect_total_reductions(|total| {
        let delta = total.wrapping_sub(LAST_REDUCTIONS.swap(total, Ordering::Relaxed));
        (total, delta)
    })
}

/// Read the exact total reduction count after synchronizing other schedulers.
// Port of erts/emulator/beam/erl_process.c (`erts_get_exact_total_reductions`), OTP-29.1.1.
pub fn erts_get_exact_total_reductions(esdp: &ErtsSchedulerData) -> u64 {
    erts_get_exact_reductions_with_diff(esdp).0
}

/// Release process MAIN until the exact reduction total and history have been sampled.
// Port of erts/emulator/beam/erl_process.c (erts_get_exact_total_reductions), OTP-29.1.1.
pub(crate) fn erts_get_exact_reductions_with_diff(esdp: &ErtsSchedulerData) -> (u64, u64) {
    let c_p = current_main_holder(esdp);
    unlock_current_main(c_p.as_ref().map(ProcPtr::process));
    let reductions = exact_total_reductions();
    relock_current_main(c_p.as_ref().map(ProcPtr::process));
    reductions
}
/// The scheduler statistics `statistics/1` reads (erl_process.c).
pub fn erts_sched_stats(_esdp: &ErtsSchedulerData) -> SchedulerStats {
    scheduler_stats(0)
}
/// `erts_sched_wall_time_change` (erl_process.c, sched_wall_time).
pub fn erts_sched_wall_time_change(esdp: &ErtsSchedulerData, enabled: bool) {
    esdp.sched_wall_time_change(enabled);
}
pub(crate) fn erts_ptab_delete_element(pid: Pid) {
    // Port of erts/emulator/beam/erl_process.c:14448-14456
    // (`erts_ptab_delete_element` while this process is still current), OTP-29.1.1.
    // One delete: the free-id ring hands the slot to the next spawn, and a second
    // delete of the same pix would destroy that process.
    erts_proc().remove(pid);
}
/// A BIF timer from this scheduler to `pid` after `ms`; its reference key.
pub(crate) fn setup_bif_timer_self(
    esdp: &ErtsSchedulerData,
    pid: Pid,
    ms: u64,
    msg: arinsal_term::Term,
) -> Result<u64, Error> {
    let pos = relative_bif_timeout(esdp, ms);
    let rcvr = pid.to_term().ok_or(Error::NoProcess)?;
    let refn = btm_refn(esdp);
    let caller = current_main_holder(esdp);
    setup_bif_timer(esdp, caller.as_deref(), rcvr, pos, msg, refn)
        .then(|| unique::ordinary_ref_key(refn))
        .ok_or(Error::NoProcess)
}

/// Create a BIF timer on `esdp` and link it to its receiver under the BTM lock.
// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer), OTP-29.1.1.
pub(crate) fn erts_setup_bif_timer(
    c_p: ProcPtr,
    esdp: &ErtsSchedulerData,
    receiver: arinsal_term::Term,
    position: TimeoutPos,
    message: arinsal_term::Term,
    refn: [u32; 3],
) {
    setup_bif_timer(esdp, Some(&c_p), receiver, position, message, refn);
}

/// Access a remote scheduler's timer through the calling process's BIF-timer tree.
// Port of erts/emulator/beam/erl_hl_timer.c (try_access_sched_remote_btm), OTP-29.1.1.
pub fn erts_try_access_sched_remote_btm(
    esdp: &ErtsSchedulerData,
    c_p: &Process,
    refn: [u32; 3],
    cancel: bool,
) -> Option<Option<u64>> {
    c_p.try_access_sched_remote_btm(esdp, refn, cancel)
}

/// Parse a BIF timer timeout into its position, wheel/tree and short-timer selection.
// Port of erts/emulator/beam/erl_hl_timer.c (`parse_timeout_pos`), OTP-29.1.1.
pub fn erts_parse_bif_timer_timeout(
    esdp: &ErtsSchedulerData,
    time: i64,
    absolute: bool,
) -> Option<TimeoutPos> {
    const BEGIN_MS: i64 = erl_time_sup::ERTS_MONOTONIC_BEGIN / 1_000_000;
    const END_MS: i64 = erl_time_sup::ERTS_MONOTONIC_END / 1_000_000;
    let now = erl_time_sup::erts_get_monotonic_time(esdp);
    let (deadline, delay, short_time) = if absolute {
        let t = time.checked_sub(erl_time_sup::ERTS_MONOTONIC_OFFSET_MSEC)?;
        if !(BEGIN_MS..=END_MS).contains(&t) {
            return None;
        }
        let tmo = t - (now / 1_000_000) as i64;
        (
            t as u64,
            tmo.max(0) as u64,
            tmo < timer::BIF_TIMER_SHORT_TIME,
        )
    } else {
        let delay = u64::try_from(time).ok()?;
        let deadline = now.div_ceil(1_000_000).checked_add(delay)?;
        if deadline < BEGIN_MS as u64 || deadline > END_MS as u64 {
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

/// `access_btm` of the timer `refn` in this scheduler's `btm_tree`.
// Port of erts/emulator/beam/erl_hl_timer.c (`access_sched_local_btm`), OTP-29.1.1.
pub fn erts_access_sched_local_btm(
    esdp: &ErtsSchedulerData,
    refn: [u32; 3],
    cancel: bool,
) -> Option<u64> {
    access_sched_local_btm(esdp, refn, cancel)
}

/// Start a timer delivering to the calling process.
// Port of erts/emulator/beam/erl_hl_timer.c (`setup_bif_timer`), OTP-29.1.1.
pub fn erts_start_timer(
    esdp: &ErtsSchedulerData,
    sender_pid: Pid,
    ms: u64,
    message: arinsal_term::Term,
) -> Result<u64, Error> {
    setup_bif_timer_self(esdp, sender_pid, ms, message)
}

/// Static handle to the process-wide scheduler once `erts_init_scheduling` has run.
// Port of erts/emulator/beam/erl_process.c (`erts_aligned_scheduler_data` / `erts_no_schedulers`),
// OTP-29.1.1.
static ERTS_SCHEDULER: OnceLock<Scheduler> = OnceLock::new();

/// The scheduler once `erts_init_scheduling` has run; returns `None` before then.
#[inline(always)]
pub(crate) fn erts_scheduler_if_started() -> Option<&'static Scheduler> {
    ERTS_SCHEDULER.get()
}

/// The scheduler of a node whose `erts_init_scheduling` has run.
#[inline(always)]
pub(crate) fn erts_scheduler() -> &'static Scheduler {
    ERTS_SCHEDULER
        .get()
        .expect("erts_init_scheduling built the scheduler")
}

/// Fallible lookup for callers returning `Result<_, VmError>`.
#[inline(always)]
pub(crate) fn try_erts_scheduler() -> Result<&'static Scheduler, crate::VmError> {
    ERTS_SCHEDULER
        .get()
        .ok_or_else(|| crate::VmError::Unsupported("scheduler has stopped".into()))
}

/// Handle to the process-wide scheduler state, which lives until the node exits.
pub struct Scheduler {
    started: AtomicBool,
}

/// A table-list invocation that reconciles removals between 1000-slot scan chunks.
pub(crate) struct PtabListSnapshot {
    table: &'static ErtsPTab,
    marker: Option<usize>,
    invocation_interval: u64,
}

impl PtabListSnapshot {
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    /// Read one table chunk directly into the caller's identifier buffer.
    pub fn scan_chunk_with(&self, first: u32, limit: u32, mut append_pid: impl FnMut(Pid)) -> u64 {
        self.table
            .scan_ptab_list_chunk(first, limit, self.invocation_interval, &mut append_pid)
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
            return (0, true);
        };
        let result = self.table.inspect_ptab_list_deleted(
            marker,
            self.invocation_interval,
            chunk_intervals,
            max_reds,
            append_pid,
        );
        if result.1 {
            self.marker = None;
        }
        result
    }
}

impl Drop for PtabListSnapshot {
    fn drop(&mut self) {
        if let Some(marker) = self.marker {
            self.table.cancel_ptab_list(marker);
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

impl Scheduler {
    /// The halt state of every dirty CPU scheduler followed by every dirty I/O scheduler.
    // Port of erts/emulator/beam/erl_nif.c (erts_nif_wait_calls), OTP-29.1.1.
    pub(crate) fn dirty_nif_halt_info(&self) -> impl Iterator<Item = &'static AtomicU32> {
        dirty_nif_halt_info()
    }

    /// Resume the process referenced by an ERTS structure.
    // Port of erts/emulator/beam/erl_process.c (erts_resume), OTP-29.1.1.
    pub fn erts_resume_process(&self, process: ProcRef) {
        resume_process(&process);
    }

    /// `erts_resume(p, ERTS_PROC_LOCK_STATUS)` with the receiver's status lock held.
    // Port of erts/emulator/beam/erl_process.c:9402 (erts_resume), OTP-29.1.1.
    pub fn erts_resume_process_locked(&self, process: &ProcRef, status: &mut StatusLock<'_>) {
        process.erts_resume_locked(status);
    }

    /// Retain the process in `erts_proc_lookup(pid)` past the current progress point.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup, erts_proc_inc_refc).
    pub fn erts_proc_lookup_ref(&self, pid: Pid) -> Option<ProcRef> {
        erts_proc().lookup(pid)
    }

    /// `erts_start_timer_callback(tmo, callback, arg)`: `callback(arg)` runs on a scheduler
    /// thread once `ms` milliseconds have passed. Any thread may call it: a normal scheduler
    /// creates the timer on its own wheel, every other thread (dirty scheduler, aux or test
    /// thread) asks scheduler 1 to create it.
    // Port of erts/emulator/beam/erl_hl_timer.c:2718 (erts_start_timer_callback), OTP-29.1.1.
    pub fn erts_start_timer_callback(&self, ms: u64, callback: TimerCallback, arg: usize) {
        start_timer_callback_global(ms, callback, arg);
    }

    /// Builds the run queues, scheduler data and dirty pools after early runtime initialization.
    /// Processes spawned before [`Scheduler::erts_start_schedulers`] wait in the run queues.
    ///
    /// Port of erts/emulator/beam/erl_process.c:6090 (erts_init_scheduling) and :6380-6395
    /// (scheduler online counts), OTP-29.1.1: the requested count is installed before threads
    /// start, while current online begins at the scheduler total and each suspended scheduler
    /// updates it.
    pub(crate) fn init_scheduling(
        config: Config,
        online: usize,
        dirty_cpu_online: usize,
    ) -> &'static Self {
        let no_schedulers = config.workers.max(1);
        // Port of erts/emulator/beam/erl_cpu_topology.c:1705-1708 (erts_init_cpu_topology:
        // `max_main_threads = erts_get_cpu_configured(cpuinfo)`, at most `no_schedulers`),
        // OTP-29.1.1.
        MAX_MAIN_THREADS.store(
            crate::natives::erl_cpu_topology::max_main_threads(no_schedulers),
            Ordering::Relaxed,
        );
        let scheduler = Self::build(config, online, dirty_cpu_online);
        assert!(
            ERTS_SCHEDULER.set(scheduler).is_ok(),
            "erts_init_scheduling runs once"
        );
        ERTS_SCHEDULER.get().expect("just initialized")
    }

    fn build(mut config: Config, online: usize, dirty_cpu_online: usize) -> Self {
        assert!(config.reductions > 0);
        config.workers = config.workers.max(1);
        let dirty_cpu = config.dirty_cpu_schedulers.max(1);
        let dirty_io = config.dirty_io_schedulers.max(1);
        ERTS_CONTEXT_REDS.store(config.reductions, Ordering::Relaxed);
        for (slot, &size) in ERTS_SCHED_THREAD_SUGGESTED_STACK_SIZE
            .iter()
            .zip(&config.sched_thread_stack_sizes)
        {
            slot.store(size, Ordering::Relaxed);
        }
        ERTS_NO_DIRTY_CPU_SCHEDULERS.store(dirty_cpu, Ordering::Relaxed);
        DIRTY_COUNT[DirtyKind::Cpu.index()]
            .active
            .store(dirty_cpu as u32, Ordering::Relaxed);
        DIRTY_COUNT[DirtyKind::Io.index()]
            .active
            .store(dirty_io as u32, Ordering::Relaxed);
        assert!((1..=dirty_cpu).contains(&dirty_cpu_online));
        let workers = config.workers;
        // Per-scheduler sleep info storage; its event is prepared by the scheduler thread in
        // erts/emulator/beam/erl_process.c:sched_thread_func, OTP-29.1.1.
        let dirty_allocators = arinsal_alloc::typed::dirty_alloc_instances();
        let sleep_info = ssi::init_sched_sleep_info(workers, dirty_allocators);
        aux_work_raw::init(workers, sleep_info);
        // Port of erts/emulator/beam/erl_init.c:1235 (erl_start -> erts_thr_progress_init),
        // OTP-29.1.1: managed are the schedulers, aux threads, the sys message dispatcher and
        // the poll threads; unmanaged are the async threads and the dirty schedulers.
        let progress = thr_progress::init(
            workers,
            sleep_info.len() + 1 + crate::check_io::erts_no_poll_threads(),
            crate::drv::erts_async_max_threads() + dirty_cpu + dirty_io,
        );
        assert!(
            ERTS_THR_PROGRESS.set(progress).is_ok(),
            "thread progress is initialized once per OS process"
        );
        thr_queue::erts_thr_q_init(workers);
        // Port of erts/emulator/beam/erl_process.c (erts_init_scheduling), OTP-29.1.1.
        arinsal_term::erl_process_sys_task::init_proc_sys_task_queues_alloc(workers);
        run_queue::raw::init_run_queues(
            workers,
            config.utilization_balancing,
            config.forced_wakeup_interval.unwrap_or(0),
        );
        arinsal_term::message::erts_init_message::<Event>(workers);
        timer::erts_hl_timer_init(workers);
        misc_aux_work::init_misc_aux_work(sleep_info, workers);
        run_queue::raw::init_migration_paths();
        balance::init_balance_info(online, config.compact_load, config.utilization_balancing);
        let dirty_cpu_ssi = alloc_dirty_sleep_info(dirty_cpu, dirty_cpu_online);
        let dirty_io_ssi = alloc_dirty_sleep_info(dirty_io, dirty_io);
        let wakeup_other_params = std::array::from_fn(|ix| {
            WakeupOtherParams::new(
                config.wakeup_thresholds[ix].as_deref().unwrap_or("medium"),
                ix == SchedulerType::Normal as usize && config.legacy_wakeup,
            )
        });
        assert!(
            SCHED_WAKEUP_OTHER_PARAMS.set(wakeup_other_params).is_ok(),
            "wakeup-other params are initialized once per OS process"
        );
        schdlr_sspnd().init(workers, online, dirty_cpu, dirty_cpu_online, dirty_io);
        let normal = sleep_info[1..=workers]
            .iter()
            .enumerate()
            .map(|(id, ssi)| {
                build_normal_scheduler_data(id, ssi, workers, &config.busy_wait_thresholds)
            })
            .collect();
        let dirty_cpu_data = dirty_cpu_ssi
            .iter()
            .enumerate()
            .map(|(index, ssi)| {
                build_dirty_scheduler_data(
                    DirtyKind::Cpu,
                    index,
                    ssi,
                    workers,
                    dirty_cpu,
                    &config.busy_wait_thresholds,
                )
            })
            .collect();
        let dirty_io_data = dirty_io_ssi
            .iter()
            .enumerate()
            .map(|(index, ssi)| {
                build_dirty_scheduler_data(
                    DirtyKind::Io,
                    index,
                    ssi,
                    workers,
                    dirty_cpu,
                    &config.busy_wait_thresholds,
                )
            })
            .collect();
        erts_init_scheduler_data(normal, dirty_cpu_data, dirty_io_data);
        // erl_process.c:6361-6365: publish initial run queue migration paths before threads start.
        if online != workers {
            balance::change_no_used_runqs(online);
            for ix in online..workers {
                suspend_run_queue(ix);
            }
        }
        Self {
            started: AtomicBool::new(false),
        }
    }

    /// Starts the normal scheduler threads with the data `Scheduler::init_scheduling`
    /// built, then the dirty CPU and dirty I/O schedulers and the run queue supervisor. A
    /// second call does nothing.
    // Port of erts/emulator/beam/erl_process.c:8909 (erts_start_schedulers), OTP-29.1.1.
    pub fn erts_start_schedulers(&self) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let workers = erts_no_schedulers();
        let dirty_cpu = erts_dirty_cpu_schedulers().len();
        let dirty_io = erts_dirty_io_schedulers().len();
        // Port of erts/emulator/beam/erl_process.c:8909 (erts_start_schedulers), OTP-29.1.1,
        // in its order: the run-queue supervisor, the normal schedulers, the dirty CPU and
        // dirty I/O schedulers.
        let mut opts = EthrThrOpts {
            detached: true,
            ..EthrThrOpts::default()
        };
        // `ethr_tid tid`: erts keeps a scheduler's id in `esdp->tid`, which only the crash
        // dump's thread signals read; the other threads' ids are dropped as here.
        let mut tid: ErtsTid = 0;
        let abort = |slogan: String| -> ! {
            arinsal_term::erts_exit(arinsal_term::ExitMode::Abort, &slogan)
        };
        if balance::runq_supervision_interval() > 0 {
            opts.suggested_stack_size = 16;
            let name = thr_name("erts_runq_sup".to_owned());
            balance::init_runq_supervision();
            let res = ethr_thr_create(
                &mut tid,
                runq_supervisor,
                ptr::null_mut(),
                Some(&EthrThrOpts {
                    name: Some(&name),
                    ..opts
                }),
            );
            if res != 0 {
                abort(format!(
                    "Failed to create run-queue supervision thread, error = {res}"
                ));
            }
        }
        opts.suggested_stack_size = sched_stack_kw(0);
        for ix in 0..workers {
            let esdp = erts_scheduler_ix(ix);
            let name = thr_name(format!("erts_sched_{}", ix + 1));
            let res = ethr_thr_create(
                &mut tid,
                raw::sched_thread_func,
                thr_arg(esdp),
                Some(&EthrThrOpts {
                    name: Some(&name),
                    ..opts
                }),
            );
            if res != 0 {
                abort(format!(
                    "Failed to create scheduler thread {ix}, error = {res}"
                ));
            }
        }
        for ix in 0..dirty_cpu {
            let esdp = erts_dirty_cpu_scheduler_ix(ix);
            let name = thr_name(format!("erts_dcpus_{}", ix + 1));
            opts.suggested_stack_size = sched_stack_kw(1);
            let res = ethr_thr_create(
                &mut tid,
                raw::sched_dirty_cpu_thread_func,
                thr_arg(esdp),
                Some(&EthrThrOpts {
                    name: Some(&name),
                    ..opts
                }),
            );
            if res != 0 {
                abort(format!(
                    "Failed to create dirty cpu scheduler thread {ix}, error = {res}"
                ));
            }
        }
        for ix in 0..dirty_io {
            let esdp = erts_dirty_io_scheduler_ix(ix);
            let name = thr_name(format!("erts_dios_{}", ix + 1));
            opts.suggested_stack_size = sched_stack_kw(2);
            let res = ethr_thr_create(
                &mut tid,
                raw::sched_dirty_io_thread_func,
                thr_arg(esdp),
                Some(&EthrThrOpts {
                    name: Some(&name),
                    ..opts
                }),
            );
            if res != 0 {
                abort(format!(
                    "Failed to create dirty io scheduler thread {ix}, error = {res}"
                ));
            }
        }
        let no_aux_work_threads = ssi::aligned_sched_sleep_info().len();
        let mut ix = 0;
        while ix < no_aux_work_threads {
            let id = if ix == 0 { 1 } else { ix + 1 - workers };
            let name = thr_name(format!("erts_aux_{id}"));
            // `(void *) (Sint) ix`.
            let res = ethr_thr_create(
                &mut tid,
                aux_thread,
                ptr::without_provenance_mut(ix),
                Some(&EthrThrOpts {
                    name: Some(&name),
                    ..opts
                }),
            );
            if res != 0 {
                abort(format!("Failed to create aux thread {ix}, error = {res}"));
            }
            if ix == 0 {
                ix = 1 + workers;
            } else {
                ix += 1;
            }
        }
        crate::check_io::erts_start_poll_threads(&opts);
    }

    /// Run `f` on the state word (`p->state`, [`psflg`]) of `pid`.
    // Port of erts/emulator/beam/erl_process_lock.h:1135 (erts_proc_lookup_raw) followed by a
    // read or cmpxchg of `rp->state`, OTP-29.1.1.
    pub fn with_proc_state<R>(&self, pid: Pid, f: impl FnOnce(&AtomicU32) -> R) -> Option<R> {
        erts_proc().with_live(pid, |process| f(process.proc_state()))
    }
    /// Whether signals wait in the outer signal queue of `pid`. `None` when the process is not
    /// alive. A light caller reads its own state only while this is false.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1547 (pending signal probe), OTP-29.1.1.
    pub fn input_has_pending(&self, pid: Pid) -> Option<bool> {
        erts_proc().with_live(pid, |process| process.has_pending_input())
    }
    /// Whether `pid` is alive with no exit started and no signals queued: the state word has none of
    /// `ERTS_PSFLG_EXITING | SIG_Q | MSG_SIG_IN_Q | NMSG_SIG_IN_Q`. `None` when the process is gone.
    // Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_1: the state test before BIF_TRAP1),
    // OTP-29.1.1.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw: the thread-progress delay
    // only on an unmanaged thread, erts_thr_progress_is_managed_thread), OTP-29.1.1.
    pub fn is_quiet(&self, pid: Pid) -> Option<bool> {
        let check = |process: &ProcRef| {
            process.proc_state().load(Ordering::Acquire)
                & (psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
                == 0
        };
        if thr_progress::is_managed_thread_of(erts_thr_progress()) {
            erts_proc().with_live_managed(pid, check)
        } else {
            erts_proc().with_live(pid, check)
        }
    }
    /// [`Scheduler::is_quiet`] of a managed caller, by the tagged pid word
    /// (`erts_proc_lookup_raw(pid)` followed by the state test of `is_process_alive_1`).
    pub fn is_quiet_word(&self, word: u64) -> Option<bool> {
        erts_proc().with_live_raw_word(word, |process| {
            process.proc_state().load(Ordering::Acquire)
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
        let c_p = sched_data_key::erts_get_scheduler_data(current_main_holder).flatten();
        unlock_current_main(c_p.as_ref().map(ProcPtr::process));
        let progress = erts_thr_progress();
        thr_progress::block(progress);
        relock_current_main(c_p.as_ref().map(ProcPtr::process));
        op();
        thr_progress::unblock(progress);
    }
    /// The thread progress domain of this scheduler, for tables whose elements are freed after
    /// thread progress.
    pub fn progress(&self) -> Progress {
        Progress(Arc::clone(erts_thr_progress()))
    }
    #[cfg(test)]
    /// Spawn a normal-priority process with no code to run yet.
    pub(crate) fn spawn(&self) -> Result<Pid, Error> {
        self.spawn_priority(Priority::Normal)
    }
    #[cfg(test)]
    /// Insert a child at `priority` with its main lock held by the caller, who schedules it
    /// with [`erts_schedule_spawned`] or [`Self::schedule_spawned`].
    pub(crate) fn spawn_unscheduled_handle(
        &self,
        priority: Priority,
    ) -> Result<SpawnedProcess, Error> {
        let run_queue = runq_word(creator_run_queue(), false);
        erts_proc().insert(priority, run_queue, 0)
    }
    /// Insert a child whose fields `build` writes into the allocated block and `init` sets up
    /// in place before it is published, on the one-based scheduler `scheduler_id` when given;
    /// the caller schedules it with [`erts_schedule_spawned`]. A failing `init` frees the
    /// child before it was ever visible.
    ///
    /// Port of erts/emulator/beam/erl_process.c (erl_create_process: alloc_process, then the
    /// fields initialized in place), OTP-29.1.1.
    #[inline(always)]
    pub fn spawn_unscheduled_init<E>(
        &self,
        build: impl for<'a> FnOnce(
            &'a mut std::mem::MaybeUninit<crate::Process>,
        ) -> &'a mut crate::Process,
        init: impl FnOnce(Pid, &mut CP<'_>) -> Result<(), E>,
        priority: Priority,
        scheduler_id: Option<usize>,
    ) -> Result<SpawnedProcess, SpawnInitError<E>> {
        let bound = match scheduler_id {
            Some(id) => {
                let worker = id
                    .checked_sub(1)
                    .filter(|worker| *worker < erts_no_schedulers())
                    .ok_or(SpawnInitError::Table(Error::Capacity))?;
                Some(worker)
            }
            None => None,
        };
        erts_proc().insert_init(
            build,
            init,
            priority,
            bound.map_or_else(
                || runq_word(creator_run_queue(), false),
                |worker| runq_word(runq(worker), true),
            ),
            0,
        )
    }

    /// Like [`Self::spawn_unscheduled_init`], but separates fallible preparation from the
    /// infallible task constructor so the task is written directly into its allocated cell.
    /// `init` writes `p->u.initial` in the embedded prefix. An unbound child inherits its
    /// parent's run queue before it is published.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process/alloc_process), OTP-29.1.1.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)] // The ErlSpawnOpts fields erl_create_process reads.
    pub fn spawn_unscheduled_try_prepare_init<P, E>(
        &self,
        parent: &Process,
        prepare: impl FnOnce() -> Result<P, E>,
        build: impl FnOnce(P, &mut std::mem::MaybeUninit<crate::Process>) -> &mut crate::Process,
        init: impl FnOnce(Pid, &mut CP<'_>) -> Result<(), E>,
        priority: Priority,
        scheduler_id: Option<usize>,
        static_flags: u32,
    ) -> Result<SpawnedProcess, SpawnInitError<E>> {
        let bound = match scheduler_id {
            Some(id) => {
                let worker = id
                    .checked_sub(1)
                    .filter(|worker| *worker < erts_no_schedulers())
                    .ok_or(SpawnInitError::Table(Error::Capacity))?;
                Some(worker)
            }
            None => None,
        };
        erts_proc().insert_try_prepare_init(
            prepare,
            build,
            init,
            priority,
            bound.map_or_else(
                || parent.get_runq_proc().0,
                |worker| runq_word(runq(worker), true),
            ),
            static_flags,
        )
    }
    #[cfg(test)]
    /// [`Self::spawn_unscheduled_handle`] bound to the one-based scheduler `scheduler_id`.
    pub(crate) fn spawn_unscheduled_on_handle(
        &self,
        scheduler_id: usize,
        priority: Priority,
    ) -> Result<SpawnedProcess, Error> {
        let worker = scheduler_id.checked_sub(1).ok_or(Error::Capacity)?;
        if worker >= erts_no_schedulers() {
            return Err(Error::Capacity);
        }
        erts_proc().insert(priority, runq_word(runq(worker), true), 0)
    }
    /// Release the main lock of a child returned by `spawn_unscheduled_*` and schedule it, from
    /// a thread that is not a normal scheduler (erl_create_process's `schedule_process`).
    // Port of erts/emulator/beam/erl_process.c:13006-13121 (erl_create_process), OTP-29.1.1.
    pub fn schedule_spawned(&self, spawned: SpawnedProcess) {
        // A thread that is not a managed scheduler passes no progress point of its own: the
        // reference taken before the unlock keeps the child alive if it exits at once.
        let counted = spawned.process.inc_refc();
        spawned.unlock();
        counted.schedule_process(None, 0);
    }
    /// Spawn onto the boot run queue after initializing the task and `p->u.initial` in place.
    // Port of erts/emulator/beam/erl_process.c:12610-12614 (erl_create_process), OTP-29.1.1.
    pub fn spawn_priority_on_init<E>(
        &self,
        build: impl for<'a> FnOnce(
            &'a mut std::mem::MaybeUninit<crate::Process>,
        ) -> &'a mut crate::Process,
        init: impl FnOnce(Pid, &mut CP<'_>) -> Result<(), E>,
        priority: Priority,
        worker: usize,
        static_flags: u32,
    ) -> Result<Pid, SpawnInitError<E>> {
        if worker >= erts_no_schedulers() {
            return Err(SpawnInitError::Table(Error::Capacity));
        }
        let spawned = erts_proc().insert_init(
            build,
            init,
            priority,
            runq_word(runq(worker), false),
            static_flags,
        )?;
        let pid = spawned.pid();
        // erl_create_process: `erts_proc_unlock(p, locks)`, then schedule_process with the
        // entry on run queue `worker`.
        erts_schedule_spawned(spawned);
        Ok(pid)
    }
    #[cfg(test)]
    /// Spawn a task at a chosen scheduler priority.
    pub(crate) fn spawn_priority(&self, priority: Priority) -> Result<Pid, Error> {
        let spawned = self.spawn_unscheduled_handle(priority)?;
        let pid = spawned.pid;
        self.schedule_spawned(spawned);
        Ok(pid)
    }
    /// Queue a message from one logical sender.
    pub fn send(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        mut msg: MessageNode,
    ) -> Result<(), Error> {
        msg.set_from(from.into());
        erts_queue_message_pid(to, msg, None)
    }

    /// Queue a system reply to a process retained by a scheduler or an auxiliary thread.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
    pub fn erts_queue_system_message(
        &self,
        process: &ProcRef,
        mut message: MessageNode,
    ) -> Result<(), Error> {
        let from = arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM);
        message.set_from(from);
        process.erts_queue_proc_message(0, from, message, None)
    }

    /// [`Self::send`] of a message node the sender allocated.
    pub fn send_node(&self, to: Pid, signal: OwnedSignal<Event>) -> Result<(), Error> {
        erts_queue_message_pid(to, signal, None)
    }

    /// Queue a message from a port or system sender on the process its lookup found.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_message), OTP-29.1.1.
    pub fn erts_queue_message(
        &self,
        receiver: &ProcRef,
        receiver_locks: ErtsProcLocks,
        message: OwnedSignal<Event>,
    ) -> Result<(), Error> {
        receiver.erts_queue_proc_message(receiver_locks, message.from(), message, None)
    }

    /// Queue an external message. The ordering term is valid only during the enqueue.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub fn erts_queue_dist_message(
        &self,
        process: &ProcRef,
        from: arinsal_term::Term,
        message: OwnedSignal<Event>,
    ) {
        if process
            .push_dist_message(process.proc_state(), from, message)
            .is_some()
        {
            process.erts_proc_notify_new_message(0);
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
        mut messages: Vec<MessageNode>,
    ) -> Result<(), Error> {
        if messages.is_empty() {
            return Ok(());
        }
        let from = from.into();
        for message in &mut messages {
            message.set_from(from);
        }
        self.send_node_block(to, messages)
    }
    /// [`Self::send_block`] of message nodes the sender allocated.
    pub fn send_node_block(
        &self,
        to: Pid,
        mut events: Vec<OwnedSignal<Event>>,
    ) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        send_pending_signal_to(to.word());
        let process = erts_proc().lookup(to).ok_or(Error::NoProcess)?;
        process.erts_queue_proc_messages(&mut events)
    }
    /// Queue a signal in the same ordered stream.
    pub fn signal(
        &self,
        from: impl Into<arinsal_term::Term>,
        to: Pid,
        signal: Signal,
    ) -> Result<(), SignalSendError> {
        erts_proc_sig_send_from(from.into(), to, signal)
    }
    /// User priority of a live process.
    pub fn process_priority(&self, pid: Pid) -> Option<Priority> {
        erts_proc().with_live(pid, |process| process.user_priority())
    }
    /// Run `work` on aux work tid `sched_id` at its next auxiliary work point: `0` is the
    /// standard aux thread and `1..=N` are normal schedulers.
    // Port of erts/emulator/beam/erl_process.c:1940-1945, OTP-29.1.1.
    pub fn erts_schedule_misc_aux_work(
        &self,
        sched_id: usize,
        work: impl FnOnce() + Send + 'static,
    ) {
        schedule_misc_aux_work_fn(sched_id, work);
    }
    /// Queue a one-shot operation on the current run queue, or run queue 0 outside a scheduler.
    ///
    /// Port of erts/emulator/beam/erl_process.c (erts_schedule_misc_op), OTP-29.1.1.
    pub fn erts_schedule_misc_op(&self, callback: fn(usize), arg: usize) {
        schedule_misc_op_global(callback, arg);
    }
    /// The run queue of a port created on the calling thread: the calling normal
    /// scheduler's run queue, else run queue 0.
    ///
    /// Port of erts/emulator/beam/io.c:352-359 (create_port), OTP-29.1.1.
    pub fn current_run_queue(&self) -> usize {
        current_worker().unwrap_or(0)
    }
    /// Wake a task that is waiting without a mailbox event.
    pub fn wake(&self, pid: Pid) -> bool {
        wake_waiting(pid)
    }
    /// Number of dirty CPU and dirty I/O scheduler threads.
    pub fn dirty_scheduler_counts(&self) -> (usize, usize) {
        (
            erts_dirty_cpu_schedulers().len(),
            erts_dirty_io_schedulers().len(),
        )
    }
    /// Whether a pid currently identifies a live task.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_lookup_raw: a managed thread
    // delays no thread progress), OTP-29.1.1.
    pub fn lookup(&self, pid: Pid) -> bool {
        self.with_proc_lookup_raw(pid, |_| ()).is_some()
    }

    /// Whether a pid identifies a process that has yet to begin exiting.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lookup), OTP-29.1.1.
    pub fn erts_proc_lookup(&self, pid: Pid) -> bool {
        self.with_proc_lookup_raw(pid, |process| {
            process.proc_state().load(Ordering::Acquire) & psflg::EXITING == 0
        }) == Some(true)
    }

    /// Look up the full pid before executing `f`, including a receiver that is exiting.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lookup_raw), OTP-29.1.1.
    pub fn with_proc_lookup_raw<R>(&self, pid: Pid, f: impl FnOnce(&ProcRef) -> R) -> Option<R> {
        if thr_progress::is_managed_thread_of(erts_thr_progress()) {
            erts_proc().with_live_managed(pid, f)
        } else {
            erts_proc().with_live(pid, f)
        }
    }

    /// The tracer references of `pid` (`common.tracee.first_ref`), read under its
    /// ERTS_PROC_LOCK_TRACE, or `None` when no process has that pid.
    // Port of erts/emulator/beam/erl_trace.c (get_tracer_ref on a process locked with
    // ERTS_PROC_LOCK_TRACE), OTP-29.1.1.
    pub fn erts_proc_tracee(&self, pid: Pid) -> Option<ErtsTracerRefOwners> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.snapshot_tracee())
    }

    /// `ERTS_TRACE_FLAGS(erts_proc_lookup(pid))`: the trace flags summary word of `pid`, read
    /// without a lock, or `None` when no process has that pid.
    // Port of erts/emulator/beam/erl_ptab.h (ERTS_P_ALL_TRACE_FLAGS: `common.tracee.
    // all_trace_flags`, read by other processes without a lock), OTP-29.1.1.
    pub fn erts_proc_trace_flags(&self, pid: Pid) -> Option<u32> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.trace_flags_word().load(Ordering::Acquire))
    }

    /// The process table interval the live task with this pid started in.
    /// Port of erts/emulator/beam/erl_db.c (heir_started_interval), OTP-29.1.1.
    pub fn started_interval(&self, pid: Pid) -> Option<u64> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.started_interval())
    }
    /// `p->static_flags` of the live process `pid`, read without its lock: erl_create_process
    /// sets it before the process is published and nothing writes it later.
    ///
    /// Port of erts/emulator/beam/erl_bif_info.c (erts_internal_is_system_process_1:
    /// `erts_proc_lookup(pid)->static_flags`), OTP-29.1.1.
    pub fn static_flags(&self, pid: Pid) -> Option<u32> {
        erts_proc()
            .lookup(pid)
            .map(|process| process.static_flags())
    }
    /// [`Self::started_interval`] of a new ETS heir, after making sure the table interval is
    /// later, so a later incarnation of the same pid starts in a different interval.
    ///
    /// Port of erts/emulator/beam/erl_db.c (set_heir) and utils.c
    /// (ensure_later_interval_nob), OTP-29.1.1.
    pub fn heir_started_interval(&self, pid: Pid) -> Option<u64> {
        let started = self.started_interval(pid)?;
        erts_proc().ensure_later_interval_nob(started);
        Some(started)
    }
    /// Whether a scheduler is executing the task right now.
    // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_state2status: ERTS_PSFLG_RUNNING), OTP-29.1.1.
    pub fn is_running(&self, pid: Pid) -> bool {
        erts_proc()
            .lookup(pid)
            .is_some_and(|process| process.run_state().load(Ordering::Acquire) == RUNNING)
    }
    /// Inspect a process only while it is not running, holding its main process lock.
    ///
    /// `ERTS_PROC_LOCK_MAIN` excludes a scheduler executing the process while the callback
    /// reads it; the state is checked again after taking the lock.
    /// Port of erts/emulator/beam/erl_debugger.c:570-600, OTP-29.1.1.
    pub fn inspect_waiting<R>(
        &self,
        pid: Pid,
        inspect: impl FnOnce(&crate::Process) -> R,
    ) -> Option<R> {
        // A suspended process may still sit in a run queue (erts: not RUNNING); a scheduler
        // that selects it sets RUNNING before it takes the main lock.
        let inspectable = |state| state == WAITING || state == QUEUED;
        let process = erts_proc().lookup(pid)?;
        if !inspectable(process.run_state().load(Ordering::Acquire)) {
            return None;
        }
        let _main = process.lock_main();
        inspectable(process.run_state().load(Ordering::Acquire)).then(|| inspect(&process))
    }
    /// Run `body` while holding `pid`'s main lock, when the receiver is not executing.
    ///
    /// `run_slice` sets `RUNNING` and then holds `ERTS_PROC_LOCK_MAIN` for the whole slice,
    /// and a dirty job does the same after setting `ERTS_PSFLG_DIRTY_RUNNING`. The lock is
    /// not recursive, so a process that sends to itself fails the try-lock.
    ///
    /// Port of erts/emulator/beam/erl_message.c:661 (`erts_proc_trylock`) and
    /// the volatile-heap check in `erts_try_alloc_message_on_heap`, OTP-29.1.1.
    /// `None` means the caller should allocate a heap fragment instead.
    pub fn try_with_task<R>(
        &self,
        pid: Pid,
        body: impl FnOnce(&mut crate::CP<'_>) -> R,
    ) -> Option<R> {
        let process = erts_proc().lookup(pid)?;
        if receiver_volatile_heap(&process) {
            return None;
        }
        let mut cell = process.try_lock_main()?;
        if receiver_volatile_heap(&process) {
            return None;
        }
        Some(body(&mut CP::new(&process, &mut cell)))
    }
    /// Number of live process table elements, O(1) like `erts_ptab_count`.
    pub fn process_count(&self) -> usize {
        erts_proc().ids.count()
    }
    /// Number of live tasks; this scan is for diagnostics.
    pub fn live_count(&self) -> usize {
        erts_proc().live_count()
    }
    /// Return scheduler-owned task counts and cumulative execution counters.
    pub fn stats(&self) -> SchedulerStats {
        scheduler_stats(0)
    }

    /// Read the counters used by the cheap `statistics/1` selectors without requesting worker
    /// snapshots.
    pub fn statistics_counters(&self) -> (u64, u64, u64) {
        statistics_counters()
    }

    /// Read reductions after all other managed schedulers have reached a progress point.
    pub fn exact_total_reductions(&self) -> u64 {
        exact_total_reductions().0
    }

    /// Completed run queue balance checks (`erts_debug:get_internal_state(nbalance)`).
    pub fn balance_checks(&self) -> u64 {
        balance::checks()
    }

    /// Return the number of scheduler workers owned by this runtime.
    pub fn worker_count(&self) -> usize {
        erts_no_schedulers()
    }

    /// Flags every normal run queue to re-check its CPU binding and wakes its scheduler.
    // Port of erts/emulator/beam/erl_process.c:3932 (erts_sched_notify_check_cpu_bind),
    // OTP-29.1.1.
    pub(crate) fn erts_sched_notify_check_cpu_bind(&self) {
        for worker in 0..self.worker_count() {
            runq(worker)
                .flags
                .fetch_or(balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
            runq(worker).wake_scheduler();
        }
    }

    /// Return the configured number of normal scheduler workers.
    pub fn scheduler_count(&self) -> usize {
        erts_no_schedulers()
    }

    /// Wake every scheduler. A signal dispatcher is not a scheduler, so its enqueue
    /// can lose the sleeping-flag race; the unconditional wake is the permit that
    /// `Thread::park` still observes.
    ///
    /// Port of erts/emulator/beam/erl_process.c:1575 (`erts_sched_poke` from the
    /// signal dispatcher), OTP-29.1.1.
    pub fn poke_schedulers(&self) {
        wake_all_workers();
    }

    /// Inspect or set the next free process table id for internal-state tests.
    ///
    /// Returns the data of the next pid to hand out (the invalid data when the table is full).
    pub fn test_next_process_id(&self, set: bool, next_id: u64) -> u64 {
        erts_proc().test_next_id(set, next_id)
    }

    /// Process-table slot of a pid; `erlang:processes/0` lists pids in this order.
    pub fn process_table_index(&self, pid: Pid) -> u32 {
        erts_proc().index(pid)
    }

    /// Live pids in process-table slots `first..limit`, at most `max`, and the slot
    /// after the last one inspected (`erts_ptab_processes_next`).
    pub fn pids_in_table_range(&self, first: u32, limit: u32, max: usize) -> (Vec<Pid>, u32) {
        erts_proc().pids_in_range(first, limit, max)
    }

    /// Bytes reported by `erts_ptab_mem_size(&erts_proc)`.
    // Port of erts/emulator/beam/erl_ptab.c:349 (erts_ptab_mem_size), OTP-29.1.1.
    pub fn process_table_bytes(&self) -> u64 {
        erts_proc().ids.mem_size() as u64
    }

    /// Process-table size (`erlang:system_info(process_limit)`).
    pub fn process_table_size(&self) -> u32 {
        erts_proc().ids.layout().max()
    }
    /// Start a port timer (`ms != 0`) on the timer wheel of the scheduler executing the port.
    /// Returns the `ErtsTimer *` word the port keeps in `prt->common.timer`: it holds one of
    /// the timer's two references until the receiver's timeout wins the word or the port
    /// passes it to [`Scheduler::cancel_port_timer`].
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:3031 (erts_set_port_timer), OTP-29.1.1.
    pub fn start_port_timer(&self, ms: i64, receiver: PortTimerReceiver) -> u64 {
        start_port_timer_global(ms, receiver)
    }

    /// Cancel the port timer `tmr`, a word the port swapped out of `prt->common.timer`; its
    /// reference goes with the timer to the owning scheduler.
    ///
    /// Port of erts/emulator/beam/erl_hl_timer.c:3063 (erts_cancel_port_timer ->
    /// continue_cancel_ptimer), OTP-29.1.1.
    pub fn cancel_port_timer(&self, tmr: u64) {
        erts_get_scheduler_data(|esdp| continue_cancel_ptimer(esdp, tmr))
            .expect("a port timer is canceled on a scheduler thread");
    }

    /// Schedule a live term for future delivery. Called on a normal scheduler of this
    /// runtime, whose wheel gets the timer (setup_bif_timer, erl_hl_timer.c). Returns the
    /// timer's reference key.
    pub fn start_timer(&self, pid: Pid, ms: u64, msg: arinsal_term::Term) -> Result<u64, Error> {
        start_timer_global(pid, ms, msg)
    }
    /// The number of BIF timers in `pid`'s bif-timer tree (`p->bif_timers`).
    pub fn bif_timers_of(&self, pid: Pid) -> usize {
        erts_proc()
            .with_live(pid, |process| {
                let mut btm = process.lock_btm();
                if process.proc_state().load(Ordering::Acquire) & psflg::EXITING != 0 {
                    return 0;
                }
                process.bif_timers(&mut btm).len()
            })
            .unwrap_or(0)
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod in_signal_tests {
    use super::*;

    #[test]
    fn non_message_signal_sets_sig_in_q() {
        // A process struct exists only once erl_start loaded the emulator.
        let input = crate::boot::test_empty_process();
        let state = AtomicU32::new(0);
        assert!(
            input
                .push_after_flush_node(&state, erts_alloc_message_term(arinsal_term::Term::NIL))
                .is_ok()
        );
        assert_eq!(
            state.load(Ordering::SeqCst) & psflg::SIG_IN_Q,
            psflg::MSG_SIG_IN_Q
        );
        input.push(
            &state,
            Event {
                payload: Signal::Flush,
            }
            .into_node(),
        );
        assert_eq!(
            state.load(Ordering::SeqCst) & psflg::SIG_IN_Q,
            psflg::SIG_IN_Q
        );
    }
}

#[cfg(test)]
mod spawn_request_tests {
    use super::*;

    #[test]
    // erl_process.c (alloc_process): the ptab slot and the process have the same address.
    fn process_table_slot_points_to_the_process_allocation() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let spawned = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let table = erts_proc();
        let pid = spawned.pid();
        let process = table.lookup(pid).unwrap();
        let slot = table
            .ids
            .process_slot_load(table.index(pid), Ordering::Acquire)
            .unwrap();
        similar_asserts::assert_eq!(slot, std::ptr::from_ref(&*process).cast_mut().cast::<()>());
        drop(spawned);
    }
}

#[cfg(test)]
mod dirty_state_tests {
    use super::*;

    #[test]
    fn scheduling_allocates_one_aligned_run_queue_array() {
        // erl_init builds the scheduler through erts_init_scheduling.
        let _scheduler = crate::boot::test_scheduler_unstarted(2);
        let queues = run_queue::raw::aligned_run_queues();
        similar_asserts::assert_eq!(queues.len(), 4);
        let stride = std::mem::size_of::<run_queue::ErtsRunQueue>();
        let base = queues.as_ptr().addr();
        for (index, rq) in queues.iter().enumerate() {
            let address = std::ptr::from_ref(rq).addr();
            similar_asserts::assert_eq!(address % 64, 0);
            similar_asserts::assert_eq!(address - base, index * stride);
            similar_asserts::assert_eq!(rq.ix, index);
        }
        for (index, esdp) in erts_normal_schedulers().iter().enumerate() {
            assert!(std::ptr::eq(esdp.runq(), &queues[index]));
            assert!(std::ptr::eq(queues[index].scheduler(), esdp));
        }
        for (kind, scheds) in [
            (DirtyKind::Cpu, erts_dirty_cpu_schedulers()),
            (DirtyKind::Io, erts_dirty_io_schedulers()),
        ] {
            let rq = &queues[2 + kind.index()];
            assert!(std::ptr::eq(rq.scheduler(), &scheds[0]));
            for esdp in scheds {
                assert!(std::ptr::eq(esdp.runq(), rq));
            }
        }
    }

    #[test]
    fn dirty_wake_takes_the_most_recent_sleeper() {
        let _scheduler = crate::boot::test_scheduler_unstarted(1);
        let rq = dirty_run_queue(DirtyKind::Io);
        let sleepers = erts_dirty_io_schedulers().iter().map(|esdp| esdp.ssi);
        for ssi in sleepers.clone() {
            ssi::sched_prep_spin_wait(ssi);
            rq.sleepers.insert(ssi);
        }
        for ssi in sleepers.rev() {
            assert_ne!(
                ssi.flags.load(Ordering::Acquire) & ssi::ERTS_SSI_FLG_WAITING,
                0
            );
            rq.wake_dirty_scheduler();
            similar_asserts::assert_eq!(
                ssi.flags.load(Ordering::Acquire) & ssi::ERTS_SSI_FLG_WAITING,
                0
            );
        }
        assert!(rq.sleepers.pop().is_none());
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
    fn executing_dirty_requires_live_running_process() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let child = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let pid = child.pid();
        let process = scheduler.erts_proc_lookup_ref(pid).unwrap();
        let state = process.proc_state();
        let esdp = erts_scheduler_ix(0);

        state.fetch_or(psflg::DIRTY_CPU_PROC, Ordering::Relaxed);
        assert!(!erts_internal_is_process_executing_dirty_1(esdp, pid));

        state.fetch_or(psflg::DIRTY_RUNNING, Ordering::Relaxed);
        assert!(erts_internal_is_process_executing_dirty_1(esdp, pid));

        state.fetch_and(!psflg::DIRTY_RUNNING, Ordering::Relaxed);
        state.fetch_or(psflg::DIRTY_RUNNING_SYS, Ordering::Relaxed);
        assert!(erts_internal_is_process_executing_dirty_1(esdp, pid));

        state.fetch_or(psflg::EXITING, Ordering::Relaxed);
        assert!(!erts_internal_is_process_executing_dirty_1(esdp, pid));
    }

    /// Every entry, a proxy too, counts in `rq->len` and `prio_info[prio].len` from
    /// enqueue_process to dequeue_process (erl_process.c:3951-4030).
    #[test]
    fn run_queue_lengths_count_every_entry() {
        let config = Config::default();
        let scheduler = crate::boot::test_scheduler_unstarted(config.workers);
        let child = scheduler.spawn_unscheduled_handle(Priority::Low).unwrap();
        let pid = child.pid();
        let process = scheduler.erts_proc_lookup_ref(pid).unwrap();
        let rq = runq(0);
        let low = Priority::Low.index();
        let high = Priority::High.index();
        let mut state = psflg::initial(low as u32) | psflg::ACTIVE;
        similar_asserts::assert_eq!(check_enqueue(&mut state), Enqueue::Real);
        state = (state & !psflg::ACT_PRIO_MASK) | high as u32;
        similar_asserts::assert_eq!(check_enqueue(&mut state), Enqueue::Proxy);
        process.run_state().0.store(state, Ordering::Relaxed);
        let process = process.ptr();
        rq.enqueue_process(low, process);
        rq.enqueue_process(high, run_queue::make_proxy_proc(None, process, high));
        similar_asserts::assert_eq!(rq.total_len(), 2);
        similar_asserts::assert_eq!(rq.len(low), 1);
        similar_asserts::assert_eq!(rq.len(high), 1);
        let first = rq.lock().pick_next_process(&mut state).unwrap();
        assert_ne!(state & psflg::PROXY, 0);
        similar_asserts::assert_eq!(psflg::prq_prio(state) as usize, high);
        run_queue::free_proxy_proc(first);
        similar_asserts::assert_eq!(rq.len(high), 0);
        similar_asserts::assert_eq!(rq.qmask(), 1 << low);
        similar_asserts::assert_eq!(rq.total_len(), 1);
        let last = rq.lock().pick_next_process(&mut state).unwrap();
        assert!(std::ptr::eq(last.into_raw(), process.into_raw()));
        similar_asserts::assert_eq!(psflg::prq_prio(state) as usize, low);
        similar_asserts::assert_eq!(rq.total_len(), 0);
        similar_asserts::assert_eq!(rq.len(low), 0);
    }

    #[test]
    fn immigrate_moves_eligible_priority_entries_with_destination_locked() {
        let _scheduler = crate::boot::test_scheduler_unstarted(2);
        let source = runq(0);
        let destination = runq(1);
        let mut path = balance::MigrationPath::NONE;

        for (priority, bound) in [
            (Priority::Low, true),
            (Priority::Normal, false),
            (Priority::Low, false),
        ] {
            let spawned = erts_proc()
                .insert(priority, runq_word(source, bound), 0)
                .unwrap();
            let process = spawned.process;
            let prio = priority.index();
            let mut state = psflg::initial(prio as u32) | psflg::ACTIVE;
            similar_asserts::assert_eq!(check_enqueue(&mut state), Enqueue::Real);
            process.run_state().0.store(state, Ordering::Relaxed);
            source.enqueue_process(prio, process);
            let _ = spawned.unlock();

            path.flags |= balance::flg_immigrate(prio);
            path.prio[prio].runq = Some(std::ptr::NonNull::from(source).cast());
            path.prio[prio].limit_here = 1;
            path.prio[prio].limit_other = 0;
        }

        let mut rq = run_queue::RqHold::new(destination);
        rq.lock();
        immigrate(&mut rq, &path);

        for priority in [Priority::Normal, Priority::Low] {
            let mut state = 0;
            let process = rq.locked().pick_next_process(&mut state).unwrap();
            similar_asserts::assert_eq!(psflg::prq_prio(state) as usize, priority.index());
            similar_asserts::assert_eq!(
                process.get_runq_proc(),
                (runq_word(destination, false), false)
            );
        }
        similar_asserts::assert_eq!(source.len(Priority::Low.index()), 1);
        similar_asserts::assert_eq!(source.total_len(), 1);
        similar_asserts::assert_eq!(destination.total_len(), 0);

        // The second pass has an eligible source queue with only a bound process.
        immigrate(&mut rq, &path);
        assert!(rq.locked().pick_next_process(&mut 0).is_none());
    }

    #[test]
    fn spawn_publishes_the_parent_run_queue_before_other_senders_can_wake_the_child() {
        let scheduler = crate::boot::test_scheduler_unstarted(2);
        let parent = scheduler
            .spawn_unscheduled_on_handle(2, Priority::Normal)
            .unwrap();
        let parent_process = scheduler.erts_proc_lookup_ref(parent.pid()).unwrap();
        let child = scheduler
            .spawn_unscheduled_try_prepare_init(
                &parent_process,
                || Ok::<_, std::convert::Infallible>(()),
                |(), slot| crate::Process::erl_create_process_fields(slot),
                |_, _| Ok(()),
                Priority::Normal,
                None,
                0,
            )
            .unwrap();
        let process = scheduler.erts_proc_lookup_ref(child.pid()).unwrap();
        similar_asserts::assert_eq!(process.get_runq_proc(), (runq_word(runq(1), false), false));

        assert!(scheduler.wake(child.pid()));
        scheduler.schedule_spawned(child);
        similar_asserts::assert_eq!(runq(0).total_len(), 0);
        similar_asserts::assert_eq!(runq(1).total_len(), 1);
        similar_asserts::assert_eq!(process.get_runq_proc(), (runq_word(runq(1), false), false));
        drop(parent);
    }

    /// A dirty run queue takes one entry per priority queue of a process; the bits live in
    /// `xstate`, one set per dirty run queue (erl_process.c:6532 fin_dirty_enq_s_change and
    /// 4288 clear_proc_dirty_queue_bit).
    #[test]
    fn a_dirty_queue_takes_one_entry_per_priority() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let child = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let process = scheduler.erts_proc_lookup_ref(child.pid()).unwrap();
        let normal = queue_index(Priority::Normal.index());
        assert!(process.fin_dirty_enq_s_change(false, normal, DirtyKind::Cpu));
        // The child is not linked into any run queue, so this reservation belongs to
        // the rejected enqueue and fin_dirty_enq_s_change must release it.
        let previous = process
            .proc_state()
            .fetch_or(psflg::IN_RUNQ, Ordering::Relaxed);
        similar_asserts::assert_eq!(previous & psflg::IN_RUNQ, 0);
        assert!(!process.fin_dirty_enq_s_change(true, normal, DirtyKind::Cpu));
        similar_asserts::assert_eq!(
            process.proc_state().load(Ordering::Relaxed) & psflg::IN_RUNQ,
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
        let initial = psflg::RUNNING
            | psflg::ACTIVE
            | psflg::DIRTY_CPU_PROC
            | ((Priority::High.index() as u32) << psflg::ACT_PRIO_OFFSET)
            | ((Priority::Normal.index() as u32) << psflg::USR_PRIO_OFFSET);
        let state = AtomicU32::new(initial);
        let (word, entry, queue) =
            RunStateWord(&state).schedule_out_process(initial, psflg::RUNNING);
        assert_eq!(queue, Some(DirtyKind::Cpu));
        assert_eq!(entry, Enqueue::Proxy);
        assert_eq!(word & psflg::RUNNING, 0);
        assert_eq!(word & psflg::DIRTY_CPU_PROC, psflg::DIRTY_CPU_PROC);
        assert_eq!(word & psflg::IN_RUNQ, 0);
    }

    #[test]
    fn dirty_admission_requeues_system_work_without_consuming_the_native_call() {
        use psflg::{
            ACTIVE, ACTIVE_SYS, DIRTY_ACTIVE_SYS, DIRTY_IO_PROC, DIRTY_RUNNING, SYS_TASKS,
        };

        let native = ACTIVE | DIRTY_IO_PROC | DIRTY_RUNNING;
        assert!(dirty_schedule_in(DirtyKind::Io, native));
        assert!(!dirty_schedule_in(DirtyKind::Cpu, native));
        assert!(!dirty_schedule_in(DirtyKind::Io, native | psflg::SUSPENDED));
        assert!(!dirty_schedule_in(DirtyKind::Io, native | psflg::EXITING));

        let initial = native | DIRTY_ACTIVE_SYS | ACTIVE_SYS | SYS_TASKS;
        assert!(!dirty_schedule_in(DirtyKind::Io, initial));
        assert!(!dirty_schedule_in(DirtyKind::Cpu, initial));
        let state = AtomicU32::new(initial);
        let (normal, entry, queue) =
            RunStateWord(&state).schedule_out_process(initial, DIRTY_RUNNING);
        assert_eq!((entry, queue), (Enqueue::Real, None));
        assert_eq!(normal & psflg::DIRTY_WORK, DIRTY_ACTIVE_SYS | DIRTY_IO_PROC);

        let initial = native | DIRTY_ACTIVE_SYS;
        assert!(!dirty_schedule_in(DirtyKind::Io, initial));
        assert!(dirty_schedule_in(DirtyKind::Cpu, initial));
        let state = AtomicU32::new(initial);
        let (cpu, entry, queue) = RunStateWord(&state).schedule_out_process(initial, DIRTY_RUNNING);
        assert_eq!((entry, queue), (Enqueue::Real, Some(DirtyKind::Cpu)));
        assert_eq!(cpu & psflg::DIRTY_WORK, DIRTY_ACTIVE_SYS | DIRTY_IO_PROC);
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
        let mut word = psflg::initial(low as u32) | psflg::ACTIVE;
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
        assert!(
            RunStateWord(&state)
                .claim(word, !psflg::IN_PRQ_NORMAL, None)
                .0
        );
        let word = state.load(Ordering::Relaxed);
        assert_eq!(word & psflg::IN_PRQ_MASK, psflg::IN_PRQ_LOW);
        assert_ne!(word & psflg::IN_RUNQ, 0);
    }

    #[test]
    fn message_receiver_lookup_is_distinct_from_main_trylock() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        // Children never scheduled: no worker runs them, so the test owns their state word.
        // The test stores run states directly, which a running worker would race with.
        let spawn = || {
            let spawned = scheduler
                .spawn_unscheduled_handle(Priority::Normal)
                .unwrap();
            spawned.pid()
        };
        let to = spawn();
        let target = scheduler.erts_proc_lookup_ref(to).unwrap();
        // Active and not executing, with no entry a worker could take.
        target
            .proc_state()
            .fetch_or(psflg::ACTIVE, Ordering::Release);
        // A queued receiver is not executing. Collection fetches the outer queue
        // before scanning, so the on-heap term is a root by then.
        assert_eq!(
            scheduler.with_proc_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ())),
            Some(Some(())),
        );
        target
            .proc_state()
            .fetch_and(!RUN_STATE_MASK, Ordering::Release);
        assert_eq!(
            scheduler.with_proc_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ())),
            Some(Some(())),
        );
        // ERTS_PSFLGS_VOLATILE_HEAP: an exiting receiver's heap is not used.
        target
            .proc_state()
            .fetch_or(psflg::EXITING, Ordering::Release);
        assert!(!scheduler.erts_proc_lookup(to));
        assert!(scheduler.with_proc_lookup_raw(to, |_| ()).is_some());
        target
            .proc_state()
            .fetch_and(!psflg::EXITING, Ordering::Release);
        // A scheduler running the receiver holds its main lock: the trylock fails.
        let held = target.try_lock_main().expect("main lock free");
        assert!(scheduler.try_with_task(to, |_| ()).is_none());
        drop(held);
        target
            .proc_state()
            .fetch_or(psflg::DIRTY_RUNNING, Ordering::Release);
        assert!(scheduler.try_with_task(to, |_| ()).is_none());
        target
            .proc_state()
            .fetch_and(!psflg::DIRTY_RUNNING, Ordering::Release);
        let _held = target.lock_main();
        assert!(scheduler.try_with_task(to, |_| ()).is_none());
        assert_eq!(
            scheduler.with_proc_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ())),
            Some(None),
        );
        erts_proc().remove(to);
        assert_eq!(
            scheduler.with_proc_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ())),
            None,
        );
    }
}

#[cfg(test)]
mod proxy_requeue_tests {
    use super::*;

    /// The priority fields of the state word follow erts: `erl_create_process` sets user and
    /// actual priority, `active_sys_enqueue` elevates ACT_PRIO with `ERTS_PSFLG_SYS_TASKS`,
    /// `erts_set_process_priority` keeps the elevation, and `fetch_sys_task` drops it again.
    /// No priority change touches the run state bits.
    #[test]
    fn state_word_priority_transitions_follow_erts() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let pid = scheduler.spawn().unwrap();
        let process = erts_proc().lookup(pid).unwrap();
        let word = || process.proc_state().load(Ordering::SeqCst);
        let normal = Priority::Normal.index() as u32;
        assert_eq!(psflg::usr_prio(word()), normal);
        assert_eq!(psflg::act_prio(word()), normal);
        assert_eq!(word() & psflg::SYS_TASKS, 0);
        let fail_state = psflg::EXITING | psflg::FREE;

        // active_sys_enqueue links the task and elevates the actual priority to it.
        process
            .schedule_process_sys_task(
                Priority::High,
                crate::signals::flush_trace_messages_task(),
                fail_state,
            )
            .ok()
            .unwrap();
        assert_eq!(psflg::act_prio(word()), 1);
        assert_eq!(psflg::usr_prio(word()), normal);
        assert_ne!(word() & psflg::SYS_TASKS, 0);
        assert_ne!(word() & psflg::ACTIVE_SYS, 0);
        assert_eq!(
            Priority::from_index(psflg::act_prio(word()) as u8),
            Priority::High
        );
        assert_eq!(process.user_priority(), Priority::Normal);

        // A lower task priority does not lower an elevated actual priority.
        process
            .schedule_process_sys_task(
                Priority::Low,
                crate::signals::flush_trace_messages_task(),
                fail_state,
            )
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
        assert_eq!(task.map(|(prio, _)| prio), Some(Priority::High));
        assert_eq!(qmask, LOW_BIT);
        assert_ne!(word() & psflg::SYS_TASKS, 0);
        assert_eq!(psflg::act_prio(word()), 3);
        let (task, qmask) = process.fetch_sys_task(word(), 0);
        assert_eq!(task.map(|(prio, _)| prio), Some(Priority::Low));
        assert_eq!(qmask, 0);
        assert_eq!(word() & psflg::SYS_TASKS, 0);
        assert_eq!(psflg::act_prio(word()), 3);
        assert_eq!(
            Priority::from_index(psflg::act_prio(word()) as u8),
            Priority::Low
        );
        process.set_user_priority(Priority::Normal, 0);
        assert_eq!(psflg::act_prio(word()), normal);
    }

    /// The task is at the start of the process struct and the state word at
    /// `process_state_offset` from it, so `c_p` reaches both by fixed offsets, as erts code
    /// reaches `c_p->state`.
    #[test]
    fn state_word_is_at_a_fixed_offset_from_the_task() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let pid = scheduler.spawn().unwrap();
        let process = erts_proc().lookup(pid).unwrap();
        let base = std::ptr::from_ref::<Process>(&process).addr();
        let mut main = process.lock_main();
        let task = CP::new(&process, &mut main).as_ptr().addr();
        assert_eq!(task, base);
        let state = std::ptr::from_ref::<AtomicU32>(process.proc_state()).addr();
        assert_eq!(state - base, process_state_offset());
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
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let pid = scheduler.spawn().unwrap();
        assert_eq!(scheduler.is_quiet(pid), Some(true));
        scheduler
            .with_proc_state(pid, |state| {
                state.fetch_or(psflg::EXITING, Ordering::AcqRel)
            })
            .unwrap();
        assert_eq!(scheduler.is_quiet(pid), Some(false));
        let process = scheduler.erts_proc_lookup_ref(pid).unwrap();
        assert_eq!(
            process.proc_state().load(Ordering::Relaxed) & psflg::OFF_HEAP_MSGQ,
            0
        );
        process
            .proc_state()
            .fetch_or(psflg::OFF_HEAP_MSGQ, Ordering::AcqRel);
        assert_ne!(
            process.proc_state().load(Ordering::Relaxed) & psflg::OFF_HEAP_MSGQ,
            0
        );
    }

    #[test]
    fn link_lookup_filters_exiting_process_before_slot_removal() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let spawned = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let pid = spawned.pid();
        assert!(scheduler.erts_proc_lookup(pid));
        scheduler
            .with_proc_state(pid, |state| {
                state.fetch_or(psflg::EXITING, Ordering::Release);
            })
            .unwrap();
        assert!(scheduler.lookup(pid));
        assert!(!scheduler.erts_proc_lookup(pid));
    }
}

#[cfg(test)]
mod rq_double_enqueue_tests {
    use super::*;

    #[test]
    fn active_free_process_can_resume_its_exit_continuation() {
        let state = AtomicU32::new(psflg::EXITING | psflg::FREE | psflg::ACTIVE | psflg::RUNNING);
        let run_state = RunStateWord(&state);
        let (queued, enqueue, dirty) =
            run_state.schedule_out_process(state.load(Ordering::Relaxed), psflg::RUNNING);
        assert_eq!(dirty, None);
        similar_asserts::assert_eq!(enqueue, Enqueue::Real);
        similar_asserts::assert_eq!(run_state_of(queued), QUEUED);

        let band_mask = !(psflg::IN_RUNQ | (psflg::IN_PRQ_OFFSET_BIT << psflg::prq_prio(queued)));
        let (runs, running) = run_state.claim(queued, band_mask, None);
        assert!(runs);
        similar_asserts::assert_eq!(run_state_of(running), RUNNING);
        similar_asserts::assert_eq!(
            running & (psflg::FREE | psflg::EXITING),
            psflg::FREE | psflg::EXITING
        );
    }
}

/// `unset_psflags` of schedule_out_process for the state word `a` it starts from: the running
/// bits of the scheduler type, and on a normal scheduler `ERTS_PSFLG_DIRTY_ACTIVE_SYS` when the
/// process has GC delayed or disabled (`p_flags`, read under the main lock): the dirty GC is
/// delayed until the next collection asks for it again.
// Port of erts/emulator/beam/erl_process.c:6744-6763 (schedule_out_process: unset_psflags),
// OTP-29.1.1.
fn schedule_out_unset_psflags(a: u32, dirty_sched: bool, p_flags: u32) -> u32 {
    use arinsal_term::pflags::{F_DELAY_GC, F_DISABLE_GC};
    if dirty_sched {
        psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS
    } else if a & psflg::DIRTY_ACTIVE_SYS != 0 && p_flags & (F_DELAY_GC | F_DISABLE_GC) != 0 {
        psflg::RUNNING | psflg::RUNNING_SYS | psflg::DIRTY_ACTIVE_SYS
    } else {
        psflg::RUNNING | psflg::RUNNING_SYS
    }
}

/// Schedule out an admitted dirty slice or a claim that must move to another scheduler.
// Port of erts/emulator/beam/erl_process.c:9744 and :6695-6840 (erts_schedule,
// `!is_normal_sched`: schedule_out_process from `state`), OTP-29.1.1.
fn schedule_out_dirty(
    esdp: &ErtsSchedulerData,
    process: ProcRef,
    held: HeldMainLock,
    calls: u32,
    proxy: Option<ProcPtr>,
    rq: &mut run_queue::RqHold<'_>,
) {
    let mut main = process.resume_main(held);
    let (reds, actual, _) = sched_out_reductions(esdp, calls);
    let p_flags = {
        let mut c_p = CP::new(&process, &mut main);
        internal_sched_out_proc(&mut c_p, actual);
        proc_ref::raw::p_flags(process.ptr())
    };
    process.schedule_out_locks();
    let profiled = crate::natives::misc::profile_runnable_procs();
    let state = process.proc_state().load(Ordering::Relaxed);
    esdp.add_reductions(u64::from(reds));
    let (own, state) = schedule_out_process(esdp, &process, state, p_flags, profiled, proxy);
    rq.lock();
    if let Some((prio, sched_p)) = own {
        rq.locked().enqueue_process(prio, sched_p);
    }
    esdp.erts_proc_reductions_executed(psflg::usr_prio(state) as usize, reds, actual);
    esdp.set_current_process(None);
    let pid = process.pid();
    process.unlock_schedule_out(main);
    let dec_refc = if own.is_some() {
        // erl_process.c:6844: the same dirty queue takes over the running reference.
        let _ = process.into_raw();
        None
    } else {
        Some(process)
    };
    // Port of erts/emulator/beam/erl_process.c:9763 (ensure signals are handled after unlock),
    // OTP-29.1.1.
    if need_dirty_sig_handling(state) {
        rq.unlock();
        let priority = Priority::from_index(psflg::act_prio(state) as u8);
        notify_dirty_signal_handler(pid, state, Some(priority));
        rq.lock();
    }
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    if let Some(process) = dec_refc {
        process.dec_refc_free_func(rq);
    }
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

/// Run one slice of a process on a dirty scheduler (no per-scheduler `Local`); its outcome is
/// in `p->state` for the next [`erts_schedule_dirty`].
// Port of erts/emulator/beam/beam_common.c:179 (erts_dirty_process_main: one dirty job),
// OTP-29.1.1.
fn run_slice(
    esdp: &ErtsSchedulerData,
    process: &ProcRef,
    held: HeldMainLock,
    start_time: Option<u64>,
) -> (HeldMainLock, u32) {
    let (kind, _) = esdp.dirty_no.expect("a dirty scheduler has its pool");
    let mut cell = process.resume_main(held);
    if process.proc_state().load(Ordering::Relaxed) & psflg::DIRTY_RUNNING_SYS != 0 {
        // beam_common.c:206: system tasks work on the saved registers with MAIN held.
        crate::process::executor_run::erts_execute_dirty_system_task(
            &mut CP::new(process, &mut cell),
            esdp,
        );
    } else {
        let mut c_p = CP::new(process, &mut cell);
        crate::process::schedule::copy_in_registers(&mut c_p, &esdp.registers);
        let job = crate::process::executor_run::take_dirty_job(&mut c_p, kind, &esdp.registers);
        // erl_nif.c:468-499 and bif.c:5803: MAIN is released around the native call.
        drop(cell);
        let result = job(esdp);
        cell = process.lock_main();
        let mut c_p = CP::new(process, &mut cell);
        crate::Process::finish_dirty_job(&mut c_p, result, &esdp.registers);
        // beam_common.c:292: an exiting native call goes straight to dirty schedule-out.
        if c_p.state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
            crate::process::schedule::copy_out_registers(&mut c_p, &esdp.registers);
        }
    }
    // Port of erts/emulator/beam/beam_common.c:152-179 (do_dirty_schedule), OTP-29.1.1.
    let virtual_reds = esdp.virtual_reds();
    let calls = match start_time {
        Some(start) => {
            let now = erl_time_sup::erts_get_monotonic_time(esdp);
            (erts_time2reds(Duration::from_nanos(now - start)) + u64::from(virtual_reds))
                .min(i32::MAX as u64) as u32
        }
        None => virtual_reds + 1,
    };
    crate::process::sig_queue::raw::erts_proc_sig_handle_pending_suspend(&mut CP::new(
        process, &mut cell,
    ));
    (cell.keep_locked(), calls)
}

/// The schedule-in half of `erts_schedule`: take MAIN and STATUS of the selected
/// process, set `p->scheduler_data`, emit the schedule-in
/// trace events and run the `ERTS_PSFLG_RUNNING_SYS` work (`process::schedule::schedule_in`). Returns
/// with the main lock held, which `process_main` keeps for the slice, and whether the
/// process executes; `false` (`goto sched_out_proc`) comes with the reductions the
/// schedule-in used in `calls`.
// Port of erts/emulator/beam/erl_process.c:10193-10450 (erts_schedule: MAIN|STATUS,
// `p->scheduler_data = esdp`, dirty admission, trace_schedule_in, the RUNNING_SYS
// signal handling and system tasks, the GC check, then `return p` with the main lock held),
// OTP-29.1.1.
fn schedule_in(
    esdp: &ErtsSchedulerData,
    process: &ProcRef,
    calls: &mut u32,
) -> (HeldMainLock, bool) {
    crate::msacc::erts_msacc_set_state(MsaccState::Emulator);
    let (mut cell, status) = process.lock_main_status();
    crate::proc_create::raw::schedule_in_long_msgq(&mut CP::new(process, &mut cell));
    let state = process.proc_state().load(Ordering::Relaxed);
    if let Some(worker) = esdp.worker {
        record_sched_stat(process, state, worker + 1);
    }
    let context_reds = if esdp.sched_type.is_dirty() {
        CONTEXT_REDS_SYS
    } else {
        context_reds()
    };
    let execute = {
        let mut c_p = CP::new(process, &mut cell);
        let can_execute = if let Some((kind, _)) = esdp.dirty_no {
            dirty_schedule_in(kind, state)
        } else {
            c_p.process().scheduler_data().set_scheduler(Some(esdp));
            state & psflg::DIRTY_WORK == 0 || state & psflg::RUNNING_SYS != 0
        };
        drop(status);
        // Port of erts/emulator/beam/erl_process.c:10287-10293 (erts_schedule:
        // `if (ERTS_IS_P_TRACED(p)) trace_schedule_in(p, state)`), OTP-29.1.1.
        if c_p.process().erts_trace_flags() & !crate::trace::F_SENSITIVE != 0 {
            crate::process::schedule::trace_schedule_in(&c_p, state);
        }
        can_execute
            && crate::process::schedule::schedule_in(&mut c_p, esdp, state, context_reds, calls)
    };
    (cell.keep_locked(), execute)
}

// Port of erts/emulator/beam/erl_process.c:10246-10285 (erts_schedule), OTP-29.1.1.
// Normal system tasks take precedence. Dirty system work takes precedence over a native call.
fn dirty_schedule_in(kind: DirtyKind, state: u32) -> bool {
    match kind {
        DirtyKind::Io => {
            state & (psflg::SYS_TASKS | psflg::EXITING | psflg::DIRTY_ACTIVE_SYS | psflg::SUSPENDED)
                == 0
                && state & psflg::DIRTY_IO_PROC != 0
        }
        DirtyKind::Cpu => {
            state & (psflg::SYS_TASKS | psflg::EXITING) == 0
                && (state & psflg::DIRTY_ACTIVE_SYS != 0
                    || state & (psflg::DIRTY_CPU_PROC | psflg::SUSPENDED) == psflg::DIRTY_CPU_PROC)
        }
    }
}

/// The schedule-out of `c_p`, whose slice used `calls` reductions, that a normal and a dirty
/// `erts_schedule` share: `p->reds += actual_reds`, then trace_schedule_out of a traced
/// process. Process_main stored the slice's
/// state (`c_p->i`, `c_p->arity`, `c_p->fcalls`) before it called erts_schedule.
// Port of erts/emulator/beam/erl_process.c:9700-9718 (erts_schedule: `p->reds += actual_reds`
// through trace_schedule_out), OTP-29.1.1.
fn internal_sched_out_proc(c_p: &mut CP<'_>, actual_reds: u32) {
    crate::proc_create::raw::add_reds(c_p, u64::from(actual_reds));
    // Port of erts/emulator/beam/erl_process.c:9715-9718 (erts_schedule: `if
    // (ERTS_IS_P_TRACED_FL(p, F_TRACE_CALLS | F_TRACE_SCHED_EXIT | F_TRACE_SCHED |
    // F_TRACE_SCHED_PROCS)) trace_schedule_out(p, state)`), OTP-29.1.1.
    let flags = c_p.process().erts_trace_flags();
    if crate::trace::is_traced_word(
        flags,
        crate::trace::CALL | crate::trace::EXITING | crate::trace::SCHED_PROCS,
    ) {
        let state = c_p.process().proc_state().load(Ordering::Relaxed);
        crate::process::schedule::trace_schedule_out(c_p, state, flags);
    }
}

// Port of erts/emulator/beam/erl_process.c:9678-9694 (erts_schedule, both scheduler types),
// OTP-29.1.1. Polling gets the context-switch cost, as does esdp->reductions.
#[inline(always)]
fn sched_out_reductions(esdp: &ErtsSchedulerData, calls: u32) -> (u32, u32, Option<u32>) {
    let actual = calls - esdp.take_virtual_reds();
    let reds = actual.max(CONTEXT_REDS_SYS / 10);
    let fcalls = erts_sched_poll_enabled().then(|| {
        FUNCTION_CALLS
            .fetch_add(reds, Ordering::AcqRel)
            .wrapping_add(reds)
    });
    (reds, actual, fcalls)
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
fn sched_out_proc(
    esdp: &ErtsSchedulerData,
    previous: (ProcPtr, HeldMainLock),
    calls: u32,
    proxy: Option<ProcPtr>,
    fcalls: &mut u32,
    rq: &mut run_queue::RqHold<'_>,
) {
    let (p, held) = previous;
    let p = &*p;
    let mut cell = p.resume_main(held);
    let (reds, actual, poll_calls) = sched_out_reductions(esdp, calls);
    if let Some(poll_calls) = poll_calls {
        *fcalls = poll_calls;
    }
    let p_flags = {
        let mut c_p = CP::new(p, &mut cell);
        internal_sched_out_proc(&mut c_p, actual);
        proc_ref::raw::p_flags(p.ptr())
    };
    p.schedule_out_locks();
    let profiled = crate::natives::misc::profile_runnable_procs();
    // erl_process.c:9739 (`esdp->reductions += reds`).
    esdp.add_reductions(u64::from(reds));
    // erl_process.c:9744 (schedule_out_process "returns with rq locked", the process enqueued
    // on it). The lock covers the enqueue of the slice that just ended up to the dequeue, so a
    // thief (trylock EBUSY) cannot take the process between the two.
    // erl_process.c:9737 (`state = erts_atomic32_read_nob(&p->state)`), passed on to
    // schedule_out_process, which returns the word it stored.
    let state = p.proc_state().load(Ordering::Relaxed);
    let (own, state) = schedule_out_process(esdp, p, state, p_flags, profiled, proxy);
    rq.lock();
    if let Some((prio, sched_p)) = own {
        rq.locked().enqueue_process(prio, sched_p);
    }
    // erl_process.c:9748 (ERTS_PROC_REDUCTIONS_EXECUTED(esdp, rq, usr_prio, reds,
    // actual_reds), erl_process.h:529).
    esdp.erts_proc_reductions_executed(psflg::usr_prio(state) as usize, reds, actual);
    // erl_process.c:9753-9761 (`esdp->current_process = NULL; p->scheduler_data = NULL;
    // erts_proc_unlock(p, ERTS_PROC_LOCK_MAIN|...)`).
    esdp.set_current_process(None);
    {
        let c_p = CP::new(p, &mut cell);
        c_p.process().scheduler_data().set_scheduler(None);
    }
    p.unlock_schedule_out(cell);
    if need_dirty_sig_handling(state) {
        rq.unlock();
        let priority = Priority::from_index(psflg::act_prio(state) as u8);
        p.erts_ensure_dirty_proc_signals_handled(state, Some(priority), 0);
        rq.lock();
    }
    // erl_process.c:9770 (ERTS_MSACC_SET_STATE_CACHED(ERTS_MSACC_STATE_OTHER) after the unlock).
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    // erl_process.c:9775-9780 (`if (state & ERTS_PSFLG_FREE) esdp->free_process = NULL`), under
    // the `rq` lock erts_process_status reads it with.
    if state & psflg::FREE != 0 {
        debug_assert_eq!(
            esdp.free_process().map(ProcPtr::as_non_null),
            Some(p.ptr().as_non_null())
        );
        esdp.set_free_process(None);
    }
    // erl_process.c:9788-9789 (`ASSERT(!esdp->free_process); ASSERT(!esdp->current_process)`).
    debug_assert!(esdp.free_process().is_none());
    debug_assert!(esdp.current_process().is_none());
}

/// schedule_out_process of either scheduler type for the process `p` it ran (`p_flags` read
/// under the main lock): the state transition `p->state` asks for, then the run queue
/// select_enqueue_run_queue picks. Returns the entry (`prio`, `sched_p`) for this scheduler's own run
/// queue, which the caller enqueues with it locked; an entry for another run queue (bound elsewhere,
/// emigrating, or dirty) is enqueued here. A process left inactive in no run queue reports
/// `inactive` to the runnable-process profiler (`profiled`, ERTS_PROC_LOCK_STATUS held).
// Port of erts/emulator/beam/erl_process.c:6695-6865 (schedule_out_process)
// and :6600-6680 (select_enqueue_run_queue), OTP-29.1.1. `state` is the caller's read of
// `p->state` (`*statep`); the word stored is returned with the entry.
fn schedule_out_process(
    esdp: &ErtsSchedulerData,
    p: &ProcRef,
    state: u32,
    p_flags: u32,
    profiled: bool,
    mut proxy: Option<ProcPtr>,
) -> (Option<(usize, ProcPtr)>, u32) {
    let unset = schedule_out_unset_psflags(state, esdp.sched_type.is_dirty(), p_flags);
    let (state, enqueue, dirty) = p.run_state().schedule_out_process(state, unset);
    let prio = psflg::act_prio(state) as usize;
    // erl_process.c:6640-6656: finish reserving the queue bit in xstate.
    let runq = match dirty {
        Some(kind) if p.fin_dirty_enq_s_change(enqueue == Enqueue::Real, prio, kind) => {
            Some(dirty_run_queue(kind))
        }
        Some(_) => None,
        None if enqueue != Enqueue::Not => {
            Some(p.select_enqueue_run_queue(prio, !esdp.sched_type.is_dirty()))
        }
        None => None,
    };
    if let Some(runq) = runq {
        let process = p.ptr();
        let sched_p = if enqueue == Enqueue::Proxy {
            run_queue::make_proxy_proc(proxy.take(), process, prio)
        } else {
            process
        };
        if let Some(proxy) = proxy {
            run_queue::free_proxy_proc(proxy);
        }
        if std::ptr::eq(runq, esdp.runq()) {
            (Some((prio, sched_p)), state)
        } else {
            // erl_process.c:6836: a different dirty queue needs its own reference.
            if dirty.is_some() {
                std::mem::forget(process.inc_refc());
            }
            runq.enqueue_process(prio, sched_p);
            if dirty.is_some() {
                runq.wake_dirty_scheduler();
            } else {
                runq.wake_scheduler();
            }
            (None, state)
        }
    } else {
        if profiled
            && state & (psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) == 0
            && (state & psflg::ACTIVE == 0 || state & psflg::SUSPENDED != 0)
        {
            p.profile_runnable_proc(false);
        }
        if let Some(proxy) = proxy {
            run_queue::free_proxy_proc(proxy);
        }
        (None, state)
    }
}

/// Claim the dequeued or stolen process using the selected priority and state.
/// A selected proxy remains available to schedule-out during this scheduler call.
// Port of erts/emulator/beam/erl_process.c:10046-10165 (erts_schedule: execute_process;
// clear_proc_dirty_queue_bit on a dirty scheduler, then the psflg_band_mask transition, which
// sets ERTS_PSFLG_DIRTY_RUNNING for a dirty scheduler), OTP-29.1.1.
#[inline]
fn execute_process(
    p: ProcPtr,
    mut state: u32,
    dirty: Option<DirtyKind>,
    proxy: &mut Option<ProcPtr>,
) -> Option<ProcPtr> {
    let prio = psflg::prq_prio(state) as usize;
    let mut band_mask = !0;
    if dirty.is_none() {
        band_mask &= !(psflg::IN_PRQ_OFFSET_BIT << prio);
    }
    let real = if state & psflg::PROXY == 0 {
        band_mask &= !psflg::IN_RUNQ;
        p
    } else {
        *proxy = Some(p);
        let real = p.proxy_real_proc();
        state = real.runq_state(Ordering::Relaxed);
        real
    };
    if let Some(kind) = dirty {
        real.clear_dirty_queue_bit(prio, kind);
    }
    let (runs, state) = real.run_state().claim(state, band_mask, dirty);
    if runs {
        return Some(real);
    }
    // Port of erts/emulator/beam/erl_process.c:10142-10154 (erts_schedule: an inactive free
    // process reached by its own entry, not a proxy: erts_proc_dec_refc of the reference
    // erts_continue_exit_process took because the entry was still queued), OTP-29.1.1.
    if let Some(proxy) = proxy.take() {
        run_queue::free_proxy_proc(proxy);
    } else if state & (psflg::ACTIVE | psflg::FREE) == psflg::FREE {
        debug_assert_ne!(state & psflg::IN_RUNQ, 0);
        drop(real.adopt_exit_refc());
    }
    if dirty.is_some() {
        drop(real.adopt_dirty_runq_refc());
    }
    None
}

/// Update the process's last scheduler and record its selection when statistics are enabled.
// Port of erts/emulator/beam/erl_process.c:10208-10224 (schedule), OTP-29.1.1.
fn record_sched_stat(process: &Process, state: u32, scheduler_id: usize) {
    use erl_process_psd::ERTS_PSD_SCHED_ID;

    if sched_stat::enabled()
        && let Some(psd) = process.erts_psd(ERTS_PSD_SCHED_ID)
    {
        let previous_scheduler =
            crate::proc_create::raw::erts_psd_set_word(psd, ERTS_PSD_SCHED_ID, scheduler_id);
        sched_stat::record_execution(
            psflg::usr_prio(state) as usize,
            previous_scheduler != 0 && previous_scheduler != scheduler_id,
        );
    }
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
        ssi::erts_sched_poke(ssi);
    }
}

/// `erts_schedule(esdp, p, calls)` of a normal scheduler, one function as in erts: the
/// schedule-out of `p` (the process that ran last, its main lock held, `calls` its reductions;
/// `sched_out_proc:`), then `check_activities_to_run` (CPU binding, aux work, timers, balance,
/// ports, the dequeue, the schedule-in). Every path without a process to run, and a schedule-in
/// that ended in `goto sched_out_proc`, continues the loop; it returns the process selected
/// with its main lock held.
// Port of erts/emulator/beam/erl_process.c:9607-10450 (erts_schedule, with the label
// `check_activities_to_run` as the loop head and :9853-9866 continue_check_activities_to_run:
// ERTS_RUNQ_FLG_CHK_CPU_BIND -> erts_sched_check_cpu_bind), OTP-29.1.1.
fn erts_schedule(
    esdp: &ErtsSchedulerData,
    mut p: Option<(ProcPtr, HeldMainLock)>,
    mut calls: u32,
) -> (ProcPtr, HeldMainLock) {
    // erl_process.c:9620-9630 (`is_normal_sched = !esdp`): the one test of the scheduler type;
    // a dirty scheduler runs erts_schedule_dirty.
    debug_assert!(!esdp.sched_type.is_dirty());
    // erl_process.c:9640 (`rq = erts_get_runq_current(esdp)`): this scheduler's run queue,
    // its counters and flags, found once.
    let own_rq = esdp.runq();
    let id = own_rq.ix;
    let managed_thread = esdp.thr_progress_data.get().expect("managed scheduler");
    // erl_process.c:9612 (`int fcalls = 0`): the function_calls total the schedule-out reads,
    // checked by every pass of this call.
    let mut fcalls = 0;
    let mut proxy = None;
    // Port of erts/emulator/beam/erl_process.c:9666-9668 (erts_schedule: `if
    // (esdp->pending_signal.sig) erts_proc_sig_send_pending(p, esdp)` once, at entry, with only
    // the main lock of `p` held), OTP-29.1.1: the send may look the receiver up, which needs this
    // scheduler's local state, not yet borrowed here. `goto sched_out_proc` does not send again.
    if let Some((process, _)) = &p
        && esdp.pending_signal.to.get() != PendingSlot::NO_TARGET
    {
        erts_proc_sig_send_pending(process, esdp);
    }
    // erts_schedule keeps rq->mtx across the jump from scheduler_wait back
    // to check_activities_to_run, until a path explicitly releases it.
    let mut rq = run_queue::RqHold::new(own_rq);
    'check_activities_to_run: loop {
        // The schedule-out half of the slice that just ran comes first; every `None` below
        // happens after it.
        match p.take() {
            Some(previous) => {
                sched_out_proc(esdp, previous, calls, proxy.take(), &mut fcalls, &mut rq);
            }
            // erts_schedule(NULL, ...) and scheduler_wait both continue with rq locked.
            None => rq.lock(),
        }
        calls = 0;
        // Port of erts/emulator/beam/erl_process.c:9803 (check_time_reds) and
        // erl_time_sup.c (erts_get_monotonic_time resets check_time_reds), OTP-29.1.1: a
        // busy scheduler reads the clock once per ERTS_CHECK_TIME_REDS reductions.
        // erts_bump_timers runs with the run queue unlocked, and only once a timer is due.
        poll_timers_with(esdp, false, &mut || rq.unlock());
        rq.lock();
        // Port of erts/emulator/beam/erl_process.c:9812-9822 (check_activities_to_run:
        // check_balance and immigrate), OTP-29.1.1.
        if own_rq.check_balance_reds.load(Ordering::Relaxed) <= 0 {
            // Entered and left with rq locked; it unlocks rq only when it does the check.
            balance::check_balance(&mut rq);
        }
        let path = balance::migration_path_managed(id);
        if path.flags & balance::IMMIGRATE_QMASK != 0 {
            immigrate(&mut rq, path);
        }
        // erl_process.c:9833 (`continue_check_activities_to_run:`): the label the sys-schedule,
        // steal and suspend paths return to, past the timers and the balance check.
        'continue_check_activities_to_run: loop {
            // Port of erts/emulator/beam/erl_process.c:9841-9854 (continue_check_activities_to_run:
            // ERTS_RUNQ_FLG_SUSPENDED or ERTS_RUNQ_FLG_MSB_EXEC → unset EXEC, suspend_scheduler,
            // set EXEC; ERTS_RUNQ_FLG_CHK_CPU_BIND → unset it, erts_sched_check_cpu_bind),
            // OTP-29.1.1. Under blocked multi-scheduling scheduler 1 passes here on every pass;
            // msb_scheduler_type_switch keeps it running unless dirty work takes over.
            let mut flags = own_rq.flags.load(Ordering::Acquire);
            if flags & (balance::FLG_CHK_CPU_BIND | balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC)
                != 0
            {
                if flags & (balance::FLG_SUSPENDED | balance::FLG_MSB_EXEC) != 0 {
                    own_rq.set_executing(false);
                    suspend_scheduler(esdp, managed_thread, &mut rq);
                    flags = own_rq.set_executing(true);
                }
                if flags & balance::FLG_CHK_CPU_BIND != 0 {
                    erts_sched_chk_cpu_bind_flag(esdp);
                }
            }
            // Port of erts/emulator/beam/erl_process.c:9857-9866 (erts_schedule), OTP-29.1.1.
            // Leader work can block for thread progress. It and auxiliary work share one
            // unlocked interval, with the auxiliary flags read before either runs.
            let leader_update = managed_thread.update();
            let aux_work = esdp.ssi.aux_work.load(Ordering::Acquire);
            if leader_update || aux_work != 0 {
                rq.unlock();
                if leader_update {
                    managed_thread.leader_update();
                }
                if aux_work != 0 {
                    let _ = handle_aux_work(
                        Some(esdp),
                        &esdp.aux_work_data,
                        &esdp.alloc_data,
                        &esdp.alcu_blockscan,
                        managed_thread,
                        aux_work,
                        false,
                    );
                }
                rq.lock();
            }
            // erl_process.c:9871 (`flags = ERTS_RUNQ_FLGS_GET_NOB(rq)`) and :9881
            // (`runq_got_work_to_execute_flags(flags)`).
            let process = 'item: {
                'activities: {
                    if !own_rq.has_runnable_work() {
                        // Port of erts/emulator/beam/erl_process.c:9881-9942 (prepare for scheduler
                        // wait: wakeup_other cleared, suspended → back to the flags, INACTIVE →
                        // empty_runq, otherwise try_steal_task, the suspend check after it, then
                        // scheduler_wait), OTP-29.1.1.
                        rq.locked().reset_wakeup_other();
                        let flags = own_rq.flags.load(Ordering::Acquire);
                        if flags & balance::FLG_SUSPENDED != 0 {
                            continue 'continue_check_activities_to_run;
                        }
                        if flags & balance::FLG_INACTIVE != 0 {
                            own_rq.empty_runq();
                        } else {
                            // Port of erts/emulator/beam/erl_process.c:9906-9914 (try_steal_task
                            // enters and returns with `rq` locked), OTP-29.1.1.
                            match try_steal_task(&mut rq) {
                                Some(Stolen::Process(found)) => {
                                    let state = found.runq_state(Ordering::Acquire);
                                    if let Some(process) =
                                        execute_process(found, state, None, &mut proxy)
                                    {
                                        break 'item process;
                                    }
                                    break 'activities;
                                }
                                Some(Stolen::Work) => {
                                    continue 'continue_check_activities_to_run;
                                }
                                None => {}
                            }
                            // Port of erts/emulator/beam/erl_process.c:9915-9930 (the suspend check
                            // after try_steal_task: suspended, or blocked multi-scheduling with dirty
                            // work and no halt; non_empty_runq, then "Go suspend..."), OTP-29.1.1.
                            let flags = own_rq.flags.load(Ordering::Acquire);
                            if flags & balance::FLG_SUSPENDED != 0
                                || (flags & (balance::FLG_HALTING | balance::FLG_MSB_EXEC)
                                    == balance::FLG_MSB_EXEC
                                    && have_dirty_work())
                            {
                                own_rq.non_empty_runq();
                                continue 'continue_check_activities_to_run;
                            }
                        }
                        // Port of erts/emulator/beam/erl_process.c:9938-9943 (erts_schedule), OTP-29.1.1.
                        own_rq.set_executing(false);
                        scheduler_wait(esdp, &mut fcalls, &mut rq);
                        own_rq.set_executing(true);
                        own_rq.non_empty_runq();
                        continue 'check_activities_to_run;
                    }
                    // Port of erts/emulator/beam/erl_process.c:9946-9949 (`is_normal_sched && fcalls >
                    // (2 * context_reds) && prepare_for_sys_schedule(esdp)`), OTP-29.1.1.
                    if fcalls > 2 * context_reds() && prepare_for_sys_schedule() {
                        // Port of erts/emulator/beam/erl_process.c:9953-9971 (erts_runq_unlock around
                        // erts_check_io and the timer bump, `fcalls = 0`, clear_sys_scheduling, then
                        // `goto continue_check_activities_to_run`), OTP-29.1.1.
                        rq.unlock();
                        erts_check_io(
                            esdp.ssi.poll_thread().expect("scheduler poll thread"),
                            ERTS_POLL_NO_TIMEOUT,
                            false,
                        );
                        poll_timers(esdp, true);
                        rq.lock();
                        fcalls = 0;
                        clear_sys_scheduling();
                        continue 'continue_check_activities_to_run;
                    }
                    // Port of erts/emulator/beam/erl_process.c:9973-9974 (`if (flags &
                    // ERTS_RUNQ_FLG_MISC_OP) exec_misc_ops(rq)`), OTP-29.1.1.
                    if own_rq.misc_ops_pending() {
                        let ops = rq.locked().detach_misc_ops(run_queue::ERTS_MAX_MISC_OPS);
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
                    runq_check_wakeup_other(own_rq);
                    // Port of erts/emulator/beam/erl_process.c:9977-9986 (find a new port to run:
                    // `if (flags & PORT_BIT) { erts_port_task_execute(rq, ...); if (flags &
                    // ERTS_RUNQ_FLG_HALTING) goto check_activities_to_run; }`), OTP-29.1.1. Port
                    // execution releases the run queue, so another scheduler can steal a port while
                    // this one is inside erts_port_task_execute.
                    let flags = own_rq.flags.load(Ordering::Relaxed);
                    if flags & balance::PORT_BIT != 0 {
                        execute_port(esdp, &mut rq);
                        if flags & balance::FLG_HALTING != 0 {
                            continue 'check_activities_to_run;
                        }
                    }
                }
                // Port of erts/emulator/beam/erl_process.c:9988-10020 (pick_next_process), OTP-29.1.1:
                // one list per priority; bound processes sit in it like any other. A stale entry
                // is dropped and `goto pick_next_process` with rq still locked (:10046-10170,
                // execute_process); no process at all is `goto check_activities_to_run` (:10014).
                let mut state = 0;
                loop {
                    let Some(found) = rq.locked().pick_next_process(&mut state) else {
                        continue 'check_activities_to_run;
                    };
                    if let Some(process) = execute_process(found, state, None, &mut proxy) {
                        break 'item process;
                    }
                }
            };
            own_rq.inc_context_switches();
            debug_assert!(esdp.free_process().is_none());
            esdp.set_current_process(Some(process));
            // The chosen process is off the run queue. Release the lock for the slice so another
            // scheduler can steal work that is still queued (erts_runq_unlock after
            // execute_process).
            rq.unlock();
            let mut in_calls = 0;
            let (held, execute) = schedule_in(esdp, &process, &mut in_calls);
            if execute {
                if let Some(proxy) = proxy.take() {
                    run_queue::free_proxy_proc(proxy);
                }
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
pub fn erts_schedule_c_abi(
    p: *mut crate::Process,
    scheduler_data: Option<SchedDataAddr>,
    calls: i32,
) -> *mut crate::Process {
    let schedule = |esdp: &ErtsSchedulerData| {
        let previous = (!p.is_null()).then(|| proc_ref::raw::current_process_held(esdp, p));
        debug_assert!(calls >= 0, "erts_schedule: calls >= 0");
        let (next, _held) = erts_schedule(esdp, previous, calls as u32);
        // `esdp->current_process` keeps the process. BeamAsm carries its address to the
        // next erts_schedule call with MAIN still held.
        next.task_ptr()
    };
    match scheduler_data {
        Some(esdp) => sched_data_key::erts_proc_sched_data_addr(esdp, schedule),
        None => sched_data_key::erts_get_scheduler_data(schedule),
    }
    .expect("erts_schedule runs on a normal scheduler thread")
}

/// `suspend_scheduler` of a normal scheduler, entered with its run queue locked and
/// `ERTS_RUNQ_FLG_SUSPENDED` or `ERTS_RUNQ_FLG_MSB_EXEC` set; it returns with the run queue
/// locked. With `ERTS_SSI_FLG_MSB_EXEC` it returns at once when
/// msb_scheduler_type_switch keeps this scheduler executing. Otherwise: evacuate the run queue (all but scheduler 1), leave the
/// active count, then handle aux work, evacuate and bump timers between sleeps on the ssi
/// event until `ERTS_SSI_FLG_SUSPENDED` is cleared by `resume_run_queue`. A wake while a
/// suspend change is in progress re-runs the online accounting under `schdlr_sspnd.mtx`.
// Port of erts/emulator/beam/erl_process.c:7790 (suspend_scheduler, ERTS_SCHED_NORMAL),
// OTP-29.1.1.
// Out of line, as suspend_scheduler is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn suspend_scheduler(
    esdp: &ErtsSchedulerData,
    managed_thread: &thr_progress::ManagedThread,
    rq: &mut run_queue::RqHold<'_>,
) {
    let own_rq = esdp.runq();
    let id = own_rq.ix;
    let ssi = esdp.ssi;
    // Port of erts/emulator/beam/erl_process.c:7840-7846 (suspend_scheduler: with
    // ERTS_SSI_FLG_MSB_EXEC, msb_scheduler_type_switch decides under the run-queue lock whether
    // scheduler 1 suspends and lets scheduler 1 of another type execute), OTP-29.1.1.
    if ssi.flags.load(Ordering::Relaxed) & ssi::ERTS_SSI_FLG_MSB_EXEC != 0
        && !msb_scheduler_type_switch(esdp)
    {
        return;
    }
    // erl_process.c:7800 (`ErtsStuckBoundProcesses sbp`): the bound processes the
    // evacuations leave here; they rejoin this run queue on resume.
    let mut sbp = run_queue::RunPrioQueue::default();
    // evacuate_run_queue takes the run-queue lock itself here.
    rq.unlock();
    if id != 0 {
        evacuate_run_queue(own_rq, &mut sbp);
    }
    // Port of erts/emulator/beam/erl_process.c:7860 (suspend_scheduler:
    // erts_sched_check_cpu_bind_prep_suspend after evacuate_run_queue), OTP-29.1.1.
    erts_sched_check_cpu_bind(esdp, true);
    sched_cpu_bind_main_status(id + 1, false);
    // Port of erts/emulator/beam/erl_process.c:7862-7863 (suspend_scheduler:
    // `if (erts_system_profile_flags.scheduler) profile_scheduler(make_small(esdp->no), am_inactive)`),
    // OTP-29.1.1.
    if crate::natives::misc::profile_scheduler_enabled() {
        crate::natives::misc::profile_scheduler_event(id as u32 + 1, false);
    }
    own_rq.empty_runq();
    let mut curr_online = true;
    let mut flgs = scheduler_suspend_check(esdp, &mut curr_online, true);
    // Port of erts/emulator/beam/erl_process.c:7795-8108 (suspend_scheduler: `int
    // thr_prgr_active = 1`; the thread leaves thread progress and wall-time "working" only
    // when it goes to sleep, and comes back at aux work, an evacuation, a due timer or the
    // resume), OTP-29.1.1.
    let mut thr_prgr_active = true;
    while flgs & ERTS_SSI_FLG_SUSPENDED != 0 {
        let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
        let evacuate = id != 0 && own_rq.has_runnable_work();
        if (aux_work != 0 || evacuate) && !thr_prgr_active {
            thr_progress::erts_thr_progress_active(true);
            thr_prgr_active = true;
            erts_sched_wall_time_change(esdp, true);
        }
        if aux_work != 0 {
            aux_work = handle_aux_work(
                Some(esdp),
                &esdp.aux_work_data,
                &esdp.alloc_data,
                &esdp.alcu_blockscan,
                managed_thread,
                aux_work,
                true,
            );
            // Port of erts/emulator/beam/erl_process.c:8016-8017 (suspend_scheduler: `if
            // (aux_work && erts_thr_progress_update(tpd)) erts_thr_progress_leader_update(tpd)`),
            // OTP-29.1.1.
            if aux_work != 0 {
                thr_progress::scheduler_progress(managed_thread);
            }
        }
        if evacuate {
            evacuate_run_queue(own_rq, &mut sbp);
        }
        // Port of erts/emulator/beam/erl_process.c:8027-8052 (suspend_scheduler), OTP-29.1.1.
        let timeout_time = if aux_work != 0 {
            esdp.next_timeout_time()
        } else {
            esdp.timer_wheel()
                .expect("normal scheduler wheel")
                .check_next_timeout_time(|| (scheduler_time(esdp, true) / 1_000_000) as i64)
                as u64
        };
        let mut current_time = scheduler_time(esdp, true);
        if aux_work == 0 && current_time < timeout_time {
            if thr_prgr_active {
                thr_progress::erts_thr_progress_active(false);
                thr_prgr_active = false;
                erts_sched_wall_time_change(esdp, false);
            }
            thr_progress::erts_thr_progress_prepare_wait();
            crate::msacc::erts_msacc_set_state(MsaccState::Sleep);
            ssi::suspend_scheduler_sleep(ssi, Some((current_time, timeout_time)), || {
                scheduler_time(esdp, true)
            });
            crate::msacc::erts_msacc_set_state(MsaccState::Other);
            thr_progress::erts_thr_progress_finalize_wait();
            current_time = scheduler_time(esdp, true);
        }
        if current_time >= timeout_time {
            if !thr_prgr_active {
                thr_progress::erts_thr_progress_active(true);
                thr_prgr_active = true;
                erts_sched_wall_time_change(esdp, true);
            }
            bump_timers(esdp, current_time);
        }
        flgs =
            ssi::sched_prep_spin_suspended(ssi, ssi::ERTS_SSI_FLG_WAITING | ERTS_SSI_FLG_SUSPENDED);
        if flgs & ERTS_SSI_FLG_SUSPENDED == 0
            || schdlr_sspnd().changing.load(Ordering::Relaxed) != 0
        {
            flgs = scheduler_suspend_check(esdp, &mut curr_online, false);
        }
    }
    debug_assert!(curr_online);
    // Port of erts/emulator/beam/erl_process.c:8100-8107 (suspend_scheduler resume: refresh
    // monotonic time, emit profile_scheduler(esdp->no, am_active), re-enter thread progress),
    // OTP-29.1.1.
    let _ = scheduler_time(esdp, true);
    if crate::natives::misc::profile_scheduler_enabled() {
        crate::natives::misc::profile_scheduler_event(id as u32 + 1, true);
    }
    if !thr_prgr_active {
        thr_progress::erts_thr_progress_active(true);
        erts_sched_wall_time_change(esdp, true);
    }
    // Port of erts/emulator/beam/erl_process.c:8110-8118 (suspend_scheduler: lock run queue,
    // non_empty_runq to balance the empty_runq on suspend, re-enqueue stuck bound processes,
    // then erts_sched_check_cpu_bind_post_suspend), OTP-29.1.1.
    rq.lock();
    own_rq.non_empty_runq();
    schedule_bound_processes(rq, sbp);
    erts_sched_check_cpu_bind_post_suspend(esdp);
}

/// `schedule_bound_processes(rq, &sbp)` with `rq->mtx` held: the bound processes evacuation
/// left on this scheduler rejoin its run queue.
// Port of erts/emulator/beam/erl_process.c:4258 (schedule_bound_processes), OTP-29.1.1.
fn schedule_bound_processes(rq: &mut run_queue::RqHold<'_>, mut sbp: run_queue::RunPrioQueue) {
    let locked = rq.locked();
    while let Some(p) = sbp.pop_first() {
        let state = p.runq_state(Ordering::Acquire);
        locked.enqueue_process(psflg::prq_prio(state) as usize, p);
    }
}

// Port of erts/emulator/beam/erl_process.c:3452-3672 (scheduler_wait), OTP-29.1.1.
// Normal scheduler wait enters and leaves with rq->mtx held. A poke ends the
// sleep, but the scheduler stays in this loop until a wake clears WAITING.
// Out of line, as scheduler_wait is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
fn scheduler_wait(esdp: &ErtsSchedulerData, fcalls: &mut u32, rq: &mut run_queue::RqHold<'_>) {
    let run_queue = esdp.runq();
    let id = run_queue.ix;
    let managed_thread = esdp.thr_progress_data.get().expect("managed scheduler");
    let timer_wheel = esdp.timer_wheel().expect("normal scheduler wheel");
    let ssi = esdp.ssi;
    let mut flgs = ssi::sched_prep_spin_wait(ssi);
    if flgs & ssi::ERTS_SSI_FLG_SUSPENDED != 0 {
        return;
    }
    sched_waiting(id as u32 + 1, run_queue);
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
            aux_work = handle_aux_work(
                Some(esdp),
                &esdp.aux_work_data,
                &esdp.alloc_data,
                &esdp.alcu_blockscan,
                managed_thread,
                aux_work,
                true,
            );
            if aux_work != 0 {
                thr_progress::scheduler_progress(managed_thread);
            }
        }

        if aux_work != 0 {
            flgs = ssi.flags.load(Ordering::Acquire);
            let now = scheduler_time(esdp, true);
            if now >= esdp.next_timeout_time() {
                bump_timers(esdp, now);
            }
        } else {
            // Port of erts/emulator/beam/erl_process.c:3533-3614 (scheduler_wait), OTP-29.1.1.
            let timeout_time = timer_wheel
                .check_next_timeout_time(|| (scheduler_time(esdp, true) / 1_000_000) as i64)
                as u64;
            let mut current_time = scheduler_time(esdp, true);
            // Port of erl_process.c:3544-3546 (scheduler_wait), OTP-29.1.1.
            if erts_sched_poll_enabled() {
                erts_io_clear_nif_select_handles(esdp);
            }
            if current_time >= timeout_time {
                if !thr_prgr_active {
                    thr_progress::erts_thr_progress_active(true);
                    thr_prgr_active = true;
                    erts_sched_wall_time_change(esdp, true);
                }
            } else if prepare_for_sys_schedule() {
                if thr_prgr_active {
                    thr_progress::erts_thr_progress_active(false);
                    thr_prgr_active = false;
                    erts_sched_wall_time_change(esdp, false);
                }
                flgs = ssi::sched_spin_wait(ssi, 0);
                if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_POLL_SLEEPING);
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        erts_check_io(
                            ssi.poll_thread().expect("scheduler poll thread"),
                            // The i64 from check_next_timeout_time, round-tripped.
                            timeout_time as i64,
                            false,
                        );
                        current_time = scheduler_time(esdp, true);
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
                    flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING);
                    if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                        current_time = scheduler_time(esdp, true);
                        loop {
                            if current_time >= timeout_time {
                                break;
                            }
                            // ERTS_MONOTONIC_TO_NSEC(timeout_time - current_time - 1) + 1.
                            let timeout = timeout_time - current_time;
                            let msacc = erts_msacc_push_and_set_state(MsaccState::Sleep);
                            let res = ssi::tse_twait(ssi, timeout);
                            drop(msacc);
                            current_time = scheduler_time(esdp, true);
                            if res != thr_progress::WaitResult::Interrupted {
                                break;
                            }
                        }
                    }
                    erts_tse_return(ssi.event());
                }
                thr_progress::erts_thr_progress_finalize_wait();
            }
            if current_time >= timeout_time {
                bump_timers(esdp, current_time);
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
    sched_active(id as u32 + 1, run_queue);
}

/// `erts_snprintf(opts.name, sizeof(name), ...)` of `erts_start_schedulers`: a thread name of
/// at most `ETHR_THR_NAME_MAX` bytes.
pub(crate) fn thr_name(mut text: String) -> CString {
    text.truncate(ETHR_THR_NAME_MAX);
    CString::new(text).expect("thread names have no NUL")
}

/// `erts_sched_thread_suggested_stack_size` (`erts_dcpu_...`, `erts_dio_...`) as the
/// `opts.suggested_stack_size` of `ethr_thr_create`.
fn sched_stack_kw(kind: usize) -> c_int {
    c_int::try_from(ERTS_SCHED_THREAD_SUGGESTED_STACK_SIZE[kind].load(Ordering::Relaxed))
        .expect("scheduler stack sizes fit an int")
}

/// `(void*)esdp`: the argument `erts_start_schedulers` gives a scheduler thread.
fn thr_arg(esdp: &'static ErtsSchedulerData) -> *mut c_void {
    ptr::from_ref(esdp).cast_mut().cast()
}

/// Start function of a normal scheduler thread: initializes its time service, runs [`process_main`],
/// then leaves thread progress.
// Port of erts/emulator/beam/erl_process.c:8840 (sched_thread_func) and :5994
// (init_scheduler_data), OTP-29.1.1.
pub(super) fn worker_loop(esdp: &'static ErtsSchedulerData) {
    let id = esdp.worker.expect("a normal scheduler has its number");
    // Port of erts/emulator/beam/erl_process.c (sched_thread_func: erts_sched_init_time_sup
    // creates the timer wheel and the timer service on the scheduler thread), OTP-29.1.1.
    erts_sched_init_time_sup(esdp);
    // Read the start affinity before this scheduler binds itself (erts_cpu_info_update).
    #[cfg(target_os = "linux")]
    CPUINFO_AFFINITY.get_or_init(|| rustix::thread::sched_getaffinity(None).ok());
    if id == 0 {
        erts_aux_work_timeout_late_init(esdp);
    }
    esdp.runq().set_executing(true);
    // Port of erl_process.c (sched_thread_func: tse = erts_tse_fetch();
    // erts_tse_prepare_timed(tse); ssi->event = tse; erts_tse_return(tse)).
    let tse = erts_tse_fetch();
    erts_tse_prepare_timed(tse);
    esdp.ssi.set_event(tse);
    erts_tse_return(tse);
    erts_msacc_init_thread("scheduler", id + 1, true);
    let managed_thread =
        ssi::raw::register_managed(erts_thr_progress(), esdp.ssi, Some(id + 1), false);
    assert!(esdp.thr_progress_data.set(managed_thread).is_ok());
    if erts_sched_poll_enabled() {
        esdp.ssi
            .set_poll_thread(erts_create_pollset_thread(-1, true).expect("scheduler poll thread"));
    }
    let _sched_data_key = sched_data_key::SchedDataKey::set(esdp);
    // Port of erts/emulator/beam/erl_alloc.c:1896 (erts_alloc_register_scheduler), OTP-29.1.1.
    arinsal_alloc::erts_alloc_register_scheduler(
        arinsal_alloc::ThreadKind::Scheduler(id + 1),
        &esdp.alloc_data,
    )
    .expect("scheduler owns its allocator instance");
    arinsal_term::set_reader_group(id);
    arinsal_alloc::mseg::erts_mseg_late_init();
    // Port of erts/emulator/beam/erl_process.c:8782 (sched_thread_func), OTP-29.1.1.
    esdp.aux_work_data
        .async_ready_queue
        .set(crate::drv::erts_get_async_ready_queue(id + 1));
    erts_sched_init_check_cpu_bind(esdp);
    crate::process::schedule::process_main(esdp)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_init_check_cpu_bind), OTP-29.1.1.
fn erts_sched_init_check_cpu_bind(esdp: &ErtsSchedulerData) {
    let data = crate::natives::erl_cpu_topology::read_topology();
    let reader_group = data.reader_groups_map.lookup(esdp.no(), None);
    let counter_group = data
        .decentralized_counter_groups_map
        .lookup(esdp.no(), None);
    drop(data);
    flxctr_groups_callback(esdp, counter_group);
    reader_groups_callback(esdp.no(), reader_group, false);
    sched_cpu_bind_main_status(esdp.no(), true);
}

// Port of erts/emulator/beam/erl_time_sup.c (erts_sched_init_time_sup), OTP-29.1.1.
fn erts_sched_init_time_sup(esdp: &ErtsSchedulerData) {
    let wheel = erts_create_timer_wheel(esdp);
    esdp.timer_wheel.set(Some(wheel));
    esdp.next_tmo_ref
        .set(Some(twheel::erts_get_next_timeout_reference(wheel)));
    let service = timer::erts_create_timer_service(erts_thr_progress().current_value());
    esdp.timer_service.set(Some(service));
    if esdp.worker == Some(0) {
        crate::natives::erl_time_sup::late_init_time_correction(esdp);
    }
}

// Port of erts/emulator/beam/erl_process.c (init_scheduler_data), OTP-29.1.1.
fn build_normal_scheduler_data(
    id: usize,
    ssi: &'static ErtsSchedulerSleepInfo,
    workers: usize,
    busy_wait_thresholds: &[Option<String>; 3],
) -> ErtsSchedulerData {
    let aux_work_data = ErtsAuxWorkData::new(id + 1, ssi, ssi::aligned_sched_sleep_info().len());
    let ssi_spin_count = scheduler_spin_count(busy_wait_thresholds, 0, "medium");
    let ssi_aux_work_spin_count = scheduler_aux_work_spin_count(busy_wait_thresholds, 0, "medium");
    ErtsSchedulerData {
        worker: Some(id),
        sched_type: SchedulerType::Normal,
        flxctr_slot_no: Cell::new(0),
        current_process: Cell::new(std::ptr::null_mut()),
        free_process: AtomicPtr::new(std::ptr::null_mut()),
        current_nif: Cell::new(std::ptr::null()),
        current_port: Cell::new(std::ptr::null()),
        ref_unique: unique::SchedRefUnique::new_normal(id as u32 + 1),
        worker_count: workers,
        // init_scheduler_data: erts_init_atom_cache_map(&esdp->atom_cache_map).
        atom_cache_map: arinsal_external::dist::ErtsAtomCacheMap::default(),
        virtual_reds: Cell::new(0),
        rand_state: Cell::new(0),
        nif_select_fds: [const { Cell::new(-1) }; 5],
        reductions: AtomicU64::new(0),
        last_monotonic_time: Cell::new(0),
        last_os_monotonic_time: Cell::new(i64::MIN),
        check_time_reds: Cell::new(0),
        ssi,
        aux_work_data,
        timer_wheel: Cell::new(None),
        next_tmo_ref: Cell::new(None),
        alloc_data: arinsal_alloc::ErtsThrAllocData::new(),
        alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData::new(),
        timer_service: Cell::new(None),
        gc_info: Cell::default(),
        match_pseudo_process: Cell::new(std::ptr::null_mut()),
        // Port of erts/emulator/beam/erl_process.c:826 (init_sched_wall_time), OTP-29.1.1.
        sched_wall_time: SchedulerWallTimeData::Normal(Cell::new(SchedWallTime {
            need: balance::utilization_balancing(),
            ..SchedWallTime::default()
        })),
        thr_progress_data: OnceCell::new(),
        pending_signal: PendingSlot::default(),
        ssi_spin_count,
        ssi_aux_work_spin_count,
        dirty_no: None,
        dirty_nif_halt_info: AtomicU32::new(0),
        run_queue: runq(id),
        registers: crate::process::SchedulerData::default(),
        #[cfg(target_os = "linux")]
        cpu_id: Cell::new(None),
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
        raw::erts_thr_set_main_status(on, no);
    }
}

/// `cpuinfo->affinity`: the CPU set the runtime was started with, read before any scheduler
/// binds itself; unbinding a scheduler restores it.
// Port of erts/emulator/beam/erl_cpu_topology.c (`static erts_cpu_info_t *cpuinfo`,
// erts_cpu_info_update), OTP-29.1.1.
#[cfg(target_os = "linux")]
static CPUINFO_AFFINITY: OnceLock<Option<rustix::thread::CpuSet>> = OnceLock::new();

/// The `ERTS_RUNQ_FLG_CHK_CPU_BIND` test of `continue_check_activities_to_run`: clears the flag
/// and runs [`erts_sched_check_cpu_bind`] when it is set.
// Port of erts/emulator/beam/erl_process.c:9841-9854 (continue_check_activities_to_run),
// OTP-29.1.1.
#[inline(always)]
fn erts_sched_chk_cpu_bind_flag(esdp: &ErtsSchedulerData) {
    let flags = &esdp.runq().flags;
    if flags.load(Ordering::Acquire) & balance::FLG_CHK_CPU_BIND != 0 {
        flags.fetch_and(!balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
        erts_sched_check_cpu_bind(esdp, false);
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (reader_groups_callback), OTP-29.1.1.
fn reader_groups_callback(no: usize, group: Option<usize>, suspending: bool) {
    if let Some(group) = group
        && no <= MAX_MAIN_THREADS.load(Ordering::Relaxed)
    {
        raw::erts_rwmtx_set_reader_group(if suspending { 0 } else { group + 1 });
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (flxctr_groups_callback) and
// erl_flxctr.c (erts_flxctr_set_slot), OTP-29.1.1.
fn flxctr_groups_callback(esdp: &ErtsSchedulerData, group: Option<usize>) {
    esdp.flxctr_slot_no
        .set(group.map_or(0, |group| group as u32 + 1));
}

/// `erts_sched_check_cpu_bind_post_suspend(esdp)`: a resumed scheduler looks at its binding
/// on its next pass.
// Port of erts/emulator/beam/erl_cpu_topology.c:487 (erts_sched_check_cpu_bind_post_suspend:
// ERTS_RUNQ_FLGS_SET(esdp->run_queue, ERTS_RUNQ_FLG_CHK_CPU_BIND)), OTP-29.1.1.
fn erts_sched_check_cpu_bind_post_suspend(esdp: &ErtsSchedulerData) {
    let id = esdp.worker.expect("a normal scheduler has its number");
    sched_cpu_bind_main_status(id + 1, true);
    esdp.runq()
        .flags
        .fetch_or(balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
}

/// `erts_sched_check_cpu_bind(esdp)`: binds the scheduler thread to the CPU its run queue's
/// bind target names (or unbinds it), `esdp->cpu_id` recording the binding applied.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_check_cpu_bind), OTP-29.1.1.
// `prep_suspend` is erl_cpu_topology.c:444 (erts_sched_check_cpu_bind_prep_suspend): a
// scheduler that suspends unbinds from its CPU.
fn erts_sched_check_cpu_bind(esdp: &ErtsSchedulerData, prep_suspend: bool) {
    let mut data = crate::natives::erl_cpu_topology::write_topology();
    let logical = bind_to_requested_cpu(esdp, &mut data, prep_suspend);
    let reader_group = data.reader_groups_map.lookup(esdp.no(), logical);
    let counter_group = data
        .decentralized_counter_groups_map
        .lookup(esdp.no(), logical);
    drop(data);
    flxctr_groups_callback(esdp, if prep_suspend { None } else { counter_group });
    reader_groups_callback(esdp.no(), reader_group, prep_suspend);
}

/// Binds the scheduler to its `scheduler2cpu_map` target (none while suspending) and returns
/// the logical CPU it is bound to.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_check_cpu_bind), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn bind_to_requested_cpu(
    esdp: &ErtsSchedulerData,
    data: &mut crate::natives::erl_cpu_topology::CpuTopologyData,
    prep_suspend: bool,
) -> Option<usize> {
    let requested = data.scheduler2cpu_map[esdp.no() - 1].bind_id;
    apply_cpu_binding(esdp, data, if prep_suspend { None } else { requested });
    esdp.cpu_id.get().flatten()
}

/// Without thread affinity no scheduler is bound to a CPU.
#[cfg(not(target_os = "linux"))]
fn bind_to_requested_cpu(
    _esdp: &ErtsSchedulerData,
    _data: &mut crate::natives::erl_cpu_topology::CpuTopologyData,
    _prep_suspend: bool,
) -> Option<usize> {
    None
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_check_cpu_bind), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn apply_cpu_binding(
    esdp: &ErtsSchedulerData,
    data: &mut crate::natives::erl_cpu_topology::CpuTopologyData,
    requested: Option<usize>,
) {
    let id = esdp.worker.expect("a normal scheduler has its number");
    let target = requested;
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
        data.scheduler2cpu_map[id].bound_id = target;
        esdp.cpu_id.set(Some(target));
    } else if target.is_some() && rustix::thread::sched_setaffinity(None, inherited).is_ok() {
        data.scheduler2cpu_map[id].bound_id = None;
        esdp.cpu_id.set(Some(None));
    }
}

/// Each auxiliary thread handles work for its allocator instance from the corresponding SSI.
// Port of erts/emulator/beam/erl_process.c:3177 (aux_thread), OTP-29.1.1.
extern "C" fn aux_thread(vix: *mut c_void) -> *mut c_void {
    // `int ix = (int) (Sint) vix`.
    let tid = vix.addr();
    // Port of erl_process.c:3180,3207 (aux_thread: id = ix==0 ? 1 : …).
    let id = if tid == 0 {
        1
    } else {
        tid + 1 - erts_no_schedulers()
    };
    erts_msacc_init_thread("aux", id, true);
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    let aux_work_data = aux_work_raw::aux_work_data_for_tid(tid, erts_no_schedulers());
    arinsal_alloc::erts_alloc_register_delayed_dealloc_handler_thread(
        &aux_work_data.alloc_data,
        tid,
    );
    let ssi = aux_work_data.data.ssi;
    // Port of erl_process.c:3204 (aux_thread: ssi->event = erts_tse_fetch();
    // erts_tse_return(ssi->event)).
    ssi.set_event(erts_tse_fetch());
    erts_tse_return(ssi.event());
    let managed = ssi::raw::register_managed(erts_thr_progress(), ssi, None, true);
    if tid == 0 {
        let sched_poll = erts_sched_poll_enabled();
        let id = -1 - i32::from(sched_poll);
        if let Some(psi) = erts_create_pollset_thread(id, sched_poll) {
            ssi.set_poll_thread(psi);
        }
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
                thr_progress::erts_thr_progress_active(true);
            }
            aux_work = handle_aux_work(
                None,
                &aux_work_data.data,
                &aux_work_data.alloc_data,
                &aux_work_data.alcu_blockscan,
                &managed,
                aux_work,
                true,
            );
            if aux_work != 0 {
                thr_progress::scheduler_progress(&managed);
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
            thr_progress::erts_thr_progress_active(false);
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
                thr_progress::erts_thr_progress_prepare_wait();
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
                thr_progress::erts_thr_progress_finalize_wait();
            }
        }
        ssi::sched_prep_spin_wait(ssi);
    }
}

// Port of erts/emulator/beam/erl_process.c:5564-5577 (default wakeup-other thresholds), OTP-29.1.1.
const WAKEUP_OTHER_FIXED_INC: i32 = CONTEXT_REDS_SYS as i32 / 10;

struct WakeupOtherParams {
    limit: i32,
    dec_shift: i32,
    dec_mask: i32,
    check: fn(&run_queue::ErtsRunQueue, &Self),
}

impl WakeupOtherParams {
    // Port of erts/emulator/beam/erl_process.c (wakeup_other_set_limit,
    // wakeup_other_set_limit_legacy, set_wakeup_other_data), OTP-29.1.1.
    fn new(threshold: &str, legacy: bool) -> Self {
        let context_reds = CONTEXT_REDS_SYS as i32;
        let (limit, dec_shift) = match threshold {
            "very_high" => (200 * context_reds, 3),
            "high" => (50 * context_reds, 1),
            "medium" => (10 * context_reds, 0),
            "low" => (context_reds, -2),
            "very_low" => (context_reds / 10, -5),
            _ => unreachable!("invalid scheduler wakeup threshold"),
        };
        let dec_mask = if dec_shift < 0 {
            (1 << (i32::BITS as i32 + dec_shift)) - 1
        } else {
            -1
        };
        Self {
            limit,
            dec_shift,
            dec_mask,
            check: if legacy {
                wakeup_other_check_legacy
            } else {
                wakeup_other_check
            },
        }
    }
}

/// Body of the run queue supervisor thread.
// Port of erts/emulator/beam/erl_process.c:5761 (runq_supervisor), OTP-29.1.1.
extern "C" fn runq_supervisor(_unused: *mut c_void) -> *mut c_void {
    let interval_ms = balance::runq_supervision_interval();
    loop {
        // erts_milli_sleep(erts_runq_supervision_interval)
        thread::sleep(Duration::from_millis(interval_ms));
        let mut no_rqs = balance::no_runqs_to_supervise();
        if no_rqs == 0 {
            no_rqs = balance::runq_supervisor_wait();
        }
        runq_supervise(no_rqs);
    }
}

// Port of erts/emulator/beam/erl_process.c:5600-5607 (runq_get_wakeup_other_params), OTP-29.1.1.
#[inline]
fn runq_check_wakeup_other(rq: &run_queue::ErtsRunQueue) {
    let params = &SCHED_WAKEUP_OTHER_PARAMS
        .get()
        .expect("wakeup-other params initialized")[rq.scheduler().sched_type as usize];
    (params.check)(rq, params);
}

// Port of erts/emulator/beam/erl_process.c:5610 (wakeup_other_check), OTP-29.1.1.
#[inline(never)]
fn wakeup_other_check(rq: &run_queue::ErtsRunQueue, params: &WakeupOtherParams) {
    let wo_reds = rq.wakeup_other_reds.load(Ordering::Relaxed);
    if wo_reds != 0 {
        let left_len = rq.total_len() - 1;
        let previous = rq.wakeup_other.load(Ordering::Relaxed);
        if left_len < 1 {
            let reduce = wo_reds.wrapping_shl(params.dec_shift as u32) & params.dec_mask;
            rq.wakeup_other
                .store(previous.wrapping_sub(reduce).max(0), Ordering::Relaxed);
        } else {
            let wakeup_other = previous
                .wrapping_add(left_len.wrapping_mul(wo_reds))
                .wrapping_add(WAKEUP_OTHER_FIXED_INC);
            rq.wakeup_other.store(wakeup_other, Ordering::Relaxed);
            if wakeup_other > params.limit {
                if rq.ix >= erts_no_schedulers() {
                    if rq.waiting.load(Ordering::Relaxed) != 0 {
                        rq.wake_dirty_scheduler();
                    }
                } else {
                    if balance::no_waiting_scheds() != 0 {
                        wake_scheduler_on_empty_runq(rq);
                    }
                    rq.wakeup_other.store(0, Ordering::Relaxed);
                }
            }
        }
        rq.wakeup_other_reds.store(0, Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_process.c:5680 (wakeup_other_check_legacy), OTP-29.1.1.
fn wakeup_other_check_legacy(rq: &run_queue::ErtsRunQueue, params: &WakeupOtherParams) {
    let wo_reds = rq.wakeup_other_reds.load(Ordering::Relaxed);
    if wo_reds != 0 {
        let len = rq.total_len();
        let previous = rq.wakeup_other.load(Ordering::Relaxed);
        if len < 2 {
            let reduce = wo_reds.wrapping_mul(10);
            rq.wakeup_other
                .store(previous.wrapping_sub(reduce).max(0), Ordering::Relaxed);
        } else if previous < params.limit {
            let wakeup_other = previous
                .wrapping_add(len.wrapping_mul(wo_reds))
                .wrapping_add(WAKEUP_OTHER_FIXED_INC);
            rq.wakeup_other.store(wakeup_other, Ordering::Relaxed);
        } else {
            if balance::no_empty_run_queues() != 0 {
                wake_scheduler_on_empty_runq(rq);
            }
            rq.wakeup_other.store(0, Ordering::Relaxed);
        }
    }
    rq.wakeup_other_reds.store(0, Ordering::Relaxed);
}

// Port of erts/emulator/beam/erl_process.c (init_scheduler_data), OTP-29.1.1.
fn build_dirty_scheduler_data(
    kind: DirtyKind,
    index: usize,
    ssi: &'static ErtsSchedulerSleepInfo,
    workers: usize,
    dirty_cpu_schedulers: usize,
    busy_wait_thresholds: &[Option<String>; 3],
) -> ErtsSchedulerData {
    // CPU IDs follow normal schedulers; IO IDs follow CPU ones.
    let normal_schedulers = unique::normal_scheduler_count();
    let thr_id = normal_schedulers
        + match kind {
            DirtyKind::Cpu => index as u32 + 1,
            DirtyKind::Io => dirty_cpu_schedulers as u32 + index as u32 + 1,
        };
    let threshold_ix = match kind {
        DirtyKind::Cpu => 1,
        DirtyKind::Io => 2,
    };
    let ssi_spin_count = scheduler_spin_count(busy_wait_thresholds, threshold_ix, "short");
    let ssi_aux_work_spin_count =
        scheduler_aux_work_spin_count(busy_wait_thresholds, threshold_ix, "short");
    ErtsSchedulerData {
        worker: None,
        sched_type: kind.into(),
        flxctr_slot_no: Cell::new(0),
        current_process: Cell::new(std::ptr::null_mut()),
        free_process: AtomicPtr::new(std::ptr::null_mut()),
        current_nif: Cell::new(std::ptr::null()),
        current_port: Cell::new(std::ptr::null()),
        ref_unique: unique::SchedRefUnique::new_dirty(thr_id),
        worker_count: workers,
        // init_scheduler_data: erts_init_atom_cache_map(&esdp->atom_cache_map).
        atom_cache_map: arinsal_external::dist::ErtsAtomCacheMap::default(),
        virtual_reds: Cell::new(0),
        rand_state: Cell::new(0),
        nif_select_fds: [const { Cell::new(-1) }; 5],
        reductions: AtomicU64::new(0),
        last_monotonic_time: Cell::new(0),
        last_os_monotonic_time: Cell::new(i64::MIN),
        check_time_reds: Cell::new(0),
        ssi,
        aux_work_data: ErtsAuxWorkData::new(thr_id as usize, ssi, 0),
        timer_wheel: Cell::new(None),
        next_tmo_ref: Cell::new(None),
        alloc_data: arinsal_alloc::ErtsThrAllocData::new(),
        alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData::new(),
        timer_service: Cell::new(None),
        gc_info: Cell::default(),
        match_pseudo_process: Cell::new(std::ptr::null_mut()),
        sched_wall_time: SchedulerWallTimeData::Dirty(DirtySchedulerWallTime::new()),
        thr_progress_data: OnceCell::new(),
        pending_signal: PendingSlot::default(),
        ssi_spin_count,
        ssi_aux_work_spin_count,
        dirty_no: Some((kind, index)),
        // erl_nif.c:5397-5404 (erts_nif_sched_init).
        dirty_nif_halt_info: AtomicU32::new(0),
        run_queue: dirty_run_queue(kind),
        registers: crate::process::schedule::dirty_scheduler_data(),
        #[cfg(target_os = "linux")]
        cpu_id: Cell::new(None),
    }
}

/// Start function of a dirty scheduler thread.
// Port of erts/emulator/beam/erl_process.c:8830, 8880 (sched_dirty_cpu_thread_func,
// sched_dirty_io_thread_func), OTP-29.1.1.
pub(super) fn dirty_scheduler_loop(esdp: &'static ErtsSchedulerData) {
    let (kind, index) = esdp.dirty_no.expect("a dirty scheduler has its pool");
    // Port of erts/emulator/beam/erl_alloc.c:1896 (erts_alloc_register_scheduler), OTP-29.1.1: a dirty
    // scheduler uses instance 0 unless dirty allocator instances are configured.
    let _ = arinsal_alloc::erts_alloc_register_scheduler(
        match kind {
            DirtyKind::Cpu => arinsal_alloc::ThreadKind::DirtyCpu(index + 1),
            DirtyKind::Io => arinsal_alloc::ThreadKind::DirtyIo(index + 1),
        },
        &esdp.alloc_data,
    );
    erts_msacc_init_thread(
        match kind {
            DirtyKind::Cpu => "dirty_cpu_scheduler",
            DirtyKind::Io => "dirty_io_scheduler",
        },
        index + 1,
        false,
    );
    crate::msacc::erts_msacc_set_state(MsaccState::Other);
    // Port of erl_process.c:8820, 8870 (sched_dirty_*_thread_func: ssi->event =
    // erts_tse_fetch(); erts_tse_return(ssi->event)).
    esdp.ssi.set_event(erts_tse_fetch());
    erts_tse_return(esdp.ssi.event());
    let _unmanaged = ssi::raw::register_unmanaged(erts_thr_progress(), esdp.ssi);
    let _sched_data_key = sched_data_key::SchedDataKey::set(esdp);
    erts_dirty_process_main(esdp);
}

/// The scheduling loop of a dirty scheduler: each turn hands the job that just ended to
/// [`erts_schedule`] and runs the process it returns.
// Port of erts/emulator/beam/beam_common.c:179 (erts_dirty_process_main), OTP-29.1.1.
fn erts_dirty_process_main(esdp: &ErtsSchedulerData) -> ! {
    let mut c_p: Option<(ProcRef, HeldMainLock, u32)> = None;
    let mut proxy = None;
    let (kind, index) = esdp.dirty_no.expect("a dirty scheduler has its pool");
    loop {
        let (item, held) = erts_schedule_dirty(esdp, kind, index, c_p.take(), &mut proxy);
        let start_time =
            (kind == DirtyKind::Cpu).then(|| erl_time_sup::erts_get_monotonic_time(esdp));
        let (held, calls) = run_slice(esdp, &item, held, start_time);
        c_p = Some((item, held, calls));
    }
}

/// The dirty-scheduler half of [`erts_schedule`]: schedule-out of the job that ended, then the
/// dequeue from the dirty run queue, waiting while it is empty. A halting run queue leaves
/// the dirty scheduler asleep until the OS process exits.
// Port of erts/emulator/beam/erl_process.c:9607 (erts_schedule, `!is_normal_sched`
// branches) and :3404 (scheduler_wait on a dirty run queue), OTP-29.1.1.
fn erts_schedule_dirty(
    esdp: &ErtsSchedulerData,
    kind: DirtyKind,
    index: usize,
    p: Option<(ProcRef, HeldMainLock, u32)>,
    proxy: &mut Option<ProcPtr>,
) -> (ProcRef, HeldMainLock) {
    let ssi = esdp.ssi;
    let spin_count = esdp.ssi_spin_count;
    // Port of erts/emulator/beam/erl_process.c:9744-9760 (erts_schedule: schedule_out_process,
    // then `esdp->current_process = NULL`), OTP-29.1.1.
    let own_rq = esdp.runq();
    let mut rq = run_queue::RqHold::new(own_rq);
    if let Some((process, held, calls)) = p {
        // schedule_out unsets ERTS_PSFLG_DIRTY_RUNNING in the state change that enqueues the
        // process (erl_process.c:6744-6747), before another scheduler can take it.
        schedule_out_dirty(esdp, process, held, calls, proxy.take(), &mut rq);
        esdp.sched_wall_time_change(false);
    } else {
        rq.lock();
    }
    let mut state = 0;
    'pick: loop {
        // Port of erts/emulator/beam/erl_process.c:9829-9833 (check_activities_to_run: a
        // dirty scheduler with ERTS_SSI_FLG_SUSPENDED or ERTS_SSI_FLG_MSB_EXEC goes to
        // suspend_scheduler, then continues with the run queue), OTP-29.1.1.
        if ssi.flags.load(Ordering::Acquire) & (ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC)
            != 0
        {
            dirty_suspend_scheduler(esdp, kind, index, &mut rq);
        }
        let flags = own_rq.flags.load(Ordering::Relaxed);
        // Port of erts/emulator/beam/erl_process.c:9875 (erts_schedule: dirty scheduler
        // waits for OS process exit after erts_halt marks its run queue), OTP-29.1.1.
        if flags & balance::FLG_HALTING != 0 {
            rq.unlock();
            loop {
                thread::sleep(Duration::from_secs(1000));
            }
        }
        if balance::runq_got_work_to_execute_flags(flags) {
            runq_check_wakeup_other(own_rq);
            // Port of erts/emulator/beam/erl_process.c:9881, :9988-10030 (test run-queue work
            // before dequeue, including ERTS_RUNQ_FLG_HALTING), OTP-29.1.1.
            // Port of erts/emulator/beam/erl_process.c:10046-10170 (execute_process; a stale
            // entry goes back to pick_next_process), OTP-29.1.1.
            while let Some(p) = rq.locked().pick_next_process(&mut state) {
                if let Some(process) = execute_process(p, state, Some(kind), proxy) {
                    own_rq.inc_context_switches();
                    esdp.set_current_process(Some(process));
                    rq.unlock();
                    esdp.sched_wall_time_change(true);
                    // The selected entry's reference belongs to this scheduler until schedule-out.
                    let process = process.adopt_dirty_runq_refc();
                    let mut calls = 0;
                    let (held, execute) = schedule_in(esdp, &process, &mut calls);
                    if execute {
                        if let Some(proxy) = proxy.take() {
                            run_queue::free_proxy_proc(proxy);
                        }
                        return (process, held);
                    }
                    // erl_process.c:10239-10243: a refused claim goes through sched_out_proc.
                    schedule_out_dirty(esdp, process, held, calls, proxy.take(), &mut rq);
                    esdp.sched_wall_time_change(false);
                    continue 'pick;
                }
            }
        }
        rq.locked().reset_wakeup_other();
        // Port of erts/emulator/beam/erl_process.c:9895-9901 (prepare for scheduler wait on
        // a dirty scheduler: SUSPENDED or MSB_EXEC → "Go suspend..."), OTP-29.1.1. Under
        // blocked multi-scheduling this hands execution back to normal scheduler 1.
        if ssi.flags.load(Ordering::Acquire) & (ERTS_SSI_FLG_SUSPENDED | ssi::ERTS_SSI_FLG_MSB_EXEC)
            != 0
        {
            continue;
        }
        own_rq.empty_runq();
        // Port of erts/emulator/beam/erl_process.c:3452 (scheduler_wait, dirty run queue):
        // publish SLEEPING|WAITING under the run-queue lock, join rq->sleepers, unlock,
        // then spin and sleep on ssi->event until a wake clears WAITING.
        let flgs = ssi::sched_prep_spin_wait(ssi);
        if flgs & ERTS_SSI_FLG_SUSPENDED != 0 {
            // "Go suspend instead..."
            own_rq.non_empty_runq();
            continue;
        }
        own_rq.sleepers.insert(ssi);
        dirty_active(kind, -1);
        sched_waiting(index as u32 + 1, own_rq);
        rq.unlock();
        dirty_scheduler_sleep(ssi, spin_count, esdp.ssi_aux_work_spin_count);
        own_rq.sleepers.remove(ssi);
        rq.lock();
        sched_active(index as u32 + 1, own_rq);
        dirty_active(kind, 1);
        own_rq.non_empty_runq();
    }
}

/// `suspend_scheduler` of a dirty scheduler: with `ERTS_SSI_FLG_MSB_EXEC` (dirty scheduler 1
/// under blocked multi-scheduling) first hand execution back to normal scheduler 1, then leave
/// the active count and sleep on the ssi event until `ERTS_SSI_FLG_SUSPENDED` is cleared (by a
/// resume, or by msb_scheduler_type_switch handing execution to this scheduler).
// Port of erts/emulator/beam/erl_process.c:7790 (suspend_scheduler, dirty types) and :7840
// (msb_scheduler_type_switch call), OTP-29.1.1.
fn dirty_suspend_scheduler(
    esdp: &ErtsSchedulerData,
    kind: DirtyKind,
    index: usize,
    rq: &mut run_queue::RqHold<'_>,
) {
    let ssi = esdp.ssi;
    if ssi.flags.load(Ordering::Relaxed) & ssi::ERTS_SSI_FLG_MSB_EXEC != 0 {
        debug_assert_eq!(index, 0);
        if !msb_scheduler_type_switch(esdp) {
            return;
        }
    }
    dirty_active(kind, -1);
    rq.unlock();
    let mut curr_online = true;
    let mut flgs = scheduler_suspend_check(esdp, &mut curr_online, true);
    while flgs & ERTS_SSI_FLG_SUSPENDED != 0 {
        crate::msacc::erts_msacc_set_state(MsaccState::Sleep);
        ssi::suspend_scheduler_sleep(ssi, None, || 0);
        crate::msacc::erts_msacc_set_state(MsaccState::Other);
        flgs =
            ssi::sched_prep_spin_suspended(ssi, ssi::ERTS_SSI_FLG_WAITING | ERTS_SSI_FLG_SUSPENDED);
        if flgs & ERTS_SSI_FLG_SUSPENDED == 0
            || schdlr_sspnd().changing.load(Ordering::Relaxed) != 0
        {
            flgs = scheduler_suspend_check(esdp, &mut curr_online, false);
        }
    }
    debug_assert!(curr_online);
    rq.lock();
    rq.run_queue().non_empty_runq();
    dirty_active(kind, 1);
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
            flgs = ssi::sched_set_sleeptype(ssi, ssi::ERTS_SSI_FLG_TSE_SLEEPING);
            if flgs & ssi::ERTS_SSI_FLG_SLEEPING != 0 {
                crate::msacc::erts_msacc_set_state(MsaccState::Sleep);
                while erts_tse_wait(ssi.event()) == libc::EINTR {}
                crate::msacc::erts_msacc_set_state(MsaccState::Other);
            }
            erts_tse_return(ssi.event());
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

impl CP<'_> {
    /// Set EXITING under the minor locks, complete the caller's exit setup, and enqueue
    /// any entry chosen by `change_proc_schedule_state`. The caller holds MAIN.
    // Port of erts/emulator/beam/erl_process.c:13485-13547 (set_self_exiting), OTP-29.1.1.
    pub fn set_self_exiting(&mut self, reason: arinsal_term::Term, setup: impl FnOnce(&mut Self)) {
        use process_lock::flags::{erts_proc_lock, erts_proc_unlock};

        let p = self.proc_ptr();
        let lock = p.native_abi();
        let minor = ERTS_PROC_LOCKS_ALL & !ERTS_PROC_LOCK_MAIN;
        erts_proc_lock(lock, minor);
        p.set_exit_reason(reason);
        let change = p.change_proc_schedule_state(
            psflg::SUSPENDED | psflg::DIRTY_WORK,
            psflg::EXITING | psflg::ACTIVE,
            true,
        );
        setup(self);
        erts_proc_unlock(lock, minor);
        p.add2runq(change.enqueue, change.enq_prio());
    }
}

impl crate::CP<'_> {
    /// Remove sender buffers and publish the private on-heap mode with MSGQ held.
    // Port of erts/emulator/beam/erl_message.c (erts_change_message_queue_management),
    // OTP-29.1.1.
    pub(crate) fn set_on_heap_msgq(&mut self) {
        use arinsal_term::ErtsSignalPrivQueues as SigQs;
        // `erts_proc_lock(c_p, ERTS_PROC_LOCK_MSGQ)`: kept past its guard while the fields it
        // protects are borrowed from `c_p` mutably, then resumed and released.
        let p = self.proc_ptr();
        let msgq = crate::MsgqLock::lock(p.native_abi()).keep_locked();
        let arinsal_term::NativeAbi {
            sig_inq,
            sig_inq_buffers,
            sig_inq_contention_counter,
            sig_qs,
            ..
        } = &mut self.heap_mut().abi;
        crate::mailbox::erts_proc_sig_queue_flush_and_deinstall_buffers(
            sig_inq_buffers,
            sig_inq_contention_counter,
            sig_inq.get_mut(),
        );
        // The flags change while MSGQ is held, so no buffer holds messages while
        // FS_ON_HEAP_MSGQ is set and MSGQ is held.
        let flags = &mut sig_qs.flags;
        *flags = (*flags & !SigQs::FS_OFF_HEAP_MSGQ) | SigQs::FS_ON_HEAP_MSGQ;
        drop(crate::MsgqLock::resume(p.native_abi(), msgq));
    }
}
