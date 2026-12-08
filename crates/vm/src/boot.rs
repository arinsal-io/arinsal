//! OTP startup through the first process used by ERTS.
//! Port of erts/emulator/beam/erl_init.c, OTP-29.1.1.

use crate::{Vm, VmError};
use arinsal_term::{Term, TermBuilder, VecHeap, global_atoms};
use std::path::Path;

pub use crate::natives::erl_cpu_topology::{
    ErtsPreEarlyCpuTopology, erts_pre_early_init_cpu_topology,
};

/// [`run`] with the emulator's debugger startup flags.
// Port of erts/emulator/beam/erl_init.c:1295-2617 (erl_start ending in
// `erts_sys_main_thread()`), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub fn run_with_debugger_flags(
    pre: crate::natives::erl_cpu_topology::ErtsPreEarlyCpuTopology,
    root: &Path,
    boot_args: &[String],
    workers: usize,
    debugger_support: bool,
    line_breakpoints: bool,
    distribution_buffer_busy_limit_kb: Option<u64>,
    initial_env: &[(String, String)],
) -> Result<std::convert::Infallible, VmError> {
    let _vm = erl_start(
        pre,
        root,
        boot_args,
        workers,
        debugger_support,
        line_breakpoints,
        distribution_buffer_busy_limit_kb,
        initial_env,
    )?;
    crate::sys_signals::erts_sys_main_thread()
}

/// Starts the node and returns once its scheduler threads run: the runtime initialisation, the
/// preloaded modules, `erl_init:start(init, BootArgs)` as the first process, which boots OTP
/// (`init:boot/1`), and the system processes. The returned `Vm` loads and evaluates in the
/// running node.
// Port of erts/emulator/beam/erl_init.c (erl_start: erl_init, load_preloaded,
// erl_first_process_otp), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub fn erl_start(
    pre: crate::natives::erl_cpu_topology::ErtsPreEarlyCpuTopology,
    root: &Path,
    boot_args: &[String],
    workers: usize,
    debugger_support: bool,
    line_breakpoints: bool,
    distribution_buffer_busy_limit_kb: Option<u64>,
    initial_env: &[(String, String)],
) -> Result<Vm, VmError> {
    let workers = workers.max(1);
    let ncpu = pre.cpus.ncpu;
    let (cpus, cpus_online) = pre.cpus.no_schedulers();
    let counts = scheduler_counts_from(
        workers,
        cpus,
        cpus_online,
        &arinsal_args::active_emulator_flags(),
    );
    let (_, dirty_cpu_workers, _, _) = counts;
    early_init(workers, dirty_cpu_workers)?;
    // Port of erts/emulator/beam/erl_init.c:2350-2366 (`+W`), OTP-29.1.1.
    if let Some(letter) = arinsal_args::active_emulator_flags().warning_map {
        crate::utils::set_error_logger_warnings(letter);
    }
    // Port of erl_init.c:138 and :2223 (`+t` into `erts_atom_table_size`), OTP-29.1.1.
    // Read before `erl_init_atoms`, which publishes the process-wide table.
    if let Some(limit) = arinsal_args::active_emulator_flags().atom_limit {
        arinsal_term::set_atom_table_limit(usize::try_from(limit).unwrap_or(usize::MAX));
    }
    // Port of erts/emulator/beam/erl_init.c:872-878, 925, 1162-1163 (ERL_THREAD_POOL_SIZE, +A),
    // OTP-29.1.1.
    let mut async_threads = std::env::var("ERL_THREAD_POOL_SIZE")
        .map_or(1, |size| i64::from(arinsal_args::c_atoi(&size)))
        .min(crate::drv::ERTS_MAX_NO_OF_ASYNC_THREADS as i64);
    if let Some(threads) = arinsal_args::active_emulator_flags().async_threads {
        async_threads = i64::from(threads);
    }
    crate::drv::set_async_threads(async_threads.max(1) as usize);
    // Port of erts/emulator/beam/erl_init.c:2274 (+a), OTP-29.1.1.
    if let Some(kilo_words) = arinsal_args::active_emulator_flags().async_thread_stack_size {
        crate::drv::set_async_thread_stack_size(kilo_words as usize);
    }
    // Port of erts/emulator/beam/erl_init.c:303 (erl_init -> erts_init_node_tables), OTP-29.1.1.
    crate::node_tables::init_node_tab_delete_delay(
        arinsal_args::active_emulator_flags().delayed_node_table_gc,
    );
    // Port of erts/emulator/sys/unix/sys.c (erl_sys_init): the boot tty mode, which the break
    // handler restores while its menu runs. The SIGINT disposition (or `+Bi` ignore) is set in
    // sys_signals::install_boot_signals.
    crate::natives::tty::erl_sys_init_tty_mode();
    let flags = arinsal_args::active_emulator_flags();
    if flags.replace_intr {
        crate::natives::tty::replace_intr();
    }
    // Port of erts/emulator/beam/erl_init.c (erl_start, +zdbbl): erts_dist_buf_busy_limit.
    crate::dist::ERTS_DIST_BUF_BUSY_LIMIT.store(
        i64::try_from(
            distribution_buffer_busy_limit_kb
                .unwrap_or(1024)
                .saturating_mul(1024),
        )
        .unwrap_or(i64::MAX),
        std::sync::atomic::Ordering::Relaxed,
    );
    // `load_preloaded` is the VM's only file-based loading step; init and code_server handle
    // the boot path after the first process starts.
    let erts_ebin = root.join(concat!("lib/erts-", env!("ARINSAL_ERTS_VERSION"), "/ebin"));
    // erl_init.c (early_init): initialize check_io before publishing the ethread topology.
    crate::drv::check_io::erts_init_check_io(flags.scheduler_polling.unwrap_or(true));
    early_init_thread_topology(workers, pre);
    // Port of erl_init.c:1281 (early_init -> erl_sys_args -> erts_sys_env_init), OTP-29.1.1:
    // after erts_thr_late_init, since sysenv_rwmtx is an ethread rwmutex.
    crate::erl_osenv::erts_sys_env_init(initial_env);
    let mut vm = crate::erl_init::erl_init(
        root.to_path_buf(),
        ncpu,
        workers,
        counts,
        debugger_support,
        line_breakpoints,
    )?;
    // Port of erts/emulator/sys/unix/sys.c (erts_sys_unix_later_init) and erl_init.c
    // (init_break_handler): the signal dispatcher and dispositions exist before init runs.
    crate::sys_signals::install_boot_signals()?;

    load_preloaded(&erts_ebin)?;

    let mut input_heap = VecHeap::new();
    let boot_list = {
        let mut builder = TermBuilder::new(&mut input_heap);
        let mut args = Vec::with_capacity(boot_args.len());
        for argument in boot_args {
            args.push(builder.binary(argument.as_bytes()));
        }
        builder.list_from_iter(args)
    };
    let init = global_atoms()
        .intern("init")
        .map_err(|error| VmError::Load(format!("cannot intern init: {error:?}")))?;
    let init_pid = vm.erl_first_process_otp(Term::atom(init), boot_list)?;
    crate::erl_init::set_erts_init_process_id(init_pid);
    vm.erl_system_processes_otp()?;
    crate::process::erts_start_schedulers()?;
    Ok(vm)
}

