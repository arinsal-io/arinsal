use arinsal_difftest::child::{ChildExt as _, CommandExt as _};
use std::ffi::OsString;
use std::process::{Command, Stdio};

/// Re-exec a comparison without Cargo's test-binary-only dynamic-loader paths.
#[allow(dead_code)]
pub(crate) fn isolate_dyld_environment(test_name: &str) -> bool {
    const CHILD_MARKER: &str = "ARINSAL_DYLD_ENV_CHILD";
    if std::env::var_os(CHILD_MARKER).is_some() {
        return true;
    }

    let dyld_vars: Vec<OsString> = std::env::vars_os()
        .filter_map(|(key, _)| key.to_string_lossy().starts_with("DYLD_").then_some(key))
        .collect();
    if dyld_vars.is_empty() {
        return true;
    }

    let mut command = arinsal_difftest::child::timeout();
    command
        .arg("120")
        .arg(std::env::current_exe().expect("current test executable"))
        .args([test_name, "--nocapture"])
        .env(CHILD_MARKER, "1");
    for key in dyld_vars {
        command.env_remove(key);
    }
    let output = command
        .output_polled()
        .expect("start isolated test process");
    assert!(
        output.status.success(),
        "isolated {test_name} exited {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

const RESULT_MARKER: &str = "ARINSAL_RESULT:";

/// Run `expr` as `-eval` in a one-shot VM `program` (erl or the arinsal CLI) with `dir` on the
/// code path, and decode the result. The VM boots OTP like erl does, so its atom table, and
/// with it erts' hash order for atom keys, matches erl. `None` when the program cannot run.
pub(crate) fn eval_once(
    program: &std::path::Path,
    flags: &[&str],
    dir: &std::path::Path,
    expr: &str,
) -> Option<arinsal_etf::OwnedTerm> {
    let script = format!(
        "io:format(\"~s~s~n\", [\"{RESULT_MARKER}\", binary:encode_hex(term_to_binary(({expr})))]), halt()."
    );
    // Keep one-shot evaluations independent of the test runner's terminal and input descriptors.
    let mut child = arinsal_difftest::child::timeout()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "-s",
            "KILL",
            &(120 * arinsal_difftest::timeout_scale()).to_string(),
        ])
        .arg(program)
        .args(flags)
        .args(["-noshell", "-noinput", "-pa"])
        .arg(dir)
        .args(["-eval", &script])
        .spawn()
        .ok()?;
    let stderr = child.stderr.take()?;
    let stderr = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = std::io::Read::read_to_end(&mut { stderr }, &mut text);
        text
    });
    let mut stdout = Vec::new();
    std::io::Read::read_to_end(&mut child.stdout.take()?, &mut stdout).ok()?;
    let stderr = stderr.join().ok()?;
    // Once the test's in-process node has booted, SIGCHLD is ignored as in erts (sys.c
    // erts_sys_unix_later_init), so the kernel reaps the child and waitpid fails with ECHILD:
    // the exit status is gone and the marked result line alone tells success.
    match child.wait_polled() {
        Ok(status) if !status.success() => {
            eprintln!(
                "{} exited {status:?}: {}{}",
                program.display(),
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
            return None;
        }
        Ok(_) => {}
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {}
        Err(_) => return None,
    }
    let output = String::from_utf8(stdout).ok()?;
    // The logger prints its reports (deprecation warnings and the like) to the same stdout, as
    // in erl, so the result is the marked line, not the first one.
    let hex = output
        .lines()
        .find_map(|line| line.strip_prefix(RESULT_MARKER))?
        .trim();
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok())
        .collect::<Option<_>>()?;
    arinsal_etf::decode(&bytes).ok()
}

/// The reference result of `expr` from a fresh one-shot erl after compiling `source` as `module`.
/// `None` when `erlc` or `erl` is not available.
#[allow(dead_code)]
pub(crate) fn erl_once(module: &str, source: &str, expr: &str) -> Option<arinsal_etf::OwnedTerm> {
    let dir =
        std::env::temp_dir().join(format!("arinsal-erl-once-{}-{module}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!("{module}.erl"));
    std::fs::write(&file, source).ok()?;
    let compiled = Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(&file)
        .output_polled()
        .ok()?;
    let result = if compiled.status.success() {
        eval_once(std::path::Path::new("erl"), &[], &dir, expr)
    } else {
        None
    };
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// The arinsal result of `expr` in a one-shot CLI with the `beam` of `module` on the code path.
/// The CLI is the `arinsal` binary next to the test executable, as `port_exec_helper` finds it.
/// Panics when that binary is missing: build it with `cargo build -p arinsal_erl_main`.
#[allow(dead_code)]
pub(crate) fn arinsal_once(module: &str, beam: &[u8], expr: &str) -> arinsal_etf::OwnedTerm {
    let cli =
        arinsal_binary().expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let dir =
        std::env::temp_dir().join(format!("arinsal-cli-once-{}-{module}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create one-shot code dir");
    std::fs::write(dir.join(format!("{module}.beam")), beam).expect("write beam");
    let result = eval_once(&cli, &[], &dir, expr);
    let _ = std::fs::remove_dir_all(&dir);
    result.unwrap_or_else(|| panic!("arinsal one-shot failed for {expr}"))
}

/// Directory containing this build's `erl_child_setup` (forker_start's `$BINDIR`).
/// OTP's `inet_gethost` is linked beside it so BINDIR stays a complete erts bindir.
fn test_bindir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        arinsal_difftest::test_bindir(std::path::Path::new(env!("CARGO_BIN_EXE_erl_child_setup")))
    })
    .clone()
}

pub(crate) fn arinsal_binary() -> Option<std::path::PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let mut directory = executable.parent();
    while let Some(parent) = directory {
        let candidate = parent.join("arinsal");
        if candidate.is_file() {
            return Some(candidate);
        }
        directory = parent.parent();
    }
    None
}

