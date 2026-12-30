//! Argument preparation for an OTP 29 `erl` compatible launcher.
//!
//! `parse` reproduces the launcher's source ordering and the preloaded `init`
//! module's argument grouping. It does not start an emulator.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// A read-only environment supplied by the caller.
pub trait Env {
    /// Return the value of an environment variable, if set.
    fn get(&self, name: &str) -> Option<String>;
}

/// The host environment adapter for a future CLI entry point.
pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

impl Env for BTreeMap<String, String> {
    fn get(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
}

impl Env for std::collections::HashMap<String, String> {
    fn get(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }
}

/// A flag and its values as returned by `init:get_arguments/0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitFlag {
    /// Flag name without the leading hyphen.
    pub name: String,
    /// Values up to the next flag or separator.
    pub values: Vec<String>,
}

/// The argument data passed to the preloaded `init` module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitArgs {
    /// Flags in the order returned by `init:get_arguments/0`.
    pub flags: Vec<InitFlag>,
    /// Arguments exposed by `init:get_plain_arguments/0`.
    pub plain_args: Vec<String>,
}

/// Code-path pieces `init` and `code_server` derive from boot arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodePath {
    /// `-pa` directories. Later groups come first.
    pub prepend: Vec<String>,
    /// `-pz` directories, in command order.
    pub append: Vec<String>,
    /// First non-empty `-path`, which replaces the default loader path.
    pub replace: Option<Vec<String>>,
    /// False only when the first `-mode` value is `embedded`.
    pub interactive: bool,
}

impl InitArgs {
    /// Return every occurrence of a flag, like `init:get_argument/1`.
    pub fn get_argument(&self, name: &str) -> Option<Vec<&[String]>> {
        let values: Vec<_> = self
            .flags
            .iter()
            .filter(|flag| flag.name == name)
            .map(|flag| flag.values.as_slice())
            .collect();
        (!values.is_empty()).then_some(values)
    }

    /// Directories `init:boot/1` and `code_server` take from these arguments.
    ///
    /// Port of `erts/preloaded/src/init.erl:1259` (`path_flags`) and
    /// `lib/kernel/src/code.erl:1741` (`start_get_mode`), OTP-29.1.1.
    pub fn code_path(&self) -> CodePath {
        let groups = |name: &str| -> Vec<&[String]> { self.get_argument(name).unwrap_or_default() };
        let mut prepend = Vec::new();
        for group in groups("pa").into_iter().rev() {
            prepend.extend(group.iter().cloned());
        }
        let mut append = Vec::new();
        for group in groups("pz") {
            append.extend(group.iter().cloned());
        }
        let replace = groups("path")
            .into_iter()
            .find(|values| !values.is_empty())
            .map(|values| values.to_vec());
        let interactive = groups("mode")
            .first()
            .is_none_or(|values| !(values.len() == 1 && values[0] == "embedded"));
        CodePath {
            prepend,
            append,
            replace,
            interactive,
        }
    }
}

/// Group a boot-argument vector the way `init:boot/1` does.
///
/// Port of `erts/preloaded/src/init.erl:1668` (`parse_boot_args`), OTP-29.1.1.
pub fn arguments_from_boot(tokens: &[String]) -> InitArgs {
    parse_init(tokens)
}

/// Fully prepared launch data for the VM and `init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The emulator's `argv` as erlexec builds it (`Eargsp`): the program, the emulator
    /// switches (`+X` turned into `-X`, with their values), `--`, `-root`, `-bindir`,
    /// `-progname`, `--` and the init arguments.
    pub emu_argv: Vec<String>,
    /// Arguments visible to `init`.
    pub init: InitArgs,
    /// Erlang installation root.
    pub root_dir: String,
    /// ERTS executable directory.
    pub bin_dir: String,
    /// First `-boot` value. `init:boot/1` uses the first occurrence.
    pub boot_script: Option<String>,
    /// First `-mode` value. `code` treats only `embedded` as embedded mode.
    pub mode: Option<String>,
    /// Whether `-noshell` was selected.
    pub noshell: bool,
    /// Whether `-detached` was selected.
    pub detached: bool,
    /// First `-sname` value. `erl_distribution` uses the first occurrence.
    pub sname: Option<String>,
    /// First `-name` value. `erl_distribution` uses the first occurrence.
    pub name: Option<String>,
    /// `-env` assignments, in their final values.
    pub set_env: BTreeMap<String, String>,
    /// The init arguments: `emu_argv` after the first `--`, which `erl_start` passes to
    /// `erl_init:start/2`.
    pub boot_args: Vec<String>,
    /// `PATH` as erlexec leaves it for the emulator and its children.
    pub path: String,
    /// Command erlexec runs through `system()` before it starts the emulator:
    /// `"$BINDIR/epmd" -daemon` or the `-epmd` value, for a node with `-sname` or
    /// `-name` unless `-start_epmd false` or `-no_epmd` turns it off.
    pub epmd_daemon: Option<String>,
    /// Text that erlexec prints instead of starting the emulator (`-emu_args_exit`,
    /// `-emu_name_exit`, `-emu_qouted_cmd_exit`).
    pub print_and_exit: Option<String>,
    /// `-emu_args`: print the emulator command before it runs.
    pub verbose: bool,
}

