//! Port task scheduling: per-port task queues, the busy queue, busy port message queue
//! accounting and the port run queue.
//!
//! Port of erts/emulator/beam/erl_port_task.c and erl_port_task.h, OTP-29.1.1. Process to
//! port signals that cannot run immediately on the caller's thread are queued as tasks of
//! the port; the port is put on its run queue and a normal scheduler runs its tasks with
//! the port lock held (the scheduler executes port entries between processes).

use arinsal_thr_progress::erts_thr_progress_unmanaged_delay;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use crate::drv::ports::{PortExecution, PortRunQueue};

use crate::drv::{CALLBACK_VREDS, CONTEXT_REDS, Port, REDS_EXECUTE};
use crate::erl_process::sched_data_key::erts_proc_sched_data_addr;
use crate::port::drv_sig::ProcSigData;

mod input;
#[allow(unsafe_code)]
pub(crate) mod raw;
pub use raw::ErtsPortTaskHandle;
pub(crate) use raw::erts_port_task_pre_alloc_init_thread;
use raw::intrusive::{BusyCallerTablePtr, TaskQueue};
use raw::{
    ErtsPortTaskType, ErtsPortTaskTypeData, HandleListPtr, TaskPtr, port_task_alloc,
    port_task_alloc_p2p_sig_data, port_task_build_outputv, port_task_free,
    reset_executed_io_task_handle, reset_handle, schedule_port_task_free, set_handle,
    set_tmp_handle,
};
pub(crate) use raw::{OutputBuf, OutputvBuf, ScheduledOutput, ScheduledOutputv, SmallWriteVec};

// Port of erts/emulator/beam/erl_port_task.h:77-82 (ERTS_PT_FLG_*), OTP-29.1.1.
/// The task waits while the port is busy (`ERTS_PT_FLG_WAIT_BUSY`).
pub const PT_FLG_WAIT_BUSY: u32 = 1 << 0;
/// Signal order dependency on earlier tasks of the same caller (`ERTS_PT_FLG_SIG_DEP`).
pub const PT_FLG_SIG_DEP: u32 = 1 << 1;
/// Aborted when the port becomes busy (`ERTS_PT_FLG_NOSUSPEND`).
pub const PT_FLG_NOSUSPEND: u32 = 1 << 2;
/// Asynchronous nosuspend output (`ERTS_PT_FLG_ASYNC_NOSUSPEND`).
pub const PT_FLG_ASYNC_NOSUSPEND: u32 = 1 << 5;

// Port of erts/emulator/beam/erl_port_task.h:97-123 (ERTS_PTS_FLG_*), OTP-29.1.1.
/// The port is in a run queue.
pub const PTS_FLG_IN_RUNQ: u32 = 1 << 0;
/// A scheduler executes the port's tasks.
pub const PTS_FLG_EXEC: u32 = 1 << 1;
/// The in queue is not empty.
pub const PTS_FLG_HAVE_TASKS: u32 = 1 << 2;
/// The port is gone; no more tasks are accepted.
pub const PTS_FLG_EXIT: u32 = 1 << 3;
/// `set_busy_port(port, 1)`.
pub const PTS_FLG_BUSY_PORT: u32 = 1 << 4;
/// The busy port message queue is above its high limit.
pub const PTS_FLG_BUSY_PORT_Q: u32 = 1 << 5;
/// The busy port message queue may have dropped below its low limit.
pub const PTS_FLG_CHK_UNSET_BUSY_PORT_Q: u32 = 1 << 6;
/// The busy queue is not empty.
pub const PTS_FLG_HAVE_BUSY_TASKS: u32 = 1 << 7;
/// Nosuspend tasks are scheduled.
pub const PTS_FLG_HAVE_NS_TASKS: u32 = 1 << 8;
/// `{parallelism, true}`.
pub const PTS_FLG_PARALLELISM: u32 = 1 << 9;
/// Operations must be scheduled.
pub const PTS_FLG_FORCE_SCHED: u32 = 1 << 10;
/// The port is exiting.
pub const PTS_FLG_EXITING: u32 = 1 << 11;
/// A process runs a driver callback immediately. Kept in [`PortSched::exec_imm`], not in the
/// flag word: [`Port::sched_flags`] adds it to the flags it reads.
pub const PTS_FLG_EXEC_IMM: u32 = 1 << 12;
/// The port's input slot was filled ([`raw::InputSlot`]); set together with `IN_RUNQ`. Beyond
/// erts, where the event is a task and `HAVE_TASKS` is set.
pub const PTS_FLG_HAVE_INPUT: u32 = 1 << 13;
/// `ERTS_PTS_FLGS_BUSY`.
pub const PTS_FLGS_BUSY: u32 = PTS_FLG_BUSY_PORT | PTS_FLG_BUSY_PORT_Q;
/// `ERTS_PTS_FLGS_FORCE_SCHEDULE_OP`: an operation cannot run immediately.
pub const PTS_FLGS_FORCE_SCHEDULE_OP: u32 = PTS_FLG_EXIT
    | PTS_FLG_HAVE_BUSY_TASKS
    | PTS_FLG_HAVE_TASKS
    | PTS_FLG_HAVE_INPUT
    | PTS_FLG_EXEC
    | PTS_FLG_EXEC_IMM
    | PTS_FLG_FORCE_SCHED
    | PTS_FLG_EXITING;

// erl_port_task.c:122-124 (ERTS_PT_STATE_*).
const STATE_SCHEDULED: u32 = 0;
const STATE_ABORTED: u32 = 1;
const STATE_EXECUTING: u32 = 2;

/// `ERTS_INVALID_PID`: the caller of a port to port signal.
pub const INVALID_CALLER: u64 = u64::MAX;

/// How a process to port signal callback is invoked (`ERTS_PROC2PORT_SIG_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigOp {
    /// Execute the operation; the port lock is held.
    Exec,
    /// The signal was aborted.
    Abort,
    /// A nosuspend signal was aborted because the port became busy.
    AbortNosuspend,
    /// The port closed before the signal executed.
    AbortClosed,
}

/// `ErtsProc2PortSigCallback`: runs the operation or its abort; returns reductions.
pub(crate) type SigCallback = fn(Option<Port>, u32, SigOp, &ProcSigData) -> i32;

/// I/O tasks scheduled and not yet executed or aborted (`erts_port_task_outstanding_io_tasks`).
static OUTSTANDING_IO_TASKS: AtomicUsize = AtomicUsize::new(0);

/// `erts_port_task_outstanding_io_tasks` itself: the scheduler loop reads it inline in
/// prepare_for_sys_schedule (erts_port_task_have_outstanding_io_tasks).
// Port of erts/emulator/beam/erl_port_task.h (erts_port_task_have_outstanding_io_tasks),
// OTP-29.1.1.
#[inline]
pub fn erts_port_task_outstanding_io_tasks() -> &'static AtomicUsize {
    &OUTSTANDING_IO_TASKS
}

// Port of erts/emulator/beam/erl_port_task.h (erts_port_task_inc_outstanding_io_tasks),
// OTP-29.1.1.
pub(crate) fn erts_port_task_inc_outstanding_io_tasks() {
    OUTSTANDING_IO_TASKS.fetch_add(1, Ordering::AcqRel);
}

// Port of erts/emulator/beam/erl_port_task.h (erts_port_task_dec_outstanding_io_tasks),
// OTP-29.1.1.
pub(crate) fn erts_port_task_dec_outstanding_io_tasks() {
    OUTSTANDING_IO_TASKS.fetch_sub(1, Ordering::AcqRel);
}

/// Set up the port task and busy caller table pools before any scheduler, poll or aux thread
/// starts.
// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_init), OTP-29.1.1.
pub(crate) fn erts_port_task_init(no_schedulers: usize) {
    raw::init_port_task_alloc(no_schedulers + crate::drv::check_io::erts_no_poll_threads() + 1);
    raw::init_busy_caller_table_alloc(no_schedulers);
    arinsal_term::monitor_link::init_port_monitor_pool(no_schedulers);
}

/// `erts_port_task_tmp_handle_detach`: the caller still delays thread progress since it
/// scheduled the task with `pthp` as a temporary handle.
// Port of erts/emulator/beam/erl_port_task.c:1299 (erts_port_task_tmp_handle_detach),
// OTP-29.1.1.
pub fn erts_port_task_tmp_handle_detach(pthp: &ErtsPortTaskHandle) {
    pthp.reset();
}

