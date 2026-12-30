//! Process scheduling and ordered signal delivery.
// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.
//!
//! Written over the one VM process struct (`struct process`), as erl_process.c is over
//! `Process *`; the scheduler data, run queues and timers link `Process *` directly.
//! Process-table lookups index `erts_proc`. Thread progress protects the published
//! process, and its tagged identifier distinguishes incarnations of the same slot.
//! Senders enqueue signals and messages in the receiver's signal in-queue (`sig_inq`, or a
//! `sig_inq_buffers` slot), which the receiver fetches into its private queue
//! (`erts_proc_sig_fetch`).
//!
//! Each scheduler has a run queue (`ErtsRunQueue`) with one process list per priority; an idle
//! scheduler steals from the others and the balancer migrates work between them.
//!
//! Run state is the `ERTS_PSFLG_*` bits of the atomic `p->state`, changed by
//! compare-and-swap. `ACTIVE` (or `ACTIVE_SYS` for system tasks): the process has work;
//! `IN_RUNQ` with an `IN_PRQ_*` bit: it has an entry in that priority list; `RUNNING` (or
//! `RUNNING_SYS`, `DIRTY_RUNNING`): a scheduler executes it; `SUSPENDED`, `EXITING`, `FREE`.
//! A sender enqueues its signal first, then `erts_proc_notify_new_message` ->
//! `schedule_process` sets `ACTIVE`; `change_proc_schedule_state` makes a run-queue entry
//! only when the new state is `ACTIVE` and neither `SUSPENDED`, running nor `IN_RUNQ`, so
//! exactly one setter enqueues. A process that finds no message in `receive` clears `ACTIVE`
//! (`beam_jit_wait_locked`) unless an in-queue bit is set in the same word; a sender whose bit
//! comes later sets `ACTIVE` again. At schedule-out `erts_schedule` clears `RUNNING` and enqueues
//! the process again when `ACTIVE`/`ACTIVE_SYS` is still set, so a signal that arrived while it
//! ran is not lost. The scheduler accounts for reductions.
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
pub use aux_work_raw::erts_schedule_thr_prgr_later_cleanup_op;
pub(crate) mod balance;
mod debug_wait_raw;
pub(crate) use debug_wait_raw::take_proc as erts_proc_take_callback_refc;
pub mod erl_process_psd;
pub mod erl_time_sup;
pub(crate) mod erl_trace;
mod msacc_request_raw;
mod sched_wall_time;
pub(crate) use crate::erl_proc_sig_queue::mailbox;
pub use arinsal_term::monitor_link;
use erl_trace::TraceMessageQueues;
pub use erl_trace::{
    ErtsTracee, ErtsTracerRef, F_SENSITIVE, F_TRACE_RECEIVE, F_TRACE_SOL, F_TRACE_SOL1, TraceInfo,
    TracerRefSnapshot,
};
pub(crate) use sched_wall_time::erts_sched_wall_time_request;
pub(crate) mod proc_ref;
pub(crate) mod process_lock;
pub use process_lock::{
    ERTS_P2P_FLG_ALLOW_OTHER_X, ERTS_P2P_FLG_TRY_LOCK, ERTS_PROC_LOCK_BTM, ERTS_PROC_LOCK_MAIN,
    ERTS_PROC_LOCK_MSGQ, ERTS_PROC_LOCK_STATUS, ERTS_PROC_LOCK_TRACE, ERTS_PROC_LOCKS_ALL,
    ErtsProcLocks,
};
pub(crate) use process_lock::{
    ERTS_P2P_FLG_INC_REFC, erts_pid2proc, erts_pid2proc_opt, erts_pid2proc_status,
};
pub(crate) mod proc_list;
pub mod raw;
pub(crate) mod run_queue;
pub(crate) mod sched_data_key;
pub(crate) mod sched_info;
use crate::erl_proc_sig_queue;
pub(crate) use crate::erl_proc_sig_queue::queues as sig_queue;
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
};
use arinsal_erts_process::erl_poll::{
    ERTS_POLL_INF_TIMEOUT, ERTS_POLL_NO_TIMEOUT, erts_create_pollset_thread,
};
pub use arinsal_erts_process::twheel;
use arinsal_erts_process::{CONTEXT_REDS_SYS, DebugWaitCompleted, aux_work_tmo, erts_time2reds};
pub(crate) use arinsal_erts_process::{ErtsAuxWorkData, msacc, ssi};
pub use arinsal_erts_process::{MSACC_STATE_COUNT, MsaccState, sys_time, unique};