impl Launch {
    /// The emulator switches of [`Launch::emu_argv`]: after the program, before the first
    /// `--`.
    pub fn emulator_switches(&self) -> &[String] {
        let end = self
            .emu_argv
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(self.emu_argv.len());
        &self.emu_argv[1.min(end)..end]
    }
}

/// Compute the `PATH` erlexec exports: ERTS bindir first, then `<root>/bin`
/// when the root is not on `PATH` yet, with later bindir duplicates removed.
// Port of erts/etc/common/erlexec.c:553-618, OTP-29.1.1.
pub fn erlexec_path(bin_dir: &str, root_dir: &str, path: Option<&str>) -> String {
    match path {
        None => format!("{bin_dir}:{root_dir}/bin"),
        Some(path) if !path.contains(root_dir) => format!("{bin_dir}:{root_dir}/bin:{path}"),
        Some(path) => {
            let mut out = bin_dir.to_owned();
            for element in path.split(':').filter(|element| *element != bin_dir) {
                out.push(':');
                out.push_str(element);
            }
            out
        }
    }
}

/// An argument rejected before VM boot.
#[derive(Debug, Error)]
pub enum ArgsError {
    /// A flag requires a following value.
    #[error("missing value for {0}")]
    MissingValue(String),
    /// A value is invalid for its flag.
    #[error("invalid value for {flag}: {value}")]
    InvalidValue { flag: String, value: String },
    /// The emulator does not recognize a plus option.
    #[error("unknown emulator flag {0}")]
    UnknownEmulatorFlag(String),
    /// An arguments file cannot be read.
    #[error("cannot read arguments file {path}: {source}")]
    ArgsFile {
        /// Requested filename.
        path: String,
        /// Filesystem failure.
        #[source]
        source: std::io::Error,
    },
    /// Nested arguments files exceed the supported limit.
    #[error("arguments files nested more than 64 levels")]
    ArgsFileDepth,
    /// A launcher action requires a later integration stage.
    #[error("unsupported launcher option {0}")]
    UnsupportedOption(String),
    /// Stderr text `erl` writes before exiting 1.
    #[error("{0}")]
    ErlDiagnostic(String),
}

impl ArgsError {
    /// Process status and stderr bytes a launcher should produce.
    pub fn exit_report(&self) -> (i32, String) {
        match self {
            ArgsError::ErlDiagnostic(text) => {
                let mut text = text.clone();
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                (1, text)
            }
            other => (2, format!("arinsal: {other}\n")),
        }
    }
}

// Port of erts/etc/common/erlexec.c:1282 (usage_aux), OTP-29.1.1.
const ERL_USAGE: &str = "Usage: erl [-version] [-sname NAME | -name NAME] [-noshell] [-noinput] [-env VAR VALUE] [-compile file ...] [-make] [-man [manopts] MANPAGE] [-x] [-emu_args] [-start_epmd BOOLEAN] [-emu_type TYPE] [-emu_flavor FLAVOR] [-args_file FILENAME] [+A THREADS] [+a SIZE] [+B[c|d|i]] [+c [BOOLEAN]] [+C MODE] [+dcg DECENTRALIZED_COUNTER_GROUPS_LIMIT] [+h HEAP_SIZE_OPTION] [+J[Pperf|Msingle] JIT_OPTION] [+M<SUBSWITCH> <ARGUMENT>] [+P MAX_PROCS] [+Q MAX_PORTS] [+r] [+rg READER_GROUPS_LIMIT] [+s<SUBSWITCH> SCHEDULER_OPTION] [+S NO_SCHEDULERS:NO_SCHEDULERS_ONLINE] [+SP PERCENTAGE_SCHEDULERS:PERCENTAGE_SCHEDULERS_ONLINE] [+T LEVEL] [+V] [+v] [+W<i|w|e>] [+z MISC_OPTION] [args ...]";