/// Port of erts/emulator/beam/erl_port_task.c:1310 (erts_port_task_abort): `true` (erts 0)
/// when the task was still scheduled and is now aborted. `pp` is needed for a process to port
/// signal only.
pub fn erts_port_task_abort(pp: Option<Port>, pthp: &ErtsPortTaskHandle) -> bool {
    let _dhndl = erts_thr_progress_unmanaged_delay();
    if let Some(port) = pthp.input_port() {
        return port.abort_input(pthp);
    }
    let Some(ptp) = pthp.handle2task() else {
        return false;
    };
    if !ptp.claim(STATE_ABORTED) {
        // Already aborted, executing, or executed.
        return false;
    }
    pthp.reset();
    match ptp.ty() {
        ErtsPortTaskType::ProcSig => {
            let abort_type = if ptp.flags() & (PT_FLG_NOSUSPEND | PT_FLG_ASYNC_NOSUSPEND) != 0 {
                SigOp::AbortNosuspend
            } else {
                SigOp::Abort
            };
            let pp = pp.expect("a signal task is aborted with its port");
            pp.abort_signal_task(ptp, abort_type, pp.bpq_enabled());
        }
        ErtsPortTaskType::Input | ErtsPortTaskType::Output => {
            if crate::drv::check_io::erts_sched_poll_enabled() && ptp.is_scheduler_event() {
                erts_port_task_dec_outstanding_io_tasks();
            }
        }
        ErtsPortTaskType::Timeout | ErtsPortTaskType::DistCmd => {}
    }
    true
}

/// Why an immediate driver call was refused (`ErtsTryImmDrvCallResult`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImmFail {
    /// Another thread holds the port lock.
    BusyLock,
    /// The port is closing or gone.
    InvalidPort,
    /// The scheduling flags (returned) forbid an immediate call.
    InvalidSchedFlags(u32),
}

/// An immediate driver call in progress (`try_imm_drv_call` .. `finalize_imm_drv_call`), the
/// `ErtsTryImmDrvCallState` of io.c. [`ImmCall::finalize`] ends it; dropping it unfinalized
/// (only on a call without `c_p`) runs the port half of `finalize_imm_drv_call`.
#[must_use = "finalize_imm_drv_call ends the call"]
pub struct ImmCall<'a> {
    port: Port,
    _guard: crate::drv::ports::raw::PortLockGuard<'a>,
    where_: &'static str,
    /// `sp->reds_left_in`.
    reds_left_in: i32,
    /// `sp->c_p != NULL`: `esdp->current_port` is this port, and the caller's MAIN is released
    /// until the call ends.
    with_c_p: bool,
    finalized: bool,
    /// Scheduling flags read when the call started.
    pub sched_flags: u32,
}

impl Drop for ImmCall<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        if !self.finalized {
            debug_assert!(
                !self.with_c_p,
                "an immediate call with c_p ends in finalize"
            );
            self.finalize_port();
        }
    }
}

impl ImmCall<'_> {
    /// The port half of `finalize_imm_drv_call`, under the port lock: `prt->reds` plus the
    /// driver callback epilogue, EXEC_IMM cleared under the port sched lock when
    /// `runnable_ports` is profiled, then port trace out and profile inactive.
    // Port of erts/emulator/beam/io.c:1022-1055 (finalize_imm_drv_call), OTP-29.1.1.
    #[inline(always)]
    fn finalize_port(&mut self) -> i32 {
        self.finalized = true;
        let prt = self.port;
        let reds = prt.locked_reds(prt.lock().is_locked(), |reds| *reds);
        let reds = reds + prt.driver_callback_epilogue();
        let prof_runnable_ports = crate::natives::misc::profile_ports_enabled();
        let sched = prof_runnable_ports.then(|| prt.sched_queues());
        debug_assert!(prt.f_exec_imm().load(Ordering::Relaxed));
        prt.f_exec_imm().store(false, Ordering::Relaxed);
        crate::port::io::trace_sched_port(&prt, false, Some(self.where_));
        if prof_runnable_ports && prt.sched_flags_acq() & (PTS_FLG_IN_RUNQ | PTS_FLG_EXEC) == 0 {
            crate::port::io::profile_runnable_port(&prt, false);
        }
        if let Some(sched) = sched {
            drop(sched);
        }
        reds
    }

    /// `finalize_imm_drv_call(sp)`: the port is released, then `c_p` (the one given to
    /// [`Port::try_imm_call`]) gets MAIN back, is charged what the driver and the epilogue
    /// used beyond `CONTEXT_REDS - reds_left_in`, traces its `in` and, under exclusive
    /// `runnable_procs` profiling, goes `active` again.
    // Port of erts/emulator/beam/io.c:1022-1080 (finalize_imm_drv_call), OTP-29.1.1.
    #[inline(always)]
    pub fn finalize(mut self, c_p: Option<&mut crate::CP<'_>>) {
        debug_assert_eq!(self.with_c_p, c_p.is_some());
        let reds = self.finalize_port();
        let reds_left_in = self.reds_left_in;
        let port = self.port.as_ptr().cast_const();
        // erts_port_release(prt).
        drop(self);
        if let Some(c_p) = c_p {
            erts_proc_sched_data_addr(c_p.process().scheduler_data().addr(), |esdp| {
                debug_assert_eq!(esdp.current_port.get(), port);
                esdp.current_port.set(std::ptr::null());
            });
            c_p.process().erts_proc_lock_main();
            let bump_reds = reds - (CONTEXT_REDS - reds_left_in);
            if bump_reds != 0 {
                debug_assert!(bump_reds > 0);
                crate::natives::bif::bump_reds(c_p, bump_reds);
            }
            trace_imm_drv_call_proc(c_p, arinsal_term::atoms::IN, true);
        }
    }
}

/// The `trace_sched` and exclusive `profile_runnable_proc` of the process that makes an
/// immediate driver call: `out`/`inactive` before the call, where erts releases MAIN,
/// `in`/`active` after it, with MAIN locked in both. No status lock is needed: only this thread can send such messages for `c_p`
/// until it is scheduled out.
// Port of erts/emulator/beam/io.c:976-990 (try_imm_drv_call) and :1064-1077
// (finalize_imm_drv_call), OTP-29.1.1.
#[inline(always)]
fn trace_imm_drv_call_proc(c_p: &crate::CP<'_>, what: arinsal_term::Atom, active: bool) {
    crate::trace::trace_virtual_sched(c_p, what);
    if crate::natives::misc::profile_runnable_procs() && crate::natives::misc::profile_exclusive() {
        std::hint::cold_path();
        c_p.process().profile_runnable_proc(active);
    }
}

/// The type of `prt->suspended`, a direct port field under `sched.mtx`.
// Port of erts/emulator/beam/erl_port.h (`ErtsProcList *suspended` in `struct _erl_drv_port`),
// OTP-29.1.1.
pub type SuspendedProcs = crate::ErtsProcList;

/// The `prt->sched` fields `sched.mtx` guards: `taskq.in` and `taskq.local.busy.nosuspend`.
#[derive(Default)]
pub(crate) struct PortTaskInQueue {
    /// `taskq.in.first` / `last`.
    incoming: TaskQueue,
    /// `taskq.local.busy.nosuspend`: handles of scheduled nosuspend tasks, newest first.
    nosuspend: Option<HandleListPtr>,
}

/// `taskq.local`: the queues of the thread that executes the port's tasks, under the port
/// lock. The in queue reaches them only through `fetch_in_queue`.
#[derive(Default)]
pub(crate) struct PortTaskLocal {
    /// `taskq.local.first`: the execution queue.
    first: TaskQueue,
    /// `taskq.local.busy.first` / `last`.
    busy: TaskQueue,
    /// `taskq.local.busy.table`: tasks per caller in the busy queue.
    table: Option<BusyCallerTablePtr>,
}

