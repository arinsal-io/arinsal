// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    DirtyKind, DirtySchedulerWallTime, ErtsAuxWorkData, ErtsSchedulerSleepInfo, PendingSlot, Pid,
    ProcPtr, ProcRef, Process, SchedWallTime, Scheduler, SchedulerType, SchedulerWallTimeData,
    Term, TimerService, balance, dirty_run_queue, erts_dirty_cpu_schedulers,
    erts_dirty_io_schedulers, raw, run_queue, runq, sched_data_key, set_aux_work_flags_wakeup_tid,
    ssi, ssi_aux_work_flags, thr_progress, twheel, unique,
};
use std::cell::Cell;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

// Port of erts/emulator/beam/erl_gc.h (ErtsGCInfo), OTP-29.1.1.
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct ErtsGcInfo {
    pub(super) reclaimed: u64,
    pub(super) garbage_cols: u64,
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
    pub(super) registers: crate::process::SchedulerData,
    /// `esdp->timer_wheel`: the normal scheduler's timer wheel. Dirty schedulers have no wheel.
    pub timer_wheel: Cell<Option<&'static twheel::TimerWheel>>,
    /// `esdp->next_tmo_ref`: reference into the wheel's cached native monotonic deadline.
    pub next_tmo_ref: Cell<Option<&'static Cell<i64>>>,
    /// `esdp->timer_service`, set before managed-thread registration on a normal scheduler.
    pub(super) timer_service: Cell<Option<&'static TimerService>>,
    /// `match_pseudo_process`: the scheduler-local match-specification process, created by
    /// the first match program run on this scheduler; the thread's `match_pseudo_process_key`
    /// owns it.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.match_pseudo_process) and
    // erl_db_util.c (get_match_pseudo_process), OTP-29.1.1.
    match_pseudo_process: Cell<*mut crate::db::match_spec::ErtsMatchPseudoProcess>,
    /// `esdp->thr_progress_data`: written by the managed-thread registration of a normal
    /// scheduler in `worker_loop`; a dirty scheduler never registers it.
    pub(super) thr_progress_data: thr_progress::ErtsThrPrgrData,
    /// `esdp->ssi`: scheduler sleep info, shared with threads that wake this scheduler.
    pub ssi: &'static ssi::ErtsSchedulerSleepInfo,
    /// `esdp->current_process`: the process this scheduler runs (`NULL` when none).
    // Port of erts/emulator/beam/erl_process.h:698 (`ErtsSchedulerData_.current_process`), OTP-29.1.1.
    pub current_process: Cell<*mut Process>,
    /// `esdp->free_process`: the process that finished or yielded its exit after leaving the
    /// process table, until its schedule-out. Other threads read it under `rq`'s lock.
    // Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData_.free_process`), OTP-29.1.1.
    free_process: AtomicPtr<Process>,
    /// `esdp->tid`: the scheduler's thread, written by its creator in
    /// `erts_start_schedulers`; only the crash dump's suspend signals read it.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.tid), OTP-29.1.1.
    pub(crate) tid: Cell<arinsal_alloc::ethread::ErtsTid>,
    /// `esdp->type`: scheduler type.
    pub sched_type: SchedulerType,
    /// `esdp->no`: 1-based number of a normal scheduler; 0 on a dirty scheduler.
    // Port of erts/emulator/beam/erl_process.h:700 (`ErtsSchedulerData_.no`), OTP-29.1.1.
    pub(crate) no: usize,
    /// `esdp->dirty_no`: 1-based number of a dirty scheduler within its type; 0 on a normal
    /// scheduler.
    // Port of erts/emulator/beam/erl_process.h:701 (`ErtsSchedulerData_.dirty_no`), OTP-29.1.1.
    pub(crate) dirty_no: usize,
    /// `esdp->flxctr_slot_no`, assigned by the decentralized counter group callback.
    pub flxctr_slot_no: Cell<u32>,
    /// The environment of the dirty NIF running on this scheduler (`NULL` when none). A normal
    /// scheduler's is in its register file: [`ErtsSchedulerData::current_nif`] is erts' field.
    // Port of erts/emulator/beam/erl_process.h:703 (`ErtsSchedulerData_.current_nif`), OTP-29.1.1.
    pub dirty_nif: Cell<*const arinsal_nif::ErlNifEnv>,
    /// `esdp->current_port`: the port executing on this scheduler (`NULL` when none).
    // Port of erts/emulator/beam/erl_process.h:705 (`ErtsSchedulerData_.current_port`), OTP-29.1.1.
    pub current_port: Cell<*const crate::drv::PortStruct>,
    /// `esdp->run_queue`: this scheduler's own run queue in `erts_aligned_run_queues`.
    // Port of erts/emulator/beam/erl_process.h:706 (`ErtsSchedulerData_.run_queue`), OTP-29.1.1.
    pub(super) run_queue: &'static run_queue::ErtsRunQueue,
    /// `esdp->virtual_reds`: reductions charged toward the context switch budget without
    /// executing work.
    pub virtual_reds: Cell<u32>,
    /// `cpu_id` from erl_process.h is negative when the scheduler is unbound.
    pub(super) cpu_id: Cell<i32>,
    /// `esdp->aux_work_data`: scheduler-owned auxiliary work.
    pub aux_work_data: ErtsAuxWorkData,
    /// `esdp->aux_work_data.alloc_data`: per-thread delayed-dealloc allocator table.
    // Port of erts/emulator/beam/erl_process.h:566 (`ErtsAuxWorkData.alloc_data`), OTP-29.1.1:
    // `ErtsAuxWorkData` is defined in `arinsal_erts_process`, below `arinsal_alloc`.
    /// `esdp->aux_work_data.yield.alcu_blockscan`: per-scheduler yielding blockscan queue.
    // Port of erts/emulator/beam/erl_process.h:600 (`ErtsAuxWorkData.yield.alcu_blockscan`),
    // OTP-29.1.1.
    pub(super) alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData,
    /// Whether a look at the free blocks of the scheduler's allocators is under way or timed:
    /// its next step, or the look after it, is on the timer wheel.
    // Beyond erts (docs/runtime/resident-memory.md).
    pub(super) free_pages_look: Cell<bool>,
    /// `esdp->last_monotonic_time`, in the native nanosecond unit.
    pub last_monotonic_time: Cell<u64>,
    /// `esdp->last_os_monotonic_time`, in raw OS monotonic nanoseconds (`ERTS_CHECK_MONOTONIC_TIME`).
    pub last_os_monotonic_time: Cell<i64>,
    /// `esdp->check_time_reds`, reset by a monotonic clock read.
    pub check_time_reds: Cell<u32>,
    /// Beyond erts: when the periodic part of `erts_schedule` is due.
    pub(crate) duties: super::sched_duties::SchedDuties,
    /// Beyond erts: how the scheduler's waits in the pollset ended.
    pub(super) poll_wakes: super::poll_spin::PollWakes,
    /// Beyond erts: the receive timers armed here since the clock was read for them.
    pub(crate) unread_deadlines: super::timer::UnreadDeadlines,
    /// `esdp->thr_id`, `esdp->unique` and `esdp->ref`.
    pub ref_unique: unique::SchedRefUnique,
    /// `esdp->nif_select_fds`: descriptors whose NIF read signals this scheduler has converted
    /// to messages.
    pub nif_select_fds: [Cell<std::os::fd::RawFd>; 5],
    /// `esdp->pending_signal`: held process monitor on a normal scheduler.
    // Port of erts/emulator/beam/erl_process.h:729-735 (`ErtsSchedulerData_.pending_signal`), OTP-29.1.1.
    pub(crate) pending_signal: PendingSlot,
    /// `esdp->reductions`: cumulative reductions charged to the scheduler.
    pub reductions: AtomicU64,
    /// `esdp->rand_state`: the scheduler's local random state.
    pub rand_state: Cell<u64>,
    /// `esdp->io`: bytes this scheduler passed to (`out`) and from (`in`) port drivers, read
    /// by `reply_io_bytes` on the owning scheduler.
    // Port of erts/emulator/beam/erl_process.h:722-725 (`ErtsSchedulerData_.io`), OTP-29.1.1.
    pub(crate) io: ErtsSchedIo,
    /// `sched_wall_time` of this scheduler.
    // Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData.sched_wall_time), OTP-29.1.1.
    pub(super) sched_wall_time: SchedulerWallTimeData,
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
    /// Beyond erts: `c_p->current` samples for the optimizing tier's hotness, taken at
    /// schedule-out and counted by this scheduler's aux work.
    pub(crate) tier2_samples: Option<Box<arinsal_tier2_rt::SampleRing>>,
    /// Beyond erts: the exports the processes on this scheduler applied last; `None` on a dirty
    /// scheduler, which runs no Erlang code.
    pub(crate) applied_exports: Option<Box<crate::export::AppliedExports>>,
}

