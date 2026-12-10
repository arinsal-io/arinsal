//! Runtime-system globals set up at boot.
// Port of erts/emulator/beam/erl_init.c, OTP-29.1.1.

use arinsal_beamops::CoverageMode;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};

pub(crate) mod c_scan;
mod early_init;
mod erl_start;

#[cfg(test)]
pub(crate) use early_init::early_init;
pub use erl_start::erl_start;
pub(crate) use erl_start::{ERTS_NODE_TAB_DELAY_GC_INFINITY, erl_start_init};

// Port of erts/emulator/beam/erl_init.c (no_schedulers, no_schedulers_online,
// no_dirty_cpu_schedulers, no_dirty_cpu_schedulers_online, no_dirty_io_schedulers), OTP-29.1.1:
// the counts `early_init` derives from `-S`, `-SP`, `-SDcpu`, `-SDPcpu` and `-SDio`.
pub(crate) static NO_SCHEDULERS: AtomicUsize = AtomicUsize::new(1);
pub(crate) static NO_SCHEDULERS_ONLINE: AtomicUsize = AtomicUsize::new(1);
pub(crate) static NO_DIRTY_CPU_SCHEDULERS: AtomicUsize = AtomicUsize::new(1);
pub(crate) static NO_DIRTY_CPU_SCHEDULERS_ONLINE: AtomicUsize = AtomicUsize::new(1);
pub(crate) static NO_DIRTY_IO_SCHEDULERS: AtomicUsize = AtomicUsize::new(10);

// Port of erts/emulator/sys/unix/sys.c (ignore_break, replace_intr), set by erl_start's `-B`.
pub(crate) static IGNORE_BREAK: AtomicBool = AtomicBool::new(false);
pub(crate) static REPLACE_INTR: AtomicBool = AtomicBool::new(false);

/// `erts_compat_rel` (erl_init.c, `-R`): the compatibility release, `this_rel_num()` unless
/// given; `erlang:system_info(compat_rel)` reads it.
pub(crate) static ERTS_COMPAT_REL: AtomicI32 = AtomicI32::new(0);

/// `erts_halt_flush_timeout` (erl_init.c, `-zhft`): milliseconds, negative for infinity.
pub(crate) static ERTS_HALT_FLUSH_TIMEOUT: AtomicI64 = AtomicI64::new(-1);

// Port of erts/emulator/beam/erl_init.c (global GC defaults), OTP-29.1.1.
pub(crate) static H_MIN_SIZE: AtomicI32 = AtomicI32::new(233);
pub(crate) static BIN_VH_MIN_SIZE: AtomicI32 = AtomicI32::new(46_422);
pub(crate) static H_MAX_SIZE: AtomicU64 = AtomicU64::new(0);
pub(crate) static H_MAX_FLAGS: AtomicU64 = AtomicU64::new(crate::process::MaxHeap::DEFAULT_FLAGS);
pub(crate) static ERTS_MAX_GEN_GCS: AtomicU32 = AtomicU32::new(u16::MAX as u32);