/// `ErtsPortTaskSched` of one port, reached only through per-field places of the
/// port (`Port::f_sched_flags`, `Port::locked_taskq_local`, ...): `taskq.local` is a plain
/// field under the port lock.
#[derive(Default)]
pub(crate) struct PortSched {
    /// `Port.sched.next`, owned by its run queue while IN_RUNQ is set.
    pub(crate) next: crate::drv::ports::raw::PortLink,
    pub(crate) flags: AtomicU32,
    /// `ERTS_PTS_FLG_EXEC_IMM`: written under the port lock, and under `sched.mtx` as well
    /// while `runnable_ports` is profiled. The port lock alone excludes other executors, so
    /// this needs no atomic read-modify-write.
    pub(crate) exec_imm: AtomicBool,
    /// The input event of a port without other tasks (`PTS_FLG_HAVE_INPUT`).
    pub(crate) input: raw::InputSlot,
    /// `sched.mtx` and what it guards.
    pub(crate) mtx: raw::PortSchedMtx,
    /// `taskq.local`, under the port lock.
    pub(crate) local: PortTaskLocal,
    /// `taskq.bpq`: the busy port queue in the port's block, NULL for a driver with
    /// `ERL_DRV_FLAG_NO_BUSY_MSGQ` or after `erl_drv_busy_msgq_limits` disabled it.
    pub(crate) bpq: std::sync::atomic::AtomicPtr<ErtsPortTaskBusyPortQ>,
}

/// `ErtsPortTaskBusyPortQ`, placed after the port struct in its `ERTS_ALC_T_PORT` block.
// Port of erts/emulator/beam/erl_port_task.h:98 (ErtsPortTaskBusyPortQ) and
// erts_port_task_pre_init_sched, OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsPortTaskBusyPortQ {
    /// `bpq->high`, written under `sched.mtx`.
    pub(crate) high: AtomicUsize,
    pub(crate) low: AtomicUsize,
    pub(crate) size: AtomicUsize,
}

impl ErtsPortTaskBusyPortQ {
    /// `erts_port_task_pre_init_sched`: the default limits and an empty queue.
    pub(crate) fn new() -> Self {
        Self {
            high: AtomicUsize::new(crate::port::io::driver_api::MSGQ_LIMITS_DEFAULT.high),
            low: AtomicUsize::new(crate::port::io::driver_api::MSGQ_LIMITS_DEFAULT.low),
            size: AtomicUsize::new(0),
        }
    }
}

impl Port {
    fn sched_flags_acq(&self) -> u32 {
        self.f_sched_flags().load(Ordering::Acquire)
    }

    fn sched_or(&self, bits: u32) -> u32 {
        self.f_sched_flags().fetch_or(bits, Ordering::AcqRel)
    }

    fn sched_and_not(&self, bits: u32) -> u32 {
        self.f_sched_flags().fetch_and(!bits, Ordering::AcqRel)
    }

    /// `erts_port_task_sched_lock(&pp->sched)`.
    pub(crate) fn sched_queues(&self) -> raw::PortSchedGuard<'_> {
        self.f_sched_mtx().lock()
    }
}

impl Port {
    /// `pp->sched.flags`, with `ERTS_PTS_FLG_EXEC_IMM` added.
    pub fn sched_flags(&self) -> u32 {
        self.sched_flags_acq() | self.exec_imm_flag()
    }

    /// `ERTS_PTS_FLG_EXEC_IMM` while a process runs a driver callback immediately.
    #[inline(always)]
    fn exec_imm_flag(&self) -> u32 {
        if self.f_exec_imm().load(Ordering::Relaxed) {
            PTS_FLG_EXEC_IMM
        } else {
            0
        }
    }

    fn bpq_enabled(&self) -> bool {
        self.bpq().is_some()
    }

    /// `&pp->sched.taskq.bpq->size` of a port whose busy queue is enabled (erts: `ASSERT(bpq)`).
    fn bpq_size(&self) -> &AtomicUsize {
        &self.bpq().expect("the port has a busy port queue").size
    }

    // Port of erts/emulator/beam/erl_port_task.c:646 (check_unset_busy_port_q), OTP-29.1.1.
    fn check_unset_busy_port_q(&self, mut flags: u32) -> u32 {
        let mut resume = SuspendedProcs::default();
        {
            let _sched = self.sched_queues();
            let qsize = self.bpq_size().load(Ordering::Acquire);
            let low = self.msgq_limits().low;
            if qsize < low {
                let old = self.sched_and_not(PTS_FLG_CHK_UNSET_BUSY_PORT_Q | PTS_FLG_BUSY_PORT_Q);
                flags = old & !(PTS_FLG_CHK_UNSET_BUSY_PORT_Q | PTS_FLG_BUSY_PORT_Q);
                if old & PTS_FLGS_BUSY == PTS_FLG_BUSY_PORT_Q {
                    resume = self.locked_suspended(self.f_sched_mtx().is_locked(), |s| s.fetch());
                }
            } else if flags & PTS_FLG_CHK_UNSET_BUSY_PORT_Q != 0 {
                flags = self.sched_and_not(PTS_FLG_CHK_UNSET_BUSY_PORT_Q)
                    & !PTS_FLG_CHK_UNSET_BUSY_PORT_Q;
            }
        }
        if !resume.is_empty() {
            self.scheduler().erts_resume_processes(resume);
        }
        flags
    }

    // Port of erts/emulator/beam/erl_port_task.c:679 (aborted_proc2port_data), OTP-29.1.1.
    fn aborted_proc2port_data(&self, size: usize) {
        if size == 0 || !self.bpq_enabled() {
            return;
        }
        let qsz = self
            .bpq_size()
            .fetch_sub(size, Ordering::AcqRel)
            .saturating_sub(size);
        let flags = self.sched_flags_acq();
        if flags & (PTS_FLG_CHK_UNSET_BUSY_PORT_Q | PTS_FLG_BUSY_PORT_Q) != PTS_FLG_BUSY_PORT_Q {
            return;
        }
        if qsz < self.msgq_limits().low {
            self.sched_or(PTS_FLG_CHK_UNSET_BUSY_PORT_Q);
        }
    }

    // Port of erts/emulator/beam/erl_port_task.c:706 (dequeued_proc2port_data), OTP-29.1.1.
    fn dequeued_proc2port_data(&self, size: usize) {
        if size == 0 || !self.bpq_enabled() {
            return;
        }
        let qsz = self
            .bpq_size()
            .fetch_sub(size, Ordering::AcqRel)
            .saturating_sub(size);
        let flags = self.sched_flags_acq();
        if flags & PTS_FLG_BUSY_PORT_Q == 0 {
            return;
        }
        if qsz < self.msgq_limits().low {
            self.check_unset_busy_port_q(flags);
        }
    }

    // Port of erts/emulator/beam/erl_port_task.c:730 (enqueue_proc2port_data), OTP-29.1.1.
    fn enqueue_proc2port_data(&self, size: usize, mut flags: u32) -> u32 {
        if size == 0 || !self.bpq_enabled() {
            return flags;
        }
        let qsz = self.bpq_size().fetch_add(size, Ordering::AcqRel) + size;
        let limits = self.msgq_limits();
        if flags & PTS_FLG_BUSY_PORT_Q == 0 && qsz > limits.high {
            flags = self.sched_or(PTS_FLG_BUSY_PORT_Q) | PTS_FLG_BUSY_PORT_Q;
            if self.bpq_size().load(Ordering::Acquire) < limits.low {
                flags =
                    self.sched_or(PTS_FLG_CHK_UNSET_BUSY_PORT_Q) | PTS_FLG_CHK_UNSET_BUSY_PORT_Q;
            }
        }
        flags
    }

    /// Busy port message queue limits were written under `sched.mtx`: re-evaluate `BUSY_PORT_Q`
    /// (the tail of erl_port_task.c:772 erl_drv_busy_msgq_limits).
    pub(crate) fn bpq_limits_written_locked(&self, low: usize, high: usize) {
        let size = self.bpq_size().load(Ordering::Acquire);
        if size > high {
            self.sched_or(PTS_FLG_BUSY_PORT_Q);
        } else if size < low {
            self.sched_or(PTS_FLG_CHK_UNSET_BUSY_PORT_Q);
        }
    }

    /// The busy port message queue was disabled under `sched.mtx` (erl_port_task.c:791).
    pub(crate) fn bpq_disabled_locked(&self) -> SuspendedProcs {
        let old = self.sched_and_not(PTS_FLG_BUSY_PORT_Q | PTS_FLG_CHK_UNSET_BUSY_PORT_Q);
        if old & PTS_FLGS_BUSY == PTS_FLG_BUSY_PORT_Q {
            self.locked_suspended(self.f_sched_mtx().is_locked(), |s| s.fetch())
        } else {
            SuspendedProcs::default()
        }
    }

