//! Argument preparation for an OTP 29 `erl` compatible launcher.
//!
//! `parse` reproduces the launcher's source ordering and the preloaded `init`
//! module's argument grouping. It does not start an emulator.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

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

/// A total and optional online scheduler count. For `+S`/`+SP` the parser stores both counts
/// resolved and checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerCount {
    /// Requested total schedulers.
    pub total: i32,
    /// Requested online schedulers, if specified.
    pub online: Option<i32>,
}

/// Resolve a parsed `+S`/`+SDcpu` count against the machine CPU count.
pub fn resolve_scheduler_count(
    count: Option<SchedulerCount>,
    cpus: usize,
) -> Option<(usize, usize)> {
    resolve_scheduler_count_online(count, cpus, cpus)
}

/// Like [`resolve_scheduler_count`] with a separate default for the online count, which on
/// Linux is limited by the affinity mask and the cgroup CPU quota.
pub fn resolve_scheduler_count_online(
    count: Option<SchedulerCount>,
    cpus: usize,
    cpus_online: usize,
) -> Option<(usize, usize)> {
    let Some(count) = count else {
        return Some((cpus, cpus_online));
    };
    let cpus = i32::try_from(cpus).unwrap_or(i32::MAX);
    let cpus_online = i32::try_from(cpus_online).unwrap_or(i32::MAX);
    let online = count.online.unwrap_or(count.total.min(cpus_online));
    let (total, online) = chk_s(count.total, online, cpus, cpus_online).ok()?;
    Some((usize::try_from(total).ok()?, usize::try_from(online).ok()?))
}

/// `ERTS_MAX_NO_OF_SCHEDULERS` (erts/emulator/beam/erl_process.h).
const ERTS_MAX_NO_OF_SCHEDULERS: i32 = 1024;

/// Total and online schedulers for the counts `tot` and `onln` of `+S`, or the diagnostic.
/// A count that is not positive is relative to the processors.
// Port of erts/emulator/beam/erl_init.c (erl_early_init, `case 'S'`: chk_S), OTP-29.1.1.
fn chk_s(
    tot: i32,
    onln: i32,
    no_schedulers: i32,
    no_schedulers_online: i32,
) -> Result<(i32, i32), String> {
    let schdlrs = if tot > 0 {
        tot
    } else {
        no_schedulers.saturating_add(tot)
    };
    let schdlrs_onln = if onln > 0 {
        onln
    } else {
        no_schedulers_online.saturating_add(onln)
    };
    if !(1..=ERTS_MAX_NO_OF_SCHEDULERS).contains(&schdlrs) {
        return Err(format!("bad amount of schedulers {tot}"));
    }
    if schdlrs_onln < 1 || schdlrs < schdlrs_onln {
        return Err(format!(
            "bad amount of schedulers online {schdlrs_onln} (total amount of schedulers {schdlrs})"
        ));
    }
    Ok((schdlrs, schdlrs_onln))
}

/// The scheduler counts of the emulator's early argument loop: each `+S` and `+SP` updates
/// them in order and the percentages are applied after the last argument.
// Port of erts/emulator/beam/erl_init.c (erl_early_init), OTP-29.1.1.
struct SchedulerArgs {
    no_schedulers: i32,
    no_schedulers_online: i32,
    schdlrs: i32,
    schdlrs_onln: i32,
    schdlrs_percentage: i32,
    schdlrs_onln_percentage: i32,
    /// Whether any `+S` or `+SP` was given.
    given: bool,
}

impl SchedulerArgs {
    fn new() -> Self {
        let (cpus, online) = arinsal_alloc::cpuinfo::default_schedulers();
        let no_schedulers = i32::try_from(cpus).unwrap_or(i32::MAX);
        let no_schedulers_online = i32::try_from(online).unwrap_or(i32::MAX);
        Self {
            no_schedulers,
            no_schedulers_online,
            schdlrs: no_schedulers,
            schdlrs_onln: no_schedulers_online,
            schdlrs_percentage: 100,
            schdlrs_onln_percentage: 100,
            given: false,
        }
    }

    /// `+S Schedulers:SchedulersOnline`.
    fn s(&mut self, arg: &str) -> Result<(), ArgsError> {
        let (tot, onln) = match sscanf_pair(arg) {
            Some(ScanPair::Both(tot, onln)) => (tot, onln),
            Some(ScanPair::First(tot)) => (tot, tot.min(self.schdlrs_onln)),
            Some(ScanPair::Second(onln)) => (self.no_schedulers, onln),
            None => {
                return Err(scheduler_diagnostic(format!(
                    "bad amount of schedulers {arg}"
                )));
            }
        };
        (self.schdlrs, self.schdlrs_onln) =
            chk_s(tot, onln, self.no_schedulers, self.no_schedulers_online)
                .map_err(scheduler_diagnostic)?;
        self.given = true;
        Ok(())
    }

    /// `+SP SchedulersPercentage:SchedulersOnlinePercentage`.
    fn sp(&mut self, arg: &str) -> Result<(), ArgsError> {
        let (ptot, ponln) = match sscanf_pair(arg) {
            Some(ScanPair::Both(ptot, ponln)) if ptot >= 0 && ponln >= 0 => (ptot, ponln),
            Some(ScanPair::First(ptot)) if ptot >= 0 => (ptot, ptot.min(100)),
            Some(ScanPair::Second(ponln)) if ponln >= 0 => (100, ponln),
            _ => {
                return Err(scheduler_diagnostic(format!(
                    "bad schedulers percentage specifier {arg}"
                )));
            }
        };
        self.schdlrs_percentage = ptot;
        self.schdlrs_onln_percentage = ponln;
        self.given = true;
        Ok(())
    }

    /// "apply any scheduler percentages"; the counts `+S`/`+SP` selected, if either was given.
    fn finish(mut self) -> Result<Option<SchedulerCount>, ArgsError> {
        if self.schdlrs_percentage != 100 || self.schdlrs_onln_percentage != 100 {
            self.schdlrs = self.schdlrs.wrapping_mul(self.schdlrs_percentage) / 100;
            self.schdlrs_onln = self.schdlrs_onln.wrapping_mul(self.schdlrs_onln_percentage) / 100;
            if self.schdlrs < 1 {
                self.schdlrs = 1;
            }
            if ERTS_MAX_NO_OF_SCHEDULERS < self.schdlrs {
                return Err(scheduler_diagnostic(format!(
                    "bad schedulers percentage {} (total amount of schedulers {})",
                    self.schdlrs_percentage, self.schdlrs
                )));
            }
            if self.schdlrs_onln < 1 {
                self.schdlrs_onln = 1;
            }
            if self.schdlrs < self.schdlrs_onln {
                return Err(scheduler_diagnostic(format!(
                    "bad schedulers online percentage {} (total amount of schedulers {}, online {})",
                    self.schdlrs_onln_percentage, self.schdlrs, self.schdlrs_onln
                )));
            }
        }
        Ok(self.given.then_some(SchedulerCount {
            total: self.schdlrs,
            online: Some(self.schdlrs_onln),
        }))
    }
}

/// An OTP process or port limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// Explicit maximum.
    Value(u64),
    /// OTP's `legacy` setting.
    Legacy,
}

/// Time warp mode selected with `+C`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeWarp {
    /// `no_time_warp`.
    None,
    /// `single_time_warp`.
    Single,
    /// `multi_time_warp`.
    Multi,
}

/// A deterministic simulation pool requested with the Arinsal extension `+Spool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorePool {
    /// Pool name.
    pub name: String,
    /// CPUs assigned to the pool.
    pub cpus: Vec<u32>,
}

/// An accepted emulator option that Arinsal does not yet implement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredFlag {
    /// Option spelling, including the leading plus.
    pub name: String,
    /// Value consumed from the following argument, if any.
    pub value: Option<String>,
}

/// Startup allocator switches made available to `system_info/1` in this process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveAllocatorOptions {
    /// Normal scheduler count selected by `+S`, if specified.
    pub schedulers: Option<i32>,
    /// Dirty allocator instance count selected by `+Mdai`, if specified.
    pub dirty_instances: Option<usize>,
    /// Valid allocator flags in original order.
    pub flags: Vec<IgnoredFlag>,
}

static ACTIVE_ALLOCATOR_OPTIONS: OnceLock<Mutex<ActiveAllocatorOptions>> = OnceLock::new();

/// Record the allocator startup options for the VM's information calls.
pub fn configure_allocator_options(options: ActiveAllocatorOptions) {
    *ACTIVE_ALLOCATOR_OPTIONS
        .get_or_init(|| Mutex::new(ActiveAllocatorOptions::default()))
        .lock()
        .expect("allocator options lock poisoned") = options;
}

/// Return the active allocator startup options.
pub fn active_allocator_options() -> ActiveAllocatorOptions {
    ACTIVE_ALLOCATOR_OPTIONS
        .get_or_init(|| Mutex::new(ActiveAllocatorOptions::default()))
        .lock()
        .expect("allocator options lock poisoned")
        .clone()
}