// Port of erts/etc/common/erlexec.c:55-126 (plusM_au_allocs, plusM_au_alloc_switches,
// plusM_other_switches) and :1007-1025, OTP-29.1.1.
fn plus_m_takes_separate_value(rest: &str) -> bool {
    const ALLOCATORS: &str = "uBIDEFHLRSTZ";
    const ALLOC_SWITCHES: &[&str] = &[
        "as", "asbcst", "atags", "acul", "acnl", "acfml", "acful", "cp", "e", "t", "lmbcs",
        "mbcgs", "mbsd", "mmbcs", "mmmbc", "mmsbc", "msbclt", "ramv", "rmbcmt", "rsbcmt", "rsbcst",
        "sbct", "smbcs",
    ];
    const OTHER: &[&str] = &[
        "ea", "umadtn", "ummc", "uycs", "usac", "im", "is", "lpm", "Mamcbf", "Mrmcbf", "Mmcs",
        "Mscs", "Mscrfsd", "Msco", "Mscrpm", "Mlp", "Ye", "Ym", "Ytp", "Ytt", "Iscs", "Xscs",
        "dai",
    ];
    OTHER.contains(&rest)
        || rest.chars().next().is_some_and(|c| ALLOCATORS.contains(c))
            && ALLOC_SWITCHES.contains(&&rest[1..])
}