    // Port of erts/emulator/beam/erl_port_task.c:865 (abort_signal_task), OTP-29.1.1.
    fn abort_signal_task(&self, task: TaskPtr, op: SigOp, bpq_data: bool) {
        debug_assert_eq!(task.ty(), ErtsPortTaskType::ProcSig);
        let size = if bpq_data { task.size() } else { 0 };
        task.invoke_signal(None, super::SFLG_INVALID, op);
        if bpq_data {
            self.aborted_proc2port_data(size);
        }
    }

    // Port of erts/emulator/beam/erl_port_task.c:990 (enqueue_task), OTP-29.1.1.
    fn enqueue_task(&self, task: TaskPtr, ns_pthlp: Option<HandleListPtr>) -> Result<u32, u32> {
        let mut fail = PTS_FLG_EXIT;
        if ns_pthlp.is_some() {
            fail |= PTS_FLG_BUSY_PORT;
        }
        let mut inq = self.sched_queues();
        let flags = self.sched_flags_acq();
        if flags & fail != 0 {
            return Err(flags);
        }
        if let Some(ns_pthlp) = ns_pthlp {
            ns_pthlp.set_next(inq.nosuspend);
            inq.nosuspend = Some(ns_pthlp);
            self.sched_or(PTS_FLG_HAVE_NS_TASKS);
        }
        inq.incoming.push_back(task);
        Ok(self.enqueue_proc2port_data(task.size(), flags))
    }

    /// Port of erts/emulator/beam/erl_port_task.c:1451 (erts_port_task_schedule) for a
    /// process to port signal: `true` (erts 0) when the port accepted it; else the callback
    /// has run in abort mode. A nosuspend task gets its own handle; any other task publishes
    /// itself in `pthp` as a temporary handle that the caller aborts or detaches before
    /// thread progress (`set_tmp_handle`).
    pub(crate) fn schedule_signal(
        &self,
        data: ProcSigData,
        callback: SigCallback,
        flags: u32,
        pthp: Option<&ErtsPortTaskHandle>,
    ) -> bool {
        let ptp = port_task_alloc_p2p_sig_data(data, callback, PT_FLG_SIG_DEP | flags);
        self.schedule_signal_task(ptp, pthp)
    }

    /// Schedule an outputv signal from an already-built immediate `OutputvBuf`.
    // Port of erts/emulator/beam/io.c:1928-1993 and erl_port_task.c
    // (erts_port_task_alloc_p2p_sig_data_extra), OTP-29.1.1.
    pub(crate) fn schedule_outputv_buf(
        &self,
        buf: OutputvBuf<'_>,
        make_data: impl FnOnce(usize, ScheduledOutputv) -> ProcSigData,
        callback: SigCallback,
        flags: u32,
        pthp: Option<&ErtsPortTaskHandle>,
    ) -> bool {
        let ptp = buf.into_task(make_data, callback, PT_FLG_SIG_DEP | flags);
        self.schedule_signal_task(ptp, pthp)
    }

    /// Build the forced-scheduled `erts_port_output` signal in one `ErtsPortTask` allocation.
    /// Returns `None` on invalid iodata.
    // Port of erts/emulator/beam/io.c:1808-1866 and erl_port_task.c
    // (erts_port_task_alloc_p2p_sig_data_extra), OTP-29.1.1.
    pub(crate) fn schedule_outputv_term(
        &self,
        data_term: arinsal_term::Term,
        make_data: impl FnOnce(usize, ScheduledOutputv) -> ProcSigData,
        callback: SigCallback,
        flags: u32,
        pthp: Option<&ErtsPortTaskHandle>,
    ) -> Option<bool> {
        let ptp = port_task_build_outputv(data_term, make_data, callback, PT_FLG_SIG_DEP | flags)?;
        Some(self.schedule_signal_task(ptp, pthp))
    }

    /// Build and schedule the `erts_port_output_async` signal with its packed vector tail.
    // Port of erts/emulator/beam/io.c:1603-1660 (erts_port_output_async), OTP-29.1.1.
    pub(crate) fn schedule_outputv_async(
        &self,
        data_term: arinsal_term::Term,
        make_data: impl FnOnce(usize, ScheduledOutputv) -> ProcSigData,
        callback: SigCallback,
    ) -> Option<bool> {
        let ptp =
            raw::port_task_build_outputv_async(data_term, make_data, callback, PT_FLG_SIG_DEP)?;
        Some(self.schedule_signal_task(ptp, None))
    }

    // Port of erts/emulator/beam/erl_port_task.c (erts_port_task_schedule), OTP-29.1.1.
    fn schedule_signal_task(&self, task: TaskPtr, handle: Option<&ErtsPortTaskHandle>) -> bool {
        crate::port::port_tab_with_lookup(self.id(), |port| {
            if let Some(port) = port {
                port.enqueue_signal(task, handle)
            } else {
                task.invoke_signal(None, super::SFLG_INVALID, SigOp::Abort);
                port_task_free(task);
                false
            }
        })
    }

    // Port of erts/emulator/beam/erl_port_task.c (erts_port_task_schedule), OTP-29.1.1.
    fn enqueue_signal(&self, ptp: TaskPtr, pthp: Option<&ErtsPortTaskHandle>) -> bool {
        let ns_pthlp = if ptp.flags() & PT_FLG_NOSUSPEND == 0 {
            set_tmp_handle(ptp, pthp);
            None
        } else {
            let ns_pthlp = raw::handle_list_alloc();
            set_handle(ptp, Some(ns_pthlp.handle()));
            Some(ns_pthlp)
        };
        match self.enqueue_task(ptp, ns_pthlp) {
            Ok(act) => {
                self.activate(act);
                true
            }
            Err(act) => {
                reset_handle(ptp);
                if let Some(pthp) = pthp {
                    pthp.reset();
                }
                ptp.set_state(STATE_ABORTED);
                let op = if ns_pthlp.is_some() && act & PTS_FLG_EXIT == 0 {
                    SigOp::AbortNosuspend
                } else {
                    SigOp::Abort
                };
                self.abort_signal_task(ptp, op, false);
                if let Some(ns_pthlp) = ns_pthlp {
                    raw::handle_list_free(ns_pthlp);
                }
                port_task_free(ptp);
                op == SigOp::AbortNosuspend
            }
        }
    }

    /// Port of erts/emulator/beam/erl_port_task.c:1451 (erts_port_task_schedule) for a task
    /// without data (`ERTS_PORT_TASK_TIMEOUT`, `ERTS_PORT_TASK_DIST_CMD`) or an I/O task,
    /// published in `pthp` (`set_handle`). `false` (erts -1) when the port is gone.
    fn schedule_task(
        &self,
        ty: ErtsPortTaskType,
        td: ErtsPortTaskTypeData,
        pthp: &ErtsPortTaskHandle,
    ) -> bool {
        debug_assert!(!pthp.is_scheduled());
        let ptp = port_task_alloc(ty, 0, td);
        set_handle(ptp, Some(pthp));
        match self.enqueue_task(ptp, None) {
            Ok(act) => {
                self.activate(act);
                true
            }
            Err(_) => {
                reset_handle(ptp);
                port_task_free(ptp);
                false
            }
        }
    }

    /// Queue a distribution command task (`ERTS_PORT_TASK_DIST_CMD`, dist.c
    /// erts_schedule_dist_command) with its handle `dep->dist_cmd`.
    pub(crate) fn schedule_dist_cmd(&self, dist_cmd: &ErtsPortTaskHandle) -> bool {
        self.schedule_task(
            ErtsPortTaskType::DistCmd,
            ErtsPortTaskTypeData::None,
            dist_cmd,
        )
    }

    /// Queue a timeout task (`ERTS_PORT_TASK_TIMEOUT`) with its handle `prt->timeout_task`.
    pub(crate) fn schedule_timeout(&self) {
        self.schedule_task(
            ErtsPortTaskType::Timeout,
            ErtsPortTaskTypeData::None,
            self.f_timeout_task(),
        );
    }