/// `esdp->io` of one scheduler: owner-only counters, as erts' plain `Uint64` fields.
// Port of erts/emulator/beam/erl_process.h:722-725 (`ErtsSchedulerData_.io`), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct ErtsSchedIo {
    out: Cell<u64>,
    in_: Cell<u64>,
}

impl ErtsSchedIo {
    /// `esdp->io.out += size`.
    #[inline(always)]
    pub(crate) fn add_out(&self, size: u64) {
        self.out.set(self.out.get().wrapping_add(size));
    }

    /// `esdp->io.in += size`.
    #[inline(always)]
    pub(crate) fn add_in(&self, size: u64) {
        self.in_.set(self.in_.get().wrapping_add(size));
    }

    /// `(esdp->io.in, esdp->io.out)`.
    pub(crate) fn read(&self) -> (u64, u64) {
        (self.in_.get(), self.out.get())
    }
}

/// `esdp->registers`: the register block of the scheduler whose data is `esdp`.
// Port of erts/emulator/beam/erl_process.h (ErtsSchedulerData_.registers) and erl_process.c
// (init_scheduler_data: `esdp->registers = ...`), OTP-29.1.1.
#[inline(always)]
pub fn erts_sched_registers(esdp: &ErtsSchedulerData) -> &crate::process::SchedulerData {
    &esdp.registers
}