/// Parse launcher `argv` (including `argv[0]`) using only the supplied environment.
///
/// Port of `erts/etc/common/erlexec.c` (`initial_argv_massage` and the main
/// option loop) and `erts/preloaded/src/init.erl` (`parse_boot_args`), OTP-29.1.1.
pub fn parse<S: AsRef<str>>(argv: &[S], env: &impl Env) -> Result<Launch, ArgsError> {
    let argv: Vec<&str> = argv.iter().map(AsRef::as_ref).collect();
    // Port of erts/etc/common/erlexec.c:1680 (get_parameters), OTP-29.1.1: ROOTDIR and BINDIR
    // from the `erl` script, or else the directory of the program.
    let root_override = env
        .get("ARINSAL_OTP_ROOT")
        .filter(|root| !root.is_empty())
        .or_else(|| env.get("ERL_ROOTDIR").filter(|root| !root.is_empty()));
    let root_dir = root_override
        .clone()
        .or_else(|| env.get("ROOTDIR").filter(|root| !root.is_empty()))
        .or_else(|| {
            let executable = std::env::current_exe().ok()?;
            Some(
                installed_otp_root(&executable)?
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .or_else(|| infer_root(argv.first().copied().unwrap_or("")))
        .or_else(|| discover_otp_root(env))
        .unwrap_or_default();
    let bin_dir = root_override
        .map(|root| format!("{root}/erts-{}/bin", env!("ARINSAL_ERTS_VERSION")))
        .or_else(|| env.get("BINDIR"))
        .unwrap_or_else(|| {
            if root_dir.is_empty() {
                String::new()
            } else {
                format!("{root_dir}/erts-{}/bin", env!("ARINSAL_ERTS_VERSION"))
            }
        });
    let progname = env.get("PROGNAME").unwrap_or_else(|| "erl".into());

    let mut args = Vec::new();
    let mut extras = Vec::new();
    let mut ending_start = Vec::new();
    let release_flags = tokenize(
        &env.get(concat!("ERL_OTP", env!("ARINSAL_OTP_RELEASE"), "_FLAGS"))
            .unwrap_or_default(),
        false,
    );
    massage_source(
        release_flags,
        true,
        &mut args,
        &mut extras,
        &mut ending_start,
    )?;
    let aflags = tokenize(&env.get("ERL_AFLAGS").unwrap_or_default(), false);
    massage_source(aflags, true, &mut args, &mut extras, &mut ending_start)?;
    massage_source(
        argv.iter().skip(1).map(|s| (*s).to_owned()).collect(),
        false,
        &mut args,
        &mut extras,
        &mut ending_start,
    )?;
    let flags = tokenize(&env.get("ERL_FLAGS").unwrap_or_default(), false);
    massage_source(flags, true, &mut args, &mut extras, &mut ending_start)?;
    let zflags = tokenize(&env.get("ERL_ZFLAGS").unwrap_or_default(), false);
    massage_source(zflags, true, &mut args, &mut extras, &mut ending_start)?;
    if !extras.is_empty() {
        args.push("-extra".into());
        args.extend(extras);
    }
    args.extend(ending_start);

    // Port of erts/etc/common/erlexec.c (Eargsp): the emulator path comes from the caller.
    let mut emu_argv = vec![argv.first().copied().unwrap_or("beam").to_owned()];
    let mut set_env = BTreeMap::new();
    let mut init_tokens = Vec::new();
    if let Some(home) = env.get("HOME") {
        init_tokens.extend(["-home".into(), home]);
    }
    // Port of erts/etc/common/erlexec.c:1754 (add_epmd_port), OTP-29.1.1.
    if let Some(port) = env.get("ERL_EPMD_PORT") {
        init_tokens.extend(["-epmd_port".into(), port]);
    }
    init_tokens.push("--".into());
    let mut i = 0;
    let mut extra = false;
    let mut emu_type: Option<String> = None;
    let mut emu_flavor: Option<String> = None;
    let mut saw_emulator_selector = false;
    // Port of erts/etc/common/erlexec.c:428-434 (isdistributed, no_epmd, proto_dist, start_epmd,
    // epmd_prog), OTP-29.1.1.
    let mut is_distributed = false;
    let mut no_epmd = false;
    let mut proto_dist = false;
    let mut start_epmd = true;
    let mut epmd_prog: Option<String> = None;
    let mut print_args_exit = false;
    let mut print_name_exit = false;
    let mut print_quoted_cmd_exit = false;
    let mut verbose = false;
    while i < args.len() {
        let token = &args[i];
        if extra {
            init_tokens.push(token.clone());
            i += 1;
            continue;
        }
        if token == "-extra" {
            extra = true;
            init_tokens.push(token.clone());
            i += 1;
            continue;
        }
        if token == "-env" {
            let name = args
                .get(i + 1)
                .ok_or_else(|| ArgsError::MissingValue(token.clone()))?;
            let value = args
                .get(i + 2)
                .ok_or_else(|| ArgsError::MissingValue(token.clone()))?;
            set_env.insert(name.clone(), value.clone());
            i += 3;
            continue;
        }
        if matches!(
            token.as_str(),
            "-sname" | "-name" | "-emu_type" | "-emu_flavor"
        ) {
            // Port of erts/etc/common/erlexec.c:412 (NEXT_ARG_CHECK) and the
            // -sname/-name/-emu_type/-emu_flavor arms, OTP-29.1.1.
            let value = require_erl_value(&args, i, token)?;
            if token == "-sname" || token == "-name" {
                is_distributed = true;
            }
            if token == "-emu_type" {
                emu_type = Some(value.clone());
                saw_emulator_selector = true;
            } else if token == "-emu_flavor" {
                // Port of erts/etc/common/erlexec.c:532 (-emu_flavor), OTP-29.1.1: the flavor
                // names an emulator file that validate_emulator looks up below.
                emu_flavor = Some(value.clone());
                saw_emulator_selector = true;
            }
            init_tokens.push(token.clone());
            init_tokens.push(value);
            i += 2;
            continue;
        }
        if token == "-man" {
            return Err(ArgsError::UnsupportedOption(token.clone()));
        }
        // Port of erts/etc/common/erlexec.c:663 (-compile), :718 (-emu_args*), :757 (-make) and
        // :857 (-version), OTP-29.1.1.
        match token.as_str() {
            "-compile" => {
                init_tokens
                    .extend(["-noshell", "-noinput", "-s", "c", "lc_batch"].map(String::from));
                emu_argv.push("-B".into());
                i += 1;
                continue;
            }
            "-make" => {
                init_tokens.extend(
                    ["-noshell", "-noinput", "-s", "make", "all_or_nothing"].map(String::from),
                );
                emu_argv.push("-B".into());
                // The rest of the command line is skipped, and the node halts afterwards.
                init_tokens.extend(["-s", "erlang", "halt"].map(String::from));
                break;
            }
            "-version" => {
                emu_argv.push("-V".into());
                i += 1;
                continue;
            }
            "-emu_args" => {
                verbose = true;
                i += 1;
                continue;
            }
            "-emu_args_exit" => {
                print_args_exit = true;
                i += 1;
                continue;
            }
            "-emu_name_exit" => {
                print_name_exit = true;
                break;
            }
            "-emu_qouted_cmd_exit" => {
                print_quoted_cmd_exit = true;
                i += 1;
                continue;
            }
            _ => {}
        }
        if token == "-epmd" {
            // Port of erts/etc/common/erlexec.c:728 (-epmd), OTP-29.1.1: the command replaces
            // the default epmd start and is not passed on.
            epmd_prog = Some(require_erl_value(&args, i, token)?);
            i += 2;
            continue;
        }
        if token == "-start_epmd" {
            // Port of erts/etc/common/erlexec.c:835 (-start_epmd), OTP-29.1.1.
            let value = require_erl_value(&args, i, token)?;
            start_epmd = match value.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "Expected boolean argument for '-start_epmd'.\n{ERL_USAGE}\n"
                    )));
                }
            };
            init_tokens.push(token.clone());
            init_tokens.push(value);
            i += 2;
            continue;
        }
        if token == "-no_epmd" {
            // Port of erts/etc/common/erlexec.c:792 (-no_epmd), OTP-29.1.1.
            no_epmd = true;
            start_epmd = false;
        }
        if token == "-proto_dist" {
            // Port of erts/etc/common/erlexec.c:801 (-proto_dist), OTP-29.1.1.
            let value = require_erl_value(&args, i, token)?;
            proto_dist = true;
            init_tokens.push(token.clone());
            init_tokens.push(value);
            i += 2;
            continue;
        }
        if token == "-detached" {
            init_tokens.extend(["-detached".into(), "-noshell".into(), "-noinput".into()]);
            i += 1;
            continue;
        }
        if token == "-noinput" {
            init_tokens.extend(["-noshell".into(), "-noinput".into()]);
            i += 1;
            continue;
        }
        if token == "-configfd" {
            // Port of erts/etc/common/erlexec.c:688 (-configfd), OTP-29.1.1: a configuration on
            // standard input leaves none for the shell to read.
            if require_erl_value(&args, i, token)? == "0" {
                init_tokens.extend(["-noshell".into(), "-noinput".into()]);
            }
        }
        if token == "++S" {
            init_tokens.extend(["-noshell".into(), "-S".into()]);
            init_tokens.extend(args[i + 1..].iter().cloned());
            break;
        }
        if token.starts_with('+') && !token.starts_with("++") {
            i += plus_arg(&args, i, &mut emu_argv)?;
            continue;
        }
        init_tokens.push(token.clone());
        i += 1;
    }
    // Port of erts/etc/common/erlexec.c:1121, OTP-29.1.1: inet_tcp, the default distribution
    // protocol, needs epmd.
    if no_epmd && !proto_dist {
        return Err(ArgsError::ErlDiagnostic(
            "erlexec: Missing -proto_dist option, expected when using -no_epmd.\n".into(),
        ));
    }
    if saw_emulator_selector {
        // Port of erts/etc/common/erlexec.c:350 (add_extra_suffixes) and
        // :1240 (ENOENT emulator type/flavor), OTP-29.1.1.
        validate_emulator(
            &bin_dir,
            emu_type.as_deref(),
            emu_flavor.as_deref().unwrap_or("smp"),
        )?;
    }
    let mut boot_tokens = vec![
        "-root".into(),
        root_dir.clone(),
        "-bindir".into(),
        bin_dir.clone(),
        "-progname".into(),
        progname,
    ];
    boot_tokens.push("--".into());
    boot_tokens.extend(init_tokens);
    let boot_args = boot_tokens.clone();
    // Port of erts/etc/common/erlexec.c:1151-1162 (add_Eargs(sep) ... the init args),
    // OTP-29.1.1.
    emu_argv.push("--".into());
    emu_argv.extend(boot_tokens.iter().cloned());
    let init = parse_init(&boot_tokens);
    // init:get_flag/3 and erl_distribution use the first occurrence.
    let first = |name: &str| {
        init.get_argument(name)
            .and_then(|groups| groups.first().and_then(|values| values.first()).cloned())
    };
    let path = erlexec_path(&bin_dir, &root_dir, env.get("PATH").as_deref());
    // Port of erts/etc/common/erlexec.c:1131 and :1328 (start_epmd_daemon), OTP-29.1.1.
    let epmd_daemon = (is_distributed && start_epmd)
        .then(|| epmd_prog.unwrap_or_else(|| format!("\"{bin_dir}/epmd\" -daemon")));
    let emulator = emulator_file(emu_type.as_deref(), emu_flavor.as_deref().unwrap_or("smp"));
    // Port of erts/etc/common/erlexec.c:720 (-emu_name_exit) and :1170-1184
    // (print_qouted_cmd_exit, print_args_exit), OTP-29.1.1.
    let print_and_exit = if print_name_exit {
        Some(format!("{emulator}\n"))
    } else if print_quoted_cmd_exit {
        let mut text = format!("\"{bin_dir}/{emulator}\" ");
        for arg in &emu_argv[1..] {
            text.push_str(&format!("\"{arg}\" "));
        }
        text.push('\n');
        Some(text)
    } else if print_args_exit {
        Some(emu_argv[1..].iter().map(|arg| format!("{arg}\n")).collect())
    } else {
        None
    };
    Ok(Launch {
        path,
        boot_script: first("boot"),
        mode: first("mode"),
        noshell: init.get_argument("noshell").is_some(),
        detached: init.get_argument("detached").is_some(),
        sname: first("sname"),
        name: first("name"),
        emu_argv,
        init,
        root_dir,
        bin_dir,
        set_env,
        boot_args,
        epmd_daemon,
        print_and_exit,
        verbose,
    })
}