/// `BEAMASM_PERF_DUMP`: `+JPperf dump`.
// Port of erts/emulator/beam/jit/beam_asm.h:41-50 (enum beamasm_perf_flags), OTP-29.1.1.
pub const BEAMASM_PERF_DUMP: u32 = 1 << 0;
/// `BEAMASM_PERF_MAP`: `+JPperf map`.
pub const BEAMASM_PERF_MAP: u32 = 1 << 1;
/// `BEAMASM_PERF_FP`: `+JPperf fp` (enables `ERTS_FRAME_LAYOUT_FP_RA` on Linux).
pub const BEAMASM_PERF_FP: u32 = 1 << 2;
/// `BEAMASM_PERF_ENABLED`: `+JPperf true`.
pub const BEAMASM_PERF_ENABLED: u32 = BEAMASM_PERF_DUMP | BEAMASM_PERF_MAP | BEAMASM_PERF_FP;
/// `BEAMASM_PERF_DISABLED`: default / `+JPperf false`.
pub const BEAMASM_PERF_DISABLED: u32 = 0;

/// Parsed emulator options; `None` means the emulator keeps its default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmulatorFlags {
    /// `+JDdump` writes AsmJit-format x86 emitter output beside loaded modules.
    pub jit_asm_dump: bool,
    /// `+JPperf` bitmask (`erts_jit_perf_support`, `BEAMASM_PERF_*`).
    pub jit_perf_support: u32,
    /// `+JPperfdirectory` directory for Linux perf files (`etrs_jit_perf_directory`, default `/tmp`).
    pub jit_perf_directory: Option<String>,
    /// `+JMsingle` forces single-mapped RWX memory for JIT code (`erts_jit_single_map`).
    pub jit_single_map: bool,
    /// `+D` enables the debugger BIFs.
    pub debugger_support: bool,
    /// `+Dibpl` selects line breakpoint instrumentation for subsequently loaded modules.
    pub debugger_line_breakpoints: Option<bool>,
    /// `+A` async thread count.
    pub async_threads: Option<u32>,
    /// `+a` suggested async thread stack size in kilo words
    /// (`erts_async_thread_suggested_stack_size`).
    pub async_thread_stack_size: Option<u32>,
    /// `+S` and `+SP`.
    pub schedulers: Option<SchedulerCount>,
    /// `+dcg`: maximum number of decentralized counter groups.
    pub decentralized_counter_groups_limit: Option<usize>,
    /// `+rg`: maximum number of reader groups.
    pub reader_groups_limit: Option<usize>,
    /// `+zebwt`: ETS mutex busy wait threshold.
    pub ets_busy_wait_threshold: Option<String>,
    /// `+SDcpu`.
    pub dirty_cpu_schedulers: Option<SchedulerCount>,
    /// `+SDio`.
    pub dirty_io_schedulers: Option<u32>,
    /// `+IOs`: schedulers poll the descriptors that are re-enabled often (default true).
    pub scheduler_polling: Option<bool>,
    /// `+P`.
    pub process_limit: Option<Limit>,
    /// `+Q`.
    pub port_limit: Option<Limit>,
    /// `+Q legacy` selects the legacy allocator independently of the size.
    pub legacy_port_table: bool,
    /// `+n s`: scheduled port operations return a reply reference.
    pub port_synchronous_ops: bool,
    /// `+n a`: force port operations to run as port tasks.
    pub port_schedule_all_ops: bool,
    /// `+t`.
    pub atom_limit: Option<u64>,
    /// `+W`: `w`, `i` or `e`, the level warnings are logged with.
    pub warning_map: Option<u8>,
    /// `+T`: the modified timing profile, `0..=9`.
    pub modified_timing_level: Option<u8>,
    /// `+hms`.
    pub min_heap_size: Option<u64>,
    /// Initial process dictionary size requested by `+hpds`.
    pub initial_process_dictionary_size: Option<u32>,
    /// `+hmbs`.
    pub min_binary_heap_size: Option<u64>,
    /// `+zdbbl` in kilobytes.
    pub distribution_buffer_busy_limit: Option<u64>,
    /// `+Bi` or `+B i`: the break signals (SIGINT, SIGQUIT, SIGTSTP) are ignored.
    pub ignore_break: bool,
    /// `+Bd`, `+B d` or a bare `+B`: no break handler is installed (`have_break_handler = 0`).
    pub no_break_handler: bool,
    /// `+Bc` or `+B c`: Ctrl-C is disabled on the tty so the shell can use it (`replace_intr`).
    pub replace_intr: bool,
    /// `+pad`: the default of the `async_dist` process flag (`erts_default_spo_flags`).
    pub async_dist: Option<bool>,
    /// `+hmqd`: the default spawn message queue mode.
    pub spawn_off_heap_msgq: Option<bool>,
    /// `+hmax`: default process heap limit in words.
    pub max_heap_size: Option<u64>,
    /// `+hmaxk`: whether exceeding the default heap limit kills the process.
    pub max_heap_kill: Option<bool>,
    /// `+hmaxel`: whether exceeding the default heap limit logs an error.
    pub max_heap_error_logger: Option<bool>,
    /// `+hmaxib`: whether the default heap limit includes shared binaries.
    pub max_heap_include_binaries: Option<bool>,
    /// `+zosrl`: the number of outstanding system requests that can be queued.
    pub outstanding_system_requests_limit: Option<u64>,
    /// `+zdntgc`: the delay before an unused node table entry is deleted.
    pub delayed_node_table_gc: Option<DelayedNodeTableGc>,
    /// `+C`.
    pub time_warp: Option<TimeWarp>,
    /// `+c`.
    pub time_correction: Option<bool>,
    /// Scheduler emulator options controlled by the `+s*` flags.
    pub scheduler: SchedulerOptions,
    /// `+fn{u|l|a}[w|i|e]`: the argument after `+fn`, which erl_init turns into
    /// `erts_set_user_requested_filename_encoding`.
    pub filename_encoding: Option<String>,
    /// `+pc latin1|unicode`: `erts_set_printable_characters`.
    pub printable_unicode: Option<bool>,
    /// Arinsal's `+Spool` assignments.
    pub core_pools: Vec<CorePool>,
    /// Recognised options whose implementation belongs to later stages.
    pub ignored: Vec<IgnoredFlag>,
    /// Validated OTP allocator switches, retained in command-line order.
    pub allocator_options: Vec<IgnoredFlag>,
}

/// `+zdntgc` value, as `node_tab_delete_delay` in seconds or `ERTS_NODE_TAB_DELAY_GC_INFINITY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelayedNodeTableGc {
    /// Delay in seconds, `0..=ERTS_NODE_TAB_DELAY_GC_MAX`.
    Seconds(u32),
    /// Entries are never deleted.
    Infinity,
}

/// Scheduler startup options parsed from OTP's scheduler emulator flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedulerOptions {
    /// `+scl` compact run-queue load balancing.
    pub compact_load: Option<bool>,
    /// `+sub` utilization balancing.
    pub utilization_balancing: Option<bool>,
    /// `+sbwt`, `+sbwtdcpu`, and `+sbwtdio` busy-wait thresholds.
    pub busy_wait: [Option<String>; 3],
    /// `+swt`, `+swtdcpu`, and `+swtdio` wakeup thresholds.
    pub wakeup: [Option<String>; 3],
    /// `+sws legacy` selects the legacy wakeup strategy for normal schedulers.
    pub legacy_wakeup: bool,
    /// `+sfwi` forced wakeup interval.
    pub forced_wakeup_interval: Option<u64>,
    /// `+spp` port parallelism hint.
    pub port_parallelism: Option<bool>,
    /// `+sbt` scheduler bind type.
    pub bind_type: Option<String>,
    /// `+sss`, `+sssdcpu`, and `+sssdio` suggested stack sizes in kilo words.
    pub stack_sizes: [Option<usize>; 3],
}

static ACTIVE_EMULATOR_FLAGS: OnceLock<Mutex<EmulatorFlags>> = OnceLock::new();
static ACTIVE_EMU_ARGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

/// Save the emulator argument vector before startup, matching erts' saved argv.
pub fn configure_emu_args(args: Vec<String>) {
    *ACTIVE_EMU_ARGS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .expect("emulator args lock poisoned") = args;
}

/// Return the emulator argument vector saved during CLI startup.
pub fn active_emu_args() -> Vec<String> {
    ACTIVE_EMU_ARGS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .expect("emulator args lock poisoned")
        .clone()
}

/// Set parsed emulator startup options before the VM starts.
pub fn configure_emulator_flags(flags: EmulatorFlags) {
    *ACTIVE_EMULATOR_FLAGS
        .get_or_init(|| Mutex::new(EmulatorFlags::default()))
        .lock()
        .expect("emulator flags lock poisoned") = flags;
}

/// Return the active emulator startup options.
pub fn active_emulator_flags() -> EmulatorFlags {
    ACTIVE_EMULATOR_FLAGS
        .get_or_init(|| Mutex::new(EmulatorFlags::default()))
        .lock()
        .expect("emulator flags lock poisoned")
        .clone()
}

/// Scheduler options visible to the runtime after CLI startup parsing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveSchedulerOptions(pub SchedulerOptions);

static ACTIVE_SCHEDULER_OPTIONS: OnceLock<Mutex<ActiveSchedulerOptions>> = OnceLock::new();

/// Set scheduler startup options before the VM starts.
pub fn configure_scheduler_options(options: ActiveSchedulerOptions) {
    *ACTIVE_SCHEDULER_OPTIONS
        .get_or_init(|| Mutex::new(ActiveSchedulerOptions::default()))
        .lock()
        .expect("scheduler options lock poisoned") = options;
}

