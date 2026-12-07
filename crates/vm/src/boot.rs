//! OTP startup through the first process used by ERTS.
//! Port of erts/emulator/beam/erl_init.c, OTP-29.1.1.

use crate::{Vm, VmError};
use arinsal_term::{Term, TermBuilder, VecHeap, global_atoms};
use std::path::Path;

/// Starts the node ([`erl_start`]) and turns the calling (main) thread into
/// `erts_sys_main_thread`: it returns only when the node could not be started. The node ends
/// through `erts_exit` (`halt/2`, or a system process terminating).
pub fn run(
    root: &Path,
    boot_args: &[String],
    workers: usize,
) -> Result<std::convert::Infallible, VmError> {
    run_with_debugger_flags(root, boot_args, workers, false, true, None, &[])
}

/// Creates the eval carrier's pipes and returns the boot arguments that start it on the node
/// (`-pa <code_dir> -run arinsal_eval_carrier start R W`, `code_dir` holding
/// `arinsal_eval_carrier.beam`): an embedder appends them to the command line before
/// [`erl_start`], and [`Vm::eval_scheduled`] then evaluates in processes of the node and
/// receives results over that port. Callable once per OS process.
pub fn eval_carrier_args(code_dir: &Path) -> Result<Vec<String>, VmError> {
    crate::process::eval_carrier_args(code_dir)
}