    /// Queue an I/O task for a fired poll registration (`ERTS_PORT_TASK_INPUT` or
    /// `ERTS_PORT_TASK_OUTPUT`, erl_check_io.c iready/oready) with its handle
    /// `ErtsIoTask.task`. Only a scheduler pollset event counts as an outstanding I/O task
    /// (erl_port_task.c:1497-1507). An input event of a port without tasks goes into the port's
    /// slot.
    pub(crate) fn schedule_io(
        &self,
        task: &crate::drv::select::ErtsIoTask,
        dir: usize,
        is_scheduler_event: bool,
    ) -> bool {
        if is_scheduler_event {
            erts_port_task_inc_outstanding_io_tasks();
        }
        if dir == 0 && self.schedule_input(task, is_scheduler_event) {
            return true;
        }
        let ty = if dir == 0 {
            ErtsPortTaskType::Input
        } else {
            ErtsPortTaskType::Output
        };
        self.schedule_task(
            ty,
            ErtsPortTaskTypeData::Io {
                fd: task.fd,
                is_scheduler_event,
            },
            &task.task,
        )
    }

    // erl_port_task.c:1561-1609: mark the port as having tasks and put it in the run
    // queue unless it is queued or executing already.
    fn activate(&self, mut act: u32) {
        let add = PTS_FLG_HAVE_TASKS;
        let prof_runnable_ports = crate::natives::misc::profile_ports_enabled();
        let sched = prof_runnable_ports.then(|| self.sched_queues());
        loop {
            if act & add == add && act & (PTS_FLG_IN_RUNQ | PTS_FLG_EXEC) != 0 {
                return;
            }
            let mut new = act | add;
            if act & (PTS_FLG_IN_RUNQ | PTS_FLG_EXEC) == 0 {
                new |= PTS_FLG_IN_RUNQ;
            }
            match self.f_sched_flags().compare_exchange(
                act,
                new,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if act & (PTS_FLG_IN_RUNQ | PTS_FLG_EXEC) != 0 {
                        return;
                    }
                    break;
                }
                Err(current) => {
                    act = current;
                    if act & PTS_FLG_EXIT != 0 {
                        return;
                    }
                }
            }
        }
        if prof_runnable_ports && self.exec_imm_flag() == 0 {
            crate::port::io::profile_runnable_port(self, true);
        }
        drop(sched);
        crate::port::erts_port_task_schedule(self);
    }

    /// `erts_port_task_abort(pp, pthp) == 0`.
    pub fn abort_task(&self, pthp: &ErtsPortTaskHandle) -> bool {
        erts_port_task_abort(Some(*self), pthp)
    }

    // Port of erts/emulator/beam/erl_port_task.c:1375 (erts_port_task_abort_nosuspend_tasks),
    // OTP-29.1.1.
    fn abort_nosuspend_tasks(&self) {
        let mut abort_list = {
            let mut inq = self.sched_queues();
            self.sched_and_not(PTS_FLG_HAVE_NS_TASKS);
            inq.nosuspend.take()
        };
        let bpq = self.bpq_enabled();
        while let Some(pthlp) = abort_list {
            abort_list = pthlp.next();
            let dhndl = erts_thr_progress_unmanaged_delay();
            let pthp = pthlp.handle();
            if let Some(ptp) = pthp.handle2task()
                && ptp.claim(STATE_ABORTED)
            {
                pthp.reset();
                self.abort_signal_task(ptp, SigOp::AbortNosuspend, bpq);
            }
            drop(dhndl);
            raw::schedule_port_task_handle_list_free(pthlp);
        }
    }

    /// Port of erts/emulator/beam/io.c:5203 (set_busy_port).
    pub fn set_busy_port(&self, on: bool) {
        if on {
            let flags = self.sched_or(PTS_FLG_BUSY_PORT);
            if flags & PTS_FLG_BUSY_PORT != 0 {
                return;
            }
            if flags & PTS_FLG_HAVE_NS_TASKS != 0 {
                self.abort_nosuspend_tasks();
            }
        } else {
            let flags = self.sched_and_not(PTS_FLG_BUSY_PORT);
            if flags & PTS_FLG_BUSY_PORT == 0 {
                return;
            }
            // Distribution keeps its suspended senders on the dist entry.
            if self.dist_entry().is_some() {
                crate::dist::erts_dist_port_not_busy(self);
            }
            if flags & PTS_FLG_BUSY_PORT_Q == 0 {
                self.resume_procs();
            }
        }
    }

    /// Port of erts/emulator/beam/io.c:5261 (erts_port_resume_procs).
    fn resume_procs(&self) {
        let list = {
            let _sched = self.sched_queues();
            self.locked_suspended(self.f_sched_mtx().is_locked(), |s| s.fetch())
        };
        if !list.is_empty() {
            self.scheduler().erts_resume_processes(list);
        }
    }

    /// Port of erts/emulator/beam/io.c:519 (erts_save_suspend_process_on_port): store the
    /// element `create` makes for the process (`erts_proclist_create(process)`) last on
    /// `prt->suspended`; `false` when the port is no longer busy.
    pub fn save_suspend_process(&self, create: impl FnOnce() -> crate::ErtsProcListEntry) -> bool {
        let _sched = self.sched_queues();
        let flags = self.sched_flags_acq();
        let saved = flags & PTS_FLGS_BUSY != 0 && flags & PTS_FLG_EXIT == 0;
        if saved {
            self.locked_suspended(self.f_sched_mtx().is_locked(), |s| s.store_last(create()));
        }
        saved
    }

    /// Port of erts/emulator/beam/io.c:923 (try_imm_drv_call): lock the port for a driver
    /// call on the caller's thread. `invalid_state` rejects port states. `invalid_flags`
    /// forces schedule on the selected task flags, and `asynchronous` adds `PARALLELISM`.
    /// With `c_p`, the caller traces its `out` (and goes `inactive` under exclusive
    /// `runnable_procs` profiling), the call starts on its reductions left and its MAIN is
    /// released until [`ImmCall::finalize`]; without, on `CONTEXT_REDS / 10`.
    /// `pre_chk_sched_flags` checks the task flags before the lock is tried; the output
    /// paths have already checked them.
    // static ERTS_INLINE in io.c: inlined into each port operation, so that the `ImmCall` stays
    // in registers.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn try_imm_call(
        &self,
        c_p: Option<&mut crate::CP<'_>>,
        invalid_state: u32,
        invalid_flags: u32,
        asynchronous: bool,
        pre_chk_sched_flags: bool,
        where_: &'static str,
    ) -> Result<ImmCall<'_>, ImmFail> {
        let mut invalid = PTS_FLGS_FORCE_SCHEDULE_OP | invalid_flags;
        if asynchronous {
            invalid |= PTS_FLG_PARALLELISM;
        }
        if pre_chk_sched_flags {
            let flags = self.f_sched_flags().load(Ordering::Relaxed) | self.exec_imm_flag();
            if flags & invalid != 0 {
                std::hint::cold_path();
                return Err(ImmFail::InvalidSchedFlags(flags));
            }
        }
        let Some(guard) = self.lock().try_lock() else {
            std::hint::cold_path();
            return Err(ImmFail::BusyLock);
        };
        if !self.valid_state(invalid_state) {
            std::hint::cold_path();
            return Err(ImmFail::InvalidPort);
        }
        let prof_runnable_ports = crate::natives::misc::profile_ports_enabled();
        let sched = prof_runnable_ports.then(|| self.sched_queues());
        // Tasks and executors that show up after this read wait for the port lock.
        let act = self.sched_flags_acq();
        if act & invalid != 0 {
            std::hint::cold_path();
            return Err(ImmFail::InvalidSchedFlags(act));
        }
        Ok(self.begin_imm_call(guard, act, sched, c_p, where_))
    }

    /// Beyond erts (docs/runtime/inet-send.md): [`Port::try_imm_call`] for a call that nothing
    /// may see, neither a trace nor a profile, when `ready` holds for the locked port.
    #[inline(always)]
    pub(crate) fn try_unseen_call(
        &self,
        c_p: &mut crate::CP<'_>,
        ready: impl FnOnce(Self) -> bool,
        where_: &'static str,
    ) -> Option<ImmCall<'_>> {
        let guard = self.try_lock_lists(c_p)?;
        let act = self.sched_flags();
        if act & PTS_FLGS_BUSY != 0 || !ready(*self) {
            std::hint::cold_path();
            return None;
        }
        Some(self.begin_imm_call(guard, act, None, Some(c_p), where_))
    }

    /// The rest of `try_imm_drv_call` on a locked port that takes the call: the port is marked
    /// as executing and the caller releases its MAIN.
    // Port of erts/emulator/beam/io.c:960-1020 (try_imm_drv_call), OTP-29.1.1.
    #[inline(always)]
    fn begin_imm_call<'a>(
        &self,
        guard: crate::drv::ports::raw::PortLockGuard<'a>,
        act: u32,
        sched: Option<raw::PortSchedGuard<'_>>,
        c_p: Option<&mut crate::CP<'_>>,
        where_: &'static str,
    ) -> ImmCall<'a> {
        let prof_runnable_ports = sched.is_some();
        self.f_exec_imm().store(true, Ordering::Relaxed);
        let with_c_p = c_p.is_some();
        let reds_left_in = match c_p {
            None => CONTEXT_REDS / 10,
            Some(c_p) => {
                trace_imm_drv_call_proc(c_p, arinsal_term::atoms::OUT, false);
                // `ERTS_BIF_REDS_LEFT(c_p)`.
                let reds_left_in = crate::natives::erl_bif_lists::bif_reds_left(c_p) as i32;
                c_p.process().erts_proc_unlock_main();
                // Port of erts/emulator/beam/io.c:995-996 (`try_imm_drv_call`), OTP-29.1.1.
                erts_proc_sched_data_addr(c_p.process().scheduler_data().addr(), |esdp| {
                    debug_assert!(esdp.current_port.get().is_null());
                    esdp.current_port.set(self.as_ptr().cast_const());
                    // Beyond erts: the port's run queue follows the caller.
                    crate::erl_process::port_follow_caller(self, esdp);
                });
                reds_left_in
            }
        };
        debug_assert!((0..=CONTEXT_REDS).contains(&reds_left_in));
        self.locked_reds(self.lock().is_locked(), |reds| {
            *reds = CONTEXT_REDS - reds_left_in;
        });
        if prof_runnable_ports && act & (PTS_FLG_IN_RUNQ | PTS_FLG_EXEC) == 0 {
            std::hint::cold_path();
            crate::port::io::profile_runnable_port(self, true);
        }
        crate::port::io::trace_sched_port(self, true, Some(where_));
        if let Some(sched) = sched {
            drop(sched);
        }
        ImmCall {
            port: *self,
            _guard: guard,
            where_,
            reds_left_in,
            with_c_p,
            finalized: false,
            sched_flags: act,
        }
    }

    /// Lock the port so that `c_p`, which keeps its MAIN, can change the port's monitor or link
    /// list. Beyond erts (docs/runtime/immediate-port-calls.md): no driver callback runs, so
    /// there is nothing to mark, charge or clean up as [`Port::try_imm_call`] does around one.
    /// `None` when that call has more to do or to refuse: a port with tasks or going away, and
    /// a trace or profile that reports the port as running or the caller as not running.
    #[inline(always)]
    pub(crate) fn try_lock_lists(
        &self,
        c_p: &crate::CP<'_>,
    ) -> Option<crate::drv::ports::raw::PortLockGuard<'_>> {
        const INVALID: u32 = PTS_FLGS_FORCE_SCHEDULE_OP | PTS_FLG_PARALLELISM;
        if self.sched_flags() & INVALID != 0
            || crate::natives::misc::profile_ports_enabled()
            || crate::natives::misc::profile_runnable_procs()
            || crate::trace::is_virtual_sched_traced(c_p)
        {
            return None;
        }
        let guard = self.lock().try_lock()?;
        // Under the lock, as in `try_imm_call`.
        (self.valid_state(crate::drv::SFLGS_INVALID_LOOKUP)
            && self.sched_flags_acq() & INVALID == 0
            && self.trace_flags().load(Ordering::Relaxed) == 0)
            .then_some(guard)
    }

    /// `erts_port_task_sched_enter_exiting_state(&prt->sched)`: operations on the port are
    /// scheduled from now on; `ERTS_PTS_FLG_EXIT` follows in `erts_port_task_free_port`.
    // Port of erts/emulator/beam/erl_port_task.h (erts_port_task_sched_enter_exiting_state),
    // OTP-29.1.1.
    pub(crate) fn erts_port_task_sched_enter_exiting_state(&self) {
        self.sched_or(PTS_FLG_EXITING);
    }

    /// Port of erts/emulator/beam/erl_port_task.c:1643 (erts_port_task_free_port): the
    /// port terminated. Write EXIT and FREE under the port's run-queue lock, and
    /// return whether cleanup belongs to this caller or to the port task executor.
    pub fn sched_free(&self) -> bool {
        let flags = {
            let _inq = self.sched_queues();
            self.sched_or(PTS_FLG_EXIT)
        };
        self.f_state()
            .update(Ordering::Release, Ordering::Relaxed, |state| {
                (state
                    & !(crate::drv::SFLG_CONNECTED
                        | crate::drv::SFLG_EXITING
                        | crate::drv::SFLG_CLOSING))
                    | crate::drv::SFLG_FREE
            });
        flags & (PTS_FLG_IN_RUNQ | PTS_FLG_EXEC) == 0
    }

    /// Port of erts/emulator/beam/erl_port_task.c:1937 (begin_port_cleanup), OTP-29.1.1.
    pub fn begin_port_cleanup(&self) {
        self.cleanup_input();
        let mut tasks = TaskQueue::default();
        {
            // Local busy queue, local queue, in queue: signal order.
            self.locked_taskq_local(self.lock().is_locked(), |local| {
                local.busy.append_to(&mut tasks);
                local.first.append_to(&mut tasks);
                local.table = None;
            });
        }
        self.sched_queues().incoming.append_to(&mut tasks);
        let bpq = self.bpq_enabled();
        while let Some(ptp) = tasks.pop_front() {
            // Normal case here is aborted tasks.
            if ptp.state() != STATE_ABORTED && ptp.claim(STATE_EXECUTING) {
                reset_handle(ptp);
                match ptp.ty() {
                    ErtsPortTaskType::Timeout | ErtsPortTaskType::DistCmd => {}
                    ErtsPortTaskType::Input | ErtsPortTaskType::Output => {
                        let fd = ptp.io_fd();
                        crate::drv::select::stale_io_task(*self, fd, ptp.ty() as usize);
                    }
                    ErtsPortTaskType::ProcSig => {
                        self.abort_signal_task(ptp, SigOp::AbortClosed, bpq);
                    }
                }
            }
            schedule_port_task_free(ptp);
        }
        self.sched_and_not(
            PTS_FLG_HAVE_BUSY_TASKS | PTS_FLG_HAVE_TASKS | PTS_FLG_HAVE_INPUT | PTS_FLGS_BUSY,
        );
        let (free_nshp, suspended) = {
            let mut inq = self.sched_queues();
            // Cleanup nosuspend handles.
            let free_nshp = get_free_nosuspend_handles(*self, &mut inq);
            debug_assert!(inq.nosuspend.is_none());
            (
                free_nshp,
                self.locked_suspended(self.f_sched_mtx().is_locked(), |s| s.fetch()),
            )
        };
        free_nosuspend_handles(free_nshp);
        if !suspended.is_empty() {
            self.scheduler().erts_resume_processes(suspended);
        }
        crate::port::io::release_port(self);
    }
}