/// Return the active scheduler startup options.
pub fn active_scheduler_options() -> ActiveSchedulerOptions {
    ACTIVE_SCHEDULER_OPTIONS
        .get_or_init(|| Mutex::new(ActiveSchedulerOptions::default()))
        .lock()
        .expect("scheduler options lock poisoned")
        .clone()
}

impl EmulatorFlags {
    /// Messages the CLI can show for accepted options without VM support.
    ///
    /// `+sbwt` and `+M*` are accepted and ignored with no diagnostic,
    /// matching an `erl` that starts successfully.
    pub fn warnings(&self) -> Vec<String> {
        self.ignored
            .iter()
            .filter(|flag| !silent_emulator_flag(&flag.name))
            .map(|flag| format!("{} is accepted but not implemented", flag.name))
            .collect()
    }
}

fn silent_emulator_flag(name: &str) -> bool {
    matches!(name, "+A" | "+T" | "+sbwt" | "+sbwtdcpu" | "+sbwtdio") || name.starts_with("+M")
}

/// Fully prepared launch data for the VM and `init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Parsed emulator options.
    pub emulator: EmulatorFlags,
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
    /// Exact binary strings passed as the second argument to `erl_init:start/2`.
    pub boot_args: Vec<String>,
    /// `PATH` as erlexec leaves it for the emulator and its children.
    pub path: String,
    /// Command erlexec runs through `system()` before it starts the emulator:
    /// `"$BINDIR/epmd" -daemon` or the `-epmd` value, for a node with `-sname` or
    /// `-name` unless `-start_epmd false` or `-no_epmd` turns it off.
    pub epmd_daemon: Option<String>,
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

// Port of erts/emulator/beam/erl_alloc.c:1324 (handle_au_arg "as"), OTP-29.1.1.
const MBAS_ALGS: &[&str] = &[
    "bf",
    "aobf",
    "gf",
    "af",
    "aoff",
    "aoffcbf",
    "aoffcaobf",
    "ageffcaoff",
    "ageffcbf",
    "ageffcaobf",
];

const OTP_29_USAGE: &str = include_str!("otp_29_1_1_usage.txt");

fn allocator_diagnostic(message: String) -> ArgsError {
    ArgsError::ErlDiagnostic(format!("{message}\r\n{OTP_29_USAGE}"))
}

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