/// [`run`] with the emulator's debugger startup flags.
// Port of erts/emulator/beam/erl_init.c:1295-2617 (erl_start ending in
// `erts_sys_main_thread()`), OTP-29.1.1.
pub fn run_with_debugger_flags(
    root: &Path,
    boot_args: &[String],
    workers: usize,
    debugger_support: bool,
    line_breakpoints: bool,
    distribution_buffer_busy_limit_kb: Option<u64>,
    initial_env: &[(String, String)],
) -> Result<std::convert::Infallible, VmError> {
    let _vm = erl_start(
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
pub fn erl_start(
    root: &Path,
    boot_args: &[String],
    workers: usize,
    debugger_support: bool,
    line_breakpoints: bool,
    distribution_buffer_busy_limit_kb: Option<u64>,
    initial_env: &[(String, String)],
) -> Result<Vm, VmError> {
    let workers = workers.max(1);
    let (cpus, cpus_online) = arinsal_alloc::cpuinfo::default_schedulers();
    let counts = scheduler_counts_from(
        workers,
        cpus,
        cpus_online,
        &arinsal_args::active_emulator_flags(),
    );
    let (_, dirty_cpu_workers, _, _) = counts;
    early_init(workers, dirty_cpu_workers)?;
    // Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_init_sys_common_misc):
    // the locale is read once at boot and decides the native file name encoding.
    crate::natives::erl_unicode::set_locale_utf8(arinsal_nif_tty::locale_is_utf8());
    // Port of erl_init.c:138 and :2223 (`+t` into `erts_atom_table_size`), OTP-29.1.1.
    // Read before `erl_init_atoms`, which publishes the process-wide table.
    if let Some(limit) = arinsal_args::active_emulator_flags().atom_limit {
        arinsal_term::set_atom_table_limit(usize::try_from(limit).unwrap_or(usize::MAX));
    }
    let async_threads = arinsal_args::active_emulator_flags()
        .async_threads
        .unwrap_or(1)
        .max(1) as usize;
    // Port of erts/emulator/beam/erl_init.c:925, 1162-1163 (+A), OTP-29.1.1.
    crate::drv::set_async_threads(async_threads);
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
    crate::node_tables::lock().set_distribution_buffer_busy_limit(
        distribution_buffer_busy_limit_kb
            .unwrap_or(1024)
            .saturating_mul(1024),
    );
    // `load_preloaded` is the VM's only file-based loading step; init and code_server handle
    // the boot path after the first process starts.
    let erts_ebin = root.join(concat!("lib/erts-", env!("ARINSAL_ERTS_VERSION"), "/ebin"));
    // erl_init.c (early_init): initialize check_io before publishing the ethread topology.
    crate::drv::check_io::erts_init_check_io(flags.scheduler_polling.unwrap_or(true));
    early_init_thread_topology(workers);
    // Port of erl_init.c:1281 (early_init -> erl_sys_args -> erts_sys_env_init), OTP-29.1.1:
    // after erts_thr_late_init, since sysenv_rwmtx is an ethread rwmutex.
    crate::erl_osenv::erts_sys_env_init(initial_env);
    let mut vm = crate::erl_init::erl_init(
        root.to_path_buf(),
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
    // Port of erts/emulator/sys/unix/sys.c (erts_sys_pre_init), OTP-29.1.1.
    arinsal_alloc::ethread::erts_thr_init();
    // Port of erts/emulator/sys/unix/sys.c:375 (erl_sys_init -> erts_init_sys_time_sup),
    // OTP-29.1.1.
    arinsal_erts_process::erl_time_sup::erts_init_sys_time_sup();
    let flags = arinsal_args::active_emulator_flags();
    if let Some(size) = flags.initial_process_dictionary_size {
        crate::natives::erl_process_dict::erts_pd_set_initial_size(size);
    }
    let dirty_instances = flags
        .allocator_options
        .iter()
        .find(|flag| flag.name == "+Mdai")
        .and_then(|flag| flag.value.as_deref())
        .and_then(|value| {
            if value == "max" {
                Some(dirty_cpu_workers)
            } else {
                value
                    .parse()
                    .ok()
                    .map(|count: usize| count.min(dirty_cpu_workers))
            }
        });
    let allocator_flags = flags
        .allocator_options
        .iter()
        .map(|flag| (flag.name.as_str(), flag.value.as_deref()))
        .collect::<Vec<_>>();
    arinsal_alloc::typed::erts_alloc_init(
        workers,
        dirty_cpu_workers,
        dirty_instances.unwrap_or(0),
        &allocator_flags,
    )
    .map_err(|_| VmError::Unsupported("erts_alloc_init: allocators already started".into()))?;
    arinsal_args::configure_allocator_options(arinsal_args::ActiveAllocatorOptions {
        schedulers: flags.schedulers.map(|count| count.total),
        dirty_instances,
        flags: flags.allocator_options,
    });
    Ok(())
}

// Port of erts/emulator/beam/erl_init.c (early_init: erts_early_init_cpu_topology,
// erts_flxctr_setup, erts_thr_late_init), OTP-29.1.1.
pub(crate) fn early_init_thread_topology(no_schedulers: usize) {
    use crate::natives::erl_cpu_topology;

    crate::db::flxctr::erts_flxctr_setup(erl_cpu_topology::decentralized_counter_groups(
        no_schedulers,
    ));
    arinsal_alloc::ethread::erts_thr_late_init(
        erl_cpu_topology::reader_groups(no_schedulers),
        erl_cpu_topology::max_main_threads(no_schedulers),
    );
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
/// Port of erts/emulator/beam/erl_init.c (erl_init): os_info_init (erts_bif_info_init),
/// init_dist and beamfile_init each build their global literal.
pub(crate) fn erl_init_global_literals() {
    arinsal_term::init_global_literals();
    crate::natives::erl_bif_info::os_info_init();
    crate::dist::init_dist_dflags_record();
    arinsal_loader::beamfile_init();
}

/// Intern the atoms that erts' C initialisation creates after the static atom
/// table and before the preloaded modules load, in `erl_init()` call order.
pub(crate) fn erl_init_atoms() -> Result<(), VmError> {
    arinsal_term::intern_erl_init_atoms()
        .map_err(|error| VmError::Load(format!("cannot intern erl_init atom: {error:?}")))
}

/// Insert `+S N:N` into a test-node argv when [`crate::Vm::request_eval_plus_s`] ran first,
/// the same way `peer_eval(&["+S", "N:N"], …)` and the CLI pass scheduler counts.
pub fn apply_eval_plus_s_argv(argv: &mut Vec<String>) {
    if let Some(n) = crate::Vm::requested_eval_plus_s() {
        argv.splice(1..1, ["+S".to_owned(), format!("{n}:{n}")]);
    }
}

/// Scheduler threads for a parsed launch, as the CLI resolves `+S`.
// Port of erts/emulator/beam/erl_init.c (`+S` / default CPU count), OTP-29.1.1.
pub fn workers_from_emulator_flags(flags: &arinsal_args::EmulatorFlags) -> usize {
    let (cpus, online) = arinsal_alloc::cpuinfo::default_schedulers();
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
        early_init(1, 1).expect("early_init");
        early_init_thread_topology(1);
        arinsal_term::init_global_literals();
        arinsal_term::init_atom_table();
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
pub(crate) fn test_node() -> std::sync::MutexGuard<'static, Vm> {
    static NODE: std::sync::OnceLock<std::sync::Mutex<Vm>> = std::sync::OnceLock::new();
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
        let launch = arinsal_args::parse(&argv, &env)
            .unwrap_or_else(|error| panic!("test node arguments: {error:?}"));
        let initial_env = [
            ("ROOTDIR".into(), launch.root_dir.clone()),
            ("BINDIR".into(), launch.bin_dir.clone()),
            ("EMU".into(), "beam".into()),
            ("PROGNAME".into(), "erl".into()),
            ("PATH".into(), launch.path.clone()),
        ];
        arinsal_args::configure_emulator_flags(launch.emulator.clone());
        let workers = workers_from_emulator_flags(&launch.emulator);
        let mut vm = erl_start(
            Path::new(&launch.root_dir),
            &launch.boot_args,
            workers,
            false,
            true,
            None,
            &initial_env,
        )
        .expect("start test node");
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