// Port of erts/emulator/beam/erl_port_task.c:900 (get_free_nosuspend_handles): unlink the
// prefix of handles whose task is no longer scheduled.
fn get_free_nosuspend_handles(port: Port, inq: &mut PortTaskInQueue) -> Option<HandleListPtr> {
    let first = inq.nosuspend?;
    let mut last = None;
    let mut nshp = Some(first);
    while let Some(handle) = nshp
        && !handle.handle().is_scheduled()
    {
        last = Some(handle);
        nshp = handle.next();
    }
    let last = last?;
    inq.nosuspend = last.next();
    last.set_next(None);
    if inq.nosuspend.is_none() {
        port.sched_and_not(PTS_FLG_HAVE_NS_TASKS);
    }
    Some(first)
}

// Port of erts/emulator/beam/erl_port_task.c:927 (free_nosuspend_handles), OTP-29.1.1.
fn free_nosuspend_handles(mut free_nshp: Option<HandleListPtr>) {
    while let Some(nshp) = free_nshp {
        free_nshp = nshp.next();
        raw::schedule_port_task_handle_list_free(nshp);
    }
}

// Port of erts/emulator/beam/erl_port_task.c:258 (popped_from_busy_queue), OTP-29.1.1.
fn popped_from_busy_queue(port: Port, local: &mut PortTaskLocal, task: TaskPtr) {
    let caller = task.caller();
    local
        .table
        .as_mut()
        .expect("busy caller table")
        .remove(caller);
    if local.busy.is_empty() {
        debug_assert!(local.table.as_ref().is_none_or(|table| table.is_empty()));
        local.table = None;
        port.sched_and_not(PTS_FLG_HAVE_BUSY_TASKS);
    }
}

