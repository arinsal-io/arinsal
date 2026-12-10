//! The runtime of a standalone NIF or table test: erl_start's `early_init` and `erl_init`, then
//! `erts_start_schedulers`, without loading a module or starting a first process.
//! Port of erts/emulator/beam/erl_init.c (erl_start: early_init, erl_init) and
//! erl_process.c (erts_start_schedulers), OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;

use std::path::PathBuf;
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

/// `BINDIR`: the build profile directory holding `erl_child_setup`, above the test binary in
/// `target/<profile>/deps`.
fn bindir() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary path");
    exe.ancestors()
        .skip(1)
        .find(|dir| dir.join("erl_child_setup").is_file())
        .unwrap_or_else(|| panic!("erl_child_setup is not built above {}", exe.display()))
        .to_path_buf()
}

/// The runtime after `erl_init`, before `erts_start_schedulers`: the scheduler data, run queues
/// and process table exist and no scheduler thread runs. One runtime per OS process, as erts.
// Port of erts/emulator/beam/erl_init.c (erl_start: early_init, erts_sys_env_init, erl_init),
// OTP-29.1.1.
pub(crate) fn erl_init_test_scheduler(
    workers: usize,
    emu_flags: &[&str],
) -> &'static crate::Scheduler {
    static SCHEDULER: OnceLock<&'static crate::Scheduler> = OnceLock::new();
    SCHEDULER.get_or_init(|| {
        let root = arinsal_test_child::otp_root()
            .expect("OTP root: set ARINSAL_OTP_ROOT or put erl on PATH");
        let pre = crate::natives::erl_cpu_topology::erts_pre_early_init_cpu_topology();
        let mut argv = vec!["arinsal".to_owned(), "-S".into(), workers.to_string()];
        argv.extend(emu_flags.iter().map(|flag| (*flag).to_owned()));
        argv.push("--".into());
        let initial_env = [
            ("ROOTDIR".into(), root.display().to_string()),
            ("BINDIR".into(), bindir().display().to_string()),
            ("EMU".into(), "beam".into()),
            ("PROGNAME".into(), "erl".into()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_default()),
        ];
        let (vm, _, _) =
            crate::erl_init::erl_start_init(argv, pre, &initial_env).expect("erl_start");
        // The node's tables live as long as the OS process, as erts never frees them.
        Box::leak(Box::new(vm));
        crate::erl_process::erts_scheduler()
    })
}

/// The test runtime after `erl_init`, before `erts_start_schedulers`: erl_start's
/// `erts_init_process` and `init_io` create the process and port tables at this point, while no
/// scheduler, aux, poll or dirty thread runs and allocates on the shared `ll_alloc` instance.
// Port of erts/emulator/beam/erl_init.c (erl_start: early_init, erl_init), OTP-29.1.1.
pub fn erl_init_test_runtime() {
    let _ = erl_init_test_scheduler(1, &[]);
}

/// `bga` of the test runtime: erl_init runs `init_atom_table` and then `beamasm_init`, which
/// creates the one global assembler a module assembler calls.
// Port of erts/emulator/beam/erl_init.c (erl_init: init_atom_table before beamasm_init) and
// jit/beam_jit_main.cpp (beamasm_init: bga), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub fn test_bga() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    erl_init_test_runtime();
    crate::beamasm_integration::bga().expect("beamasm_init creates bga")
}

/// `bga` of the runtime a test already started with `erl_start` (`common::node()`): the one
/// runtime of the OS process, so no second `early_init` runs.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_init: bga), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub fn started_runtime_bga() -> &'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler {
    crate::beamasm_integration::bga().expect("the started runtime's beamasm_init created bga")
}

/// Start the scheduler threads of the test runtime before a standalone test loads a NIF
/// library or uses a table.
pub fn start_nif_test_scheduler() {
    start_test_schedulers(1);
}

/// Start the test runtime with `workers` normal schedulers and the early emulator flags
/// `emu_flags` (in erlexec's `-` form), which `early_init` reads.
pub fn start_test_schedulers_with(workers: usize, emu_flags: &[&str]) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = erl_init_test_scheduler(workers, emu_flags);
        crate::process::erts_start_schedulers().expect("erts_start_schedulers");
    });
}

/// Start the test runtime with `workers` normal schedulers (`+S workers`), for a test whose
/// code runs on several scheduler threads. The first start in the OS process decides the count,
/// as one runtime runs per OS process.
pub fn start_test_schedulers(workers: usize) {
    start_test_schedulers_with(workers, &[]);
}

/// A process of the test runtime that no process table entry holds (erl_init.c's `parent`:
/// `erts_init_empty_process`), for tests that run a match program as a BIF caller does.
pub fn new_test_process() -> crate::EmptyProcess {
    start_nif_test_scheduler();
    crate::EmptyProcess::new()
}

/// `c_p` of a process [`new_test_process`] returned, for BIF-level code under test.
pub fn test_c_p(process: &mut crate::EmptyProcess) -> crate::CP<'_> {
    process.c_p()
}

/// Run `f` on normal scheduler 1 and return its result: code that erts runs only on a normal
/// scheduler, such as a caller of `erts_schedule_thr_prgr_later_op` (erl_process.c
/// `enqueue_later_op` asserts `esdp && !dirty`), runs there as misc aux work.
pub fn run_on_normal_scheduler<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    run_on_scheduler(1, f)
}

/// Run `f` as misc aux work on normal scheduler `ix` (1-based) and return its result.
pub fn run_on_scheduler<R: Send + 'static>(ix: usize, f: impl FnOnce() -> R + Send + 'static) -> R {
    start_nif_test_scheduler();
    let (done, result) = mpsc::channel::<R>();
    arinsal_drv::misc_aux_work::schedule_owned(ix, move || done.send(f()).unwrap());
    result.recv_timeout(Duration::from_secs(60)).unwrap()
}

/// Wait until scheduler 1 has run the thread-progress later ops queued on it before this call,
/// as `erts_debug:set_internal_state(wait, thread_progress)` waits for a later op of its own.
// Port of erts/emulator/beam/erl_process.c:2475 (later_thr_debug_wait_completed), OTP-29.1.1.
pub fn wait_for_thread_progress() {
    let (done, reached) = mpsc::channel::<()>();
    run_on_normal_scheduler(move || raw::schedule_thread_progress_wait(done));
    reached.recv_timeout(Duration::from_secs(60)).unwrap();
}

/// Wait until scheduler 1 processes the aux work already queued by the test thread.
pub fn wait_for_nif_test_aux_work() {
    let (reached, processed) = mpsc::channel::<()>();
    arinsal_drv::misc_aux_work::schedule_owned(1, move || reached.send(()).unwrap());
    processed.recv_timeout(Duration::from_secs(5)).unwrap();
}