// Port of erts/emulator/beam/erl_alloc.c:1088-1554 (handle_au_arg) and
// :1556-1858 (handle_args), OTP-29.1.1.
fn parse_allocator_flag<'a>(
    token: &'a str,
    separate_value: Option<&'a str>,
) -> Result<(String, String), ArgsError> {
    let param = &token[1..];
    let rest = token.strip_prefix("+M").unwrap_or("");
    let bad_param = |end: usize| {
        allocator_diagnostic(format!(
            "bad \"{}\" parameter",
            &param[..end.min(param.len())]
        ))
    };
    let bad_value = |end: usize, value: &str| {
        allocator_diagnostic(format!(
            "bad \"{}\" value: {value}",
            &param[..end.min(param.len())]
        ))
    };
    let resolve_value = |inline: &'a str, end: usize| -> Result<&'a str, ArgsError> {
        if !inline.is_empty() {
            Ok(inline)
        } else {
            let val = separate_value.unwrap_or("");
            if val == "--" {
                Err(bad_value(end, ""))
            } else {
                Ok(val)
            }
        }
    };
    let check_bool = |inline: &'a str, end: usize| -> Result<&'a str, ArgsError> {
        let value = resolve_value(inline, end)?;
        if matches!(value, "true" | "false") {
            Ok(value)
        } else {
            Err(bad_value(end, value))
        }
    };
    let check_amount = |inline: &'a str, end: usize| -> Result<&'a str, ArgsError> {
        let value = resolve_value(inline, end)?;
        if allocator_signed_prefix(value).is_some_and(|number| number >= 0) {
            Ok(value)
        } else {
            Err(bad_value(end, value))
        }
    };
    let check_kb = |inline: &'a str, end: usize| -> Result<&'a str, ArgsError> {
        let value = resolve_value(inline, end)?;
        let max_kb = (usize::MAX / 1024) + 1;
        if allocator_signed_prefix(value)
            .is_some_and(|number| number >= 0 && (number as usize) <= max_kb)
        {
            Ok(value)
        } else {
            Err(bad_value(end, value))
        }
    };
    let check_mb = |inline: &'a str, end: usize| -> Result<&'a str, ArgsError> {
        let value = resolve_value(inline, end)?;
        let max_mb = (usize::MAX / (1024 * 1024)) + 1;
        if allocator_signed_prefix(value)
            .is_some_and(|number| number >= 0 && (number as usize) <= max_mb)
        {
            Ok(value)
        } else {
            Err(bad_value(end, value))
        }
    };
    let handle_au = |allocator: char,
                     sub_param: &'a str,
                     u_switch: bool|
     -> Result<(String, String), ArgsError> {
        let disable_allowed = !matches!(allocator, 'T' | 'I');
        let thr_spec_allowed = allocator != 'I';
        let migration_allowed = !matches!(allocator, 'T' | 'I');
        let prefix_len = 2; // "M<S>"
        let canonical =
            |switch: &str, value: &str| (format!("+M{allocator}{switch}"), value.to_owned());

        match sub_param.as_bytes().first().copied() {
            Some(b'a') => {
                if sub_param.starts_with("ac") {
                    if !migration_allowed && !u_switch {
                        return Err(bad_param(prefix_len));
                    }
                    if let Some(inline) = sub_param.strip_prefix("acul") {
                        let end = prefix_len + 4;
                        let value = resolve_value(inline, end)?;
                        if value == "de"
                            || allocator_signed_prefix(value)
                                .is_some_and(|n| (0..=100).contains(&n))
                        {
                            Ok(canonical("acul", value))
                        } else {
                            Err(bad_value(end, value))
                        }
                    } else if let Some(inline) = sub_param.strip_prefix("acnl") {
                        Ok(canonical("acnl", check_amount(inline, prefix_len + 4)?))
                    } else if let Some(inline) = sub_param.strip_prefix("acfml") {
                        Ok(canonical("acfml", check_amount(inline, prefix_len + 5)?))
                    } else if let Some(inline) = sub_param.strip_prefix("acful") {
                        let end = prefix_len + 5;
                        let value = resolve_value(inline, end)?;
                        if value == "de"
                            || allocator_signed_prefix(value)
                                .is_some_and(|n| (0..=100).contains(&n))
                        {
                            Ok(canonical("acful", value))
                        } else {
                            Err(bad_value(end, value))
                        }
                    } else {
                        Err(bad_param(prefix_len))
                    }
                } else if let Some(inline) = sub_param.strip_prefix("asbcst") {
                    Ok(canonical("asbcst", check_kb(inline, prefix_len + 6)?))
                } else if let Some(inline) = sub_param.strip_prefix("as") {
                    // erl_alloc.c:1378 passes `sub_param + 1` ("M<S>a") to bad_value.
                    let value = resolve_value(inline, prefix_len + 2)?;
                    if MBAS_ALGS.contains(&value) || allocator == 'Z' && value == "chaosff" {
                        Ok(canonical("as", value))
                    } else {
                        Err(bad_value(prefix_len + 1, value))
                    }
                } else if let Some(inline) = sub_param.strip_prefix("atags") {
                    let end = prefix_len + 5;
                    let value = resolve_value(inline, end)?;
                    if matches!(value, "true" | "false" | "code") {
                        Ok(canonical("atags", value))
                    } else {
                        Err(allocator_diagnostic(format!(
                            "bad \"atags\" value: {value}"
                        )))
                    }
                } else {
                    Err(bad_param(prefix_len))
                }
            }
            Some(b'c') => {
                if let Some(inline) = sub_param.strip_prefix("cp") {
                    if !migration_allowed && !u_switch {
                        return Err(bad_param(prefix_len));
                    }
                    let end = prefix_len + 2;
                    let value = resolve_value(inline, end)?;
                    if matches!(
                        value,
                        "B" | "D" | "E" | "F" | "H" | "L" | "R" | "S" | "@" | ":"
                    ) {
                        Ok(canonical("cp", value))
                    } else {
                        Err(bad_value(end, value))
                    }
                } else {
                    Err(bad_param(prefix_len))
                }
            }
            Some(b'e') => {
                let end = prefix_len + 1;
                let value = check_bool(&sub_param[1..], end)?;
                if !disable_allowed && value == "false" && !u_switch {
                    return Err(bad_value(end, "false"));
                }
                Ok(canonical("e", value))
            }
            Some(b'l') => {
                if let Some(inline) = sub_param.strip_prefix("lmbcs") {
                    Ok(canonical("lmbcs", check_kb(inline, prefix_len + 5)?))
                } else {
                    Err(bad_param(prefix_len))
                }
            }
            Some(b'm') => {
                if let Some(inline) = sub_param.strip_prefix("mbcgs") {
                    Ok(canonical("mbcgs", check_amount(inline, prefix_len + 5)?))
                } else if let Some(inline) = sub_param.strip_prefix("mbsd") {
                    Ok(canonical("mbsd", check_amount(inline, prefix_len + 4)?))
                } else if let Some(inline) = sub_param.strip_prefix("mmbcs") {
                    Ok(canonical("mmbcs", check_kb(inline, prefix_len + 5)?))
                } else if let Some(inline) = sub_param.strip_prefix("mmmbc") {
                    Ok(canonical("mmmbc", check_amount(inline, prefix_len + 5)?))
                } else if let Some(inline) = sub_param.strip_prefix("mmsbc") {
                    Ok(canonical("mmsbc", check_amount(inline, prefix_len + 5)?))
                } else {
                    Err(bad_param(prefix_len))
                }
            }
            Some(b'r') => {
                if let Some(inline) = sub_param.strip_prefix("rsbcmt") {
                    Ok(canonical("rsbcmt", check_amount(inline, prefix_len + 6)?))
                } else if let Some(inline) = sub_param.strip_prefix("rsbcst") {
                    Ok(canonical("rsbcst", check_amount(inline, prefix_len + 6)?))
                } else if let Some(inline) = sub_param.strip_prefix("rmbcmt") {
                    Ok(canonical("rmbcmt", check_amount(inline, prefix_len + 6)?))
                } else if let Some(inline) = sub_param.strip_prefix("ramv") {
                    Ok(canonical("ramv", check_bool(inline, prefix_len + 4)?))
                } else {
                    Err(bad_param(prefix_len))
                }
            }
            Some(b's') => {
                if let Some(inline) = sub_param.strip_prefix("sbct") {
                    Ok(canonical("sbct", check_kb(inline, prefix_len + 4)?))
                } else if let Some(inline) = sub_param.strip_prefix("smbcs") {
                    Ok(canonical("smbcs", check_kb(inline, prefix_len + 5)?))
                } else {
                    Err(bad_param(prefix_len))
                }
            }
            Some(b't') => {
                let end = prefix_len + 1;
                let value = check_bool(&sub_param[1..], end)?;
                if !thr_spec_allowed && value == "true" && !u_switch {
                    return Err(bad_value(end, "true"));
                }
                Ok(canonical("t", value))
            }
            _ => Err(bad_param(prefix_len)),
        }
    };

    match rest.as_bytes().first().copied() {
        Some(c @ (b'B' | b'D' | b'E' | b'F' | b'H' | b'L' | b'R' | b'S' | b'T' | b'Z')) => {
            handle_au(c as char, &rest[1..], false)
        }
        Some(b'I') => {
            if let Some(inline) = rest[1..].strip_prefix("scs") {
                Ok(("+MIscs".to_owned(), check_mb(inline, 5)?.to_owned()))
            } else {
                handle_au('I', &rest[1..], false)
            }
        }
        Some(b'M') => {
            let sub = &rest[1..];
            if let Some(inline) = sub.strip_prefix("amcbf") {
                Ok(("+MMamcbf".to_owned(), check_kb(inline, 7)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("rmcbf") {
                Ok(("+MMrmcbf".to_owned(), check_amount(inline, 7)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("mcs") {
                Ok(("+MMmcs".to_owned(), check_amount(inline, 5)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("scs") {
                Ok(("+MMscs".to_owned(), check_mb(inline, 5)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("sco") {
                Ok(("+MMsco".to_owned(), check_bool(inline, 5)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("scrpm") {
                Ok(("+MMscrpm".to_owned(), check_bool(inline, 7)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("scrfsd") {
                Ok(("+MMscrfsd".to_owned(), check_amount(inline, 8)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("lp") {
                let value = resolve_value(inline, 4)?;
                if matches!(value, "on" | "off") {
                    Ok(("+MMlp".to_owned(), value.to_owned()))
                } else {
                    Err(bad_value(4, value))
                }
            } else {
                Err(bad_param(2))
            }
        }
        Some(b'Y') => {
            let sub = &rest[1..];
            if let Some(inline) = sub.strip_prefix("tt") {
                let value = resolve_value(inline, 4)?;
                if allocator_signed_prefix(value)
                    .is_some_and(|n| n >= 0 && n <= i64::from(i32::MAX / 1024))
                {
                    Ok(("+MYtt".to_owned(), value.to_owned()))
                } else {
                    Err(bad_value(4, value))
                }
            } else if let Some(inline) = sub.strip_prefix("tp") {
                let value = resolve_value(inline, 4)?;
                if allocator_signed_prefix(value)
                    .is_some_and(|n| n >= 0 && n <= i64::from(i32::MAX / 1024))
                {
                    Ok(("+MYtp".to_owned(), value.to_owned()))
                } else {
                    Err(bad_value(4, value))
                }
            } else if let Some(inline) = sub.strip_prefix('m') {
                let value = resolve_value(inline, 3)?;
                Ok(("+MYm".to_owned(), value.to_owned()))
            } else if let Some(inline) = sub.strip_prefix('e') {
                let value = resolve_value(inline, 3)?;
                if value == "true" {
                    Ok(("+MYe".to_owned(), value.to_owned()))
                } else {
                    Err(bad_value(3, value))
                }
            } else {
                Err(bad_param(2))
            }
        }
        Some(b'e') => {
            if let Some(inline) = rest[1..].strip_prefix('a') {
                let value = resolve_value(inline, 3)?;
                if matches!(value, "min" | "max" | "r9c" | "r10b" | "r11b") {
                    Ok(("+Mea".to_owned(), value.to_owned()))
                } else {
                    Err(bad_param(3))
                }
            } else {
                Err(bad_param(1))
            }
        }
        Some(b'l') => {
            if let Some(inline) = rest[1..].strip_prefix("pm") {
                let value = resolve_value(inline, 4)?;
                if matches!(value, "all" | "no") {
                    Ok(("+Mlpm".to_owned(), value.to_owned()))
                } else {
                    Err(bad_value(4, value))
                }
            } else {
                Err(bad_param(2))
            }
        }
        Some(b'd') => {
            if let Some(inline) = rest[1..].strip_prefix("ai") {
                let value = resolve_value(inline, 4)?;
                if value == "max" || allocator_signed_prefix(value).is_some_and(|n| n >= 0) {
                    Ok(("+Mdai".to_owned(), value.to_owned()))
                } else {
                    Err(bad_value(4, value))
                }
            } else {
                Err(bad_param(2))
            }
        }
        Some(b'u') => {
            let sub = &rest[1..];
            if let Some(inline) = sub.strip_prefix("ycs") {
                Ok(("+Muycs".to_owned(), check_kb(inline, 5)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("mmc") {
                Ok(("+Mummc".to_owned(), check_amount(inline, 5)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("sac") {
                Ok(("+Musac".to_owned(), check_bool(inline, 5)?.to_owned()))
            } else if let Some(inline) = sub.strip_prefix("madtn") {
                Ok(("+Mumadtn".to_owned(), check_bool(inline, 7)?.to_owned()))
            } else {
                handle_au('u', sub, true)
            }
        }
        _ => Err(bad_param(1)),
    }
}

fn allocator_signed_prefix(value: &str) -> Option<i64> {
    let value = value.trim_start();
    let (negative, digits) = if let Some(rest) = value.strip_prefix('-') {
        (true, rest)
    } else {
        (false, value.strip_prefix('+').unwrap_or(value))
    };
    let digits = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .collect::<Vec<_>>();
    if digits.is_empty() {
        return None;
    }
    let magnitude = digits.iter().try_fold(0_i128, |number, digit| {
        number
            .checked_mul(10)?
            .checked_add(i128::from(digit - b'0'))
    })?;
    let signed = if negative { -magnitude } else { magnitude };
    i64::try_from(signed).ok()
}

/// Parse launcher `argv` (including `argv[0]`) using only the supplied environment.
///
/// Port of `erts/etc/common/erlexec.c` (`initial_argv_massage` and the main
/// option loop) and `erts/preloaded/src/init.erl` (`parse_boot_args`), OTP-29.1.1.
pub fn parse<S: AsRef<str>>(argv: &[S], env: &impl Env) -> Result<Launch, ArgsError> {
    let argv: Vec<&str> = argv.iter().map(AsRef::as_ref).collect();
    // An installed Arinsal release is self-contained. Only the explicit
    // Arinsal override may take precedence over its adjacent OTP bundle.
    let arinsal_override = env.get("ARINSAL_OTP_ROOT").filter(|root| !root.is_empty());
    let bundled_root = bundled_otp_root().map(|root| root.to_string_lossy().into_owned());
    let erl_root_override = env.get("ERL_ROOTDIR").filter(|root| !root.is_empty());
    let root_override = arinsal_override.or(bundled_root).or(erl_root_override);
    let root_dir = root_override
        .clone()
        .or_else(|| env.get("ROOTDIR").filter(|root| !root.is_empty()))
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

    let mut emulator = EmulatorFlags::default();
    let mut scheduler_args = SchedulerArgs::new();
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
    // Port of erts/etc/common/erlexec.c:428-434 (isdistributed, start_epmd, epmd_prog), OTP-29.1.1.
    let mut is_distributed = false;
    let mut start_epmd = true;
    let mut epmd_prog: Option<String> = None;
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
        if matches!(
            token.as_str(),
            "-compile"
                | "-make"
                | "-man"
                | "-version"
                | "-start_erl"
                | "-emu_args_exit"
                | "-emu_name_exit"
                | "-emu_qouted_cmd_exit"
        ) {
            return Err(ArgsError::UnsupportedOption(token.clone()));
        }
        if token == "-emu_args" {
            i += 1;
            continue;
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
            start_epmd = false;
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
        if token == "++S" {
            init_tokens.extend(["-noshell".into(), "-S".into()]);
            init_tokens.extend(args[i + 1..].iter().cloned());
            break;
        }
        if token.starts_with('+') {
            i += parse_emulator_flag(&args, i, &mut emulator, &mut scheduler_args)?;
            continue;
        }
        init_tokens.push(token.clone());
        i += 1;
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
    // beam.smp's part: erlexec's own diagnostics above come first.
    emulator.schedulers = scheduler_args.finish()?;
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
    Ok(Launch {
        path,
        boot_script: first("boot"),
        mode: first("mode"),
        noshell: init.get_argument("noshell").is_some(),
        detached: init.get_argument("detached").is_some(),
        sname: first("sname"),
        name: first("name"),
        emulator,
        init,
        root_dir,
        bin_dir,
        set_env,
        boot_args,
        epmd_daemon,
    })
}

/// Find the OTP tree bundled beside the running `arinsal` executable.
pub fn bundled_otp_root() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    bundled_otp_root_for_executable(&executable)
}

/// Resolve the bundle location for an executable at `<prefix>/bin/arinsal`.
pub fn bundled_otp_root_for_executable(executable: &Path) -> Option<PathBuf> {
    let bin = executable.parent()?;
    if bin.file_name()?.to_str()? != "bin" {
        return None;
    }
    let prefix = bin.parent()?;
    let root = prefix.join("lib/arinsal/otp");
    // `lib/arinsal` marks an installed release: a missing bundle inside it
    // must fail loudly rather than fall back to a system Erlang.
    prefix.join("lib/arinsal").is_dir().then_some(root)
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

fn parse_emulator_flag(
    args: &[String],
    i: usize,
    out: &mut EmulatorFlags,
    scheduler_args: &mut SchedulerArgs,
) -> Result<usize, ArgsError> {
    let token = &args[i];
    let (name, inline) = split_emulator_flag(token);
    let mut consumed = 1;
    let value = |required: bool, consumed: &mut usize| -> Result<Option<String>, ArgsError> {
        if let Some(v) = inline {
            return Ok(Some(v.into()));
        }
        if let Some(next) = args.get(i + 1)
            && next != "--"
            && (required || (!next.starts_with('-') && !next.starts_with('+')))
        {
            *consumed = 2;
            return Ok(Some(next.clone()));
        }
        if required {
            Err(ArgsError::MissingValue(token.clone()))
        } else {
            Ok(None)
        }
    };
    match name {
        // Port of erts/emulator/beam/erl_init.c (erl_start, -rg), OTP-29.1.1.
        "+rg" => {
            let arg = value(true, &mut consumed)?.unwrap();
            let limit = scan_i32(&arg)
                .and_then(|(limit, _)| usize::try_from(limit).ok())
                .ok_or_else(|| {
                    ArgsError::ErlDiagnostic(format!("bad reader groups limit: {arg}"))
                })?;
            out.reader_groups_limit = Some(limit);
        }
        // Port of erts/emulator/beam/erl_init.c (erl_start, -dcg), OTP-29.1.1.
        "+dcg" => {
            // erlexec forwards +dcg as one switch; a separate number goes to init.
            let arg = inline.unwrap_or("--");
            let limit = scan_i32(arg)
                .and_then(|(limit, _)| usize::try_from(limit).ok())
                .ok_or_else(|| {
                    ArgsError::ErlDiagnostic(format!(
                        "bad decentralized counter groups limit: {arg}"
                    ))
                })?;
            out.decentralized_counter_groups_limit = Some(limit);
        }
        // Port of erts/emulator/beam/erl_init.c (erl_start, -n), OTP-29.1.1.
        "+n" => {
            let mode = value(true, &mut consumed)?.unwrap();
            if !matches!(mode.as_str(), "s" | "a" | "d") {
                return Err(invalid(token, &mode));
            }
            out.port_synchronous_ops = mode == "s";
            out.port_schedule_all_ops = mode == "a";
        }
        // Port of erts/emulator/beam/erl_init.c:1935-2038 (scheduler option parsing), OTP-29.1.1.
        "+scl" | "+sub" | "+spp" => {
            let v = value(true, &mut consumed)?.unwrap();
            let parsed = match v.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    let message = match name {
                        "+scl" => format!("bad scheduler compact load value '{v}'"),
                        "+sub" => format!("bad scheduler utilization balancing  value '{v}'"),
                        _ => format!("bad port parallelism scheduling hint {v}"),
                    };
                    return Err(scheduler_diagnostic(message));
                }
            };
            match name {
                "+scl" => {
                    out.scheduler.compact_load = Some(parsed);
                    if parsed {
                        out.scheduler.utilization_balancing = Some(false);
                    }
                }
                "+sub" => out.scheduler.utilization_balancing = Some(parsed),
                _ => out.scheduler.port_parallelism = Some(parsed),
            }
        }
        // Port of erts/emulator/beam/erl_init.c:1925-1978 and erl_process.c:5814-5899,
        // OTP-29.1.1.
        "+sbwt" | "+sbwtdcpu" | "+sbwtdio" => {
            let v = value(true, &mut consumed)?.unwrap();
            if !matches!(
                v.as_str(),
                "none" | "very_short" | "short" | "medium" | "long" | "very_long"
            ) {
                let scheduler = match name {
                    "+sbwt" => "scheduler",
                    "+sbwtdcpu" => "dirty CPU scheduler",
                    _ => "dirty IO scheduler",
                };
                return Err(scheduler_diagnostic(format!(
                    "bad {scheduler} busy wait threshold: {v}"
                )));
            }
            let index = match name {
                "+sbwt" => 0,
                "+sbwtdcpu" => 1,
                _ => 2,
            };
            out.scheduler.busy_wait[index] = Some(v);
        }
        // Port of erts/emulator/beam/erl_init.c:2136-2187 (+sssdcpu, +sssdio, +sss),
        // OTP-29.1.1: atoi of the value, bounded by ERTS_SCHED_THREAD_MIN_STACK_SIZE (20) and
        // ERTS_SCHED_THREAD_MAX_STACK_SIZE (8192) kilo words.
        "+sss" | "+sssdcpu" | "+sssdio" => {
            let v = value(true, &mut consumed)?.unwrap();
            let size = atoi(&v);
            if !(20..=8192).contains(&size) {
                let scheduler = match name {
                    "+sss" => "scheduler",
                    "+sssdcpu" => "dirty CPU scheduler",
                    _ => "dirty IO scheduler",
                };
                return Err(scheduler_diagnostic(format!(
                    "bad stack size for {scheduler} threads {v}"
                )));
            }
            let index = match name {
                "+sss" => 0,
                "+sssdcpu" => 1,
                _ => 2,
            };
            out.scheduler.stack_sizes[index] = Some(size as usize);
        }
        // Port of erts/emulator/beam/erl_init.c:2095-2124 and erl_process.c:5814-5837,
        // OTP-29.1.1.
        "+swt" | "+swtdcpu" | "+swtdio" => {
            let v = value(true, &mut consumed)?.unwrap();
            if !matches!(
                v.as_str(),
                "very_low" | "low" | "medium" | "high" | "very_high"
            ) {
                let scheduler = match name {
                    "+swt" => "scheduler",
                    "+swtdcpu" => "dirty CPU scheduler",
                    _ => "dirty IO scheduler",
                };
                return Err(scheduler_diagnostic(format!(
                    "{scheduler} wakeup threshold: {v}"
                )));
            }
            let index = match name {
                "+swt" => 0,
                "+swtdcpu" => 1,
                _ => 2,
            };
            out.scheduler.wakeup[index] = Some(v);
        }
        // Port of erts/emulator/beam/erl_init.c (erl_start, `ws` scheduler flag), OTP-29.1.1.
        "+sws" => {
            let v = value(true, &mut consumed)?.unwrap();
            out.scheduler.legacy_wakeup = match v.as_str() {
                "default" => false,
                "legacy" => true,
                _ => {
                    return Err(scheduler_diagnostic(format!(
                        "scheduler wakeup strategy: {v}"
                    )));
                }
            };
        }
        // Port of erts/emulator/beam/erl_init.c:2087-2094 and erl_process.c:5892-5904,
        // OTP-29.1.1.
        "+sfwi" => {
            let v = value(true, &mut consumed)?.unwrap();
            let parsed = v
                .parse::<i64>()
                .ok()
                .filter(|value| *value >= 0)
                .ok_or_else(|| {
                    scheduler_diagnostic(format!("bad scheduler forced wakeup interval {v}"))
                })? as u64;
            out.scheduler.forced_wakeup_interval = Some(parsed);
        }
        // Port of erts/emulator/beam/erl_init.c:1914-1944, OTP-29.1.1.
        "+sbt" => {
            let v = value(true, &mut consumed)?.unwrap();
            if !matches!(
                v.as_str(),
                "u" | "db" | "s" | "ps" | "ts" | "tnnps" | "nnps" | "nnts" | "ns"
            ) {
                return Err(scheduler_diagnostic(format!(
                    "setting scheduler bind type '{v}' failed: invalid type"
                )));
            }
            // erts_init_scheduler_bind_type_string: erts_bind_to_cpu is -ENOTSUP without an
            // affinity API (no sched_setaffinity on Darwin), so only `u` is accepted there.
            #[cfg(not(target_os = "linux"))]
            if v != "u" {
                return Err(scheduler_diagnostic(format!(
                    "setting scheduler bind type '{v}' failed: not supported"
                )));
            }
            out.scheduler.bind_type = Some(v);
        }
        // Port of erts/emulator/beam/erl_init.c:1648-1667, OTP-29.1.1.
        "+D" => {
            if let Some(value) = inline {
                return Err(invalid(token, value));
            }
            out.debugger_support = true;
        }
        // Port of erts/emulator/beam/erl_init.c:1715-1726 (+JDdump), OTP-29.1.1.
        "+JDdump" => {
            let value = value(true, &mut consumed)?.unwrap();
            out.jit_asm_dump = match value.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad +JDdump flag {value}"
                    )));
                }
            };
        }
        // Port of erts/emulator/beam/erl_init.c:1732-1740 (+JPperfdirectory), OTP-29.1.1.
        "+JPperfdirectory" => {
            let dir = value(true, &mut consumed)?.unwrap();
            out.jit_perf_directory = Some(dir);
        }
        // Port of erts/emulator/beam/erl_init.c:1742-1762 (+JPperf), OTP-29.1.1.
        "+JPperf" => {
            let value = value(true, &mut consumed)?.unwrap();
            match value.as_str() {
                "true" => out.jit_perf_support |= BEAMASM_PERF_ENABLED,
                "false" => out.jit_perf_support &= !BEAMASM_PERF_ENABLED,
                "dump" => out.jit_perf_support |= BEAMASM_PERF_DUMP,
                "map" => out.jit_perf_support |= BEAMASM_PERF_MAP | BEAMASM_PERF_FP,
                "fp" => out.jit_perf_support |= BEAMASM_PERF_FP,
                "no_fp" => out.jit_perf_support &= !BEAMASM_PERF_FP,
                _ => {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad +JPperf support flag {value}"
                    )));
                }
            }
        }
        // Port of erts/emulator/beam/erl_init.c:1787-1803 (+JMsingle), OTP-29.1.1.
        "+JMsingle" => {
            let value = value(true, &mut consumed)?.unwrap();
            out.jit_single_map = match value.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad +JMsingle support flag {value}"
                    )));
                }
            };
        }
        _ if name.starts_with("+JM") => {
            return Err(ArgsError::ErlDiagnostic(format!(
                "bad +JM sub-option {}",
                &name[3..]
            )));
        }
        "+Dibpl" => {
            let v = value(true, &mut consumed)?.unwrap();
            out.debugger_line_breakpoints = Some(match v.as_str() {
                "true" => true,
                "false" => false,
                _ => return Err(invalid(token, &v)),
            });
        }
        "+S" => scheduler_args.s(&require_plus_value(args, i, token, &mut consumed)?)?,
        "+SP" => scheduler_args.sp(&require_plus_value(args, i, token, &mut consumed)?)?,
        "+SDPcpu" => {
            let v = value(true, &mut consumed)?.unwrap();
            out.dirty_cpu_schedulers = Some(scheduler_count(token, &v)?);
        }
        "+SDcpu" => {
            // Port of erts/emulator/beam/erl_init.c:1031 (erl_start -SDcpu), OTP-29.1.1.
            // The count is recorded and not applied: Arinsal does not run dirty CPU schedulers.
            let v = require_plus_value(args, i, token, &mut consumed)?;
            out.dirty_cpu_schedulers = Some(dirty_cpu_schedulers(token, &v)?);
        }
        "+IOs" => {
            // Port of erts/emulator/sys/common/erl_check_io.c (parse_args +IOs), OTP-29.1.1.
            let v = value(true, &mut consumed)?.unwrap();
            out.scheduler_polling = Some(match v.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return Err(scheduler_diagnostic(format!(
                        "bad +IOs boolean argument: {v}"
                    )));
                }
            });
        }
        "+SDio" => {
            let v = value(true, &mut consumed)?.unwrap();
            out.dirty_io_schedulers = Some(positive_u32(token, &v)?);
        }
        "+P" | "+Q" => {
            let v = value(true, &mut consumed)?.unwrap();
            let limit = if v == "legacy" {
                Limit::Legacy
            } else {
                let minimum = 1024;
                let maximum = (1_u64 << 27) - 1;
                let number = positive_u64(token, &v)?;
                if !(minimum..=maximum).contains(&number) {
                    return Err(invalid(token, &v));
                }
                Limit::Value(number)
            };
            if name == "+P" {
                out.process_limit = Some(limit);
            } else if limit == Limit::Legacy {
                out.legacy_port_table = true;
                out.port_limit.get_or_insert(limit);
            } else {
                out.port_limit = Some(limit);
            }
        }
        "+W" => {
            // Port of erts/emulator/beam/erl_init.c:2350-2366 (erl_start, case 'W'),
            // OTP-29.1.1: only the first letter of the argument counts.
            let v = require_plus_value(args, i, token, &mut consumed)?;
            match v.bytes().next() {
                Some(letter @ (b'i' | b'e' | b'w')) => out.warning_map = Some(letter),
                _ => {
                    return Err(scheduler_diagnostic(format!(
                        "unrecognized warning_map option {v}"
                    )));
                }
            }
        }
        "+t" => {
            let v = value(true, &mut consumed)?.unwrap();
            let number = positive_u64(token, &v)?;
            if !(8192..=i32::MAX as u64).contains(&number) {
                return Err(invalid(token, &v));
            }
            out.atom_limit = Some(number);
        }
        "+hms" | "+hmbs" => {
            let v = require_plus_value(args, i, token, &mut consumed)?;
            if name == "+hms" {
                // Port of erts/emulator/beam/erl_init.c:1556 (erl_start -hms), OTP-29.1.1.
                // The VM applies this through erts_next_heap_size at startup.
                let words = c_atoi(&v);
                if words <= 0 {
                    return Err(ArgsError::ErlDiagnostic(format!("bad heap size {v}")));
                }
                out.min_heap_size = Some(u64::try_from(words).unwrap_or(u64::MAX));
            } else {
                // Port of erts/emulator/beam/erl_init.c:1548 (erl_start -hmbs), OTP-29.1.1.
                let words = c_atoi(&v);
                if words <= 0 {
                    return Err(ArgsError::ErlDiagnostic(format!("bad heap size {v}")));
                }
                out.min_binary_heap_size = Some(words as u64);
            }
        }
        "+hpds" => {
            // Port of erts/emulator/beam/erl_init.c (erl_start -hpds), OTP-29.1.1.
            let v = require_plus_value(args, i, token, &mut consumed)?;
            let size = c_atoi(&v);
            if size <= 0 {
                return Err(ArgsError::ErlDiagnostic(format!(
                    "bad initial process dictionary size {v}"
                )));
            }
            out.initial_process_dictionary_size = Some(size as u32);
        }
        "+zdbbl" => {
            let v = value(true, &mut consumed)?.unwrap();
            // Port of erts/emulator/beam/erl_init.c:2376 (erl_start -zdbbl), OTP-29.1.1.
            let limit = c_atoi(&v);
            if !(1..=2_097_151).contains(&limit) {
                return Err(ArgsError::ErlDiagnostic(format!(
                    "Invalid dbbl limit: {limit}"
                )));
            }
            out.distribution_buffer_busy_limit = Some(limit as u64);
        }
        // Port of erts/emulator/beam/erl_init.c (erl_start, -zebwt), OTP-29.1.1.
        "+zebwt" => {
            let threshold = value(true, &mut consumed)?.unwrap();
            if !matches!(
                threshold.as_str(),
                "none"
                    | "very_short"
                    | "short"
                    | "medium"
                    | "long"
                    | "very_long"
                    | "extremely_long"
            ) {
                return Err(ArgsError::ErlDiagnostic(format!(
                    "Invalid ets busy wait threshold: {threshold}"
                )));
            }
            out.ets_busy_wait_threshold = Some(threshold);
        }
        "+C" => {
            let v = value(true, &mut consumed)?.unwrap();
            out.time_warp = Some(match v.as_str() {
                "no_time_warp" => TimeWarp::None,
                "single_time_warp" => TimeWarp::Single,
                "multi_time_warp" => TimeWarp::Multi,
                _ => return Err(invalid(token, &v)),
            });
        }
        "+c" => {
            // erlexec consumes a separate value only when it is a boolean.
            let v = if inline.is_some() {
                value(false, &mut consumed)?
            } else if matches!(args.get(i + 1).map(String::as_str), Some("true" | "false")) {
                consumed = 2;
                args.get(i + 1).cloned()
            } else {
                None
            };
            out.time_correction = Some(match v.as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                Some(other) => return Err(invalid(token, other)),
            });
        }
        "+B" => {
            let v = if matches!(args.get(i + 1).map(String::as_str), Some("i" | "c" | "d")) {
                consumed = 2;
                args.get(i + 1).cloned()
            } else {
                None
            };
            // Port of erts/emulator/beam/erl_init.c (erl_start, case 'B'), OTP-29.1.1.
            match v.as_deref() {
                Some("i") => out.ignore_break = true,
                Some("c") => out.replace_intr = true,
                _ => out.no_break_handler = true,
            }
            out.ignored.push(IgnoredFlag {
                name: name.into(),
                value: v,
            });
        }
        "+Spool" => {
            let v = value(true, &mut consumed)?.unwrap();
            let (name, cpus) = v.split_once(':').ok_or_else(|| invalid(token, &v))?;
            if name.is_empty() {
                return Err(invalid(token, &v));
            }
            let cpus: Result<Vec<_>, _> = cpus.split(',').map(|s| s.parse::<u32>()).collect();
            let cpus = cpus.map_err(|_| invalid(token, &v))?;
            if cpus.is_empty() {
                return Err(invalid(token, &v));
            }
            out.core_pools.push(CorePool {
                name: name.into(),
                cpus,
            });
        }
        _ => {
            let kind =
                ignored_kind(name).ok_or_else(|| ArgsError::UnknownEmulatorFlag(token.clone()))?;
            let v = if kind {
                Some(require_plus_value(args, i, token, &mut consumed)?)
            } else {
                None
            };
            if name == "+T" {
                // Port of erts/emulator/beam/erl_init.c:2232-2246, OTP-29.1.1.
                let level = v.as_deref().unwrap_or("").parse::<i32>().ok();
                if !level.is_some_and(|level| (0..10).contains(&level)) {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad modified timing level {}",
                        v.as_deref().unwrap_or("")
                    )));
                }
                out.modified_timing_level = level.map(|level| level as u8);
            } else if name == "+zosrl" {
                // Port of erts/emulator/beam/erl_init.c (erl_start, -zosrl), OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                let requested = atoi(arg);
                if !(1..(1 << 27)).contains(&requested) {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "Invalid outstanding requests limit {arg}"
                    )));
                }
                out.outstanding_system_requests_limit = Some(requested as u64);
            } else if name == "+zhft" {
                // Port of erts/emulator/beam/erl_init.c:2435-2448, OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                if arg != "infinity"
                    && !arg
                        .parse::<i64>()
                        .ok()
                        .is_some_and(|timeout| (0..=i32::MAX as i64).contains(&timeout))
                {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "Invalid halt flush timeout {arg}"
                    )));
                }
            }
            if name == "+A" {
                // Port of erts/emulator/beam/erl_init.c:925 (erl_start -A), OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                let threads = c_atoi(arg);
                if !(0..=1024).contains(&threads) {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad number of async threads {arg}"
                    )));
                }
                out.async_threads = Some(threads as u32);
            } else if name == "+a" {
                // Port of erts/emulator/beam/erl_init.c:2274 (erl_start +a), OTP-29.1.1:
                // ERTS_ASYNC_THREAD_MIN_STACK_SIZE..ERTS_ASYNC_THREAD_MAX_STACK_SIZE.
                let arg = v.as_deref().unwrap_or("");
                let size = c_atoi(arg);
                if !(16..=8192).contains(&size) {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad stack size for async threads {arg}"
                    )));
                }
                out.async_thread_stack_size = Some(size as u32);
            } else if name == "+sbwt" {
                // Port of erts/emulator/beam/erl_process.c:5852
                // (erts_sched_set_busy_wait_threshold), OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                if !matches!(
                    arg,
                    "none" | "very_short" | "short" | "medium" | "long" | "very_long"
                ) {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad scheduler busy wait threshold: {arg}"
                    )));
                }
            } else if name == "+hmqd" {
                // Port of erts/emulator/beam/erl_init.c:1583 (erl_start -hmqd), OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                if !matches!(arg, "on_heap" | "off_heap") {
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "Invalid message_queue_data flag: {arg}"
                    )));
                }
                out.spawn_off_heap_msgq = Some(arg == "off_heap");
            } else if name == "+hmax" {
                // Port of erts/emulator/beam/erl_init.c:1619 (erl_start -hmax), OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                let size = arg.parse::<i64>().unwrap_or(0);
                if !(0..=(1_i64 << 59) - 1).contains(&size) {
                    return Err(ArgsError::ErlDiagnostic(format!("bad max heap size {arg}")));
                }
                out.max_heap_size = Some(size as u64);
            } else if matches!(name, "+hmaxk" | "+hmaxel" | "+hmaxib") {
                // Port of erts/emulator/beam/erl_init.c:1593 (erl_start -hmax*), OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                if !matches!(arg, "true" | "false") {
                    let label = match name {
                        "+hmaxk" => "kill",
                        "+hmaxel" => "error logger",
                        _ => "include bins",
                    };
                    return Err(ArgsError::ErlDiagnostic(format!(
                        "bad max heap {label} {arg}"
                    )));
                }
                let slot = match name {
                    "+hmaxk" => &mut out.max_heap_kill,
                    "+hmaxel" => &mut out.max_heap_error_logger,
                    _ => &mut out.max_heap_include_binaries,
                };
                *slot = Some(arg == "true");
            }
            if name.starts_with("+M") {
                let (canonical_name, canonical_value) = parse_allocator_flag(name, v.as_deref())?;
                out.allocator_options.push(IgnoredFlag {
                    name: canonical_name,
                    value: Some(canonical_value),
                });
            }
            if name == "+Bi" {
                // Port of erts/emulator/beam/erl_init.c (erl_start, case 'B'), OTP-29.1.1.
                out.ignore_break = true;
            } else if name == "+Bc" {
                out.replace_intr = true;
            } else if name == "+Bd" {
                out.no_break_handler = true;
            } else if name == "+pad" {
                // Port of erts/emulator/beam/erl_init.c (erl_start, -pad), OTP-29.1.1.
                out.async_dist = Some(match v.as_deref().unwrap_or("") {
                    "true" => true,
                    "false" => false,
                    arg => {
                        return Err(ArgsError::ErlDiagnostic(format!(
                            "bad async dist value {arg}"
                        )));
                    }
                });
            } else if name == "+zdntgc" {
                // Port of erts/emulator/beam/erl_init.c (erl_start, -zdntgc), OTP-29.1.1.
                let arg = v.as_deref().unwrap_or("");
                out.delayed_node_table_gc = Some(if arg == "infinity" {
                    DelayedNodeTableGc::Infinity
                } else {
                    // strtol skips leading white space and accepts a sign.
                    let seconds = arg
                        .trim_start_matches(|c: char| c.is_ascii_whitespace())
                        .parse::<i64>()
                        .ok()
                        .filter(|secs| (0..=100 * 1000 * 1000).contains(secs));
                    match seconds {
                        Some(secs) => DelayedNodeTableGc::Seconds(secs as u32),
                        None => {
                            return Err(ArgsError::ErlDiagnostic(format!(
                                "Invalid delayed node table gc: {arg}"
                            )));
                        }
                    }
                });
            }
            if let Some(arg) = name.strip_prefix("+fn") {
                // Port of erts/emulator/beam/erl_init.c:1405-1468 (erl_start, -fn), OTP-29.1.1:
                // `ignored_kind` admitted only the spellings erl_init accepts.
                out.filename_encoding = Some(arg.to_owned());
            } else if name == "+pc" {
                // Port of erts/emulator/beam/erl_init.c:1370-1383 (erl_start, -pc), OTP-29.1.1.
                out.printable_unicode = Some(match v.as_deref().unwrap_or("") {
                    "unicode" => true,
                    "latin1" => false,
                    arg => {
                        return Err(ArgsError::ErlDiagnostic(format!(
                            "bad range of printable characters: {arg}"
                        )));
                    }
                });
            }
            if name != "+A" && name != "+pc" && !name.starts_with("+fn") {
                out.ignored.push(IgnoredFlag {
                    name: name.into(),
                    value: v,
                });
            }
        }
    }
    Ok(consumed)
}