// Port of erts/emulator/beam/erl_port_task.c:308 (busy_wait_move_to_busy_queue), OTP-29.1.1.
fn busy_wait_move_to_busy_queue(port: Port, local: &mut PortTaskLocal, task: TaskPtr) {
    if local.busy.is_empty() {
        port.sched_or(PTS_FLG_HAVE_BUSY_TASKS);
        local.table = Some(BusyCallerTablePtr::alloc());
    }
    local
        .table
        .as_mut()
        .expect("busy caller table")
        .add(task.caller(), task);
    local.busy.push_back(task);
}

// Port of erts/emulator/beam/erl_port_task.c:376 (check_sig_dep_move_to_busy_queue): the
// task follows the caller's last task in the busy queue. `false` when the caller has none.
fn check_sig_dep_move_to_busy_queue(local: &mut PortTaskLocal, task: TaskPtr) -> bool {
    local
        .table
        .as_mut()
        .is_some_and(|table| table.insert_dependent(task.caller(), task, &mut local.busy))
}

// Port of erts/emulator/beam/erl_port_task.c:423 (no_sig_dep_move_from_busyq), OTP-29.1.1.
fn no_sig_dep_move_from_busyq(port: Port, local: &mut PortTaskLocal) {
    let (busy, first, table) = (&mut local.busy, &mut local.first, &mut local.table);
    busy.move_prefix_to_front(
        first,
        |task| task.flags() & PT_FLG_WAIT_BUSY == 0,
        |task| {
            table
                .as_mut()
                .expect("busy caller table")
                .remove(task.caller())
        },
    );
    if busy.is_empty() {
        *table = None;
        port.sched_and_not(PTS_FLG_HAVE_BUSY_TASKS);
    }
}

// Port of erts/emulator/beam/erl_port_task.c:1035 (prepare_exec): the port leaves the run
// queue and is executing. The flags before.
fn prepare_exec(port: Port) -> u32 {
    let mut act = port.sched_flags_acq();
    loop {
        let new = (act & !(PTS_FLG_IN_RUNQ | PTS_FLG_HAVE_INPUT)) | PTS_FLG_EXEC;
        match port
            .f_sched_flags()
            .compare_exchange(act, new, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return act,
            Err(current) => act = current,
        }
    }
}

// Port of erts/emulator/beam/erl_port_task.c:1040-1047 (prepare_exec): the busy queue is
// processed first unless it is empty or the port is busy (`processing_busy_q`).
fn begin_processing_busy(port: Port) -> bool {
    port.locked_taskq_local(port.lock().is_locked(), |local| {
        !(local.busy.is_empty() || port.sched_flags_acq() & PTS_FLG_BUSY_PORT != 0)
    })
}

// Port of erts/emulator/beam/erl_port_task.c:1069 (finalize_exec): `true` when the port
// must stay in the run queue.
fn finalize_exec(port: Port) -> bool {
    let mut act = port.sched_flags_acq();
    if act & PTS_FLG_CHK_UNSET_BUSY_PORT_Q != 0 {
        act = port.check_unset_busy_port_q(act);
    }
    let prof_runnable_ports = crate::natives::misc::profile_ports_enabled();
    let sched = prof_runnable_ports.then(|| port.sched_queues());
    loop {
        let mut new = act & !PTS_FLG_EXEC;
        if act & PTS_FLG_HAVE_TASKS != 0 {
            new |= PTS_FLG_IN_RUNQ;
        }
        match port
            .f_sched_flags()
            .compare_exchange(act, new, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => break,
            Err(current) => act = current,
        }
    }
    crate::port::io::trace_sched_port(&port, false, None);
    if prof_runnable_ports && act & PTS_FLG_HAVE_TASKS == 0 && port.exec_imm_flag() == 0 {
        crate::port::io::profile_runnable_port(&port, false);
    }
    drop(sched);
    act & PTS_FLG_HAVE_TASKS != 0
}

// Port of erts/emulator/beam/erl_port_task.c:1126 (select_queue_for_exec), OTP-29.1.1.
fn select_queue_for_exec(
    port: Port,
    local: &mut PortTaskLocal,
    flags: u32,
    processing_busy_q: &mut bool,
) -> u32 {
    if flags & PTS_FLG_BUSY_PORT != 0 {
        if *processing_busy_q {
            if local
                .busy
                .first()
                .is_some_and(|task| task.flags() & PT_FLG_WAIT_BUSY == 0)
            {
                no_sig_dep_move_from_busyq(port, local);
            }
            *processing_busy_q = false;
        }
        return flags;
    }
    if !*processing_busy_q && !local.busy.is_empty() {
        *processing_busy_q = true;
    }
    flags
}

// Port of erts/emulator/beam/erl_port_task.c:1172 (check_task_for_exec), OTP-29.1.1.
// `true` when `task` is to be executed now.
fn check_task_for_exec(
    port: Port,
    flags: u32,
    local: &mut PortTaskLocal,
    processing_busy_q: &mut bool,
    task: TaskPtr,
) -> bool {
    if !*processing_busy_q {
        if flags & PTS_FLG_BUSY_PORT != 0 && task.flags() & PT_FLG_WAIT_BUSY != 0 {
            busy_wait_move_to_busy_queue(port, local, task);
            return false;
        }
        if !local.busy.is_empty() && task.flags() & PT_FLG_SIG_DEP != 0 {
            return !check_sig_dep_move_to_busy_queue(local, task);
        }
    } else {
        popped_from_busy_queue(port, local, task);
        if local.busy.is_empty() {
            *processing_busy_q = false;
        }
    }
    true
}

// Port of erts/emulator/beam/erl_port_task.c:1225 (fetch_in_queue), OTP-29.1.1: the in
// queue becomes the local queue under `sched.mtx`. A task queued but not flagged yet needs no
// look at the queue: its scheduler sets HAVE_TASKS and finds EXEC, or puts the port in a run
// queue (`activate`), and `finalize_exec` sees the flag.
fn fetch_in_queue(port: Port, local: &mut PortTaskLocal) -> Option<TaskPtr> {
    if port.sched_flags_acq() & PTS_FLG_HAVE_TASKS == 0 {
        return None;
    }
    let (task, free_nshp) = {
        let mut inq = port.sched_queues();
        let task = inq.incoming.pop_front();
        if task.is_some() {
            inq.incoming.append_to(&mut local.first);
        } else {
            port.sched_and_not(PTS_FLG_HAVE_TASKS);
        }
        let free_nshp = if inq.nosuspend.is_some() {
            get_free_nosuspend_handles(port, &mut inq)
        } else {
            None
        };
        (task, free_nshp)
    };
    free_nosuspend_handles(free_nshp);
    task
}

// Port of erts/emulator/beam/erl_port_task.c:1254 (select_task_for_exec), OTP-29.1.1.
fn select_task_for_exec(port: Port, processing_busy_q: &mut bool) -> Option<TaskPtr> {
    let mut flags = port.sched_flags_acq();
    if flags & PTS_FLG_CHK_UNSET_BUSY_PORT_Q != 0 {
        std::hint::cold_path();
        flags = port.check_unset_busy_port_q(flags);
    }
    port.locked_taskq_local(port.lock().is_locked(), |local| {
        let flags = select_queue_for_exec(port, local, flags, processing_busy_q);
        loop {
            let next = if *processing_busy_q {
                local.busy.pop_front()
            } else {
                local.first.pop_front()
            };
            let task = match next {
                Some(task) => task,
                None => fetch_in_queue(port, local)?,
            };
            if check_task_for_exec(port, flags, local, processing_busy_q, task) {
                return Some(task);
            }
        }
    })
}