pub use crate::drv::{AsyncReadyClean, erts_msacc_init_thread, sched_stat};
pub(crate) use crate::erl_message::erts_alloc_message_heap;
pub use crate::erl_message::{
    MessageNode, erts_alloc_message, erts_proc_trylock_main, erts_queue_message,
    erts_queue_proc_message,
};
pub use arinsal_term::NativeAbi;
pub use arinsal_term::erl_process_sys_task::{
    DirtySysTasks, ERTS_MAX_PROC_SYS_TASK_ARGS, ErtsProcSysTask, ErtsProcSysTaskQs, HIGH_BIT,
    LOW_BIT, MAX_BIT, NORMAL_BIT, SysTask, SysTaskQsRef,
};
use erl_proc_sig_queue::PendingSlot;
use erl_proc_sig_queue::erts_proc_sig_send_pending;
pub use erl_proc_sig_queue::handle::raw::ProcSigRpc;
pub(crate) use erl_proc_sig_queue::init_dirty_signal_handlers;
pub(crate) use erl_proc_sig_queue::proc_queue_signal;
pub use erl_proc_sig_queue::{
    DistUnlinkOp, Event, LiteralAreaCopyRequest, ProcessInfoRequest, Signal,
    erts_internal_dirty_process_handle_signals_1, erts_proc_notify_new_message,
    erts_proc_sig_send_link, erts_proc_sig_send_monitor, erts_proc_sig_send_nif_select,
    erts_schedule_sched_sig_notify, plain_event_node, plain_event_node_with_fragment,
    signal_event_node_with_fragment,
};
pub(crate) use mailbox::signal_buffer_slot;
pub use mailbox::{InSignal, SigNotify, psflg, pxsflg};
pub use msacc::{
    MsAccAction, MsAccSnapshot, MsAccStateGuard, erts_msacc_enabled, erts_msacc_push_and_set_state,
    erts_msacc_set_state,
};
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
    erts_thr_instruction_barrier, erts_thr_progress_active, erts_thr_progress_finalize_wait,
    erts_thr_progress_prepare_wait, erts_thr_progress_register_managed_thread,
    erts_thr_progress_register_unmanaged_thread, erts_thr_progress_unmanaged_delay,
    erts_thr_progress_update,
};
pub use timer::{BifTimerYieldState, TimerCallback};
pub(crate) use timer::{PTMR_NONE, PTMR_TIMEDOUT};

use crate::Process;
use arinsal_term::{ErtsPsState, ErtsRunQueueHead, PsFlg, PxsFlg, Term, atoms};
use arinsal_thr_progress::ethread::{
    erts_tse_fetch, erts_tse_prepare_timed, erts_tse_return, erts_tse_wait,
};
pub use proc_list::{
    ErtsProcList, ErtsProcListEntry, ErtsProcListU, erts_proclist_create, erts_proclist_pid,
    erts_proclist_same,
};
pub(crate) use proc_ref::ProcPtr;
use proc_ref::raw::HeldMainLock;
pub(crate) use proc_ref::raw::ProcStatic;
pub use proc_ref::raw::{BtmLock, ErtsProcLockGuard, MainLock, MsgqLock, StatusLock, TraceLock};
pub use proc_ref::{CP, EmptyProcess, ProcRef};
use raw::schdlr_sspnd;
pub use sched_data_key::{
    ProcSchedData, SchedDataAddr, current_scheduler_type,
    erts_alloc_ensure_handle_delayed_dealloc_call, erts_alloc_notify_delayed_dealloc,
    erts_get_scheduler_data, erts_get_scheduler_id, erts_make_ref_in_array, erts_proc_sched_data,
    erts_proc_sched_data_addr, erts_proc_sched_data_ref, erts_sched_local_random,
    erts_unique_integer,
};
use sched_data_key::{
    erts_dirty_cpu_scheduler_ix, erts_dirty_cpu_schedulers, erts_dirty_io_scheduler_ix,
    erts_dirty_io_schedulers, erts_init_scheduler_data, erts_normal_schedulers, erts_scheduler_ix,
};
use ssi::{ERTS_SSI_FLG_SUSPENDED, ErtsSchedulerSleepInfo};
use std::fmt;
use std::sync::atomic::AtomicU32;
#[cfg(test)]
use std::sync::atomic::Ordering;

pub(crate) use timer::{BifTimerTree, PausedBifTimersPtr, TimerService};

