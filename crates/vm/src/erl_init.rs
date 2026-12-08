//! Runtime-system globals set up at boot.
// Port of erts/emulator/beam/erl_init.c, OTP-29.1.1.

use arinsal_beamops::CoverageMode;
use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};

// Port of erts/emulator/beam/erl_init.c (global GC defaults), OTP-29.1.1.
pub(crate) static H_MIN_SIZE: AtomicI32 = AtomicI32::new(233);
pub(crate) static BIN_VH_MIN_SIZE: AtomicI32 = AtomicI32::new(46_422);
pub(crate) static H_MAX_SIZE: AtomicU64 = AtomicU64::new(0);
pub(crate) static H_MAX_FLAGS: AtomicU64 = AtomicU64::new(crate::process::MaxHeap::DEFAULT_FLAGS);
pub(crate) static ERTS_MAX_GEN_GCS: AtomicU32 = AtomicU32::new(u16::MAX as u32);

// Port of erts/emulator/beam/erl_init.c (erl_start, erl_init), OTP-29.1.1.
fn init_heap_defaults() {
    let emulator = arinsal_args::active_emulator_flags();
    if let Some(words) = emulator.min_heap_size {
        H_MIN_SIZE.store(
            arinsal_term::erts_next_heap_size(words as usize, 0) as i32,
            Ordering::Relaxed,
        );
    }
    if let Some(words) = emulator.min_binary_heap_size {
        BIN_VH_MIN_SIZE.store(
            arinsal_term::erts_next_heap_size(words as usize, 0) as i32,
            Ordering::Relaxed,
        );
    }
    if let Some(words) = emulator.max_heap_size {
        H_MAX_SIZE.store(words, Ordering::Relaxed);
    }
    let mut limit = crate::process::MaxHeap::default();
    limit.kill = emulator.max_heap_kill.unwrap_or(limit.kill);
    limit.log = emulator.max_heap_error_logger.unwrap_or(limit.log);
    limit.include_shared_binaries = emulator
        .max_heap_include_binaries
        .unwrap_or(limit.include_shared_binaries);
    H_MAX_FLAGS.store(limit.flags(), Ordering::Relaxed);
    if let Ok(value) = std::env::var("ERL_FULLSWEEP_AFTER") {
        ERTS_MAX_GEN_GCS.store(
            u32::from(arinsal_args::atoi(&value) as u16),
            Ordering::Relaxed,
        );
    }
}

// Port of erts/emulator/beam/erl_init.c (erts_coverage_mode), OTP-29.1.1.
static ERTS_COVERAGE_MODE: AtomicU8 = AtomicU8::new(CoverageMode::None as u8);

/// Coverage compiled into subsequently loaded modules.
pub(crate) fn erts_coverage_mode() -> CoverageMode {
    match ERTS_COVERAGE_MODE.load(Ordering::Relaxed) {
        0 => CoverageMode::None,
        1 => CoverageMode::Function,
        2 => CoverageMode::FunctionCounters,
        3 => CoverageMode::Line,
        4 => CoverageMode::LineCounters,
        _ => unreachable!("invalid coverage mode"),
    }
}

/// Change the coverage model used by the loader.
pub(crate) fn set_erts_coverage_mode(mode: CoverageMode) {
    ERTS_COVERAGE_MODE.store(mode as u8, Ordering::Relaxed);
}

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
    crate::drv::erts_exit_flush_async();
    let scheduler =
        crate::erl_process::erts_scheduler_if_started().expect("an orderly halt has a scheduler");
    crate::natives::nif::erts_nif_wait_calls(scheduler.dirty_nif_halt_info());
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    crate::erts_exit(crate::drv::halt::code())
}

/// `DEFAULT_BACKTRACE_SIZE` (error.h).
const DEFAULT_BACKTRACE_SIZE: i32 = 8;

/// `int erts_backtrace_depth` (erl_init.c): how many functions a backtrace in an error shows.
/// A plain global in erts, read without ordering; `system_flag(backtrace_depth, N)` (bif.c)
/// stores it.
static ERTS_BACKTRACE_DEPTH: AtomicI32 = AtomicI32::new(DEFAULT_BACKTRACE_SIZE);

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
pub(crate) fn erts_backtrace_depth() -> i32 {
    ERTS_BACKTRACE_DEPTH.load(Ordering::Relaxed)
}

/// `erts_backtrace_depth = n` (bif.c, system_flag_2); returns the previous depth.
pub(crate) fn set_erts_backtrace_depth(n: i32) -> i32 {
    ERTS_BACKTRACE_DEPTH.swap(n, Ordering::Relaxed)
}