// Port of erts/emulator/beam/erl_init.c (early_init), OTP-29.1.1.
pub(crate) fn early_init(workers: usize, dirty_cpu_workers: usize) -> Result<(), VmError> {
    crate::sys_signals::erts_sys_pre_init();
    let flags = arinsal_args::active_emulator_flags();
    if let Some(size) = flags.initial_process_dictionary_size {
        crate::natives::erl_process_dict::erts_pd_set_initial_size(size);
    }
    let alloc_argv = flags
        .alloc_argv
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    arinsal_alloc::typed::erts_alloc_init(workers, dirty_cpu_workers, &alloc_argv)
        .map_err(|_| VmError::Unsupported("erts_alloc_init: allocators already started".into()))?;
    Ok(())
}

// Port of erts/emulator/beam/erl_init.c (early_init: erts_early_init_cpu_topology,
// erts_flxctr_setup, erts_thr_late_init), OTP-29.1.1.
pub(crate) fn early_init_thread_topology(
    no_schedulers: usize,
    pre: crate::natives::erl_cpu_topology::ErtsPreEarlyCpuTopology,
) {
    use crate::natives::erl_cpu_topology;

    let flags = arinsal_args::active_emulator_flags();
    let counts = erl_cpu_topology::erts_early_init_cpu_topology(
        pre.cpuinfo,
        no_schedulers,
        flags.reader_groups_limit.unwrap_or(pre.max_reader_groups),
        flags
            .decentralized_counter_groups_limit
            .unwrap_or(pre.max_decentralized_counter_groups),
        flags.skip_read_topology,
    );
    crate::db::flxctr::erts_flxctr_setup(counts.decentralized_counter_groups);
    let elid = arinsal_alloc::ethread::ErtsThrLateInitData {
        mem: Some(arinsal_alloc::ethread::EthrMemoryAllocators {
            std: arinsal_alloc::ethread::EthrMemoryAllocator {
                alloc: ethr_std_alloc,
            },
        }),
        reader_groups: u16::try_from(counts.reader_groups)
            .expect("reader groups fit the ethread index"),
        main_threads: u16::try_from(counts.max_main_threads)
            .expect("main threads fit the ethread index"),
    };
    arinsal_alloc::ethread::erts_thr_late_init(&elid);
}