pub(crate) mod ptab;
#[cfg(test)]
pub(crate) use ptab::proc_tab_insert;
pub use ptab::{
    Pid, RawProc, SpawnedProcess, UNDEFINED_PID, erts_internal_is_process_executing_dirty_1,
    erts_proc_lookup, erts_proc_lookup_raw, erts_schedule_spawned,
};
pub(crate) use ptab::{
    erts_debug_process_foreach, erts_init_process, erts_pix2proc_foreach, erts_proc,
    erts_proc_lookup_inc_refc, erts_proc_lookup_raw_inc_refc, erts_proc_ptab_initialized,
    erts_ptab_delete_element, proc_tab_index, proc_tab_lookup, proc_tab_lookup_raw,
    proc_tab_with_slot_range, proc_tab_with_slot_range_limit,
};
mod run_queue_ops;
pub(crate) use run_queue_ops::{
    ERTS_RUNQ_SUPERVISION_INTERVAL, ERTS_SCHED_BALANCE_UTIL, ERTS_SCHED_COMPACT_LOAD,
    erts_active_schedulers, erts_run_queues_len, erts_sched_set_wakeup_other_threshold,
    erts_sched_set_wakeup_other_type,
};
use run_queue_ops::{
    PROC_QUEUES, Stolen, creator_run_queue, evacuate_run_queue, first_process_queue, immigrate,
    normal_run_queue_counts, queue_index, resume_run_queue, run_queue_lengths,
    runq_check_wakeup_other, runq_supervisor, runq_word, sched_active, sched_waiting,
    schedule_bound_processes, set_wakeup_other_data, suspend_run_queue, try_change_runq_proc,
    try_steal_task,
};
mod wake_affinity;
pub(crate) use wake_affinity::{port_follow_caller, port_wake_run_queue};
mod run_state;
pub use run_state::{DirtyKind, ErtsTracerRefOwners, ErtsTracerRefs, Priority};
use run_state::{Enqueue, StateChange, in_dirty_state};
#[cfg(test)]
use run_state::{RUN_STATE_MASK, RunStateWord, check_enqueue};
pub(crate) use run_state::{in_dirty_state_word, need_dirty_sig_handling};
mod sys_task;
pub(crate) use sys_task::schedule_generic_sys_task_inner;
pub use sys_task::{
    FetchedSysTask, ProcSysTaskQs, SysTaskRefused, erts_schedule_cla_gc, schedule_generic_sys_task,
};
mod suspend;
use suspend::{
    ERTS_NO_DIRTY_CPU_SCHEDULERS, ErtsSchedSuspend, SchedulerSuspend, SchedulerTypeCounts,
    have_dirty_work, suspend_scheduler,
};
pub use suspend::{
    SchedulerSuspendResult, SuspendedProcess, erts_block_multi_scheduling,
    erts_resume_process_locked, erts_set_schedulers_online,
};
pub(crate) use suspend::{
    abort_sched_onln_chng_waitq, erts_is_multi_scheduling_blocked, erts_multi_scheduling_blockers,
    erts_schedulers_state, release_multi_scheduling_blocks, resume_process,
};
mod sched_data;
use sched_data::{ErtsGcInfo, build_dirty_scheduler_data, build_normal_scheduler_data};
pub use sched_data::{ErtsSchedulerData, erts_current_proc_ref, erts_sched_registers};
pub(crate) use sched_data::{erts_get_current_pid, erts_no_schedulers};
mod scheduler;
use scheduler::{
    DIRTY_COUNT, bump_timers, dirty_active, dirty_scheduler_loop, scheduler_time, worker_loop,
};
#[cfg(test)]
use scheduler::{SCHED_BUSY_WAIT_PARAMS, dirty_schedule_in};
pub use scheduler::{
    erts_aux_thread_poke, erts_break_requested, erts_schedule_c_abi, erts_set_break_requested,
    erts_wait_clear_active,
};
pub(crate) use scheduler::{erts_early_init_scheduling, erts_sched_set_busy_wait_threshold};
mod sched_init;
use sched_init::context_reds;
pub use sched_init::{Config, ERTS_DEFAULT_SCHED_STACK_SIZES, Scheduler};
pub(crate) use sched_init::{
    erts_sched_clamp_suggested_stack_sizes, erts_sched_set_suggested_stack_size,
    erts_sched_suggested_stack_sizes, erts_scheduler, erts_scheduler_if_started, thr_name,
};
mod poll_spin;
mod sched_accounting;
mod sched_duties;
pub(crate) use sched_accounting::{
    DirtySchedulerWallTime, erts_get_exact_reductions_with_diff, erts_get_total_context_switches,
    erts_get_total_reductions_with_diff,
};
use sched_accounting::{SchedWallTime, SchedulerWallTimeData};
pub use sched_accounting::{
    SchedulerStats, SchedulerWallTimeSnapshot, erts_get_exact_total_reductions,
    erts_get_total_reductions, erts_sched_stats, erts_sched_wall_time_change,
};
mod aux_work;
pub(crate) use aux_work::ssi_aux_work_flags::ERTS_SSI_AUX_WORK_TIER2;
use aux_work::{
    DebugWaitLaterOp, aux_thread, aux_work_timeout, enqueue_later_op,
    erts_aux_work_timeout_late_init, erts_create_timer_wheel, handle_aux_work,
    init_thr_debug_wait_completed, set_aux_work_flags_wakeup_tid, setup_thr_debug_wait_completed,
    ssi_aux_work_flags,
};
pub(crate) use aux_work::{
    ErtsMsAccReq, erts_more_yield_aux_work, erts_notify_canceled_timer,
    erts_sched_set_wake_cleanup_threshold, reply_msacc, send_msacc_reply, setup_aux_work_timer,
    with_current_alcu_blockscan,
};
pub use aux_work::{
    debug_wait_flags, erts_halt, erts_msacc_gather, erts_msacc_request,
    erts_schedule_thr_prgr_later_op,
};
mod cpu_bind;
pub use cpu_bind::{
    AtForkBinding, erts_sched_bind_atfork_child, erts_sched_bind_atfork_parent,
    erts_sched_bind_atfork_prepare,
};
use cpu_bind::{
    MAX_MAIN_THREADS, erts_sched_check_cpu_bind, erts_sched_check_cpu_bind_post_suspend,
    erts_sched_chk_cpu_bind_flag, erts_sched_init_check_cpu_bind, sched_cpu_bind_main_status,
};
pub(crate) use cpu_bind::{
    erts_sched_bind_atthrcreate_child, erts_sched_bind_atthrcreate_parent,
    erts_sched_bind_atthrcreate_prepare,
};
mod thr_progress_ops;
use thr_progress_ops::{current_main_holder, relock_current_main, unlock_current_main};
pub(crate) use thr_progress_ops::{
    erts_debug_later_op_foreach, erts_info_dump_blocked,
    erts_thr_progress_block_with_main_released, erts_with_thr_progress_blocked,
};
pub use thr_progress_ops::{
    erts_reset_seq_trace, erts_thr_progress_block_for, erts_trace_existing,
};