fn split_emulator_flag(token: &str) -> (&str, Option<&str>) {
    const SCHEDULER_FLAGS: &[&str] = &[
        "+sssdcpu",
        "+sssdio",
        "+sss",
        "+sbwtdcpu",
        "+sbwtdio",
        "+swtdcpu",
        "+swtdio",
        "+scl",
        "+sub",
        "+sbwt",
        "+swt",
        "+sws",
        "+sfwi",
        "+spp",
        "+sbt",
    ];
    for prefix in SCHEDULER_FLAGS {
        if let Some(rest) = token.strip_prefix(prefix) {
            return (*prefix, (!rest.is_empty()).then_some(rest));
        }
    }
    const PREFIXES: &[&str] = &[
        "+SDPcpu",
        "+SDcpu",
        "+SDio",
        "+Spool",
        "+zhft",
        "+zdbbl",
        "+zebwt",
        "+hmbs",
        "+hms",
        "+hpds",
        "+Dibpl",
        "+JDdump",
        "+JMsingle",
        "+JPperfdirectory",
        "+JPperf",
        "+dcg",
        "+D",
        "+T",
        "+s",
        "+h",
        "+M",
        "+JP",
        "+fn",
        "+pc",
        "+pa",
        "+SP",
        "+S",
        "+P",
        "+Q",
        "+t",
        "+C",
        "+c",
        "+rg",
        // erl_init.c reads these with get_arg(argv[i]+2, argv[i+1], &i): `+A0` as `+A 0`.
        "+A",
        "+a",
        "+e",
        "+i",
        "+n",
        "+R",
        "+W",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = token.strip_prefix(prefix) {
            if *prefix == "+s"
                || *prefix == "+h"
                || *prefix == "+M"
                || *prefix == "+JP"
                || *prefix == "+fn"
                || *prefix == "+pc"
                || *prefix == "+pa"
            {
                return (token, None);
            }
            return (prefix, (!rest.is_empty()).then_some(rest));
        }
    }
    (token, None)
}