/// The OTP root of an installed runtime, whose program is `<root>/erts-<vsn>/bin/<name>`.
pub fn installed_otp_root(executable: &Path) -> Option<PathBuf> {
    let bin = executable.parent()?;
    let erts = bin.parent()?;
    (bin.file_name()? == "bin"
        && erts.file_name()? == concat!("erts-", env!("ARINSAL_ERTS_VERSION")))
    .then(|| erts.parent().map(Path::to_path_buf))?
}

/// Discover the OTP root through an `erl` executable other than this process.
///
/// A launcher shim may itself be named `erl`; excluding the current executable
/// prevents root discovery from recursively starting the same emulator.
// Port of erts/etc/common/erlexec.c:1632-1650, OTP-29.1.1.
pub fn discover_otp_root(env: &impl Env) -> Option<String> {
    let path = env.get("PATH")?;
    let current = std::env::current_exe()
        .ok()
        .and_then(|executable| executable.canonicalize().ok())?;
    let executable = if cfg!(windows) { "erl.exe" } else { "erl" };
    let directories: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|directory| {
            let candidate = directory.join(executable);
            if !candidate.exists() {
                return true;
            }
            candidate
                .canonicalize()
                .is_ok_and(|resolved| resolved != current)
        })
        .collect();
    let candidates: Vec<PathBuf> = directories
        .iter()
        .map(|directory| directory.join(executable))
        .filter(|candidate| candidate.is_file())
        .collect();
    let safe_path = std::env::join_paths(&directories).ok()?;
    for candidate in candidates {
        let Ok(output) = std::process::Command::new(candidate)
            .env("PATH", &safe_path)
            .args([
                "-noshell",
                "-eval",
                "io:format(\"~s\",[code:root_dir()]),halt().",
            ])
            .output()
        else {
            continue;
        };
        if output.status.success()
            && let Ok(root) = String::from_utf8(output.stdout)
            && !root.is_empty()
        {
            return Some(root);
        }
    }
    None
}