// Port of erts/emulator/beam/erl_process.c (erts_default_spo_flags), OTP-29.1.1.
pub(crate) const SPO_OFF_HEAP_MSGQ: u32 = 1 << 3;
pub(crate) const SPO_ON_HEAP_MSGQ: u32 = 1 << 4;
pub(crate) const SPO_ASYNC_DIST: u32 = 1 << 14;
pub(crate) static ERTS_DEFAULT_SPO_FLAGS: AtomicU32 = AtomicU32::new(SPO_ON_HEAP_MSGQ);

pub use arinsal_erts_process::SchedulerType;

/// Failure to find the receiving process for a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    NoProcess,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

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

    /// Whether the process is not exiting and has no signal waiting: the state word has none of
    /// `ERTS_PSFLG_EXITING | SIG_Q | MSG_SIG_IN_Q | NMSG_SIG_IN_Q`, read without a table lookup
    /// (`ERTS_PROC_HAS_INCOMING_SIGNALS(c_p)`).
    pub fn is_quiet(&self) -> bool {
        !self
            .proc_state()
            .read_acqb()
            .intersects(psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q)
    }
}

// erl_alloc.c erts_alloc_init: fix_type_sizes[PROC] = sizeof(Process).
const _: () = assert!(Process::ALLOCATION_SIZE == arinsal_alloc::typed::PROC_SIZE);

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
    pub(crate) fn id(&self) -> arinsal_term::Term {
        proc_ref::raw::common_id(self)
    }

    /// The tagged process identifier in `p->common.id`.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.id), OTP-29.1.1.
    #[inline(always)]
    pub fn pid(&self) -> Pid {
        Pid::from_internal(self.id())
    }

    /// `erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)`: the fields MAIN protects are plain members
    /// of the process, reached mutably through [`CP::new`] given the guard.
    // Port of erts/emulator/beam/erl_process_lock.h (erts_proc_lock(p, ERTS_PROC_LOCK_MAIN)),
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn lock_main(&self) -> MainLock<'_> {
        MainLock::lock(self.native_abi())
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