// Port of erts/emulator/beam/erl_init.c (ethr_std_alloc), OTP-29.1.1.
fn ethr_std_alloc(size: usize) -> *mut std::ffi::c_void {
    arinsal_alloc::typed::erts_alloc_fnf(arinsal_alloc::typed::ErtsAlcType::ETHR_STD, size)
        .map_or(std::ptr::null_mut(), |block| block.as_ptr().cast())
}

/// Loads the preloaded modules into one staging code index and commits it once.
// Port of erts/emulator/beam/erl_init.c:508 (load_preloaded) and erl_start's
// `erts_end_staging_code_ix(); erts_commit_staging_code_ix();`, OTP-29.1.1: modules load in
// the generated preload.c order, each name interned first.
fn load_preloaded(erts_ebin: &Path) -> Result<(), VmError> {
    let staging = crate::code_ix::erts_start_staging_code_ix(PRELOADED.len());
    for module in PRELOADED {
        let path = erts_ebin.join(format!("{module}.beam"));
        if crate::calls::trace_boot_enabled() {
            eprintln!("arinsal boot: load {}", path.display());
        }
        let name = global_atoms()
            .intern(module)
            .map_err(|error| VmError::Load(format!("cannot intern {module}: {error:?}")))?;
        let bytes = std::fs::read(&path).map_err(|e| VmError::Load(e.to_string()))?;
        let bytes = preload_strip(&bytes);
        // Port of erts/emulator/beam/beam_load.c:103-122 (erts_preload_module), OTP-29.1.1.
        let magic = crate::load::erts_alloc_loader_state();
        let stp = magic
            .downcast_ref::<crate::load::LoaderState>()
            .expect("allocated loader state");
        crate::load::erts_prepare_loading(stp, Term::NIL, name, &bytes)
            .map_err(crate::load::PrepareLoadingError::into_vm_error)?;
        crate::load::erts_finish_loading(&staging, stp);
    }
    staging.end().commit();
    Ok(())
}