/// Whether `erl_init` has initialized the runtime-system tables in this OS process.
// Port of erts/emulator/beam/erl_init.c (erl_init), OTP-29.1.1.
static ERTS_INITIALIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether `erl_init` has run in this OS process.
#[inline(always)]
pub(crate) fn erts_is_initialized() -> bool {
    ERTS_INITIALIZED.load(Ordering::Acquire)
}

/// The `+fn` and `+pc` switches of `erl_start`'s argument loop, applied before `erl_init`
/// reads them in `erts_init_sys_common_misc` and `io:printable_range/0`.
// Port of erts/emulator/beam/erl_init.c:1370-1383, 1405-1468 (erl_start: -pc, -fn), OTP-29.1.1.
fn set_filename_and_printable_flags(flags: &arinsal_args::EmulatorFlags) {
    use crate::erl_sys_common_misc as misc;
    if let Some(unicode) = flags.printable_unicode {
        misc::erts_set_printable_characters(if unicode {
            misc::ERL_PRINTABLE_CHARACTERS_UNICODE
        } else {
            misc::ERL_PRINTABLE_CHARACTERS_LATIN1
        });
    }
    let Some(arg) = flags.filename_encoding.as_deref() else {
        return;
    };
    let mut chars = arg.chars();
    let encoding = match chars.next() {
        Some('u') => misc::ERL_FILENAME_UTF8,
        Some('l') => misc::ERL_FILENAME_LATIN1,
        Some('a') => misc::ERL_FILENAME_UNKNOWN,
        _ => unreachable!("arinsal_args admits only +fnu, +fnl and +fna"),
    };
    // `+fnl` takes no warning type: erl_init.c passes the default.
    let warning = match (encoding, chars.next()) {
        (misc::ERL_FILENAME_LATIN1, _) | (_, None | Some('w')) => {
            misc::ERL_FILENAME_WARNING_WARNING
        }
        (_, Some('i')) => misc::ERL_FILENAME_WARNING_IGNORE,
        (_, Some('e')) => misc::ERL_FILENAME_WARNING_ERROR,
        _ => unreachable!("arinsal_args admits only the w, i and e warning types"),
    };
    misc::erts_set_user_requested_filename_encoding(encoding, warning);
}

