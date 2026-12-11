//! OTP startup through the first process used by ERTS.
//! Port of erts/emulator/beam/erl_init.c, OTP-29.1.1.

use crate::{Vm, VmError};
use arinsal_term::{AtomEncoding, Term, TermBuilder, VecHeap, global_atoms};
use arinsal_thr_progress::erl_init::{ExitMode, erts_exit};
use std::path::Path;

pub use crate::natives::erl_cpu_topology::{
    ErtsPreEarlyCpuTopology, erts_pre_early_init_cpu_topology,
};

pub use crate::erl_init::erl_start;

/// `erl_start(argc, argv)` on the main thread, ending in `erts_sys_main_thread`, which never
/// returns: the node ends through `erts_exit`.
// Port of erts/emulator/sys/unix/erl_main.c (main) and erl_init.c:2617 (erl_start ending in
// `erts_sys_main_thread()`), OTP-29.1.1.
pub fn erl_main(
    argv: Vec<String>,
    root: &Path,
    initial_env: &[(String, String)],
) -> Result<std::convert::Infallible, VmError> {
    // "Must be done before we have a chance to spawn any scheduler threads."
    crate::sys_signals::sys_init_signal_stack();
    let pre = erts_pre_early_init_cpu_topology();
    let _vm = erl_start(argv, pre, root, initial_env)?;
    crate::sys_signals::erts_sys_main_thread()
}

/// `erts_init_process_id = erl_first_process_otp(init, boot_argc, boot_argv)`: the boot
/// arguments as binaries.
// Port of erts/emulator/beam/erl_init.c (erl_start, erl_first_process_otp), OTP-29.1.1.
pub(crate) fn erl_first_process_otp_init(
    vm: &mut Vm,
    modname: &str,
    boot_argv: &[String],
) -> Result<crate::erl_process::Pid, VmError> {
    let mut input_heap = VecHeap::new();
    let boot_list = {
        let mut builder = TermBuilder::new(&mut input_heap);
        let mut args = Vec::with_capacity(boot_argv.len());
        for argument in boot_argv {
            args.push(builder.binary(argument.as_bytes()));
        }
        builder.list_from_iter(args)
    };
    let init = global_atoms()
        .put(modname.as_bytes(), AtomEncoding::Latin1, true)
        .expect("a truncated Latin-1 boot module name");
    vm.erl_first_process_otp(Term::atom(init), boot_list)
}

// Port of erts/emulator/beam/erl_init.c (early_init: erts_early_init_cpu_topology,
// erts_flxctr_setup, erts_thr_late_init), OTP-29.1.1.
pub(crate) fn early_init_thread_topology(
    no_schedulers: usize,
    pre: crate::natives::erl_cpu_topology::ErtsPreEarlyCpuTopology,
    max_reader_groups: usize,
    max_decentralized_counter_groups: usize,
    skip_read_topology: bool,
) {
    use crate::natives::erl_cpu_topology;

    let counts = erl_cpu_topology::erts_early_init_cpu_topology(
        pre.cpuinfo,
        no_schedulers,
        max_reader_groups,
        max_decentralized_counter_groups,
        skip_read_topology,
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
pub(crate) fn load_preloaded(erts_ebin: &Path) {
    let staging = crate::code_ix::erts_start_staging_code_ix(PRELOADED.len());
    for module in PRELOADED {
        let path = erts_ebin.join(format!("{module}.beam"));
        let name = global_atoms()
            .put(module.as_bytes(), AtomEncoding::Latin1, true)
            .expect("a builtin preload module name");
        let bytes = std::fs::read(&path).unwrap_or_else(|_| {
            erts_exit(
                ExitMode::Error,
                &format!("Failed to find preloaded code for module {module}"),
            )
        });
        let bytes = preload_strip(&bytes);
        // Port of erts/emulator/beam/beam_load.c:103-122 (erts_preload_module), OTP-29.1.1.
        let magic = crate::load::erts_alloc_loader_state();
        let stp = magic
            .downcast_ref::<crate::load::LoaderState>()
            .expect("allocated loader state");
        if let Err(error) = crate::load::erts_prepare_loading(stp, Term::NIL, name, &bytes) {
            drop(magic);
            let reason = crate::erl_printf::printf_t(error.reason(), -1);
            erts_exit(
                ExitMode::Error,
                &format!(
                    "Failed loading preloaded module {module} ({})",
                    String::from_utf8_lossy(&reason)
                ),
            );
        }
        crate::load::erts_finish_loading(&staging, stp);
    }
    staging.end().commit();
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
pub(crate) fn erl_init_atoms() {
    arinsal_term::intern_erl_init_atoms().expect("builtin erl_init atom names");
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
        let mut argv = vec!["arinsal".to_owned(), "-S".into(), "1".into(), "--".into()];
        crate::erl_init::early_init(&mut argv, pre, &[]).expect("early_init");
        arinsal_term::init_global_literals();
        arinsal_term::init_atom_table();
        arinsal_alloc::magic_ref::init_magic_ref_tables(1);
    });
}

/// The scheduler of this test process after `erl_init`, before `erts_start_schedulers`: a
/// process struct a test creates is only ever moved by the test itself.
#[cfg(test)]
pub(crate) fn test_scheduler_unstarted(workers: usize) -> &'static crate::Scheduler {
    crate::nif_test_support::erl_init_test_scheduler(workers, &[])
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
    if arinsal_thr_progress::erl_init::erts_initialized() {
        return;
    }
    drop(test_node());
    assert!(
        arinsal_thr_progress::erl_init::erts_initialized(),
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
        let launch = arinsal_args::parse(&argv, &env)
            .unwrap_or_else(|error| panic!("test node arguments: {error:?}"));
        let initial_env = [
            ("ROOTDIR".into(), launch.root_dir.clone()),
            ("BINDIR".into(), launch.bin_dir.clone()),
            ("EMU".into(), "beam".into()),
            ("PROGNAME".into(), "erl".into()),
            ("PATH".into(), launch.path.clone()),
        ];
        let mut vm = TestNode::new(
            erl_start(
                launch.emu_argv.clone(),
                pre,
                Path::new(&launch.root_dir),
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