/// The beam a preloaded module is compiled into: only the chunks the loader needs, in chunk-id
/// order. Line, debug and attribute chunks are dropped, so frames of preloaded modules have no
/// file or line (`init:start_it/1` is `{init,start_it,1,[]}`), as in erl.
// Port of erts/emulator/utils/make_preload (beam_strip), OTP-29.1.1.
fn preload_strip(beam: &[u8]) -> Vec<u8> {
    const NEEDED: [&[u8; 4]; 8] = [
        b"Code", b"AtU8", b"ImpT", b"ExpT", b"StrT", b"FunT", b"LitT", b"Type",
    ];
    // A compressed module is not an IFF form: make_preload leaves it as it is.
    if beam.len() < 12 || &beam[..4] != b"FOR1" || &beam[8..12] != b"BEAM" {
        return beam.to_vec();
    }
    let mut chunks = std::collections::BTreeMap::new();
    let mut rest = &beam[12..];
    while rest.len() >= 8 {
        let id: [u8; 4] = rest[..4].try_into().expect("four bytes");
        let size = u32::from_be_bytes(rest[4..8].try_into().expect("four bytes")) as usize;
        let padded = size.div_ceil(4) * 4;
        let end = (8 + padded).min(rest.len());
        chunks.insert(id, &rest[..end]);
        rest = &rest[end..];
    }
    let body: Vec<u8> = chunks
        .iter()
        .filter(|(id, _)| NEEDED.contains(id))
        .flat_map(|(_, chunk)| chunk.iter().copied())
        .collect();
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(b"FOR1");
    out.extend_from_slice(
        &u32::try_from(body.len() + 4)
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    out.extend_from_slice(b"BEAM");
    out.extend_from_slice(&body);
    out
}

/// Preloaded modules in the order of `PRELOAD_BEAM`.
// Port of erts/emulator/Makefile.in:804-828 (ESOCK_PRELOAD_BEAM, PRELOAD_BEAM), OTP-29.1.1.
const PRELOADED: [&str; 22] = [
    "erts_code_purger",
    "erl_init",
    "init",
    "prim_buffer",
    "prim_eval",
    "prim_inet",
    "prim_file",
    "zlib",
    "socket_registry",
    "prim_socket",
    "prim_net",
    "prim_zip",
    "erl_prim_loader",
    "erlang",
    "erts_internal",
    "erl_tracer",
    "erts_literal_area_collector",
    "erts_trace_cleaner",
    "erts_dirty_process_signal_handler",
    "atomics",
    "counters",
    "persistent_term",
];

/// The global literals the owners' inits build.
///
/// Port of erts/emulator/beam/erl_init.c (erl_init): os_info_init (erts_bif_info_init) and
/// init_dist each build their global literal.
pub(crate) fn erl_init_global_literals() {
    arinsal_term::init_global_literals();
    crate::natives::erl_bif_info::os_info_init();
    crate::dist::init_dist_dflags_record();
}

/// Intern the atoms that erts' C initialisation creates after the static atom
/// table and before the preloaded modules load, in `erl_init()` call order.
pub(crate) fn erl_init_atoms() -> Result<(), VmError> {
    arinsal_term::intern_erl_init_atoms()
        .map_err(|error| VmError::Load(format!("cannot intern erl_init atom: {error:?}")))
}

/// Scheduler threads for a parsed launch, as the CLI resolves `+S`.
// Port of erts/emulator/beam/erl_init.c (`+S` / default CPU count), OTP-29.1.1.
pub fn workers_from_emulator_flags(
    flags: &arinsal_args::EmulatorFlags,
    cpus: &arinsal_args::EarlyCpuCounts,
) -> usize {
    let (cpus, online) = cpus.no_schedulers();
    arinsal_args::resolve_scheduler_count_online(flags.schedulers, cpus.max(1), online.max(1))
        .map_or(cpus.max(1), |(total, _)| total)
        .max(1)
}

/// Initial normal online, dirty CPU total and online, and dirty I/O scheduler counts.
// Port of erts/emulator/beam/erl_init.c:851-867,951-1140,1193-1211 (erl_start), OTP-29.1.1.
pub(crate) fn scheduler_counts_from(
    workers: usize,
    cpus: usize,
    cpus_online: usize,
    flags: &arinsal_args::EmulatorFlags,
) -> (usize, usize, usize, usize) {
    let (_, online) =
        arinsal_args::resolve_scheduler_count_online(flags.schedulers, cpus, cpus_online)
            .unwrap_or((cpus, cpus_online));
    let online = online.clamp(1, workers);
    let (dirty_cpu, dirty_online) =
        arinsal_args::resolve_scheduler_count_online(flags.dirty_cpu_schedulers, cpus, cpus_online)
            .unwrap_or((cpus, cpus_online));
    let dirty_cpu = dirty_cpu.clamp(1, workers);
    let dirty_online = dirty_online.clamp(1, dirty_cpu).min(online);
    let dirty_io = flags
        .dirty_io_schedulers
        .map_or(10, |count| count as usize)
        .max(1);
    (online, dirty_cpu, dirty_online, dirty_io)
}

/// Directory containing this build's `erl_child_setup` (forker_start's `$BINDIR`).
/// erlexec always exports BINDIR; cargo tests that skip erlexec must seed it the same way.
#[cfg(test)]
fn test_bindir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| arinsal_difftest::test_bindir(&find_erl_child_setup()))
        .clone()
}

#[cfg(test)]
fn find_erl_child_setup() -> std::path::PathBuf {
    if let Some(path) = option_env!("CARGO_BIN_EXE_erl_child_setup") {
        let helper = std::path::PathBuf::from(path);
        if helper.is_file() {
            return helper;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent();
        while let Some(parent) = dir {
            let candidate = parent.join("erl_child_setup");
            if candidate.is_file() {
                return candidate;
            }
            dir = parent.parent();
        }
    }
    panic!(
        "erl_child_setup missing; build it with `cargo build -p arinsal_vm --bin erl_child_setup`"
    );
}

/// Initialise the early-boot allocator, thread topology, global literals and atom table for a
/// unit test that uses atoms/terms without booting a full runtime.
// Port of erts/emulator/beam/erl_init.c (early_init, init_global_literals, init_atom_table),
// OTP-29.1.1.
#[cfg(test)]
pub(crate) fn test_init_atoms() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let pre = crate::natives::erl_cpu_topology::erts_pre_early_init_cpu_topology();
        early_init(1, 1).expect("early_init");
        early_init_thread_topology(1, pre);
        arinsal_term::init_global_literals();
        arinsal_term::init_atom_table();
        arinsal_alloc::magic_ref::init_magic_ref_tables(1);
    });
}