pub use thr_progress::debug_print_state as thread_progress_debug_print_state;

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

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod in_signal_tests {
    use super::*;

    #[test]
    fn exiting_receiver_cleans_up_single_message_and_message_run() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let spawned = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let pid = spawned.pid();
        drop(spawned);
        let receiver = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        receiver.proc_state().read_bor_nob(psflg::EXITING);

        let binary = arinsal_term::RefcBinary::new_uninit(128);
        let witness = binary.share();
        let from = Term::atom(arinsal_term::atoms::SYSTEM);
        let message = || {
            let mut heap = arinsal_term::message::MessageHeapBlock::with_words(8);
            let term = arinsal_term::TermBuilder::new(&mut heap).refc_bits(&binary, 0, 1024);
            (crate::process::Message::from_heap_block(heap), term)
        };
        let single = message();
        let run = vec![message(), message()];
        drop(binary);
        similar_asserts::assert_eq!(witness.ref_count(), Some(4));

        crate::erts_queue_message(&receiver, 0, single.0, single.1, from, None);
        similar_asserts::assert_eq!(witness.ref_count(), Some(3));
        let mut messages = ErtsSignalInQueue::new_unbound();
        messages.init();
        let num_msgs = run.len();
        for (mut message, term) in run {
            // A run is queued with TERM, FROM and TOKEN set (erts_queue_proc_messages).
            let words = message.message_words_mut();
            words.term = term;
            words.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
            message.set_from(from);
            messages.push_back_node(message);
        }
        receiver.queue_messages(from, messages.take_run(num_msgs), None, 0, None);
        similar_asserts::assert_eq!(witness.ref_count(), Some(1));
        assert!(receiver.sig_inq(&mut receiver.lock_msgq()).is_empty());
    }

    #[test]
    fn non_message_signal_sets_sig_in_q() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let spawned = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let pid = spawned.pid();
        drop(spawned);
        let input = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let state = input.proc_state();
        // A sender that cannot take MAIN leaves the message in the outer queue.
        let main = input.lock_main();
        crate::erts_queue_message(
            &input,
            0,
            erts_alloc_message(0),
            Term::NIL,
            Term::atom(arinsal_term::atoms::SYSTEM),
            None,
        );
        drop(main);
        assert_eq!(state.read_mb() & psflg::SIG_IN_Q, psflg::MSG_SIG_IN_Q);
        input.push(
            state,
            Event {
                payload: Signal::Flush,
            }
            .into_node(),
        );
        assert_eq!(state.read_mb() & psflg::SIG_IN_Q, psflg::SIG_IN_Q);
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
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let slot = table
            .erts_ptab_pix2intptr(crate::erl_process::proc_tab_index(pid))
            .load(Ordering::Acquire);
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
    fn busy_wait_thresholds_match_erts_spin_counts() {
        let params = |kind: SchedulerType| {
            let params = &SCHED_BUSY_WAIT_PARAMS[kind as usize];
            (
                params.tse.load(Ordering::Relaxed),
                params.aux_work.load(Ordering::Relaxed),
            )
        };
        // erts_early_init_scheduling: medium for normal, short for dirty schedulers.
        erts_early_init_scheduling(1);
        assert_eq!(params(SchedulerType::Normal), (10_000, 10_000));
        assert_eq!(params(SchedulerType::DirtyCpu), (10_000, 0));
        assert_eq!(params(SchedulerType::DirtyIo), (10_000, 0));

        for (threshold, expected) in [
            ("none", (0, 0)),
            ("very_short", (5_000, 0)),
            ("short", (10_000, 0)),
            ("medium", (10_000, 10_000)),
            ("long", (20_000, 20_000)),
            ("very_long", (40_000, 40_000)),
        ] {
            assert_eq!(
                erts_sched_set_busy_wait_threshold(SchedulerType::DirtyCpu, threshold),
                0
            );
            assert_eq!(params(SchedulerType::DirtyCpu), expected);
        }
        assert_eq!(
            erts_sched_set_busy_wait_threshold(SchedulerType::DirtyCpu, "bogus"),
            libc::EINVAL
        );
        assert_eq!(params(SchedulerType::DirtyCpu), (40_000, 40_000));
    }

    #[test]
    fn executing_dirty_requires_live_running_process() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let child = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let pid = child.pid();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let state = process.proc_state();
        // The test thread is not a managed thread: as any such caller of
        // erts_proc_lookup_raw, it delays thread progress around the lookups.
        let _delay = crate::erts_thr_progress_unmanaged_delay();

        state.read_bor_nob(psflg::DIRTY_CPU_PROC);
        assert!(!erts_internal_is_process_executing_dirty_1(pid));

        state.read_bor_nob(psflg::DIRTY_RUNNING);
        assert!(erts_internal_is_process_executing_dirty_1(pid));

        state.read_band_nob(!psflg::DIRTY_RUNNING);
        state.read_bor_nob(psflg::DIRTY_RUNNING_SYS);
        assert!(erts_internal_is_process_executing_dirty_1(pid));

        state.read_bor_nob(psflg::EXITING);
        assert!(!erts_internal_is_process_executing_dirty_1(pid));
    }

    #[test]
    fn ptab_counted_lookup_releases_unmanaged_delay() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let child = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let pid = child.pid();
        let process = erts_proc_lookup_inc_refc(pid).unwrap();
        #[cfg(debug_assertions)]
        assert!(!thr_progress::erts_thr_progress_lc_is_delaying());

        process.proc_state().read_bor_relb(psflg::EXITING);
        assert!(erts_proc_lookup_inc_refc(pid).is_none());
        assert!(erts_proc_lookup_raw_inc_refc(pid).is_some());
        #[cfg(debug_assertions)]
        assert!(!thr_progress::erts_thr_progress_lc_is_delaying());
    }

    /// Every entry, a proxy too, counts in `rq->len` and `prio_info[prio].len` from
    /// enqueue_process to dequeue_process (erl_process.c:3951-4030).
    #[test]
    fn run_queue_lengths_count_every_entry() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let child = scheduler.spawn_unscheduled_handle(Priority::Low).unwrap();
        let pid = child.pid();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let rq = runq(0);
        let low = Priority::Low.index();
        let high = Priority::High.index();
        let mut state = psflg::initial(low as u32) | psflg::ACTIVE;
        similar_asserts::assert_eq!(check_enqueue(&mut state), Enqueue::Real);
        state = (state & !psflg::ACT_PRIO_MASK) | psflg::act_prio_bits(high as u32);
        similar_asserts::assert_eq!(check_enqueue(&mut state), Enqueue::Proxy);
        process.run_state().0.set_nob(state);
        let process = process.ptr();
        rq.enqueue_process(low, process);
        rq.enqueue_process(high, run_queue::make_proxy_proc(None, process, high));
        similar_asserts::assert_eq!(rq.total_len(), 2);
        similar_asserts::assert_eq!(rq.len(low), 1);
        similar_asserts::assert_eq!(rq.len(high), 1);
        let first = rq.lock().pick_next_process(&mut state).unwrap();
        assert!(state.intersects(psflg::PROXY));
        similar_asserts::assert_eq!(psflg::prq_prio(state) as usize, high);
        run_queue::free_proxy_proc(first);
        similar_asserts::assert_eq!(rq.len(high), 0);
        similar_asserts::assert_eq!(rq.qmask(), 1 << low);
        similar_asserts::assert_eq!(rq.total_len(), 1);
        let last = rq.lock().pick_next_process(&mut state).unwrap();
        assert!(last == process);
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
            let spawned = crate::erl_process::proc_tab_insert(
                priority,
                runq_word(source, bound),
                arinsal_term::StcFlags::EMPTY,
            )
            .unwrap();
            let process = spawned.process;
            let prio = priority.index();
            let mut state = psflg::initial(prio as u32) | psflg::ACTIVE;
            similar_asserts::assert_eq!(check_enqueue(&mut state), Enqueue::Real);
            process.run_state().0.set_nob(state);
            source.enqueue_process(prio, process);
            let _ = spawned.unlock();

            path.flags |= balance::flg_immigrate(prio);
            path.prio[prio].runq = Some(std::ptr::NonNull::from(source));
            path.prio[prio].limit_here = 1;
            path.prio[prio].limit_other = 0;
        }

        let mut rq = run_queue::RqHold::new(destination);
        rq.lock();
        immigrate(&mut rq, &path);

        for priority in [Priority::Normal, Priority::Low] {
            let mut state = PsFlg::EMPTY;
            let process = rq.locked().pick_next_process(&mut state).unwrap();
            similar_asserts::assert_eq!(psflg::prq_prio(state) as usize, priority.index());
            similar_asserts::assert_eq!(process.get_runq_proc(), (destination.as_ptr(), false));
        }
        similar_asserts::assert_eq!(source.len(Priority::Low.index()), 1);
        similar_asserts::assert_eq!(source.total_len(), 1);
        similar_asserts::assert_eq!(destination.total_len(), 0);

        // The second pass has an eligible source queue with only a bound process.
        immigrate(&mut rq, &path);
        let mut state = PsFlg::EMPTY;
        assert!(rq.locked().pick_next_process(&mut state).is_none());
    }

    #[test]
    fn spawn_publishes_the_parent_run_queue_before_other_senders_can_wake_the_child() {
        let scheduler = crate::boot::test_scheduler_unstarted(2);
        let parent = scheduler
            .spawn_unscheduled_on_handle(2, Priority::Normal)
            .unwrap();
        let parent_process =
            crate::erl_process::erts_proc_lookup_raw_inc_refc(parent.pid()).unwrap();
        let child = scheduler
            .spawn_unscheduled_child_init(
                &parent_process,
                crate::Process::erl_create_process_fields,
                |_, _| {},
                Priority::Normal,
                None,
                arinsal_term::StcFlags::EMPTY,
                false,
            )
            .unwrap();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(child.pid()).unwrap();
        similar_asserts::assert_eq!(process.get_runq_proc(), (runq(1).as_ptr(), false));

        assert!(scheduler.wake(child.pid()));
        scheduler.schedule_spawned(child);
        similar_asserts::assert_eq!(runq(0).total_len(), 0);
        similar_asserts::assert_eq!(runq(1).total_len(), 1);
        similar_asserts::assert_eq!(process.get_runq_proc(), (runq(1).as_ptr(), false));
        drop(parent);
    }

    /// `erl_create_process` puts the priority and ERTS_PSFLG_OFF_HEAP_MSGQ into the `state`
    /// `alloc_process` receives, so an off-heap child keeps its priority.
    #[test]
    fn an_off_heap_child_keeps_its_priority() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let child = scheduler
            .spawn_unscheduled_init(
                |block| {
                    crate::proc_create::raw::initialize_spawned(
                        block,
                        0,
                        arinsal_term::spawned_heap_words(arinsal_term::s_reserved(), 233),
                        233,
                        46_422,
                        true,
                    );
                },
                |_, _| {},
                Priority::High,
                None,
                true,
            )
            .unwrap();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(child.pid()).unwrap();
        let state = process.proc_state().read_nob();
        similar_asserts::assert_eq!(psflg::usr_prio(state) as usize, Priority::High.index());
        assert!(state.intersects(psflg::OFF_HEAP_MSGQ));
        similar_asserts::assert_eq!(
            process.heap.abi.sig_qs.flags,
            arinsal_term::ErtsSignalPrivQueues::FS_OFF_HEAP_MSGQ
        );
        scheduler.schedule_spawned(child);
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
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(child.pid()).unwrap();
        let normal = queue_index(Priority::Normal.index());
        assert!(process.fin_dirty_enq_s_change(false, normal, DirtyKind::Cpu));
        // The child is not linked into any run queue, so this reservation belongs to
        // the rejected enqueue and fin_dirty_enq_s_change must release it.
        let previous = process.proc_state().read_bor_nob(psflg::IN_RUNQ);
        assert!(!previous.intersects(psflg::IN_RUNQ));
        assert!(!process.fin_dirty_enq_s_change(true, normal, DirtyKind::Cpu));
        assert!(!process.proc_state().read_nob().intersects(psflg::IN_RUNQ));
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
            | psflg::act_prio_bits(Priority::High.index() as u32)
            | psflg::usr_prio_bits(Priority::Normal.index() as u32);
        let state = ErtsPsState::new(initial);
        let (word, entry, queue) =
            RunStateWord(&state).schedule_out_process(initial, psflg::RUNNING);
        assert_eq!(queue, Some(DirtyKind::Cpu));
        assert_eq!(entry, Enqueue::Proxy);
        assert!(!word.intersects(psflg::RUNNING));
        assert_eq!(word & psflg::DIRTY_CPU_PROC, psflg::DIRTY_CPU_PROC);
        assert!(!word.intersects(psflg::IN_RUNQ));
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
        let state = ErtsPsState::new(initial);
        let (normal, entry, queue) =
            RunStateWord(&state).schedule_out_process(initial, DIRTY_RUNNING);
        assert_eq!((entry, queue), (Enqueue::Real, None));
        assert_eq!(normal & psflg::DIRTY_WORK, DIRTY_ACTIVE_SYS | DIRTY_IO_PROC);

        let initial = native | DIRTY_ACTIVE_SYS;
        assert!(!dirty_schedule_in(DirtyKind::Io, initial));
        assert!(dirty_schedule_in(DirtyKind::Cpu, initial));
        let state = ErtsPsState::new(initial);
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
        let at = |word: &mut PsFlg, prio: usize| {
            *word = (*word & !psflg::ACT_PRIO_MASK) | psflg::act_prio_bits(prio as u32);
            check_enqueue(word)
        };
        let mut word = psflg::initial(low as u32) | psflg::ACTIVE;
        assert_eq!(at(&mut word, low), Enqueue::Real);
        assert_eq!(word & psflg::IN_PRQ_MASK, psflg::IN_PRQ_LOW);
        assert_eq!(psflg::prq_prio(word), low as u32);
        assert_eq!(at(&mut word, low), Enqueue::Not);
        assert_eq!(at(&mut word, normal), Enqueue::Proxy);
        assert_eq!(
            word & psflg::IN_PRQ_MASK,
            psflg::IN_PRQ_LOW | psflg::IN_PRQ_NORMAL
        );
        // The real entry keeps its own priority.
        assert_eq!(psflg::prq_prio(word), low as u32);
        assert_eq!(at(&mut word, normal), Enqueue::Not);
        assert_eq!(at(&mut word, low), Enqueue::Not);
        let state = ErtsPsState::new(word);
        assert!(
            RunStateWord(&state)
                .claim(word, !psflg::IN_PRQ_NORMAL, None)
                .0
        );
        let word = state.read_nob();
        assert_eq!(word & psflg::IN_PRQ_MASK, psflg::IN_PRQ_LOW);
        assert!(word.intersects(psflg::IN_RUNQ));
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
        let target = crate::erl_process::erts_proc_lookup_raw_inc_refc(to).unwrap();
        // Active and not executing, with no entry a worker could take.
        target.proc_state().read_bor_relb(psflg::ACTIVE);
        // A queued receiver is not executing. Collection fetches the outer queue
        // before scanning, so the on-heap term is a root by then.
        assert_eq!(
            {
                let _delay = crate::erts_thr_progress_unmanaged_delay();
                proc_tab_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ()))
            },
            Some(Some(())),
        );
        target.proc_state().read_band_relb(!RUN_STATE_MASK);
        assert_eq!(
            {
                let _delay = crate::erts_thr_progress_unmanaged_delay();
                proc_tab_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ()))
            },
            Some(Some(())),
        );
        // ERTS_PSFLGS_VOLATILE_HEAP: an exiting receiver's heap is not used.
        target.proc_state().read_bor_relb(psflg::EXITING);
        assert!({
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            crate::erl_process::proc_tab_lookup(to, |_| ()).is_none()
        });
        assert!({
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            proc_tab_lookup_raw(to, |_| ()).is_some()
        });
        target.proc_state().read_band_relb(!psflg::EXITING);
        // A scheduler running the receiver holds its main lock: the trylock fails.
        let held = target.try_lock_main().expect("main lock free");
        let lookup = || {
            process_lock::erts_pid2proc_opt(None, 0, to, ERTS_PROC_LOCK_MAIN, ERTS_P2P_FLG_TRY_LOCK)
        };
        assert!(lookup() == Some(process_lock::ERTS_PROC_LOCK_BUSY));
        drop(held);
        assert!(lookup() == Some(target.ptr()));
        target.erts_proc_unlock(ERTS_PROC_LOCK_MAIN);
        let _held = target.lock_main();
        assert_eq!(
            {
                let _delay = crate::erts_thr_progress_unmanaged_delay();
                proc_tab_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ()))
            },
            Some(None),
        );
        erts_proc().erts_ptab_delete_element(to.id);
        assert!(lookup().is_none());
        assert_eq!(
            {
                let _delay = crate::erts_thr_progress_unmanaged_delay();
                proc_tab_lookup_raw(to, |rp| erts_proc_trylock_main(rp, |_, _| ()))
            },
            None,
        );
    }
}