/// Compile `source` as `module` with `erlc` and return the beam bytes. `None` when `erlc` is not
/// available.
#[allow(dead_code)]
pub(crate) fn erl_beam(module: &str, source: &str) -> Option<Vec<u8>> {
    let dir =
        std::env::temp_dir().join(format!("arinsal-erl-beam-{}-{module}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!("{module}.erl"));
    std::fs::write(&file, source).ok()?;
    let compiled = Command::new("erlc")
        .arg("-o")
        .arg(&dir)
        .arg(&file)
        .output_polled()
        .ok()?;
    let beam = if compiled.status.success() {
        std::fs::read(dir.join(format!("{module}.beam"))).ok()
    } else {
        None
    };
    let _ = std::fs::remove_dir_all(&dir);
    beam
}

/// The test binary's one node. erts runs one node per OS process (erl_init.c, erl_start) and an
/// OTP suite runs all its cases in it; a case loads its module here and evaluates in it. A case
/// that needs different emulator flags starts a separate OS process, never a second `Vm`.
///
/// The node boots as `erl -noshell -noinput` does: erlexec's argument handling
/// (`arinsal_args::parse`) and the release binary's `arinsal_vm::boot::erl_start`, which runs
/// `init:boot/1` with the `start_clean` boot script; cases run once `init:get_status()` is
/// `{started, started}`. Panics when no OTP root is found.
#[allow(dead_code)]
pub(crate) fn node() -> std::sync::MutexGuard<'static, Vm> {
    node_booted_with(&[])
}

/// [`node`] booted with the init arguments `init_args` after `-noshell -noinput` (`-boot
/// <script>`), for a case that compares with an `erl` started with the same arguments. The
/// first caller in the test process decides the arguments; the node is the process's only one.
#[allow(dead_code)]
pub(crate) fn node_booted_with(init_args: &[String]) -> std::sync::MutexGuard<'static, Vm> {
    static NODE: std::sync::OnceLock<std::sync::Mutex<Vm>> = std::sync::OnceLock::new();
    NODE.get_or_init(|| {
        let root = arinsal_difftest::reference::otp_root().expect("OTP root (erl on PATH)");
        let bindir = test_bindir();
        let mut env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
        env.insert("ERL_ROOTDIR".into(), root.display().to_string());
        env.insert("BINDIR".into(), bindir.display().to_string());
        let mut argv = vec!["arinsal".to_owned(), "-noshell".into(), "-noinput".into()];
        argv.extend_from_slice(init_args);
        eval_carrier::apply_eval_plus_s_argv(&mut argv);
        let carrier = concat!(env!("CARGO_MANIFEST_DIR"), "/eval_carrier");
        argv.extend(
            eval_carrier::eval_carrier_args(std::path::Path::new(carrier)).expect("eval carrier"),
        );
        let pre = arinsal_vm::boot::erts_pre_early_init_cpu_topology();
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
        let workers = arinsal_vm::boot::workers_from_emulator_flags(&launch.emulator, &pre.cpus);
        let mut vm = Vm::new(
            arinsal_vm::boot::erl_start(
                pre,
                std::path::Path::new(&launch.root_dir),
                &launch.boot_args,
                workers,
                false,
                true,
                None,
                &initial_env,
            )
            .expect("start test node"),
        );
        // `init:get_status/0` calls the registered `init`, which `init:boot/1` registers first.
        let init = arinsal_term::Term::atom(
            arinsal_term::global_atoms()
                .intern("init")
                .expect("intern init"),
        );
        for _ in 0..12_000 {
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
    // A failed case must not fail the cases after it.
    .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Load `beam` as the current code of its module the way a CT suite reloads a same-name module:
/// `erts_code_purger:purge/1` and `erlang:delete_module/1` (what code_server runs for
/// `code:purge/1` and `code:delete/1`), then `erlang:load_module/2`.
#[allow(dead_code)]
pub(crate) fn load_fresh(vm: &mut Vm, beam: &[u8]) {
    use arinsal_term::{Term, global_atoms};
    let module = beam_module_name(beam);
    let atom = Term::atom(global_atoms().intern(&module).unwrap());
    // Both report false when the module has no such code, the state of a first load.
    for (m, function) in [
        ("erts_code_purger", "purge"),
        ("erlang", "delete_module"),
        ("erts_code_purger", "purge"),
    ] {
        vm.eval_scheduled(m, function, &[atom], 1)
            .unwrap_or_else(|error| panic!("{m}:{function}({module}): {error:?}"));
    }
    crate::common::load_fixture(vm, beam).expect("load module");
}

/// Run `expr` in a separate `erl` OS process with `flags` and `beams` on the code path.
/// Returns `None` when `erl` is unavailable.
#[allow(dead_code)]
pub(crate) fn erl_peer_eval(
    flags: &[&str],
    beams: &[&[u8]],
    expr: &str,
) -> Option<arinsal_etf::OwnedTerm> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "arinsal-erl-peer-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).ok()?;
    for beam in beams {
        let module = beam_module_name(beam);
        std::fs::write(dir.join(format!("{module}.beam")), beam).ok()?;
    }
    let result = eval_once(std::path::Path::new("erl"), flags, &dir, expr);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Run `expr` in a separate `arinsal` OS process, as an erts test runs a peer node: `flags` are
/// emulator flags (`+D`), `beams` are put on the code path. For cases that need a fresh node or
/// different emulator flags; the test binary's own node stays untouched. Panics when the
/// `arinsal` binary is missing (`cargo build -p arinsal_erl_main`).
#[allow(dead_code)]
pub(crate) fn peer_eval(flags: &[&str], beams: &[&[u8]], expr: &str) -> arinsal_etf::OwnedTerm {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let cli =
        arinsal_binary().expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let dir = std::env::temp_dir().join(format!(
        "arinsal-peer-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create peer code dir");
    for beam in beams {
        let module = beam_module_name(beam);
        std::fs::write(dir.join(format!("{module}.beam")), beam).expect("write beam");
    }
    let result = eval_once(&cli, flags, &dir, expr);
    let _ = std::fs::remove_dir_all(&dir);
    result.unwrap_or_else(|| panic!("arinsal peer failed for {expr}"))
}

/// The test binary's node with every `.beam` in `dir` loaded as current code, standing in for
/// `-pa dir` on a node that loads modules lazily from its code path.
#[allow(dead_code)]
pub(crate) use fixture_code::beam_module_name;

/// The file read by `beamfile_read` with its decoded instructions. The node (whose atom table
/// the reader puts the atoms in) must be up: the caller passes it.
pub(crate) fn read_beam(_node: &Vm, beam: &[u8]) -> arinsal_beamops::disasm::Disassembly {
    arinsal_beamops::disasm::read(beam).expect("read beam")
}

pub(crate) fn node_with_dir(dir: &std::path::Path) -> std::sync::MutexGuard<'static, Vm> {
    let mut vm = node();
    for entry in std::fs::read_dir(dir).expect("read code dir") {
        let path = entry.expect("code dir entry").path();
        if path.extension().is_some_and(|ext| ext == "beam") {
            load_fresh(&mut vm, &std::fs::read(&path).expect("read beam"));
        }
    }
    vm
}

/// [`peer_eval`] over a code directory that already holds the beams (`-pa dir`).
#[allow(dead_code)]
pub(crate) fn peer_eval_dir(
    flags: &[&str],
    dir: &std::path::Path,
    expr: &str,
) -> arinsal_etf::OwnedTerm {
    let cli =
        arinsal_binary().expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    eval_once(&cli, flags, dir, expr).unwrap_or_else(|| panic!("arinsal peer failed for {expr}"))
}
mod fixture_code;
#[allow(unused_imports)]
pub(crate) use fixture_code::{load as load_fixture, load_over};
mod eval_carrier;
#[allow(unused_imports)]
pub(crate) use eval_carrier::{EvalError, ScheduledResult, Vm};

/// Evaluation result as a term on a heap of its own.
#[allow(dead_code)]
pub(crate) struct EvalResult {
    /// Returned Erlang term, valid while this value lives.
    pub term: arinsal_term::Term,
    _process: arinsal_vm::EmptyProcess,
}

impl Vm {
    /// Run an exported function and keep the result as a term.
    #[allow(dead_code)]
    pub(crate) fn eval_exported(
        &mut self,
        module: &str,
        function: &str,
        args: &[arinsal_term::Term],
    ) -> Result<EvalResult, EvalError> {
        let scheduled = self.eval_scheduled(module, function, args, 1)?;
        let mut process = self.new_process();
        let term = {
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            arinsal_term::from_owned(&scheduled.term, &mut heap)
                .map_err(|error| EvalError::Unsupported(format!("eval result: {error:?}")))?
        };
        Ok(EvalResult {
            term,
            _process: process,
        })
    }
}