/// The scheduler of this test process after `erl_init`, before `erts_start_schedulers`: a
/// process struct a test creates is only ever moved by the test itself.
#[cfg(test)]
pub(crate) fn test_scheduler_unstarted(workers: usize) -> &'static crate::Scheduler {
    crate::nif_test_support::erl_init_test_scheduler(workers)
}

/// A process that no process table entry holds, on this test process's node (erl_init.c's
/// `parent`: `erts_init_empty_process` after `erl_init`).
#[cfg(test)]
pub(crate) fn test_empty_process() -> crate::EmptyProcess {
    init_test_node();
    crate::EmptyProcess::new()
}

/// Boot the in-process test node if `erl_init` has not yet run.
#[cfg(test)]
pub(crate) fn init_test_node() {
    if crate::erl_init::erts_is_initialized() {
        return;
    }
    drop(test_node());
    assert!(
        crate::erl_init::erts_is_initialized(),
        "test node runs erl_init"
    );
}

/// The node of this test process, started as `arinsal -noshell -noinput` ([`erl_start`]) and
/// returned once `init:get_status()` is `{started, started}`: erts has no bare VM to evaluate
/// in. Each test runs in its own OS process (nextest), so every test gets a fresh node.
#[cfg(test)]
pub(crate) fn test_node() -> std::sync::MutexGuard<'static, crate::eval_carrier::Vm> {
    use crate::eval_carrier::{Vm as TestNode, apply_eval_plus_s_argv, eval_carrier_args};
    static NODE: std::sync::OnceLock<std::sync::Mutex<TestNode>> = std::sync::OnceLock::new();
    NODE.get_or_init(|| {
        let root = arinsal_difftest::reference::otp_root().expect("OTP root (erl on PATH)");
        let bindir = test_bindir();
        let mut env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
        env.insert("ERL_ROOTDIR".into(), root.display().to_string());
        env.insert("BINDIR".into(), bindir.display().to_string());
        let mut argv = vec!["arinsal".to_owned(), "-noshell".into(), "-noinput".into()];
        apply_eval_plus_s_argv(&mut argv);
        let carrier = concat!(env!("CARGO_MANIFEST_DIR"), "/eval_carrier");
        argv.extend(eval_carrier_args(Path::new(carrier)).expect("eval carrier"));
        let pre = crate::natives::erl_cpu_topology::erts_pre_early_init_cpu_topology();
        let launch = arinsal_args::parse(&argv, &env, &pre.cpus)
            .unwrap_or_else(|error| panic!("test node arguments: {error:?}"));
        let initial_env = [
            ("ROOTDIR".into(), launch.root_dir.clone()),
            ("BINDIR".into(), launch.bin_dir.clone()),
            ("EMU".into(), "beam".into()),
            ("PROGNAME".into(), "erl".into()),
            ("PATH".into(), launch.path.clone()),
        ];
        arinsal_args::configure_emulator_flags(launch.emulator.clone());
        let workers = workers_from_emulator_flags(&launch.emulator, &pre.cpus);
        let mut vm = TestNode::new(
            erl_start(
                pre,
                Path::new(&launch.root_dir),
                &launch.boot_args,
                workers,
                false,
                true,
                None,
                &initial_env,
            )
            .expect("start test node"),
        );
        let init = Term::atom(global_atoms().intern("init").expect("intern init"));
        for _ in 0..12_000 {
            // `init:get_status/0` calls the registered `init`, which `init:boot/1` registers first.
            let registered = vm
                .eval_scheduled("erlang", "whereis", &[init], 0)
                .expect("erlang:whereis(init)")
                .text()
                != "undefined";
            if registered
                && vm
                    .eval_scheduled("init", "get_status", &[], 0)
                    .expect("init:get_status()")
                    .text()
                    == "{started,started}"
            {
                return std::sync::Mutex::new(vm);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("test node did not finish booting");
    })
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
}