fn infer_root(executable: &str) -> Option<String> {
    let path = Path::new(executable);
    let parent = path.parent()?;
    if parent.file_name()?.to_str()? == "bin" {
        let grandparent = parent.parent()?;
        if grandparent.file_name()?.to_str()?.starts_with("erts-") {
            return Some(grandparent.parent()?.to_string_lossy().into_owned());
        }
        return Some(grandparent.to_string_lossy().into_owned());
    }
    None
}

// Port of erlexec.c:1770-1929 (build_args_from_string), OTP-29.1.1.
fn tokenize(input: &str, comments: bool) -> Vec<String> {
    let mut result = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        if comments && ch == '#' {
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            continue;
        }
        let mut token = String::new();
        let mut quote = None;
        while let Some(&c) = chars.peek() {
            if quote.is_none() && (c.is_ascii_whitespace() || (comments && c == '#')) {
                break;
            }
            chars.next();
            match (quote, c) {
                (None, '\'') | (None, '"') => quote = Some(c),
                (Some(q), c) if q == c => quote = None,
                (None, '\\') => {
                    if let Some(next) = chars.next() {
                        token.push(next);
                    }
                }
                _ => token.push(c),
            }
        }
        result.push(token);
    }
    result
}

// Port of erlexec.c:2106-2259 (args_file expansion and source merge), OTP-29.1.1.
fn massage_source(
    mut tokens: Vec<String>,
    from_string: bool,
    args: &mut Vec<String>,
    extras: &mut Vec<String>,
    ending_start: &mut Vec<String>,
) -> Result<(), ArgsError> {
    if tokens.is_empty() {
        return Ok(());
    }
    if from_string && !tokens.iter().any(|s| s == "-extra") {
        tokens.push("--".into());
    }
    massage_tokens(&tokens, args, extras, ending_start, 0, !from_string)?;
    if !from_string {
        args.push("--".into());
    }
    Ok(())
}

fn massage_tokens(
    tokens: &[String],
    args: &mut Vec<String>,
    extras: &mut Vec<String>,
    ending_start: &mut Vec<String>,
    depth: usize,
    command_line: bool,
) -> Result<(), ArgsError> {
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "-args_file" => {
                let file = tokens
                    .get(i + 1)
                    .ok_or_else(|| ArgsError::MissingValue("-args_file".into()))?;
                if depth >= 64 {
                    return Err(ArgsError::ArgsFileDepth);
                }
                let contents = fs::read_to_string(file).map_err(|source| ArgsError::ArgsFile {
                    path: file.clone(),
                    source,
                })?;
                let mut nested = tokenize(&contents, true);
                if !nested.is_empty() {
                    if !nested.iter().any(|s| s == "-extra") {
                        nested.push("--".into());
                    }
                    massage_tokens(&nested, args, extras, ending_start, depth + 1, false)?;
                }
                i += 2;
            }
            "-extra" => {
                extras.extend_from_slice(&tokens[i + 1..]);
                args.push("--".into());
                return Ok(());
            }
            "-S" if command_line => {
                ending_start.push("++S".into());
                ending_start.extend(
                    tokens[i + 1..]
                        .iter()
                        .map(|v| if v == "--" { "\\--".into() } else { v.clone() }),
                );
                args.push("--".into());
                return Ok(());
            }
            _ => {
                args.push(tokens[i].clone());
                i += 1;
            }
        }
    }
    Ok(())
}

