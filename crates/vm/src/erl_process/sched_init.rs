// Port of erts/emulator/beam/erl_process.c, OTP-29.1.1.

use super::{
    CONTEXT_REDS_SYS, DIRTY_COUNT, DirtyKind, ERTS_NO_DIRTY_CPU_SCHEDULERS, ERTS_SSI_FLG_SUSPENDED,
    ErtsSchedulerData, ErtsSchedulerSleepInfo, MAX_MAIN_THREADS, SchedulerType, aux_thread,
    aux_work_raw, balance, build_dirty_scheduler_data, build_normal_scheduler_data,
    erts_dirty_cpu_scheduler_ix, erts_dirty_cpu_schedulers, erts_dirty_io_scheduler_ix,
    erts_dirty_io_schedulers, erts_init_scheduler_data, erts_no_schedulers, erts_scheduler_ix,
    misc_aux_work, raw, run_queue, runq_supervisor, schdlr_sspnd, set_wakeup_other_data, ssi,
    suspend_run_queue,
};
use arinsal_alloc::ethread::{ETHR_THR_NAME_MAX, ErtsTid, EthrThrOpts, ethr_thr_create};
use std::ffi::{CString, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// `erts_{,dcpu_,dio_}sched_thread_suggested_stack_size = atoi(arg)` (`-sss*`).
pub(crate) fn erts_sched_set_suggested_stack_size(kind: SchedulerType, kilo_words: usize) {
    ERTS_SCHED_THREAD_SUGGESTED_STACK_SIZE[kind as usize].store(kilo_words, Ordering::Relaxed);
}

/// erl_start's floor on the suggested stack sizes after its argument loop; the defaults are
/// `ERTS_DEFAULT_*SCHED_STACK_SIZE` where no `-sss*` was given.
// Port of erts/emulator/beam/erl_init.c (erl_start, ERTS_SCHED_THREAD_MIN_STACK_SIZE),
// OTP-29.1.1.
pub(crate) fn erts_sched_clamp_suggested_stack_sizes(min: i32) {
    for (slot, default) in ERTS_SCHED_THREAD_SUGGESTED_STACK_SIZE
        .iter()
        .zip(ERTS_DEFAULT_SCHED_STACK_SIZES)
    {
        let size = match slot.load(Ordering::Relaxed) {
            0 => default,
            size => size,
        };
        slot.store(size.max(min as usize), Ordering::Relaxed);
    }
}

/// The three suggested scheduler stack sizes in kilo words.
pub(crate) fn erts_sched_suggested_stack_sizes() -> [usize; 3] {
    std::array::from_fn(|ix| ERTS_SCHED_THREAD_SUGGESTED_STACK_SIZE[ix].load(Ordering::Relaxed))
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

// Emulator-wide scheduling statics initialized once in `erts_init_scheduling`.
// Port of erts/emulator/beam/erl_process.c (`erts_sched_thread_suggested_stack_size`,
// `sched_wakeup_other_params`) and erl_vm.h (`CONTEXT_REDS`), OTP-29.1.1.
static ERTS_CONTEXT_REDS: AtomicU32 = AtomicU32::new(CONTEXT_REDS_SYS);
static ERTS_SCHED_THREAD_SUGGESTED_STACK_SIZE: [AtomicUsize; 3] =
    [const { AtomicUsize::new(0) }; 3];

#[inline(always)]
pub(super) fn context_reds() -> u32 {
    ERTS_CONTEXT_REDS.load(Ordering::Relaxed)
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

/// Handle to the process-wide scheduler state, which lives until the node exits.
pub struct Scheduler {
    started: AtomicBool,
}

impl Scheduler {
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
        // Port of erts/emulator/beam/erl_cpu_topology.c:1705-1708 (erts_init_cpu_topology:
        // `max_main_threads = erts_get_cpu_configured(cpuinfo)`, at most `no_schedulers`),
        // OTP-29.1.1.
        MAX_MAIN_THREADS.store(
            crate::natives::erl_cpu_topology::topology_counts().max_main_threads,
            Ordering::Relaxed,
        );
        let scheduler = Self::build(config, online, dirty_cpu_online);
        assert!(
            ERTS_SCHEDULER.set(scheduler).is_ok(),
            "erts_init_scheduling runs once"
        );
        ERTS_SCHEDULER.get().expect("just initialized")
    }

    pub(super) fn build(mut config: Config, online: usize, dirty_cpu_online: usize) -> Self {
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
        // Port of erts/emulator/beam/erl_process.c (erts_init_scheduling), OTP-29.1.1.
        arinsal_term::erl_process_sys_task::init_proc_sys_task_queues_alloc(workers);
        run_queue::raw::init_run_queues(
            workers,
            config.utilization_balancing,
            config.forced_wakeup_interval.unwrap_or(0),
        );
        misc_aux_work::init_misc_aux_work(sleep_info, workers);
        run_queue::raw::init_migration_paths();
        balance::init_balance_info(online, config.compact_load, config.utilization_balancing);
        let dirty_cpu_ssi = alloc_dirty_sleep_info(dirty_cpu, dirty_cpu_online);
        let dirty_io_ssi = alloc_dirty_sleep_info(dirty_io, dirty_io);
        set_wakeup_other_data();
        schdlr_sspnd().init(workers, online, dirty_cpu, dirty_cpu_online, dirty_io);
        let normal = sleep_info[1..=workers]
            .iter()
            .enumerate()
            .map(|(id, ssi)| build_normal_scheduler_data(id, ssi, workers))
            .collect();
        let dirty_cpu_data = dirty_cpu_ssi
            .iter()
            .enumerate()
            .map(|(index, ssi)| {
                build_dirty_scheduler_data(DirtyKind::Cpu, index, ssi, workers, dirty_cpu)
            })
            .collect();
        let dirty_io_data = dirty_io_ssi
            .iter()
            .enumerate()
            .map(|(index, ssi)| {
                build_dirty_scheduler_data(DirtyKind::Io, index, ssi, workers, dirty_cpu)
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
        // `ethr_tid tid`: a scheduler's id goes to `esdp->tid` (the crash dump's suspend
        // signals); the other threads' ids are dropped as here.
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
            esdp.tid.set(tid);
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
            esdp.tid.set(tid);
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
            esdp.tid.set(tid);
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