impl Port {
    /// `prt->run_queue`, the run queue this port belongs to.
    pub fn run_queue(&self) -> &PortRunQueue {
        self.f_run_queue()
    }

    /// Execute queued tasks on the normal scheduler until its reduction budget runs out.
    pub fn execute(&self, scheduler_id: usize) -> PortExecution {
        execute(*self, scheduler_id)
    }
}

/// What the executor runs next.
#[derive(Clone, Copy)]
enum Work {
    /// The event of the port's input slot.
    Input(raw::InputEvent),
    /// A claimed task of the queues.
    Task(TaskPtr),
}

/// Port of erts/emulator/beam/erl_port_task.c:1677 (erts_port_task_execute): run the
/// port's tasks until it runs out of tasks or reductions. The scheduler re-enqueues the
/// port when it is still active and accounts the returned reductions.
fn execute(port: Port, scheduler_id: usize) -> PortExecution {
    // ERTS_MSACC_PUSH_STATE_M(): the scheduler's state comes back after the task loop.
    let msacc = arinsal_erts_process::msacc::erts_msacc_push_state();
    // erl_port_task.c:1706-1717: `ERTS_PORT_SCHED_ID(pp, esdp->no)` before preparing tasks.
    if crate::drv::sched_stat::enabled() {
        let no = scheduler_id + 1;
        let old = port.erts_port_sched_id(no);
        crate::drv::sched_stat::record_port_execution(old != 0 && old != no);
    }
    // The slot was filled when the port had no task, so its event comes first.
    let mut have_input = prepare_exec(port) & PTS_FLG_HAVE_INPUT != 0;
    let guard = port.guard();
    let mut processing_busy_q = begin_processing_busy(port);
    crate::port::io::trace_sched_port(&port, true, None);
    // erl_port_task.c:1730-1735: ERTS_PORT_REDS_EXECUTE, then the virtual reductions of
    // `begin_handle_tasks` before the first task.
    port.locked_reds(port.lock().is_locked(), |reds| {
        *reds = REDS_EXECUTE + CALLBACK_VREDS;
    });
    let mut vreds = CALLBACK_VREDS;
    let mut io_tasks_executed = 0;
    msacc.set_state_cached(arinsal_erts_process::MsaccState::Port);
    let mut exited = port.sched_flags_acq() & PTS_FLG_EXIT != 0;
    if exited {
        port.begin_port_cleanup();
    }
    while !exited {
        let input = if std::mem::take(&mut have_input) {
            port.f_input().take()
        } else {
            None
        };
        let work = match input {
            Some(event) => Work::Input(event),
            None => {
                let Some(task) = select_task_for_exec(port, &mut processing_busy_q) else {
                    break;
                };
                if !task.claim(STATE_EXECUTING) {
                    debug_assert_eq!(task.state(), STATE_ABORTED);
                    schedule_port_task_free(task);
                    continue;
                }
                Work::Task(task)
            }
        };
        // Port of erl_port_task.c:1750: read timestamp only when long_schedule monitor is active.
        let started = (crate::raw::erl_process_ffi::erts_system_monitor_long_schedule
            .load(Ordering::Relaxed)
            != 0)
            .then(std::time::Instant::now);
        let (reds, op) = match work {
            Work::Input(event) => {
                port.execute_input(&event);
                if event.is_scheduler_event {
                    io_tasks_executed += 1;
                }
                (crate::drv::REDS_INPUT, "input")
            }
            Work::Task(task) => match task.ty() {
                ErtsPortTaskType::Timeout => {
                    reset_handle(task);
                    // ERTS_PTMR_IS_TIMED_OUT: a timeout canceled or set anew runs nothing.
                    let reds = if port.f_common().timer.load(Ordering::Relaxed)
                        != crate::erl_process::PTMR_TIMEDOUT
                    {
                        0
                    } else {
                        port.f_common()
                            .timer
                            .store(crate::erl_process::PTMR_NONE, Ordering::Relaxed);
                        if port.live() {
                            crate::port::io::trace_timeout(&port);
                            crate::drv::task::call1(port.f_driver().timeout, port.data());
                        }
                        crate::drv::REDS_TIMEOUT
                    };
                    (reds, "timeout")
                }
                ty @ (ErtsPortTaskType::Input | ErtsPortTaskType::Output) => {
                    let fd = task.io_fd();
                    let dir = ty as usize;
                    port.run_io(dir, fd);
                    reset_executed_io_task_handle(port, task);
                    if task.is_scheduler_event() {
                        io_tasks_executed += 1;
                    }
                    (
                        crate::drv::REDS_INPUT,
                        if dir == 0 { "input" } else { "output" },
                    )
                }
                ErtsPortTaskType::DistCmd => {
                    reset_handle(task);
                    // erl_port_task.c:1822-1825: erts_dist_command(pp, CONTEXT_REDS - pp->reds).
                    let initial_reds =
                        port.locked_reds(port.lock().is_locked(), |reds| CONTEXT_REDS - *reds);
                    let reds = crate::port::io::dist_command(&port, initial_reds);
                    (reds, "dist_cmd")
                }
                ErtsPortTaskType::ProcSig => {
                    reset_handle(task);
                    let state = port.port_state();
                    let bpq = port.bpq_enabled();
                    let size = if bpq { task.size() } else { 0 };
                    let reds = task.invoke_signal(Some(port), state, SigOp::Exec);
                    if bpq {
                        port.dequeued_proc2port_data(size);
                    }
                    (reds, "proc_sig")
                }
            },
        };
        let reds = reds + port.driver_callback_epilogue();
        if let Some(started) = started {
            crate::port::io::task_done(&port, op, started.elapsed().as_nanos() as u64);
        }
        if let Work::Task(task) = work {
            schedule_port_task_free(task);
        }
        if port.sched_flags_acq() & PTS_FLG_EXIT != 0 {
            // erl_port_task.c:1845-1850: the freed port's task reductions are not added.
            port.begin_port_cleanup();
            exited = true;
            continue;
        }
        vreds += CALLBACK_VREDS;
        let used = reds + CALLBACK_VREDS;
        let exhausted = port.locked_reds(port.lock().is_locked(), |reds| {
            *reds += used;
            *reds >= CONTEXT_REDS
        });
        if exhausted {
            break;
        }
    }
    // ERTS_MSACC_POP_STATE_M().
    drop(msacc);
    // erl_port_task.c:1866-1871: the executed scheduler events leave the outstanding count.
    if io_tasks_executed != 0 && crate::drv::check_io::erts_sched_poll_enabled() {
        OUTSTANDING_IO_TASKS.fetch_sub(io_tasks_executed, Ordering::AcqRel);
    }
    let active = finalize_exec(port);
    let reds = port.locked_reds(port.lock().is_locked(), |reds| *reds - vreds);
    drop(guard);
    PortExecution { active, reds }
}

/// A scheduled I/O task in no queue, for check-I/O unit tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::raw::{
        ErtsPortTaskType, ErtsPortTaskTypeData, TaskPtr, port_task_alloc, port_task_free,
        set_handle,
    };
    use super::{ErtsPortTaskHandle, STATE_EXECUTING};

    pub(crate) struct ScheduledIo(TaskPtr);

    pub(crate) fn scheduled_io(pthp: &ErtsPortTaskHandle) -> ScheduledIo {
        // erts_port_task_abort delays thread progress, which the booted runtime runs.
        crate::nif_test_support::start_nif_test_scheduler();
        let task = port_task_alloc(
            ErtsPortTaskType::Input,
            0,
            ErtsPortTaskTypeData::Io {
                fd: 0,
                is_scheduler_event: false,
            },
        );
        set_handle(task, Some(pthp));
        ScheduledIo(task)
    }

    impl ScheduledIo {
        pub(crate) fn claim_for_execution(&self) -> bool {
            self.0.claim(STATE_EXECUTING)
        }
    }

    impl Drop for ScheduledIo {
        fn drop(&mut self) {
            port_task_free(self.0);
        }
    }
}

#[cfg(test)]
mod layout_tests {
    #[test]
    fn reports_port_task_layout() {
        eprintln!(
            "PortSched={} PortTaskInQueue={} PortTaskLocal={}",
            std::mem::size_of::<super::PortSched>(),
            std::mem::size_of::<super::PortTaskInQueue>(),
            std::mem::size_of::<super::PortTaskLocal>(),
        );
    }
}
