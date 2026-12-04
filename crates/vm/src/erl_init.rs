//! Runtime-system globals set up at boot.
// Port of erts/emulator/beam/erl_init.c, OTP-29.1.1.

use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};

/// `erts_init_process_id` is assigned before system processes and schedulers start.
// Port of erts/emulator/beam/erl_init.c (erts_init_process_id, erl_start), OTP-29.1.1.
static ERTS_INIT_PROCESS_ID: AtomicU64 =
    AtomicU64::new(arinsal_term::ptab::INVALID_PID.tagged_word());

/// Publishes the pid assigned by `erl_first_process_otp`.
pub(crate) fn set_erts_init_process_id(pid: crate::erl_process::Pid) {
    ERTS_INIT_PROCESS_ID.store(pid.word(), Ordering::Relaxed);
    debug_assert!(!pid.is_undefined());
}

/// The tagged pid word of the first process.
pub(crate) fn erts_init_process_id() -> arinsal_term::Term {
    crate::native_hooks::from_raw(ERTS_INIT_PROCESS_ID.load(Ordering::Relaxed))
}

/// Complete an orderly halt once the port table has been reaped.
// Port of erts/emulator/beam/erl_init.c (system_cleanup, erts_flush_exit), OTP-29.1.1.
pub(crate) fn erts_flush_exit() -> ! {
    use std::io::Write;

    arinsal_nif::erts_nif_execute_on_halt();
    crate::drv::flush_async_exit();
    let scheduler = erts_runtime()
        .and_then(|runtime| runtime.scheduler().ok())
        .expect("an orderly halt has a scheduler");
    crate::natives::nif::erts_nif_wait_calls(scheduler.dirty_nif_halt_info());
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    crate::erts_exit(crate::drv::halt::code())
}

/// `DEFAULT_BACKTRACE_SIZE` (error.h).
const DEFAULT_BACKTRACE_SIZE: usize = 8;

/// `int erts_backtrace_depth` (erl_init.c): how many functions a backtrace in an error shows.
/// A plain global in erts, read without ordering; `system_flag(backtrace_depth, N)` (bif.c)
/// stores it.
static ERTS_BACKTRACE_DEPTH: AtomicUsize = AtomicUsize::new(DEFAULT_BACKTRACE_SIZE);

/// `ErtsModifiedTimings` in `global.h`, selected by the read-only-after-init
/// `erts_modified_timing_level` from `erl_init.c`.
#[derive(Clone, Copy)]
struct ErtsModifiedTimings {
    delay_time: u64,
    context_reds: u32,
}

// Port of erts/emulator/beam/erl_init.c:142-173 (modified timing globals and table), OTP-29.1.1.
const ERTS_MODIFIED_TIMINGS: [ErtsModifiedTimings; 10] = [
    ErtsModifiedTimings {
        delay_time: 0,
        context_reds: 4_000,
    },
    ErtsModifiedTimings {
        delay_time: 0,
        context_reds: 3_000,
    },
    ErtsModifiedTimings {
        delay_time: 0,
        context_reds: 2_000,
    },
    ErtsModifiedTimings {
        delay_time: 0,
        context_reds: 3_500,
    },
    ErtsModifiedTimings {
        delay_time: 0,
        context_reds: 1_333,
    },
    ErtsModifiedTimings {
        delay_time: 0,
        context_reds: 3_636,
    },
    ErtsModifiedTimings {
        delay_time: 1,
        context_reds: 1_000,
    },
    ErtsModifiedTimings {
        delay_time: 1,
        context_reds: 2_857,
    },
    ErtsModifiedTimings {
        delay_time: 10,
        context_reds: 800,
    },
    ErtsModifiedTimings {
        delay_time: 10,
        context_reds: 3_428,
    },
];

/// `erts_modified_timing_level`, initialized by `erl_init` before scheduler creation.
static ERTS_MODIFIED_TIMING_LEVEL: AtomicI32 = AtomicI32::new(-1);

/// Set `erts_modified_timing_level` from `erl_start`'s parsed `+T` option.
pub(crate) fn init_modified_timing(level: Option<u8>) {
    let level = level.map_or(-1, |level| {
        assert!(usize::from(level) < ERTS_MODIFIED_TIMINGS.len());
        i32::from(level)
    });
    ERTS_MODIFIED_TIMING_LEVEL.store(level, Ordering::Relaxed);
}

fn modified_timings() -> Option<ErtsModifiedTimings> {
    let level = ERTS_MODIFIED_TIMING_LEVEL.load(Ordering::Relaxed);
    if level < 0 {
        None
    } else {
        Some(ERTS_MODIFIED_TIMINGS[usize::try_from(level).expect("nonnegative timing level")])
    }
}

/// Read `erts_modified_timing_level` for `system_info(modified_timing_level)`.
pub(crate) fn modified_timing_level() -> Option<u8> {
    u8::try_from(ERTS_MODIFIED_TIMING_LEVEL.load(Ordering::Relaxed)).ok()
}

/// Read `ERTS_MODIFIED_TIMING_DELAY` for the `bif.c` spawn BIFs.
pub(crate) fn modified_timing_delay() -> Option<u64> {
    modified_timings().map(|timings| timings.delay_time)
}

/// Read `ERTS_MODIFIED_TIMING_CONTEXT_REDS` when initializing the normal scheduler quantum.
pub(crate) fn modified_timing_context_reds() -> Option<u32> {
    modified_timings().map(|timings| timings.context_reds)
}