fn ignored_kind(name: &str) -> Option<bool> {
    // The accepted spellings follow erlexec.c's plus-option tables. Options
    // whose value is embedded in the spelling are returned with `false`.
    const VALUE: &[&str] = &[
        "+a",
        "+A",
        "+e",
        "+i",
        "+T",
        "+R",
        "+K",
        "+IOt",
        "+IOp",
        "+IOPt",
        "+IOPp",
        "+pc",
        "+pad",
        "+zdbbl",
        "+zdntgc",
        "+zosrl",
        "+zhft",
        "+h",
        "+hmax",
        "+hmaxk",
        "+hmaxel",
        "+hmaxib",
        "+hmqd",
        "+sbt",
        "+sbwt",
        "+sbwtdcpu",
        "+sbwtdio",
        "+scl",
        "+sct",
        "+secio",
        "+sfwi",
        "+stbt",
        "+swct",
        "+swtdcpu",
        "+swtdio",
        "+swt",
        "+sws",
        "+spp",
        "+sub",
    ];
    if VALUE.contains(&name) {
        return Some(true);
    }
    if let Some(rest) = name.strip_prefix("+M") {
        // Port of erts/etc/common/erlexec.c:1007-1025: exact two-token +M switches consume
        // the next argv entry; all other +M tokens pass as a single argument so erl_alloc.c
        // `handle_args`/`handle_au_arg` can parse attached values (e.g. `+Meamin`, `+MEefalse`)
        // or report `bad "..." parameter`.
        return Some(plus_m_takes_separate_value(rest));
    }
    if name == "+JPcover" {
        return Some(true);
    }
    if name == "+B"
        || matches!(
            name,
            "+Bi" | "+Bc" | "+Bd" | "+d" | "+L" | "+v" | "+V" | "+r" | "+H" | "+ec"
        )
    {
        return Some(false);
    }
    if name.starts_with("+fn")
        && matches!(
            &name[3..],
            "u" | "l" | "a" | "uw" | "ui" | "ue" | "aw" | "ai" | "ae"
        )
    {
        return Some(false);
    }
    None
}