impl ErtsSchedulerData {
    /// `esdp->current_nif`: the NIF environment running on this scheduler (`NULL` when none).
    // Port of erts/emulator/beam/erl_process.h:703 (`ErtsSchedulerData_.current_nif`), OTP-29.1.1.
    pub fn current_nif(&self) -> *const arinsal_nif::ErlNifEnv {
        let env = self.registers.running_nif_env();
        if env.is_null() {
            self.dirty_nif.get()
        } else {
            env
        }
    }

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
    pub(super) fn timer_wheel(&self) -> Option<&'static twheel::TimerWheel> {
        self.timer_wheel.get()
    }

    /// `esdp->timer_service`, NULL (`None`) on a dirty scheduler.
    #[inline(always)]
    pub(crate) fn timer_service(&self) -> Option<&'static TimerService> {
        self.timer_service.get()
    }

    /// `erts_next_timeout_time(esdp->next_tmo_ref)`.
    #[inline(always)]
    pub(super) fn next_timeout_time(&self) -> u64 {
        self.next_tmo_ref
            .get()
            .expect("normal scheduler deadline")
            .get() as u64
    }

    /// `Some(self)` on a normal scheduler (`is_normal_sched`), `None` on a dirty scheduler.
    #[inline(always)]
    pub(crate) fn as_normal(&self) -> Option<&Self> {
        (!self.sched_type.is_dirty()).then_some(self)
    }

    /// `read_dirty_sched_wall_time` reads only the dirty scheduler's atomic counters.
    pub(super) fn dirty_wall_time(&self) -> &DirtySchedulerWallTime {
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

    /// `init_aux_work_data(&esdp->aux_work_data, esdp, ...)`: `awdp->esdp = esdp` once the
    /// scheduler data is in its permanent place.
    // Port of erts/emulator/beam/erl_process.c:5935,6078 (init_aux_work_data from
    // init_scheduler_data), OTP-29.1.1.
    pub(crate) fn init_aux_work_data_esdp(&'static self) {
        self.aux_work_data.set_esdp(&self.thr_progress_data);
    }

    /// Initialize `esdp->rand_state` after the scheduler data reaches its final stack address.
    // Port of erts/emulator/beam/erl_process.c:6083 (init_scheduler_data), OTP-29.1.1.
    #[inline]
    pub(super) fn initialize_random_state(&self) {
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
        self.no
    }

    /// The dirty run queue type of `esdp->type`; `None` on a normal scheduler.
    #[inline]
    pub(crate) fn dirty_kind(&self) -> Option<DirtyKind> {
        match self.sched_type {
            SchedulerType::Normal => None,
            SchedulerType::DirtyCpu => Some(DirtyKind::Cpu),
            SchedulerType::DirtyIo => Some(DirtyKind::Io),
        }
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

// Port of erts/emulator/beam/erl_process.c (init_scheduler_data), OTP-29.1.1.
pub(super) fn build_normal_scheduler_data(
    id: usize,
    ssi: &'static ErtsSchedulerSleepInfo,
    workers: usize,
) -> ErtsSchedulerData {
    let aux_work_data = ErtsAuxWorkData::new(id + 1, ssi, ssi::aligned_sched_sleep_info().len());
    ErtsSchedulerData {
        no: id + 1,
        sched_type: SchedulerType::Normal,
        flxctr_slot_no: Cell::new(0),
        current_process: Cell::new(std::ptr::null_mut()),
        free_process: AtomicPtr::new(std::ptr::null_mut()),
        dirty_nif: Cell::new(std::ptr::null()),
        current_port: Cell::new(std::ptr::null()),
        ref_unique: unique::SchedRefUnique::new_normal(id as u32 + 1),
        worker_count: workers,
        // init_scheduler_data: erts_init_atom_cache_map(&esdp->atom_cache_map).
        atom_cache_map: arinsal_external::dist::ErtsAtomCacheMap::default(),
        tier2_samples: Some(Box::new(arinsal_tier2_rt::SampleRing::new())),
        applied_exports: Some(Box::new(crate::export::AppliedExports::new())),
        virtual_reds: Cell::new(0),
        rand_state: Cell::new(0),
        nif_select_fds: [const { Cell::new(-1) }; 5],
        reductions: AtomicU64::new(0),
        // init_scheduler_data: esdp->io.out = 0; esdp->io.in = 0.
        io: ErtsSchedIo::default(),
        last_monotonic_time: Cell::new(0),
        last_os_monotonic_time: Cell::new(i64::MIN),
        check_time_reds: Cell::new(0),
        duties: Default::default(),
        poll_wakes: Default::default(),
        unread_deadlines: super::timer::UnreadDeadlines::new(),
        ssi,
        aux_work_data,
        timer_wheel: Cell::new(None),
        next_tmo_ref: Cell::new(None),
        alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData::new(),
        free_pages_look: Cell::new(false),
        timer_service: Cell::new(None),
        gc_info: Cell::default(),
        match_pseudo_process: Cell::new(std::ptr::null_mut()),
        // Port of erts/emulator/beam/erl_process.c:826 (init_sched_wall_time), OTP-29.1.1.
        sched_wall_time: SchedulerWallTimeData::Normal(Cell::new(SchedWallTime {
            need: balance::utilization_balancing(),
            ..SchedWallTime::default()
        })),
        thr_progress_data: thr_progress::ErtsThrPrgrData::new_esdp(),
        pending_signal: PendingSlot::default(),
        // init_scheduler_data: `esdp->dirty_no = 0` on a normal scheduler.
        dirty_no: 0,
        tid: Cell::new(0),
        dirty_nif_halt_info: AtomicU32::new(0),
        run_queue: runq(id),
        registers: crate::process::SchedulerData::default(),
        cpu_id: Cell::new(-1),
    }
}

// Port of erts/emulator/beam/erl_process.c (init_scheduler_data), OTP-29.1.1.
pub(super) fn build_dirty_scheduler_data(
    kind: DirtyKind,
    index: usize,
    ssi: &'static ErtsSchedulerSleepInfo,
    workers: usize,
    dirty_cpu_schedulers: usize,
) -> ErtsSchedulerData {
    // CPU IDs follow normal schedulers; IO IDs follow CPU ones.
    let normal_schedulers = unique::normal_scheduler_count();
    let thr_id = normal_schedulers
        + match kind {
            DirtyKind::Cpu => index as u32 + 1,
            DirtyKind::Io => dirty_cpu_schedulers as u32 + index as u32 + 1,
        };
    ErtsSchedulerData {
        no: 0,
        sched_type: kind.into(),
        flxctr_slot_no: Cell::new(0),
        current_process: Cell::new(std::ptr::null_mut()),
        free_process: AtomicPtr::new(std::ptr::null_mut()),
        dirty_nif: Cell::new(std::ptr::null()),
        current_port: Cell::new(std::ptr::null()),
        ref_unique: unique::SchedRefUnique::new_dirty(thr_id),
        worker_count: workers,
        // init_scheduler_data: erts_init_atom_cache_map(&esdp->atom_cache_map).
        atom_cache_map: arinsal_external::dist::ErtsAtomCacheMap::default(),
        tier2_samples: None,
        applied_exports: None,
        virtual_reds: Cell::new(0),
        rand_state: Cell::new(0),
        nif_select_fds: [const { Cell::new(-1) }; 5],
        reductions: AtomicU64::new(0),
        // init_scheduler_data: esdp->io.out = 0; esdp->io.in = 0.
        io: ErtsSchedIo::default(),
        last_monotonic_time: Cell::new(0),
        last_os_monotonic_time: Cell::new(i64::MIN),
        check_time_reds: Cell::new(0),
        duties: Default::default(),
        poll_wakes: Default::default(),
        unread_deadlines: super::timer::UnreadDeadlines::new(),
        ssi,
        aux_work_data: ErtsAuxWorkData::new(thr_id as usize, ssi, 0),
        timer_wheel: Cell::new(None),
        next_tmo_ref: Cell::new(None),
        alcu_blockscan: crate::natives::erts_debug::ErtsAlcuBlockscanYieldData::new(),
        free_pages_look: Cell::new(false),
        timer_service: Cell::new(None),
        gc_info: Cell::default(),
        match_pseudo_process: Cell::new(std::ptr::null_mut()),
        sched_wall_time: SchedulerWallTimeData::Dirty(DirtySchedulerWallTime::new()),
        thr_progress_data: thr_progress::ErtsThrPrgrData::new_esdp(),
        pending_signal: PendingSlot::default(),
        // init_scheduler_data: `esdp->no = 0; esdp->dirty_no = (Uint) num`.
        dirty_no: index + 1,
        tid: Cell::new(0),
        // erl_nif.c:5397-5404 (erts_nif_sched_init).
        dirty_nif_halt_info: AtomicU32::new(0),
        run_queue: dirty_run_queue(kind),
        registers: crate::process::schedule::dirty_scheduler_data(),
        cpu_id: Cell::new(-1),
    }
}

/// Configured normal scheduler count, one per normal run queue.
// Port of erts/emulator/beam/erl_process.c (erts_no_schedulers, erts_no_run_queues), OTP-29.1.1.
pub(crate) fn erts_no_schedulers() -> usize {
    balance::no_run_queues()
}

impl Scheduler {
    /// Number of dirty CPU and dirty I/O scheduler threads.
    pub fn dirty_scheduler_counts(&self) -> (usize, usize) {
        (
            erts_dirty_cpu_schedulers().len(),
            erts_dirty_io_schedulers().len(),
        )
    }
}

impl Scheduler {
    /// Return the number of scheduler workers owned by this runtime.
    pub fn worker_count(&self) -> usize {
        erts_no_schedulers()
    }
}

impl Scheduler {
    /// Return the configured number of normal scheduler workers.
    pub fn scheduler_count(&self) -> usize {
        erts_no_schedulers()
    }
}