/// Reads `erts_backtrace_depth`.
#[inline]
pub(crate) fn erts_backtrace_depth() -> usize {
    ERTS_BACKTRACE_DEPTH.load(Ordering::Relaxed)
}

/// `erts_backtrace_depth = n` (bif.c, system_flag_2); returns the previous depth.
pub(crate) fn set_erts_backtrace_depth(n: usize) -> usize {
    ERTS_BACKTRACE_DEPTH.swap(n, Ordering::Relaxed)
}

/// The node's runtime-system tables that `erl_init` (erl_init.c) creates once per OS process:
/// the process and port tables (`erts_proc`, `erts_port`), `erts_schedulers`, the
/// registered-name table (register.c `process_reg`), the trap exports and the statistics
/// state. erts keeps each as its own global; here they are still fields of one
/// [`crate::process::Runtime`] that lives until `erts_exit`.
static ERTS_RUNTIME: std::sync::OnceLock<&'static crate::process::Runtime> =
    std::sync::OnceLock::new();

/// The runtime-system tables, once `erl_init` built them.
pub(crate) fn erts_runtime() -> Option<&'static crate::process::Runtime> {
    ERTS_RUNTIME.get().copied()
}

/// `erl_init` (erl_init.c): initialises the runtime system in one ordered sequence on the
/// main thread, before any module is loaded and before any scheduler thread exists. Returns
/// the `Vm` handle that loads code and the runtime-system tables.
// Port of erts/emulator/beam/erl_init.c:248 (erl_init), OTP-29.1.1.
pub(crate) fn erl_init(
    root: std::path::PathBuf,
    workers: usize,
    system_flags: crate::natives::sys::SystemFlags,
    debugger_support: bool,
    line_breakpoints: bool,
) -> Result<(crate::Vm, &'static crate::process::Runtime), crate::VmError> {
    use crate::VmError;
    if ERTS_RUNTIME.get().is_some() {
        return Err(VmError::Unsupported(
            "erl_init: the runtime system is already initialised".into(),
        ));
    }
    // Port of erts/emulator/beam/erl_init.c:828, 2232-2246 (+T global initialization), OTP-29.1.1.
    init_modified_timing(arinsal_args::active_emulator_flags().modified_timing_level);
    // The atoms the C initialisers create, in erl_init call order, so that they get the
    // indices erts gives them (flatmap key order, HAMT hash of atom keys).
    crate::boot::erl_init_atoms()?;
    // os_info_init, init_dist, beamfile_init.
    crate::boot::erl_init_global_literals();
    let no_schedulers = workers.max(system_flags.schedulers_total());
    // Port of erl_init.c:262 (erts_bif_unique_init), OTP-29.1.1: its init_magic_ref_tables;
    // the reference counters of init_reference are `arinsal_sched::unique`'s.
    arinsal_alloc::magic_ref::init_magic_ref_tables(no_schedulers);
    crate::trace_bp::configure_debugger(debugger_support, line_breakpoints);
    // erts_code_ix_init and the time/statistics origins, then argv.
    let vm = crate::Vm::new_with_otp_root(root);
    // erts_init_process, erts_ptab_init, init_register_table, init_db, erts_init_io.
    let runtime = crate::process::Runtime::erl_init_tables(no_schedulers, system_flags);
    ERTS_RUNTIME
        .set(runtime)
        .map_err(|_| VmError::Unsupported("erl_init: runtime set twice".into()))?;
    // erts_init_scheduling: run queues and scheduler data; the threads start in erl_start.
    runtime.erts_init_scheduling(workers.max(1))?;
    // Port of erts/emulator/beam/io.c (erts_init_io, init_xports_list_alloc), OTP-29.1.1.
    crate::drv::ports::raw::init_xports_list_alloc(no_schedulers);
    // Port of erts/emulator/beam/erl_init.c:306 (erts_init_async, after erts_init_scheduling),
    // OTP-29.1.1: async ready queues snapshot the initialized thread-progress value.
    crate::drv::erts_init_async(workers.max(1));
    // Port of erl_init.c (erl_start -> erl_init -> erts_init_trace), OTP-29.1.1.
    crate::erl_trace::init_sys_msg_dispatcher(runtime)?;
    // Must be after erts_init_scheduling (erl_init.c:275).
    runtime
        .cpu_topology
        .erts_init_cpu_topology(runtime.scheduler()?)?;
    // Port of erts/emulator/beam/erl_init.c (erl_init), OTP-29.1.1.
    arinsal_alloc::mseg::erts_mseg_late_init();
    // Port of erts/emulator/sys/unix/sys_drivers.c:170 (erl_sys_late_init): the forker is the
    // node's first port.
    crate::spawn_drv::open_forker(runtime)?;
    Ok((vm, runtime))
}

/// Release root used by `open_port({spawn, ...})` children.
static ERTS_ROOT_DIR: std::sync::RwLock<Option<std::path::PathBuf>> = std::sync::RwLock::new(None);

/// Records `ROOTDIR` from erl_start.
pub(crate) fn erts_set_root_dir(root: std::path::PathBuf) {
    let root = (!root.as_os_str().is_empty()).then_some(root);
    *ERTS_ROOT_DIR.write().unwrap_or_else(|e| e.into_inner()) = root;
}

/// `-root`: the release root, or the one the loaded erts ebin directory implies.
pub(crate) fn erts_root_dir() -> Option<std::path::PathBuf> {
    ERTS_ROOT_DIR
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}
