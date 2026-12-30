// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    CP, DirtyKind, ERTS_SSI_FLG_SUSPENDED, ErtsProcList, ErtsSchedulerData, Pid, ProcRef, Process,
    PsFlg, Scheduler, SchedulerType, StatusLock, Term, atoms, balance, bump_timers, dirty_active,
    dirty_run_queue, erts_dirty_cpu_scheduler_ix, erts_dirty_cpu_schedulers,
    erts_dirty_io_scheduler_ix, erts_dirty_io_schedulers, erts_no_schedulers, erts_proclist_create,
    erts_proclist_pid, erts_proclist_same, erts_sched_check_cpu_bind,
    erts_sched_check_cpu_bind_post_suspend, erts_sched_wall_time_change, erts_scheduler_ix,
    evacuate_run_queue, handle_aux_work, process_lock, psflg, raw, relock_current_main,
    resume_run_queue, run_queue, runq, schdlr_sspnd, sched_cpu_bind_main_status,
    schedule_bound_processes, scheduler_time, ssi, suspend_run_queue, thr_progress,
    unlock_current_main,
};
use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};

impl Process {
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
            self.proc_state().read_band_relb(!psflg::SUSPENDED);
            return true;
        }
        false
    }
}

// Port of erts/emulator/beam/erl_process.c (suspend_process, c_p == p), OTP-29.1.1.
fn suspend_process_self(state: &arinsal_term::ErtsPsState, rcount: &mut u32) {
    if !state.read_acqb().intersects(psflg::SUSPENDED) {
        state.read_bor_relb(psflg::SUSPENDED);
    }
    *rcount += 1;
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
pub(super) struct SchedulerTypeCounts {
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
pub(super) struct ErtsSchedSuspend {
    mtx: raw::SchdlrSspndMtx,
    changing: AtomicU32,
    /// The SSI handoff orders accesses by schedulers holding `ERTS_SSI_FLG_MSB_EXEC`.
    last_msb_dirty_type: AtomicU8,
}

// Port of erts/emulator/beam/erl_init.c:1207 (erts_no_dirty_cpu_schedulers), OTP-29.1.1.
pub(super) static ERTS_NO_DIRTY_CPU_SCHEDULERS: AtomicUsize = AtomicUsize::new(0);

pub(super) struct SchedulerSuspend {
    pub(super) online: SchedulerTypeCounts,
    pub(super) current_online: SchedulerTypeCounts,
    pub(super) active: SchedulerTypeCounts,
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
    pub(super) const fn new() -> Self {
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
    pub(super) fn init(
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
#[derive(Default)]
struct ErtsSchdlrSspndResume {
    changer: Option<Pid>,
    next: Option<Pid>,
    msb: ErtsProcList,
}

impl SchedulerSuspend {
    fn blocker_state(&self) -> i32 {
        if !self.full_block.blockers.is_empty() {
            1
        } else if !self.normal_block.blockers.is_empty() {
            -1
        } else {
            0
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

/// Resume the process a scheduler suspend change waited for: `erts_pid2proc_opt(NULL, 0,
/// pid, ERTS_PROC_LOCK_STATUS, ...)`, which gives no process once it is exiting, then
/// `resume_process` under that STATUS lock.
// Port of erts/emulator/beam/erl_process.c:7483 (schdlr_sspnd_resume_proc), OTP-29.1.1.
fn schdlr_sspnd_resume_proc(pid: Pid) {
    let _ = process_lock::erts_pid2proc_status(pid, |process, status| {
        process.erts_resume_locked(status);
    });
}

/// `erts_resume(p, 0)`: release one suspend of `process` (`--p->rcount` under its lock)
/// and, when it was the last, clear `ERTS_PSFLG_SUSPENDED` and enqueue it if it is active
/// and not executing. A process still running when resumed is enqueued by its own
/// schedule-out, which finds it active and no longer suspended.
// Port of erts/emulator/beam/erl_process.c:9402 (erts_resume) and :7306 (resume_process:
// `--p->rcount`, change_proc_schedule_state(p, ERTS_PSFLG_SUSPENDED, 0, ...), add2runq),
// OTP-29.1.1.
pub(crate) fn resume_process(process: &ProcRef) {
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
pub(super) fn have_dirty_work() -> bool {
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

impl ProcRef {
    /// Release one suspension with STATUS held and enqueue the process on its own run queue.
    // Port of erts/emulator/beam/erl_process.c:7306,9402 (resume_process, erts_resume), OTP-29.1.1.
    pub(crate) fn erts_resume_locked(&self, status: &mut StatusLock<'_>) {
        let rcount = self.rcount_mut(status);
        debug_assert_ne!(*rcount, 0);
        *rcount -= 1;
        if *rcount == 0 {
            let change = self.change_proc_schedule_state(psflg::SUSPENDED, PsFlg::EMPTY, true);
            self.add2runq(&change);
        }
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

/// The `Process *` an erts structure stores for a process that suspended itself and is
/// resumed by whoever takes the pointer back.
/// It outlives the process-table entry of an exiting process, as `c_p` does in erts after
/// ERTS_CONTINUE_EXIT_FREE. Dropping it only releases the reference; the one
/// resume that matches the suspend is [`SuspendedProcess::erts_resume`].
pub struct SuspendedProcess {
    process: ProcRef,
}

impl SuspendedProcess {
    /// Retain the suspended process while its owner waits to resume it.
    // Port of erts/emulator/beam/dist.c (erts_internal_create_dist_channel_3), OTP-29.1.1.
    pub(crate) fn retain(process: &ProcRef) -> Self {
        Self {
            process: process.clone(),
        }
    }

    /// Resume the nodeup waiter under STATUS if it is still live.
    // Port of erts/emulator/beam/dist.c:455-462 (con_monitor_link_seq_cleanup), OTP-29.1.1.
    pub fn erts_resume(self) {
        let mut status = self.process.lock_status();
        if !self
            .process
            .proc_state()
            .read_nob()
            .intersects(psflg::EXITING)
        {
            self.process.erts_resume_locked(&mut status);
        }
    }
}

impl fmt::Debug for SuspendedProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuspendedProcess")
            .field("pid", &self.process.pid())
            .finish()
    }
}

impl Process {
    /// Suspend `c_p` with MAIN held, publishing SUSPENDED under STATUS.
    // Port of erts/emulator/beam/erl_process.c (erts_suspend), OTP-29.1.1.
    pub(crate) fn erts_suspend(&self) {
        let mut status = self.lock_status();
        suspend_process_self(self.proc_state(), self.rcount_mut(&mut status));
    }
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

/// Total, reached online and active counts in normal, dirty CPU and dirty I/O order.
// Port of erts/emulator/beam/erl_process.c:8130 (erts_schedulers_state), OTP-29.1.1.
pub(crate) fn erts_schedulers_state() -> [[usize; 3]; 3] {
    let [online, current_online, active] = schdlr_sspnd().mtx.nscheds();
    let dirty_io = online.dirty_io;
    [
        [erts_no_schedulers(), current_online.normal, active.normal],
        [
            ERTS_NO_DIRTY_CPU_SCHEDULERS.load(Ordering::Relaxed),
            current_online.dirty_cpu,
            active.dirty_cpu,
        ],
        [dirty_io, dirty_io, active.dirty_io],
    ]
}

/// `1` while a full multi-scheduling block has blockers, `-1` while only a normal block has,
/// else `0`.
// Port of erts/emulator/beam/erl_process.c:8677 (erts_is_multi_scheduling_blocked), OTP-29.1.1.
pub(crate) fn erts_is_multi_scheduling_blocked() -> i32 {
    schdlr_sspnd().mtx.lock().blocker_state()
}

/// The distinct blockers of the full (or normal) multi-scheduling block, as a list built
/// on `p`'s heap while holding the suspend mutex.
// Port of erts/emulator/beam/erl_process.c:8692 (erts_multi_scheduling_blockers), OTP-29.1.1.
pub(crate) fn erts_multi_scheduling_blockers(p: &mut crate::CP<'_>, normal: bool) -> Term {
    let state = schdlr_sspnd().mtx.lock();
    let blockers = if normal {
        &state.normal_block.blockers
    } else {
        &state.full_block.blockers
    };
    let max_size = 2 * blockers.iter().count();
    if max_size == 0 {
        return Term::NIL;
    }
    let mut hp = arinsal_term::HeapReservation::new(p.heap_mut(), max_size);
    let mut res = Term::NIL;
    for (index, plp1) in blockers.iter().enumerate() {
        let pid = erts_proclist_pid(plp1);
        // A pid already in the result list is not added again.
        if blockers
            .iter()
            .take(index)
            .all(|plp2| erts_proclist_pid(plp2) != pid)
        {
            let pid = pid.to_term().expect("a blocker is a local pid");
            res = arinsal_term::TermBuilder::new(&mut hp).cons(pid, res);
        }
    }
    res
}

/// Release the selected multi-scheduling block if `process` still holds it.
///
/// Port of erts/emulator/beam/erl_process.c:14318-14353 (erts_continue_exit_process,
/// ERTS_CONTINUE_EXIT_BLCKD_MSHED / _NMSHED), OTP-29.1.1.
pub(crate) fn release_multi_scheduling_blocks(
    p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    normal: bool,
) -> bool {
    let flag = if normal {
        arinsal_term::pflags::F_HAVE_BLCKD_NMSCHED
    } else {
        arinsal_term::pflags::F_HAVE_BLCKD_MSCHED
    };
    if !p.heap().has_flag(flag) {
        return false;
    }
    match erts_block_multi_scheduling(p, esdp, false, normal, true) {
        SchedulerSuspendResult::Done
        | SchedulerSuspendResult::DoneMschedBlocked
        | SchedulerSuspendResult::DoneNmschedBlocked => {
            // Both phases clear F_HAVE_BLCKD_MSCHED; the unblock cleared its own flag.
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_HAVE_BLCKD_MSCHED, false)
        }
        result => unreachable!("exiting multi-scheduling blocker returned {result:?}"),
    }
    true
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
            if c_p.heap_mut().abi.flags.intersects(have_block) {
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

/// `suspend_scheduler(esdp)` of any scheduler type, entered with its run queue locked and
/// `ERTS_SSI_FLG_SUSPENDED` or `ERTS_SSI_FLG_MSB_EXEC` set (normal: `ERTS_RUNQ_FLG_SUSPENDED` or
/// `ERTS_RUNQ_FLG_MSB_EXEC`); it returns with the run queue locked. With
/// `ERTS_SSI_FLG_MSB_EXEC` it returns at once when msb_scheduler_type_switch keeps this
/// scheduler executing. A normal scheduler evacuates its run queue (all but scheduler 1) and
/// handles aux work, evacuations and timers between sleeps; a dirty one leaves the dirty
/// active count and only sleeps. Both sleep on the ssi event until `ERTS_SSI_FLG_SUSPENDED` is
/// cleared; a wake while a suspend change is in progress re-runs the online accounting under
/// `schdlr_sspnd.mtx`.
// Port of erts/emulator/beam/erl_process.c:7790-8122 (suspend_scheduler), OTP-29.1.1.
// Out of line, as suspend_scheduler is in erts: erts_schedule's loop keeps only its own state live.
#[inline(never)]
pub(super) fn suspend_scheduler(esdp: &ErtsSchedulerData, rq: &mut run_queue::RqHold<'_>) {
    let ssi = esdp.ssi;
    let managed_thread = &esdp.thr_progress_data;
    let sched_type = esdp.sched_type;
    // erl_process.c:7816-7832 (`switch (sched_type)`: `no = esdp->no` or `esdp->dirty_no`).
    let no = match sched_type {
        SchedulerType::Normal => esdp.no(),
        SchedulerType::DirtyCpu | SchedulerType::DirtyIo => esdp.dirty_no,
    };
    let is_normal_sched = sched_type == SchedulerType::Normal;
    // Port of erts/emulator/beam/erl_process.c:7840-7846 (suspend_scheduler: with
    // ERTS_SSI_FLG_MSB_EXEC, msb_scheduler_type_switch decides under the run-queue lock whether
    // scheduler 1 suspends and lets scheduler 1 of another type execute), OTP-29.1.1.
    if ssi.flags.load(Ordering::Relaxed) & ssi::ERTS_SSI_FLG_MSB_EXEC != 0 {
        debug_assert_eq!(no, 1);
        if !msb_scheduler_type_switch(esdp) {
            return;
        }
    }
    // erl_process.c:7800 (`ErtsStuckBoundProcesses sbp`): the bound processes the
    // evacuations leave here; they rejoin this run queue on resume.
    let mut sbp = run_queue::RunPrioQueue::default();
    // Port of erts/emulator/beam/erl_process.c:7849-7864 (suspend_scheduler), OTP-29.1.1.
    if let Some(kind) = esdp.dirty_kind() {
        dirty_active(kind, -1);
        // Unlike erts: the wake-up of a new entry may have gone to this scheduler, which takes
        // none any more, and it is the only one the entry has. It goes on to the next sleeper;
        // one that is being suspended too passes it on in turn. An entry added from here on
        // finds this scheduler out of the list of sleepers.
        let entries_left = rq.run_queue().has_runnable_work();
        rq.unlock();
        if entries_left {
            esdp.runq().wake_dirty_scheduler();
        }
        esdp.sched_wall_time_change(false);
    } else {
        if no != 1 {
            evacuate_run_queue(rq, &mut sbp);
        }
        rq.unlock();
        // Beyond erts: before the timers are looked at and progress is reported.
        esdp.unread_deadlines.settle(esdp);
        // erts_sched_check_cpu_bind_prep_suspend(esdp).
        erts_sched_check_cpu_bind(esdp, true);
        sched_cpu_bind_main_status(no, false);
        if crate::natives::misc::profile_scheduler_enabled() {
            crate::natives::misc::profile_scheduler_event(no as u32, false);
        }
    }
    let mut curr_online = true;
    let mut resume = ErtsSchdlrSspndResume::default();
    // erl_process.c:7795 (`int thr_prgr_active = 1`): a normal scheduler leaves thread progress
    // and wall-time "working" only when it goes to sleep, and comes back at aux work, an
    // evacuation, a due timer or the resume.
    let mut thr_prgr_active = true;
    // erl_process.c:7816-7832 (`online_flag` of `switch (sched_type)`).
    let online_flag = match sched_type {
        SchedulerType::Normal => SCHDLR_SSPND_CHNG_ONLN,
        SchedulerType::DirtyCpu => SCHDLR_SSPND_CHNG_DCPU_ONLN,
        SchedulerType::DirtyIo => 0,
    };
    let changes = &schdlr_sspnd().changing;
    // Port of erts/emulator/beam/erl_process.c:7866-8093 (suspend_scheduler: the
    // `schdlr_sspnd.mtx` loop), OTP-29.1.1.
    let mut state = schdlr_sspnd().mtx.lock();
    let flgs = ssi::sched_prep_spin_suspended(ssi, ERTS_SSI_FLG_SUSPENDED);
    if flgs & ERTS_SSI_FLG_SUSPENDED != 0 {
        *state.active.get_mut(sched_type) -= 1;
        let mut changing = changes.load(Ordering::Relaxed);
        loop {
            if changing & SCHDLR_SSPND_CHNG_NMSB != 0
                && state.normal_block.ongoing
                && state.active.normal == 1
            {
                changing = changes.fetch_and(!SCHDLR_SSPND_CHNG_NMSB, Ordering::Relaxed)
                    & !SCHDLR_SSPND_CHNG_NMSB;
                let mut pending = std::mem::take(&mut state.normal_block.change_queue);
                for plp in pending.iter() {
                    state.normal_block.blockers.store_last(plp.proclist_copy());
                }
                pending.append(&mut resume.msb);
                resume.msb = pending;
            }
            if changing & SCHDLR_SSPND_CHNG_MSB != 0
                && state.full_block.ongoing
                && state.active.normal == 1
                && state.active.dirty_cpu == 0
                && state.active.dirty_io == 0
            {
                // erl_process.c:7908-7912: begin switching between the scheduler types
                // executing.
                let rq0 = runq(0);
                rq0.set_rq_flag(balance::FLG_MSB_EXEC);
                rq0.scheduler()
                    .ssi
                    .flags
                    .fetch_or(ssi::ERTS_SSI_FLG_MSB_EXEC, Ordering::Relaxed);
                changing = changes.fetch_and(!SCHDLR_SSPND_CHNG_MSB, Ordering::Relaxed)
                    & !SCHDLR_SSPND_CHNG_MSB;
                let mut pending = std::mem::take(&mut state.full_block.change_queue);
                for plp in pending.iter() {
                    state.full_block.blockers.store_last(plp.proclist_copy());
                }
                pending.append(&mut resume.msb);
                resume.msb = pending;
            }
            if changing & online_flag != 0 {
                let st_online = *state.online.get_mut(sched_type);
                let mut changed = false;
                if no > st_online && curr_online {
                    *state.current_online.get_mut(sched_type) -= 1;
                    curr_online = false;
                    changed = true;
                } else if no <= st_online && !curr_online {
                    *state.current_online.get_mut(sched_type) += 1;
                    curr_online = true;
                    changed = true;
                }
                if changed && *state.current_online.get_mut(sched_type) == st_online {
                    changes.fetch_and(!online_flag, Ordering::Relaxed);
                    if sched_type == SchedulerType::Normal {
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
            if curr_online && esdp.ssi.flags.load(Ordering::Acquire) & ERTS_SSI_FLG_SUSPENDED == 0 {
                break;
            }
            drop(state);
            schdlr_sspnd_resume_procs(std::mem::take(&mut resume));
            loop {
                if !is_normal_sched {
                    ssi::suspend_scheduler_sleep(ssi, None, || 0);
                } else {
                    // Port of erts/emulator/beam/erl_process.c:7997-8052 (suspend_scheduler, normal
                    // sleep loop), OTP-29.1.1.
                    let mut aux_work = ssi.aux_work.load(Ordering::Acquire);
                    let evacuate = no != 1 && esdp.runq().has_runnable_work();
                    if aux_work != 0 || evacuate {
                        if !thr_prgr_active {
                            thr_progress::erts_thr_progress_active(managed_thread, true);
                            thr_prgr_active = true;
                            erts_sched_wall_time_change(esdp, true);
                        }
                        if aux_work != 0 {
                            aux_work = handle_aux_work(
                                Some(esdp),
                                &esdp.aux_work_data,
                                &esdp.alcu_blockscan,
                                aux_work,
                                true,
                            );
                        }
                        // `if (aux_work && erts_thr_progress_update(tpd))
                        // erts_thr_progress_leader_update(tpd)`.
                        if aux_work != 0 {
                            thr_progress::scheduler_progress(managed_thread);
                        }
                        if evacuate {
                            rq.lock();
                            evacuate_run_queue(rq, &mut sbp);
                            rq.unlock();
                        }
                    }
                    let timeout_time = if aux_work != 0 {
                        esdp.next_timeout_time()
                    } else {
                        esdp.timer_wheel()
                            .expect("normal scheduler wheel")
                            .check_next_timeout_time(|| {
                                (scheduler_time(esdp, true) / 1_000_000) as i64
                            }) as u64
                    };
                    let mut current_time = scheduler_time(esdp, true);
                    if aux_work == 0 && current_time < timeout_time {
                        if thr_prgr_active {
                            thr_progress::erts_thr_progress_active(managed_thread, false);
                            thr_prgr_active = false;
                            erts_sched_wall_time_change(esdp, false);
                        }
                        thr_progress::erts_thr_progress_prepare_wait(managed_thread);
                        ssi::suspend_scheduler_sleep(
                            ssi,
                            Some((current_time, timeout_time)),
                            || scheduler_time(esdp, true),
                        );
                        thr_progress::erts_thr_progress_finalize_wait(managed_thread);
                        current_time = scheduler_time(esdp, true);
                    }
                    if current_time >= timeout_time {
                        if !thr_prgr_active {
                            thr_progress::erts_thr_progress_active(managed_thread, true);
                            thr_prgr_active = true;
                            erts_sched_wall_time_change(esdp, true);
                        }
                        bump_timers(esdp, current_time);
                    }
                }
                let flgs = ssi::sched_prep_spin_suspended(
                    ssi,
                    ssi::ERTS_SSI_FLG_WAITING | ERTS_SSI_FLG_SUSPENDED,
                );
                if flgs & ERTS_SSI_FLG_SUSPENDED == 0 || changes.load(Ordering::Relaxed) != 0 {
                    break;
                }
            }
            state = schdlr_sspnd().mtx.lock();
            changing = changes.load(Ordering::Relaxed);
        }
        *state.active.get_mut(sched_type) += 1;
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
    drop(state);
    schdlr_sspnd_resume_procs(resume);
    debug_assert!(curr_online);
    // Port of erts/emulator/beam/erl_process.c:8097-8122 (suspend_scheduler resume: dirty
    // wall time, or refresh monotonic time, profile_scheduler(esdp->no, am_active) and re-enter
    // thread progress; lock run queue, non_empty_runq; dirty_active(+1), or re-enqueue stuck
    // bound processes and erts_sched_check_cpu_bind_post_suspend), OTP-29.1.1.
    if !is_normal_sched {
        esdp.sched_wall_time_change(true);
    } else {
        let _ = scheduler_time(esdp, true);
        if crate::natives::misc::profile_scheduler_enabled() {
            crate::natives::misc::profile_scheduler_event(no as u32, true);
        }
        if !thr_prgr_active {
            thr_progress::erts_thr_progress_active(managed_thread, true);
            erts_sched_wall_time_change(esdp, true);
        }
    }
    rq.lock();
    rq.run_queue().non_empty_runq();
    if let Some(kind) = esdp.dirty_kind() {
        dirty_active(kind, 1);
    } else {
        schedule_bound_processes(rq, sbp);
        erts_sched_check_cpu_bind_post_suspend(esdp);
    }
}

impl Scheduler {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// The crash dump prints the numbers of schedulers while it holds the schedulers suspended by
    /// a signal, and one of them may own `schdlr_sspnd.mtx`. Any other thread still waits for the
    /// owner, a dump or not.
    #[test]
    fn the_thread_that_dumps_reads_the_scheduler_counts_without_the_mutex() {
        arinsal_thr_progress::ethread::ethr_ts_event_key_create();
        let limit = std::time::Duration::from_secs(60);
        let owned = schdlr_sspnd().mtx.lock();
        let (counts, dumped) = mpsc::channel();
        let ask = |dumps: bool, counts: mpsc::Sender<_>| {
            std::thread::spawn(move || {
                if dumps {
                    arinsal_thr_progress::erl_init::erts_set_writing_erl_crash_dump();
                }
                counts.send((dumps, erts_schedulers_state())).unwrap();
            })
        };
        let dumping = ask(true, counts.clone());
        let expected = [[0; 3]; 3];
        assert_eq!(dumped.recv_timeout(limit), Ok((true, expected)));
        let running = ask(false, counts);
        assert_eq!(
            dumped.recv_timeout(std::time::Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "a thread that does not dump passed the mutex"
        );
        drop(owned);
        assert_eq!(dumped.recv_timeout(limit), Ok((false, expected)));
        dumping.join().unwrap();
        running.join().unwrap();
    }
}