// Port of init.erl:1668-1748 (parse_boot_args, check, get_args), OTP-29.1.1.
fn parse_init(tokens: &[String]) -> InitArgs {
    let mut result = InitArgs::default();
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        if token == "-extra" {
            result.plain_args.extend_from_slice(&tokens[i + 1..]);
            break;
        }
        if token == "--" {
            i += 1;
            continue;
        }
        if token == "-S" && !tokens[i + 1..].iter().any(|v| v == "--") {
            break;
        }
        if token == "-s" || token == "-run" || token == "-eval" {
            i += 1;
            while i < tokens.len() && !is_boundary(&tokens[i], &tokens[i + 1..]) {
                i += 1;
            }
            continue;
        }
        if let Some(name) = token.strip_prefix('-') {
            i += 1;
            let start = i;
            while i < tokens.len() && !is_boundary(&tokens[i], &tokens[i + 1..]) {
                i += 1;
            }
            result.flags.push(InitFlag {
                name: name.into(),
                values: tokens[start..i].to_vec(),
            });
            continue;
        }
        result.plain_args.push(token.clone());
        i += 1;
    }
    result
}

fn is_boundary(token: &str, rest: &[String]) -> bool {
    token == "--"
        || token == "-extra"
        || token == "-s"
        || token == "-run"
        || token == "-eval"
        || (token == "-S" && !rest.iter().any(|s| s == "--"))
        || token.starts_with('-')
}

// Port of erts/etc/common/erlexec.c:412 (NEXT_ARG_CHECK), OTP-29.1.1.
fn require_erl_value(args: &[String], i: usize, flag: &str) -> Result<String, ArgsError> {
    match args.get(i + 1) {
        Some(value) if value != "--" => Ok(value.clone()),
        _ => Err(missing_erl_argument(flag)),
    }
}

fn missing_erl_argument(flag: &str) -> ArgsError {
    ArgsError::ErlDiagnostic(format!("Missing argument(s) for '{flag}'.\n{ERL_USAGE}\n"))
}

// Port of erts/etc/common/erlexec.c:350 (add_extra_suffixes), OTP-29.1.1.
fn emulator_file(emu_type: Option<&str>, flavor: &str) -> String {
    match emu_type {
        Some(kind) if kind != "opt" => format!("beam.{kind}.{flavor}"),
        _ => format!("beam.{flavor}"),
    }
}

// Port of erts/etc/common/erlexec.c:1240 (the ENOENT type/flavor report), OTP-29.1.1.
fn validate_emulator(bindir: &str, emu_type: Option<&str>, flavor: &str) -> Result<(), ArgsError> {
    if Path::new(bindir)
        .join(emulator_file(emu_type, flavor))
        .is_file()
    {
        return Ok(());
    }
    let combos = emulator_combinations(bindir);
    Err(ArgsError::ErlDiagnostic(format!(
        "erlexec: Invalid emulator type or flavor. Available combinations are: {combos}\n\n"
    )))
}

fn emulator_combinations(bindir: &str) -> String {
    let mut out = String::new();
    let Ok(entries) = fs::read_dir(bindir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some((_, after)) = name.split_once('.') else {
            continue;
        };
        if !name.starts_with("beam") {
            continue;
        }
        out.push_str("\n  ");
        if let Some((emu_type, flavor)) = after.split_once('.') {
            out.push_str("-emu_type ");
            out.push_str(emu_type);
            out.push(' ');
            out.push_str("-emu_flavor ");
            out.push_str(flavor);
        } else {
            out.push_str("-emu_flavor ");
            out.push_str(after);
        }
    }
    out
}