/// `erl_init`'s rounding of the `-hms`/`-hmbs` minimum heap sizes to heap sizes.
// Port of erts/emulator/beam/erl_init.c (erl_init: H_MIN_SIZE, BIN_VH_MIN_SIZE), OTP-29.1.1.
fn init_heap_defaults() {
    for size in [&H_MIN_SIZE, &BIN_VH_MIN_SIZE] {
        let words = size.load(Ordering::Relaxed) as usize;
        size.store(
            arinsal_term::erts_next_heap_size(words, 0) as i32,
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

/// `erl_init` (erl_init.c): initialises the runtime system in one ordered sequence on the
/// main thread, before any module is loaded and before any scheduler thread exists. Returns
/// the `Vm` handle that loads code.
// Port of erts/emulator/beam/erl_init.c:248 (erl_init), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn erl_init(
    ncpu: i32,
    proc_tab_sz: i32,
    legacy_proc_tab: bool,
    port_tab_sz: i32,
    port_tab_sz_ignore_files: bool,
    legacy_port_tab: bool,
    sys_proc_outst_req_lim: u64,
    time_correction: bool,
    time_warp_mode: crate::erl_time_sup::ErtsTimeWarpMode,
    node_tab_delete_delay: i32,
    db_spin_count: crate::db::ErtsDbSpinCount,
) -> Result<crate::Vm, crate::VmError> {
    let workers = NO_SCHEDULERS.load(Ordering::Relaxed);
    let scheduler_counts = (
        NO_SCHEDULERS_ONLINE.load(Ordering::Relaxed),
        NO_DIRTY_CPU_SCHEDULERS.load(Ordering::Relaxed),
        NO_DIRTY_CPU_SCHEDULERS_ONLINE.load(Ordering::Relaxed),
        NO_DIRTY_IO_SCHEDULERS.load(Ordering::Relaxed),
    );
    // Port of erts/emulator/beam/erl_init.c:264 (erts_init_time -> erts_init_time_sup),
    // OTP-29.1.1. `erts_init_sys_time_sup` ran earlier in `early_init`.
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
    // Port of erl_init.c:262 (erts_bif_unique_init), OTP-29.1.1: its init_magic_ref_tables;
    // the reference counters of init_reference are `crate::unique`'s.
    arinsal_alloc::magic_ref::init_magic_ref_tables(workers);
    // Port of erl_init.c (erl_init -> erts_init_process(ncpu, proc_tab_sz, legacy_proc_tab)) and
    // erl_process.c:765 (erts_ptab_init_table), OTP-29.1.1: the table rounds the limit up to a
    // power of two. The legacy id algorithm of `-P legacy` is not ported: it keeps the size.
    if !legacy_proc_tab {
        arinsal_term::ptab::set_process_table_layout(arinsal_term::ptab::PtabLayout::new(
            u32::try_from(proc_tab_sz).unwrap_or(u32::MAX),
        ));
    }
    crate::erl_process::erts_init_process(
        ncpu,
        arinsal_term::ptab::process_table_layout().max(),
        workers.max(1),
    );
    // Port of erts/emulator/beam/erl_init.c:283-308 (erts_code_ix_init, init_export_table,
    // init_module_table, init_register_table, beamasm_init, init_emulator, init_load ->
    // beam_catches_init, erts_init_ranges), OTP-29.1.1.
    let vm = crate::Vm::erl_init_code();
    crate::erl_fun::erts_init_fun_table();
    crate::export::init_export_table();
    crate::module::init_module_table();
    crate::register::init_register_table();
    crate::beam_jit_main::beamasm_init();
    // erts_bif_info_init puts its exports before init_emulator installs the BIFs: the export
    // table lists exports in creation order.
    crate::natives::erl_bif_info::erts_bif_info_init();
    crate::beam_jit_main::init_emulator();
    crate::beam_catches::beam_catches_init();
    crate::beam_ranges::erts_init_ranges();
    // Port of erl_init.c:297-299 (erts_ptab_init, erts_init_binary, erts_init_iolist),
    // OTP-29.1.1.
    crate::natives::erl_ptab::init_trap_exports();
    crate::natives::binary::init_trap_exports();
    crate::natives::erl_iolist::init_trap_exports();
    crate::process::erl_init_tables(workers, db_spin_count);
    // erts_init_scheduling: run queues and scheduler data; the threads start in erl_start.
    let scheduler = crate::process::erts_init_scheduling(workers, scheduler_counts);
    // Port of erts/emulator/beam/erl_init.c:274 (erts_late_init_time_sup), OTP-29.1.1.
    crate::erl_time_sup::erts_late_init_time_sup();
    // Must be after erts_init_scheduling and before the trace list lock is initialized.
    crate::natives::erl_cpu_topology::erts_init_cpu_topology(scheduler)?;
    init_heap_defaults();
    crate::natives::erl_debugger::erts_init_debugger();
    // Port of erts/emulator/beam/erl_init.c:306 (erts_init_async, after erts_init_scheduling),
    // OTP-29.1.1: async ready queues snapshot the initialized thread-progress value.
    // Port of erl_init.c:303-304 (erts_init_node_tables, init_dist), OTP-29.1.1.
    crate::node_tables::init_node_tab_delete_delay(node_tab_delete_delay);
    crate::node_tables::erts_init_node_tables();
    crate::node_tables::init_dist();
    // Port of erl_init.c (erl_init: erl_drv_thr_init), OTP-29.1.1.
    arinsal_drv::erl_drv_thread::erl_drv_thr_init();
    crate::drv::erts_init_async(workers.max(1));
    crate::port::erts_init_io(
        port_tab_sz,
        port_tab_sz_ignore_files,
        legacy_port_tab,
        workers,
    );
    // Port of erl_init.c:309-319 (erts_init_bif, erts_init_bif_chksum, erts_init_bif_binary,
    // erts_init_bif_guard, erts_init_bif_persistent_term, erts_init_bif_re, erts_init_unicode,
    // erts_init_external, erts_init_map, erts_beam_bif_load_init, erts_delay_trap),
    // OTP-29.1.1: the exports are created in this order.
    crate::natives::bif::init_trap_exports();
    crate::natives::erl_bif_chksum::init_trap_exports();
    crate::natives::erl_bif_binary::init_trap_exports();
    crate::natives::erl_bif_guard::init_trap_exports();
    crate::natives::erl_bif_persistent::init_trap_exports();
    crate::natives::erl_bif_re::init_trap_exports();
    crate::natives::erl_unicode::init_trap_exports();
    crate::natives::external::init_trap_exports();
    crate::natives::erl_map::init_trap_exports();
    crate::natives::code::erts_beam_bif_load_init(sys_proc_outst_req_lim);
    crate::natives::bif::init_delay_trap();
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