// Port of erts/etc/common/erlexec.c:412 (NEXT_ARG_CHECK), OTP-29.1.1.
fn require_erl_value(args: &[String], i: usize, flag: &str) -> Result<String, ArgsError> {
    match args.get(i + 1) {
        Some(value) if value != "--" => Ok(value.clone()),
        _ => Err(missing_erl_argument(flag)),
    }
}

fn require_plus_value(
    args: &[String],
    i: usize,
    token: &str,
    consumed: &mut usize,
) -> Result<String, ArgsError> {
    let (name, inline) = split_emulator_flag(token);
    if let Some(value) = inline {
        return Ok(value.to_owned());
    }
    match args.get(i + 1) {
        Some(value) if value != "--" => {
            *consumed = 2;
            Ok(value.clone())
        }
        _ => Err(missing_erl_argument(name)),
    }
}

fn missing_erl_argument(flag: &str) -> ArgsError {
    ArgsError::ErlDiagnostic(format!("Missing argument(s) for '{flag}'.\n{ERL_USAGE}\n"))
}

// Port of erts/etc/common/erlexec.c:350 (add_extra_suffixes) and
// :1240 (the ENOENT type/flavor report), OTP-29.1.1.
fn validate_emulator(bindir: &str, emu_type: Option<&str>, flavor: &str) -> Result<(), ArgsError> {
    let file = match emu_type {
        Some(kind) if kind != "opt" => format!("beam.{kind}.{flavor}"),
        _ => format!("beam.{flavor}"),
    };
    if Path::new(bindir).join(file).is_file() {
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

// Port of erts/emulator/beam/erl_init.c:1031 (erl_start, -SDcpu), OTP-29.1.1.
fn dirty_cpu_schedulers(_flag: &str, value: &str) -> Result<SchedulerCount, ArgsError> {
    let cpus = i32::try_from(
        std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1),
    )
    .unwrap_or(i32::MAX);
    let parsed = sscanf_pair(value).ok_or_else(|| {
        ArgsError::ErlDiagnostic(format!("bad amount of dirty CPU schedulers {value}"))
    })?;
    let (check_total, check_online) = match parsed {
        ScanPair::Both(total, online) => (total, online),
        ScanPair::First(total) => (total, if total < cpus { total } else { cpus }),
        ScanPair::Second(online) => (cpus, online),
    };
    let dirty = if check_total > 0 {
        check_total
    } else {
        cpus.saturating_add(check_total)
    };
    let online_resolved = if check_online > 0 {
        check_online
    } else {
        cpus.saturating_add(check_online)
    };
    if !(1..=1024).contains(&dirty) {
        return Err(ArgsError::ErlDiagnostic(format!(
            "bad amount of dirty CPU schedulers {check_total}"
        )));
    }
    if online_resolved < 1 || dirty < online_resolved {
        return Err(ArgsError::ErlDiagnostic(format!(
            "bad amount of dirty CPU schedulers online {online_resolved} (total amount of dirty CPU schedulers {dirty})"
        )));
    }
    Ok(match parsed {
        ScanPair::Both(total, online) => SchedulerCount {
            total,
            online: Some(online),
        },
        ScanPair::First(total) => SchedulerCount {
            total,
            online: None,
        },
        ScanPair::Second(online) => SchedulerCount {
            total: 0,
            online: Some(online),
        },
    })
}

/// What `sscanf(arg, "%d:%d", ..)`, or then `sscanf(arg, ":%d", ..)`, converted.
#[derive(Clone, Copy)]
enum ScanPair {
    Both(i32, i32),
    First(i32),
    Second(i32),
}

fn sscanf_pair(value: &str) -> Option<ScanPair> {
    if let Some((first, rest)) = scan_i32(value) {
        if let Some(rest) = rest.strip_prefix(':')
            && let Some((second, _)) = scan_i32(rest)
        {
            return Some(ScanPair::Both(first, second));
        }
        return Some(ScanPair::First(first));
    }
    let (second, _) = scan_i32(value.strip_prefix(':')?)?;
    Some(ScanPair::Second(second))
}

/// C `atoi`: optional sign and digits, with a zero result when none are present.
pub fn c_atoi(value: &str) -> i32 {
    scan_i32(value).map(|(n, _)| n).unwrap_or(0)
}

fn scan_i32(value: &str) -> Option<(i32, &str)> {
    let value = value.trim_start();
    let (sign, rest) = if let Some(rest) = value.strip_prefix('+') {
        (1, rest)
    } else if let Some(rest) = value.strip_prefix('-') {
        (-1, rest)
    } else {
        (1, value)
    };
    let bytes = rest.as_bytes();
    if bytes.first().is_none_or(|byte| !byte.is_ascii_digit()) {
        return None;
    }
    let mut number: i32 = 0;
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        number = number
            .saturating_mul(10)
            .saturating_add(i32::from(bytes[index] - b'0'));
        index += 1;
    }
    Some((number.saturating_mul(sign), &rest[index..]))
}