/// `erl_init` (erl_init.c): initialises the runtime system in one ordered sequence on the
/// main thread, before any module is loaded and before any scheduler thread exists. Returns
/// the `Vm` handle that loads code.
// Port of erts/emulator/beam/erl_init.c:248 (erl_init), OTP-29.1.1.
pub(crate) fn erl_init(
    root: std::path::PathBuf,
    workers: usize,
    scheduler_counts: (usize, usize, usize, usize),
    debugger_support: bool,
    line_breakpoints: bool,
) -> Result<crate::Vm, crate::VmError> {
    use crate::VmError;
    if ERTS_INITIALIZED.swap(true, Ordering::AcqRel) {
        return Err(VmError::Unsupported(
            "erl_init: the runtime system is already initialised".into(),
        ));
    }
    // Port of erts/emulator/beam/erl_init.c:828, 2232-2246 (+T global initialization), OTP-29.1.1.
    let flags = arinsal_args::active_emulator_flags();
    // Port of erts/emulator/beam/erl_init.c:1715-1726 (+JDdump: erts_jit_asm_dump),
    // OTP-29.1.1.
    arinsal_beamops::ERTS_JIT_ASM_DUMP.store(flags.jit_asm_dump, Ordering::Relaxed);
    init_modified_timing(flags.modified_timing_level);
    set_filename_and_printable_flags(&flags);
    crate::erl_process::init_default_spo_flags(&flags);
    // Port of erts/emulator/beam/erl_init.c:264 (erts_init_time -> erts_init_time_sup),
    // OTP-29.1.1. `erts_init_sys_time_sup` ran earlier in `early_init`.
    let time_warp_mode = match flags.time_warp {
        Some(arinsal_args::TimeWarp::None) => crate::erl_time_sup::ErtsTimeWarpMode::NoTimeWarp,
        Some(arinsal_args::TimeWarp::Single) => {
            crate::erl_time_sup::ErtsTimeWarpMode::SingleTimeWarp
        }
        Some(arinsal_args::TimeWarp::Multi) | None => {
            crate::erl_time_sup::ErtsTimeWarpMode::MultiTimeWarp
        }
    };
    let time_correction = flags.time_correction.unwrap_or(true);
    crate::erl_time_sup::erts_init_time_sup(time_correction, time_warp_mode);
    // Port of erts/emulator/beam/erl_init.c:265 (erts_init_sys_common_misc), OTP-29.1.1.
    crate::erl_sys_common_misc::erts_init_sys_common_misc();
    // Port of erts/emulator/beam/erl_init.c:260, 285 (init_global_literals, init_atom_table),
    // OTP-29.1.1.
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    // The atoms the C initialisers create, in erl_init call order, so that they get the
    // indices erts gives them (flatmap key order, HAMT hash of atom keys).
    crate::boot::erl_init_atoms()?;
    // os_info_init, init_dist.
    crate::boot::erl_init_global_literals();
    crate::natives::erl_cpu_topology::erts_early_init_cpu_topology();
    // Port of erl_init.c:262 (erts_bif_unique_init), OTP-29.1.1: its init_magic_ref_tables;
    // the reference counters of init_reference are `crate::unique`'s.
    arinsal_alloc::magic_ref::init_magic_ref_tables(workers);
    crate::erl_process::erts_init_process(
        arinsal_term::ptab::process_table_layout().max(),
        workers.max(1),
    );
    crate::trace_bp::configure_debugger(debugger_support, line_breakpoints);
    // Port of erts/emulator/beam/erl_init.c:283-308 (erts_code_ix_init, init_export_table,
    // init_module_table, init_register_table, beamasm_init, init_emulator, init_load ->
    // beam_catches_init), OTP-29.1.1.
    let vm = crate::Vm::new_with_otp_root(root);
    crate::export::init_export_table();
    crate::module::init_module_table();
    crate::register::init_register_table();
    crate::beam_jit_main::beamasm_init();
    crate::beam_jit_main::init_emulator();
    crate::beam_catches::beam_catches_init();
    // init_db, erts_init_bif, erts_init_bif_re, erts_init_unicode, erts_delay_trap.
    crate::process::erl_init_tables(workers);
    // erts_init_scheduling: run queues and scheduler data; the threads start in erl_start.
    let scheduler = crate::process::erts_init_scheduling(workers, scheduler_counts);
    // Port of erts/emulator/beam/erl_init.c:274 (erts_late_init_time_sup), OTP-29.1.1.
    crate::erl_time_sup::erts_late_init_time_sup();
    // Must be after erts_init_scheduling and before the trace list lock is initialized.
    crate::natives::erl_cpu_topology::erts_init_cpu_topology(scheduler)?;
    init_heap_defaults();
    crate::natives::erl_debugger::erts_init_debugger();
    // Port of erts/emulator/beam/erl_init.c (erl_start, erl_init -> erts_beam_bif_load_init).
    let outstanding_limit = arinsal_args::active_emulator_flags()
        .outstanding_system_requests_limit
        .unwrap_or(2 * workers.max(1) as u64);
    crate::natives::code::init_outstanding_system_requests_limit(outstanding_limit);
    // Port of erts/emulator/beam/erl_init.c:306 (erts_init_async, after erts_init_scheduling),
    // OTP-29.1.1: async ready queues snapshot the initialized thread-progress value.
    // Port of erl_init.c:303-304 (erts_init_node_tables, init_dist), OTP-29.1.1.
    crate::node_tables::erts_init_node_tables();
    crate::node_tables::init_dist();
    // Port of erl_init.c (erl_init: erl_drv_thr_init), OTP-29.1.1.
    arinsal_drv::erl_drv_thread::erl_drv_thr_init();
    crate::drv::erts_init_async(workers.max(1));
    crate::port::erts_init_io(workers);
    // Port of erl_init.c (erl_start -> erl_init -> erts_init_trace), OTP-29.1.1.
    crate::erl_trace::erts_init_trace();
    // Port of erts/emulator/beam/erl_init.c (erl_init), OTP-29.1.1.
    arinsal_alloc::mseg::erts_mseg_late_init();
    // Port of erts/emulator/sys/unix/sys_drivers.c:170 (erl_sys_late_init): the forker is the
    // node's first port.
    crate::spawn_drv::open_forker()?;
    // Port of erl_init.c:327 (erl_init -> erl_nif_init), OTP-29.1.1.
    crate::natives::erl_nif::erl_nif_init();
    // Port of erl_init.c:329 (erl_init -> beamfile_init), OTP-29.1.1.
    arinsal_beam::beamfile_init();
    Ok(vm)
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