/// The `case '+':` arm of erlexec's argument loop: `+X` becomes the emulator switch `-X`, with
/// the following argument as its value where erlexec takes one. Returns the arguments used.
// Port of erts/etc/common/erlexec.c:869-1100 (main, case '+'), OTP-29.1.1.
fn plus_arg(args: &[String], i: usize, eargs: &mut Vec<String>) -> Result<usize, ArgsError> {
    const PLUSS_VAL_SWITCHES: &[&str] = &[
        "bt", "bwtdcpu", "bwtdio", "bwt", "cl", "ct", "ecio", "fwi", "tbt", "wct", "wtdcpu",
        "wtdio", "wt", "ws", "ss", "ssdcpu", "ssdio", "pp", "ub",
    ];
    const PLUSH_VAL_SWITCHES: &[&str] = &[
        "ms", "mbs", "pds", "max", "maxk", "maxel", "maxib", "mqd", "",
    ];
    const PLUSR_VAL_SWITCHES: &[&str] = &["g"];
    const PLUSZ_VAL_SWITCHES: &[&str] = &["dbbl", "dntgc", "ebwt", "osrl", "hft"];
    let arg = args[i].as_str();
    let b = arg.as_bytes();
    let at = |n: usize| b.get(n).copied().unwrap_or(0);
    let minus = format!("-{}", &arg[1..]);
    // NEXT_ARG_CHECK; argv[i][0] = '-'; add_Eargs(argv[i]); add_Eargs(argv[i+1]); i++.
    let with_value = |eargs: &mut Vec<String>| -> Result<usize, ArgsError> {
        let value = require_erl_value(args, i, arg)?;
        eargs.push(minus.clone());
        eargs.push(value);
        Ok(2)
    };
    // the_default: argv[i][0] = '-'; add_Eargs(argv[i]).
    let alone = |eargs: &mut Vec<String>| {
        eargs.push(minus.clone());
        Ok(1)
    };
    let rest = &arg[2.min(arg.len())..];
    match at(1) {
        b'a' | b'A' | b'C' | b'e' | b'i' | b'n' | b'P' | b'Q' | b't' | b'T' | b'R' | b'W'
        | b'K' => {
            if at(2) != 0 {
                alone(eargs)
            } else {
                with_value(eargs)
            }
        }
        b'D' => {
            if at(2) != b'i' {
                alone(eargs)
            } else {
                with_value(eargs)
            }
        }
        b'I' => {
            let ot_op = at(2) == b'O' && (at(3) == b't' || at(3) == b'p');
            let opt_opp = at(2) == b'O' && at(3) == b'P' && (at(4) == b't' || at(4) == b'p');
            if ot_op {
                if at(4) != 0 {
                    alone(eargs)
                } else {
                    with_value(eargs)
                }
            } else if opt_opp {
                if at(5) != 0 {
                    alone(eargs)
                } else {
                    with_value(eargs)
                }
            } else if at(2) == b'O' && at(3) == b's' {
                if at(4) != 0 {
                    alone(eargs)
                } else {
                    with_value(eargs)
                }
            } else {
                Err(missing_erl_argument(arg))
            }
        }
        b'J' => with_value(eargs),
        b'S' => {
            if at(2) == b'P' {
                if at(3) != 0 {
                    return alone(eargs);
                }
            } else if at(2) == b'D' {
                let kind = &arg[3..];
                if !kind.starts_with("cpu") && !kind.starts_with("Pcpu") && !kind.starts_with("io")
                {
                    return Err(missing_erl_argument(arg));
                }
                if (at(3) == b'c' && at(6) != 0)
                    || (at(3) == b'P' && at(7) != 0)
                    || (at(3) == b'i' && at(5) != 0)
                {
                    return alone(eargs);
                }
            } else if at(2) != 0 {
                return alone(eargs);
            }
            with_value(eargs)
        }
        b'B' => {
            if at(2) != 0 {
                if !matches!(at(2), b'i' | b'c' | b'd') {
                    return Err(missing_erl_argument(&minus));
                }
                return alone(eargs);
            }
            if let Some(next) = args.get(i + 1)
                && matches!(next.as_str(), "i" | "c" | "d")
            {
                eargs.push(minus.clone());
                eargs.push(next.clone());
                return Ok(2);
            }
            alone(eargs)
        }
        b'c' => {
            if at(2) == 0
                && let Some(next) = args.get(i + 1)
                && (next == "true" || next == "false")
            {
                eargs.push(minus.clone());
                eargs.push(next.clone());
                return Ok(2);
            }
            alone(eargs)
        }
        b'M' => {
            if plus_m_takes_separate_value(rest) {
                with_value(eargs)
            } else {
                alone(eargs)
            }
        }
        b'h' if PLUSH_VAL_SWITCHES.contains(&rest) => with_value(eargs),
        b'r' if PLUSR_VAL_SWITCHES.contains(&rest) => with_value(eargs),
        b's' if PLUSS_VAL_SWITCHES.contains(&rest) => with_value(eargs),
        b'p' if rest == "c" || rest == "ad" => with_value(eargs),
        b'z' if PLUSZ_VAL_SWITCHES.contains(&rest) => with_value(eargs),
        _ => alone(eargs),
    }
}