fn scheduler_count(flag: &str, value: &str) -> Result<SchedulerCount, ArgsError> {
    let (total, online) = match value.split_once(':') {
        Some(("", online)) => (
            0,
            Some(online.parse::<i32>().map_err(|_| invalid(flag, value))?),
        ),
        Some((total, online)) => (
            total.parse::<i32>().map_err(|_| invalid(flag, value))?,
            Some(online.parse::<i32>().map_err(|_| invalid(flag, value))?),
        ),
        None => (
            value.parse::<i32>().map_err(|_| invalid(flag, value))?,
            None,
        ),
    };
    if total == 0 && online.is_none() || online == Some(0) {
        return Err(invalid(flag, value));
    }
    Ok(SchedulerCount { total, online })
}

fn positive_u32(flag: &str, value: &str) -> Result<u32, ArgsError> {
    value
        .parse::<u32>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid(flag, value))
}

fn positive_u64(flag: &str, value: &str) -> Result<u64, ArgsError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid(flag, value))
}

fn invalid(flag: &str, value: &str) -> ArgsError {
    ArgsError::InvalidValue {
        flag: flag.into(),
        value: value.into(),
    }
}

/// C `atoi`: optional leading whitespace and sign, then decimal digits; 0 when none.
pub fn atoi(text: &str) -> i64 {
    let text = text.trim_ascii_start();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let mut value: i64 = 0;
    for byte in digits.bytes().take_while(u8::is_ascii_digit) {
        value = value
            .saturating_mul(10)
            .saturating_add(i64::from(byte - b'0'));
    }
    if negative { -value } else { value }
}

fn scheduler_diagnostic(message: String) -> ArgsError {
    ArgsError::ErlDiagnostic(format!("{message}\r\n{OTP_29_USAGE}"))
}