#[cfg(test)]
mod proxy_requeue_tests {
    use super::*;

    /// `active_sys_enqueue` reads the state word before it takes the status lock. The process may
    /// fetch its last task in between and clear `ERTS_PSFLG_SYS_TASKS`; the task linked after
    /// that has to set it again, or nobody ever fetches the task and its requester waits forever.
    #[test]
    fn a_task_linked_after_the_last_one_was_fetched_is_announced() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let pid = scheduler.spawn().unwrap();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let word = || process.proc_state().read_mb();
        let fail_state = psflg::EXITING | psflg::FREE;
        let task = || crate::signals::flush_trace_messages_task();
        process
            .schedule_process_sys_task(Priority::Normal, task(), fail_state)
            .ok()
            .unwrap();
        // The requester's read of the state word.
        let state = word();
        assert!(state.intersects(psflg::SYS_TASKS));
        // The process fetches the last task.
        let (fetched, qmask) = process.fetch_sys_task(state, 0);
        assert!(fetched.is_some());
        assert_eq!(qmask, 0);
        assert!(!word().intersects(psflg::SYS_TASKS));
        // The requester gets the status lock and links its task.
        process.active_sys_enqueue(
            Some((Priority::Normal, task())),
            psflg::SYS_TASKS,
            state,
            fail_state,
        );
        assert!(word().intersects(psflg::SYS_TASKS));
        assert!(process.fetch_sys_task(word(), 0).0.is_some());
    }

    /// The priority fields of the state word follow erts: `erl_create_process` sets user and
    /// actual priority, `active_sys_enqueue` elevates ACT_PRIO with `ERTS_PSFLG_SYS_TASKS`,
    /// `erts_set_process_priority` keeps the elevation, and `fetch_sys_task` drops it again.
    /// No priority change touches the run state bits.
    #[test]
    fn state_word_priority_transitions_follow_erts() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let pid = scheduler.spawn().unwrap();
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let word = || process.proc_state().read_mb();
        let normal = Priority::Normal.index() as u32;
        assert_eq!(psflg::usr_prio(word()), normal);
        assert_eq!(psflg::act_prio(word()), normal);
        assert!(!word().intersects(psflg::SYS_TASKS));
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
        assert!(word().intersects(psflg::SYS_TASKS));
        assert!(word().intersects(psflg::ACTIVE_SYS));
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
        assert!(word().intersects(psflg::SYS_TASKS));
        assert_eq!(psflg::act_prio(word()), 3);
        let (task, qmask) = process.fetch_sys_task(word(), 0);
        assert_eq!(task.map(|(prio, _)| prio), Some(Priority::Low));
        assert_eq!(qmask, 0);
        assert!(!word().intersects(psflg::SYS_TASKS));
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
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        let base = std::ptr::from_ref::<Process>(&process).addr();
        let mut main = process.lock_main();
        let task = CP::new(&process, &mut main).as_ptr().addr();
        assert_eq!(task, base);
        let state = std::ptr::from_ref::<ErtsPsState>(process.proc_state()).addr();
        assert_eq!(state - base, process_state_offset());
    }

    /// `ERTS_PSFLG_EXITING`, `SUSPENDED` and `OFF_HEAP_MSGQ` are bits of the one state word at
    /// their erts positions, readable through every accessor.
    #[test]
    fn exiting_suspended_off_heap_are_state_word_bits() {
        assert_eq!(psflg::EXITING.bits(), 1 << 11);
        assert_eq!(psflg::SUSPENDED.bits(), 1 << 16);
        assert_eq!(psflg::GC.bits(), 1 << 17);
        assert_eq!(psflg::SYS_TASKS.bits(), 1 << 18);
        assert_eq!(psflg::ACTIVE_SYS.bits(), 1 << 20);
        assert_eq!(psflg::OFF_HEAP_MSGQ.bits(), 1 << 24);
        assert_eq!(psflg::USR_PRIO_MASK.bits(), 0b1100);
        assert_eq!(psflg::ACT_PRIO_MASK.bits(), 0b0011);
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let pid = scheduler.spawn().unwrap();
        // The test thread is not a managed thread: as any such caller of
        // erts_proc_lookup_raw, it delays thread progress around the lookup.
        let state = || {
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            proc_tab_lookup_raw(pid, |rp| rp.proc_state().read_acqb()).unwrap()
        };
        assert!(!state().intersects(psflg::EXITING | psflg::SIG_Q | psflg::SIG_IN_Q));
        {
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            proc_tab_lookup_raw(pid, |rp| rp.proc_state().read_bor_mb(psflg::EXITING)).unwrap();
        }
        assert!(state().intersects(psflg::EXITING));
        let process = crate::erl_process::erts_proc_lookup_raw_inc_refc(pid).unwrap();
        assert_eq!(
            process.proc_state().read_nob() & psflg::OFF_HEAP_MSGQ,
            PsFlg::EMPTY
        );
        process.proc_state().read_bor_mb(psflg::OFF_HEAP_MSGQ);
        assert!(
            process
                .proc_state()
                .read_nob()
                .intersects(psflg::OFF_HEAP_MSGQ)
        );
    }

    #[test]
    fn link_lookup_filters_exiting_process_before_slot_removal() {
        let scheduler = crate::boot::test_scheduler_unstarted(1);
        let spawned = scheduler
            .spawn_unscheduled_handle(Priority::Normal)
            .unwrap();
        let pid = spawned.pid();
        assert!({
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            crate::erl_process::proc_tab_lookup(pid, |_| ()).is_some()
        });
        {
            // Unmanaged caller of erts_proc_lookup_raw.
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            proc_tab_lookup_raw(pid, |rp| rp.proc_state().read_bor_relb(psflg::EXITING)).unwrap();
        }
        assert!({
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            proc_tab_lookup_raw(pid, |_| ()).is_some()
        });
        assert!({
            let _delay = crate::erts_thr_progress_unmanaged_delay();
            crate::erl_process::proc_tab_lookup(pid, |_| ()).is_none()
        });
    }
}

#[cfg(test)]
mod rq_double_enqueue_tests {
    use super::*;

    #[test]
    fn active_free_process_can_resume_its_exit_continuation() {
        let state = ErtsPsState::new(psflg::EXITING | psflg::FREE | psflg::ACTIVE | psflg::RUNNING);
        let run_state = RunStateWord(&state);
        let (queued, enqueue, dirty) =
            run_state.schedule_out_process(state.read_nob(), psflg::RUNNING);
        assert_eq!(dirty, None);
        similar_asserts::assert_eq!(enqueue, Enqueue::Real);
        // `is_active` and not `is_running` (erl_process.c erts_schedule).
        assert!(queued.intersects(psflg::ACTIVE));
        assert!(!queued.intersects(psflg::RUNNING | psflg::RUNNING_SYS));

        let band_mask = !(psflg::IN_RUNQ | psflg::in_prq(psflg::prq_prio(queued)));
        let (runs, running) = run_state.claim(queued, band_mask, None);
        assert!(runs);
        assert!(running.intersects(psflg::RUNNING));
        similar_asserts::assert_eq!(
            running & (psflg::FREE | psflg::EXITING),
            psflg::FREE | psflg::EXITING
        );
    }
}
