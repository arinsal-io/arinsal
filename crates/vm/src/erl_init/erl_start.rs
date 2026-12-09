//! `early_init` and `erl_start`: the emulator argument loops and the boot sequence.
// Port of erts/emulator/beam/erl_init.c (early_init, erl_start, get_arg, has_prefix),
// OTP-29.1.1.

use super::c_scan::{ScanPair, atoi, sscanf_d, sscanf_pair, strtol};
use crate::{Vm, VmError};
use arinsal_alloc::usage::{erts_fprintf_stderr_line, erts_usage};
use std::path::Path;
use std::sync::atomic::Ordering;

/// `ERTS_MAX_NO_OF_SCHEDULERS` (erl_process.h).
const ERTS_MAX_NO_OF_SCHEDULERS: i32 = 1024;
/// `ERTS_MAX_NO_OF_DIRTY_CPU_SCHEDULERS` (erl_process.h).
const ERTS_MAX_NO_OF_DIRTY_CPU_SCHEDULERS: i32 = ERTS_MAX_NO_OF_SCHEDULERS;
/// `ERTS_MAX_NO_OF_DIRTY_IO_SCHEDULERS` (erl_process.h).
const ERTS_MAX_NO_OF_DIRTY_IO_SCHEDULERS: i32 = ERTS_MAX_NO_OF_SCHEDULERS;
/// `ERTS_MIN_NO_OF_ASYNC_THREADS` (erl_async.h).
const ERTS_MIN_NO_OF_ASYNC_THREADS: i32 = 0;
/// `ERTS_ASYNC_THREAD_MIN_STACK_SIZE`, `ERTS_ASYNC_THREAD_MAX_STACK_SIZE` (erl_async.h).
const ERTS_ASYNC_THREAD_MIN_STACK_SIZE: i32 = 16;
const ERTS_ASYNC_THREAD_MAX_STACK_SIZE: i32 = 8192;
/// `ERTS_SCHED_THREAD_MIN_STACK_SIZE`, `ERTS_SCHED_THREAD_MAX_STACK_SIZE` (erl_process.h).
const ERTS_SCHED_THREAD_MIN_STACK_SIZE: i32 = 20;
const ERTS_SCHED_THREAD_MAX_STACK_SIZE: i32 = 8192;
/// `ERTS_DEFAULT_MAX_PROCESSES` (erl_process.h).
const ERTS_DEFAULT_MAX_PROCESSES: i32 = 1 << 20;
/// `ERTS_MIN_PROCESSES` (erl_process.h), `ERTS_MAX_PROCESSES` (erl_node_container_utils.h).
const ERTS_MIN_PROCESSES: i64 = 1024;
const ERTS_MAX_PROCESSES: i64 = arinsal_term::ptab::PTAB_MAX_SIZE as i64 - 1;
/// `ERTS_MIN_PORTS` (erl_port.h), `ERTS_MAX_PORTS` (erl_node_container_utils.h).
const ERTS_MIN_PORTS: i64 = 1024;
const ERTS_MAX_PORTS: i64 = arinsal_term::ptab::PTAB_MAX_SIZE as i64 - 1;
/// `ERTS_DEFAULT_MAX_PORTS` (erl_port.h).
const ERTS_DEFAULT_MAX_PORTS: i32 = 1 << 16;
/// `MIN_ATOM_TABLE_SIZE`, `MAX_ATOM_TABLE_SIZE` (atom.h, 64-bit).
const MIN_ATOM_TABLE_SIZE: i64 = 8192;
const MAX_ATOM_TABLE_SIZE: i64 = (1 << 31) - 1;
/// `ERTS_MODIFIED_TIMING_LEVELS` (erl_init.c).
const ERTS_MODIFIED_TIMING_LEVELS: i32 = 10;
/// `ERTS_NODE_TAB_DELAY_GC_DEFAULT`, `_MAX`, `_INFINITY` (erl_node_tables.h).
const ERTS_NODE_TAB_DELAY_GC_DEFAULT: i32 = 60;
const ERTS_NODE_TAB_DELAY_GC_MAX: i64 = 100 * 1000 * 1000;
pub(crate) const ERTS_NODE_TAB_DELAY_GC_INFINITY: i32 = ERTS_NODE_TAB_DELAY_GC_MAX as i32 + 1;
/// `MAX_SMALL` (erl_term.h, 64-bit).
const MAX_SMALL: i64 = (1 << 59) - 1;
/// `this_rel_num()`: the OTP major release.
const THIS_REL: i32 = 29;

/// `erts_fprintf(stderr, "<text>\n"); erts_usage();`
fn usage(text: &str) -> ! {
    erts_fprintf_stderr_line(text);
    erts_usage()
}

/// `get_arg(rest, next, &i)`: the value glued to the switch, else the next argument.
// Port of erts/emulator/beam/erl_init.c:494 (get_arg), OTP-29.1.1.
fn get_arg<'a>(rest: &'a str, argv: &'a [String], i: &mut usize) -> &'a str {
    if rest.is_empty() {
        let Some(next) = argv.get(*i + 1) else {
            usage("too few arguments");
        };
        *i += 1;
        return next;
    }
    rest
}

/// `argv[i][n]`, 0 past the end.
fn at(arg: &str, n: usize) -> u8 {
    arg.as_bytes().get(n).copied().unwrap_or(0)
}

/// `argv[i] + n`.
fn from(arg: &str, n: usize) -> &str {
    arg.get(n..).unwrap_or("")
}

/// `early_init`: the scheduler, thread pool and group counts from the arguments, then the
/// allocators (`erts_alloc_init` takes the `-M` switches out of `argv`), check_io (takes the
/// `-IO` switches), the thread topology and `erl_sys_args`/`erl_sys_init`. Returns `ncpu`.
// Port of erts/emulator/beam/erl_init.c:771 (early_init), OTP-29.1.1.
pub(crate) fn early_init(
    argv: &mut Vec<String>,
    pre: crate::natives::erl_cpu_topology::ErtsPreEarlyCpuTopology,
    initial_env: &[(String, String)],
) -> Result<i32, VmError> {
    crate::utils::erts_save_emu_args(argv);
    let ncpu = pre.cpus.ncpu;
    let mut max_decentralized_counter_groups = pre.max_decentralized_counter_groups as i32;
    let mut max_reader_groups = pre.max_reader_groups as i32;
    let mut skip_read_topology = false;

    super::IGNORE_BREAK.store(false, Ordering::Relaxed);
    super::REPLACE_INTR.store(false, Ordering::Relaxed);
    crate::sys_signals::erts_sys_pre_init();

    let (no_schedulers, no_schedulers_online) = pre.cpus.no_schedulers();
    let no_schedulers = no_schedulers as i32;
    let no_schedulers_online = no_schedulers_online as i32;
    let mut schdlrs = no_schedulers;
    let mut schdlrs_onln = no_schedulers_online;
    let mut schdlrs_percentage = 100;
    let mut schdlrs_onln_percentage = 100;
    let mut dirty_cpu_scheds = no_schedulers;
    let mut dirty_cpu_scheds_online = no_schedulers_online;
    let mut dirty_cpu_scheds_pctg = 100;
    let mut dirty_cpu_scheds_onln_pctg = 100;
    let mut dirty_io_scheds = 10;

    // erts_osenv is not initialized yet: erts_sys_explicit_host_getenv.
    let mut async_max_threads = std::env::var("ERL_THREAD_POOL_SIZE")
        .map_or(crate::drv::ERTS_DEFAULT_NO_ASYNC_THREADS as i32, |size| {
            atoi(&size)
        });
    if async_max_threads > crate::drv::ERTS_MAX_NO_OF_ASYNC_THREADS as i32 {
        async_max_threads = crate::drv::ERTS_MAX_NO_OF_ASYNC_THREADS as i32;
    }

    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" {
            break;
        }
        if at(arg, 0) == b'-' {
            match at(arg, 1) {
                b'd' => {
                    let sub_param = from(arg, 2);
                    if sub_param.starts_with("cg") {
                        let value = get_arg(from(sub_param, 2), argv, &mut i);
                        let Some((limit, _)) = sscanf_d(value) else {
                            usage(&format!("bad decentralized counter groups limit: {value}"));
                        };
                        if limit < 0 {
                            usage(&format!("bad decentralized counter groups limit: {limit}"));
                        }
                        max_decentralized_counter_groups = limit;
                    }
                }
                b'r' => {
                    let sub_param = from(arg, 2);
                    if sub_param.starts_with('g') {
                        let value = get_arg(from(sub_param, 1), argv, &mut i);
                        let Some((limit, _)) = sscanf_d(value) else {
                            usage(&format!("bad reader groups limit: {value}"));
                        };
                        if limit < 0 {
                            usage(&format!("bad reader groups limit: {limit}"));
                        }
                        max_reader_groups = limit;
                    }
                }
                b'A' => {
                    let value = get_arg(from(arg, 2), argv, &mut i);
                    async_max_threads = atoi(value);
                    if async_max_threads < ERTS_MIN_NO_OF_ASYNC_THREADS
                        || async_max_threads > crate::drv::ERTS_MAX_NO_OF_ASYNC_THREADS as i32
                    {
                        usage(&format!("bad number of async threads {value}"));
                    }
                }
                b's' => {
                    let sub_param = from(arg, 2);
                    if sub_param.starts_with("srct") || sub_param.starts_with("ct") {
                        skip_read_topology = true;
                    }
                }
                b'S' => {
                    if at(arg, 2) == b'P' {
                        let value = get_arg(from(arg, 3), argv, &mut i);
                        match sscanf_pair(value) {
                            Some(ScanPair::Second(ponln)) if ponln >= 0 => {
                                schdlrs_percentage = 100;
                                schdlrs_onln_percentage = ponln;
                            }
                            Some(ScanPair::First(ptot)) if ptot >= 0 => {
                                schdlrs_percentage = ptot;
                                schdlrs_onln_percentage = ptot.min(100);
                            }
                            Some(ScanPair::Both(ptot, ponln)) if ptot >= 0 && ponln >= 0 => {
                                schdlrs_percentage = ptot;
                                schdlrs_onln_percentage = ponln;
                            }
                            _ => usage(&format!("bad schedulers percentage specifier {value}")),
                        }
                    } else if at(arg, 2) == b'D' {
                        let kind = from(arg, 3);
                        if kind.starts_with("Pcpu") {
                            let value = get_arg(from(arg, 7), argv, &mut i);
                            match sscanf_pair(value) {
                                Some(ScanPair::Second(ponln)) if ponln >= 0 => {
                                    dirty_cpu_scheds_pctg = 100;
                                    dirty_cpu_scheds_onln_pctg = ponln;
                                }
                                Some(ScanPair::First(ptot)) if ptot >= 0 => {
                                    dirty_cpu_scheds_pctg = ptot;
                                    dirty_cpu_scheds_onln_pctg = ptot.min(100);
                                }
                                Some(ScanPair::Both(ptot, ponln)) if ptot >= 0 && ponln >= 0 => {
                                    dirty_cpu_scheds_pctg = ptot;
                                    dirty_cpu_scheds_onln_pctg = ponln;
                                }
                                _ => usage(&format!(
                                    "bad dirty CPU schedulers percentage specifier {value}"
                                )),
                            }
                        } else if kind.starts_with("cpu") {
                            let value = get_arg(from(arg, 6), argv, &mut i);
                            let (tot, onln) = match sscanf_pair(value) {
                                Some(ScanPair::Second(onln)) => (no_schedulers, onln),
                                Some(ScanPair::First(tot)) => {
                                    (tot, tot.min(dirty_cpu_scheds_online))
                                }
                                Some(ScanPair::Both(tot, onln)) => (tot, onln),
                                None => {
                                    usage(&format!("bad amount of dirty CPU schedulers {value}"))
                                }
                            };
                            dirty_cpu_scheds = if tot > 0 {
                                tot
                            } else {
                                no_schedulers.wrapping_add(tot)
                            };
                            dirty_cpu_scheds_online = if onln > 0 {
                                onln
                            } else {
                                no_schedulers_online.wrapping_add(onln)
                            };
                            if !(1..=ERTS_MAX_NO_OF_DIRTY_CPU_SCHEDULERS)
                                .contains(&dirty_cpu_scheds)
                            {
                                usage(&format!("bad amount of dirty CPU schedulers {tot}"));
                            }
                            if dirty_cpu_scheds_online < 1
                                || dirty_cpu_scheds < dirty_cpu_scheds_online
                            {
                                usage(&format!(
                                    "bad amount of dirty CPU schedulers online {dirty_cpu_scheds_online} \
                                     (total amount of dirty CPU schedulers {dirty_cpu_scheds})"
                                ));
                            }
                        } else if kind.starts_with("io") {
                            let value = get_arg(from(arg, 5), argv, &mut i);
                            dirty_io_scheds = atoi(value);
                            if !(1..=ERTS_MAX_NO_OF_DIRTY_IO_SCHEDULERS).contains(&dirty_io_scheds)
                            {
                                usage(&format!("bad number of dirty I/O schedulers {value}"));
                            }
                        } else {
                            usage(&format!("bad or missing dirty scheduler specifier: {arg}"));
                        }
                    } else {
                        let value = get_arg(from(arg, 2), argv, &mut i);
                        let (tot, onln) = match sscanf_pair(value) {
                            Some(ScanPair::Second(onln)) => (no_schedulers, onln),
                            Some(ScanPair::First(tot)) => (tot, tot.min(schdlrs_onln)),
                            Some(ScanPair::Both(tot, onln)) => (tot, onln),
                            None => usage(&format!("bad amount of schedulers {value}")),
                        };
                        schdlrs = if tot > 0 {
                            tot
                        } else {
                            no_schedulers.wrapping_add(tot)
                        };
                        schdlrs_onln = if onln > 0 {
                            onln
                        } else {
                            no_schedulers_online.wrapping_add(onln)
                        };
                        if !(1..=ERTS_MAX_NO_OF_SCHEDULERS).contains(&schdlrs) {
                            usage(&format!("bad amount of schedulers {tot}"));
                        }
                        if schdlrs_onln < 1 || schdlrs < schdlrs_onln {
                            usage(&format!(
                                "bad amount of schedulers online {schdlrs_onln} \
                                 (total amount of schedulers {schdlrs})"
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }

    if async_max_threads < 1 {
        async_max_threads = 1;
    }
    // Apply any scheduler percentages.
    if schdlrs_percentage != 100 || schdlrs_onln_percentage != 100 {
        schdlrs = schdlrs.wrapping_mul(schdlrs_percentage) / 100;
        schdlrs_onln = schdlrs_onln.wrapping_mul(schdlrs_onln_percentage) / 100;
        if schdlrs < 1 {
            schdlrs = 1;
        }
        if ERTS_MAX_NO_OF_SCHEDULERS < schdlrs {
            usage(&format!(
                "bad schedulers percentage {schdlrs_percentage} \
                 (total amount of schedulers {schdlrs})"
            ));
        }
        if schdlrs_onln < 1 {
            schdlrs_onln = 1;
        }
        if schdlrs < schdlrs_onln {
            usage(&format!(
                "bad schedulers online percentage {schdlrs_onln_percentage} \
                 (total amount of schedulers {schdlrs}, online {schdlrs_onln})"
            ));
        }
    }
    // Apply any dirty scheduler percentages.
    if dirty_cpu_scheds_pctg != 100 || dirty_cpu_scheds_onln_pctg != 100 {
        dirty_cpu_scheds = dirty_cpu_scheds.wrapping_mul(dirty_cpu_scheds_pctg) / 100;
        dirty_cpu_scheds_online =
            dirty_cpu_scheds_online.wrapping_mul(dirty_cpu_scheds_onln_pctg) / 100;
    }
    dirty_cpu_scheds = dirty_cpu_scheds.min(schdlrs).max(1);
    dirty_cpu_scheds_online = dirty_cpu_scheds_online.min(schdlrs_onln).max(1);

    crate::drv::set_async_threads(async_max_threads as usize);
    super::NO_SCHEDULERS.store(schdlrs as usize, Ordering::Relaxed);
    super::NO_SCHEDULERS_ONLINE.store(schdlrs_onln as usize, Ordering::Relaxed);
    super::NO_DIRTY_CPU_SCHEDULERS.store(dirty_cpu_scheds as usize, Ordering::Relaxed);
    super::NO_DIRTY_CPU_SCHEDULERS_ONLINE
        .store(dirty_cpu_scheds_online as usize, Ordering::Relaxed);
    super::NO_DIRTY_IO_SCHEDULERS.store(dirty_io_scheds as usize, Ordering::Relaxed);

    // erts_alloc_init: handles (and removes) the -M flags.
    arinsal_alloc::typed::erts_alloc_init(schdlrs as usize, dirty_cpu_scheds as usize, argv)
        .map_err(|_| VmError::Unsupported("erts_alloc_init: allocators already started".into()))?;
    // erts_init_check_io: handles (and removes) the -IO and -K flags.
    crate::drv::check_io::erts_init_check_io(argv);
    crate::boot::early_init_thread_topology(
        schdlrs as usize,
        pre,
        max_reader_groups.max(0) as usize,
        max_decentralized_counter_groups.max(0) as usize,
        skip_read_topology,
    );
    // erl_sys_args: init_smp_sig_suspend, then erts_sys_env_init after erts_thr_late_init
    // (sysenv_rwmtx is an ethread rwmutex).
    crate::sys_signals::erl_sys_init_smp_sig_suspend();
    crate::erl_osenv::erts_sys_env_init(initial_env);
    // erl_sys_init: the boot tty mode, which the break handler restores while its menu runs,
    // and the reserved crash dump fd.
    crate::natives::tty::erl_sys_init_tty_mode();
    crate::sys_signals::erl_sys_init_crashdump_companion_cube();
    // erts_dist_buf_busy_limit = ERTS_DE_BUSY_LIMIT.
    crate::dist::ERTS_DIST_BUF_BUSY_LIMIT.store(1024 * 1024, Ordering::Relaxed);
    Ok(ncpu)
}

/// `erl_start(argc, argv)`: `early_init`, the emulator argument loop up to `--`, `erl_init`,
/// the preloaded modules, `erl_init:start(init, BootArgs)` as the first process with the
/// arguments after `--`, the system processes and the scheduler threads. Returns once the
/// schedulers run; the returned `Vm` loads and evaluates in the running node.
///
/// A bad emulator flag writes its diagnostic and the usage text and exits 1 (`erts_usage`).
// Port of erts/emulator/beam/erl_init.c:1295 (erl_start), OTP-29.1.1.
pub fn erl_start(
    argv: Vec<String>,
    pre: crate::natives::erl_cpu_topology::ErtsPreEarlyCpuTopology,
    root: &Path,
    initial_env: &[(String, String)],
) -> Result<Vm, VmError> {
    let (mut vm, boot_argv) = erl_start_init(argv, pre, initial_env)?;
    // Port of erts/emulator/sys/unix/sys.c (erts_sys_unix_later_init) and erl_init.c
    // (init_break_handler): the signal dispatcher and dispositions exist before init runs.
    crate::sys_signals::install_boot_signals()?;

    let erts_ebin = root.join(concat!("lib/erts-", env!("ARINSAL_ERTS_VERSION"), "/ebin"));
    crate::boot::load_preloaded(&erts_ebin)?;
    arinsal_thr_progress::erl_init::erts_set_initialized();
    let init_pid = crate::boot::erl_first_process_otp_init(&mut vm, &boot_argv)?;
    super::set_erts_init_process_id(init_pid);
    vm.erl_system_processes_otp()?;
    crate::process::erts_start_schedulers()?;
    Ok(vm)
}

/// The part of `erl_start` up to and including `erl_init`: `early_init`, the argument loop up
/// to `--` and `erl_init`. Returns the runtime and the init arguments after `--`.
// Port of erts/emulator/beam/erl_init.c:1295-2532 (erl_start), OTP-29.1.1.
pub(crate) fn erl_start_init(
    mut argv: Vec<String>,
    pre: crate::natives::erl_cpu_topology::ErtsPreEarlyCpuTopology,
    initial_env: &[(String, String)],
) -> Result<(Vm, Vec<String>), VmError> {
    let ncpu = early_init(&mut argv, pre, initial_env)?;
    let mut proc_tab_sz = ERTS_DEFAULT_MAX_PROCESSES;
    let mut port_tab_sz = ERTS_DEFAULT_MAX_PORTS;
    let mut port_tab_sz_ignore_files = false;
    let mut legacy_proc_tab = false;
    let mut legacy_port_tab = false;
    // set_default_time_adj.
    let mut time_correction = true;
    let mut time_warp_mode = crate::erl_time_sup::ErtsTimeWarpMode::MultiTimeWarp;
    let mut node_tab_delete_delay = ERTS_NODE_TAB_DELAY_GC_DEFAULT;
    let mut db_spin_count = "medium";
    let mut have_break_handler = true;
    let mut debugger_flags = (false, true);

    if let Ok(value) = std::env::var("ERL_FULLSWEEP_AFTER") {
        super::ERTS_MAX_GEN_GCS.store(u32::from(atoi(&value) as u16), Ordering::Relaxed);
    }
    if let Ok(value) = std::env::var("ERL_MAX_PORTS") {
        port_tab_sz = atoi(&value);
        port_tab_sz_ignore_files = true;
    }
    crate::utils::set_error_logger_warnings(b'w');
    let no_schedulers = super::NO_SCHEDULERS.load(Ordering::Relaxed);
    let mut sys_proc_outst_req_lim = 2 * no_schedulers as u64;

    let mut i = 1;
    while i < argv.len() {
        let argi = argv[i].as_str();
        if at(argi, 0) != b'-' {
            erts_usage();
        }
        if argi == "--" {
            i += 1;
            break;
        }
        match at(argi, 1) {
            b'p' => {
                if argi.starts_with("-pc") {
                    let value = get_arg(from(argi, 3), &argv, &mut i);
                    use crate::erl_sys_common_misc as misc;
                    let printable_chars = if value == "unicode" {
                        misc::ERL_PRINTABLE_CHARACTERS_UNICODE
                    } else if value != "latin1" {
                        usage(&format!("bad range of printable characters: {value}"));
                    } else {
                        misc::ERL_PRINTABLE_CHARACTERS_LATIN1
                    };
                    misc::erts_set_printable_characters(printable_chars);
                } else if from(argi, 2).starts_with("ad") {
                    let value = get_arg(from(argi, 4), &argv, &mut i);
                    let flags = &crate::erl_process::ERTS_DEFAULT_SPO_FLAGS;
                    match value {
                        "true" => {
                            flags.fetch_or(crate::erl_process::SPO_ASYNC_DIST, Ordering::Relaxed);
                        }
                        "false" => {
                            flags.fetch_and(!crate::erl_process::SPO_ASYNC_DIST, Ordering::Relaxed);
                        }
                        _ => usage(&format!("bad async dist value {value}")),
                    }
                } else {
                    usage(&format!("{} unknown flag {argi}", argv[0]));
                }
            }
            b'f' => {
                if !argi.starts_with("-fn") {
                    usage(&format!("{} unknown flag {argi}", argv[0]));
                }
                use crate::erl_sys_common_misc as misc;
                let value = get_arg(from(argi, 3), &argv, &mut i);
                let warning_type = |rest: &str| match at(rest, 0) {
                    b'w' | 0 => misc::ERL_FILENAME_WARNING_WARNING,
                    b'i' => misc::ERL_FILENAME_WARNING_IGNORE,
                    b'e' => misc::ERL_FILENAME_WARNING_ERROR,
                    _ => usage(&format!(
                        "bad type of warnings for wrongly coded filename: {rest}"
                    )),
                };
                match at(value, 0) {
                    b'u' => misc::erts_set_user_requested_filename_encoding(
                        misc::ERL_FILENAME_UTF8,
                        warning_type(from(value, 1)),
                    ),
                    b'l' => misc::erts_set_user_requested_filename_encoding(
                        misc::ERL_FILENAME_LATIN1,
                        misc::ERL_FILENAME_WARNING_WARNING,
                    ),
                    b'a' => misc::erts_set_user_requested_filename_encoding(
                        misc::ERL_FILENAME_UNKNOWN,
                        warning_type(from(value, 1)),
                    ),
                    _ => usage(&format!(
                        "bad filename encoding {value}, can be (l,u or a, optionally followed \
                         by w, i or e)"
                    )),
                }
            }
            // erts_no_line_info: the loader keeps line information (known gap).
            b'L' => {}
            b'v' => erts_fprintf_stderr_line("warning: -v (only in debug compiled code)"),
            b'V' => {
                erts_fprintf_stderr_line(concat!(
                    "Erlang (SMP,ASYNC_THREADS) (BEAM) emulator version ",
                    env!("ARINSAL_ERTS_VERSION")
                ));
                crate::erts_exit(0)
            }
            b'H' => {
                eprint!("The undocumented +H option has been removed (R10B-6).\n\n");
            }
            b'h' => erl_start_h(argi, &argv, &mut i),
            b'D' => {
                if argi == "-D" {
                    debugger_flags.0 = true;
                } else if at(argi, 2) == b'i' {
                    let instr_opt = from(argi, 1);
                    if instr_opt != "Dibpl" {
                        usage(&format!("Unknown instrumentation option {instr_opt}"));
                    }
                    let value = get_arg(from(argi, 6), &argv, &mut i);
                    debugger_flags.1 = match value {
                        "true" => true,
                        "false" => false,
                        _ => usage(&format!(
                            "{instr_opt} expected `true' or `false' but got: `{value}'"
                        )),
                    };
                } else {
                    usage(&format!("Unknown option {}", from(argi, 1)));
                }
            }
            b'd' => arinsal_thr_progress::erl_init::erts_set_no_crash_dump(),
            b'e' => {
                // `-ec` (erts_ets_always_compress) and `-e` (user_requested_db_max_tabs) are
                // read and not applied (known gap).
                if from(argi, 2) != "c" {
                    let value = get_arg(from(argi, 2), &argv, &mut i);
                    if atoi(value) < 0 {
                        usage(&format!("bad maximum number of ets tables {value}"));
                    }
                }
            }
            b'i' => {
                // The module of the initial function: erl_first_process_otp starts `init`.
                let _ = get_arg(from(argi, 2), &argv, &mut i);
            }
            b'J' => erl_start_j(argi, &argv, &mut i),
            b'B' => {
                let next = argv.get(i + 1).map_or(0, |next| at(next, 0));
                match at(argi, 2) {
                    b'i' => super::IGNORE_BREAK.store(true, Ordering::Relaxed),
                    b'c' => super::REPLACE_INTR.store(true, Ordering::Relaxed),
                    b'd' => have_break_handler = false,
                    _ if next == b'i' => {
                        let _ = get_arg(from(argi, 2), &argv, &mut i);
                        super::IGNORE_BREAK.store(true, Ordering::Relaxed);
                    }
                    _ if next == b'c' => {
                        let _ = get_arg(from(argi, 2), &argv, &mut i);
                        super::REPLACE_INTR.store(true, Ordering::Relaxed);
                    }
                    _ if next == b'd' => {
                        let _ = get_arg(from(argi, 2), &argv, &mut i);
                        have_break_handler = false;
                    }
                    _ => have_break_handler = false,
                }
            }
            b'n' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                let (sync, all) = match at(value, 0) {
                    b's' => (true, false),
                    b'a' => (false, true),
                    b'd' => (false, false),
                    _ => usage(&format!("bad -n option {value}")),
                };
                crate::port::ERTS_PORT_SYNCHRONOUS_OPS.store(sync, Ordering::Relaxed);
                crate::port::ERTS_PORT_SCHEDULE_ALL_OPS.store(all, Ordering::Relaxed);
                if at(value, 1) != 0 {
                    usage(&format!("bad -n option {value}"));
                }
            }
            b'P' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                if value == "legacy" {
                    legacy_proc_tab = true;
                } else {
                    let (val, overflow, _) = strtol(value);
                    if overflow || !(ERTS_MIN_PROCESSES..=ERTS_MAX_PROCESSES).contains(&val) {
                        usage(&format!("bad number of processes {value}"));
                    }
                    proc_tab_sz = val as i32;
                }
            }
            b'Q' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                if value == "legacy" {
                    legacy_port_tab = true;
                } else {
                    let (val, overflow, _) = strtol(value);
                    if overflow || !(ERTS_MIN_PORTS..=ERTS_MAX_PORTS).contains(&val) {
                        usage(&format!("bad number of ports {value}"));
                    }
                    port_tab_sz = val as i32;
                    port_tab_sz_ignore_files = true;
                }
            }
            // Handled in early_init; read past the value.
            b'S' => {
                if at(argi, 2) == b'D' {
                    let kind = from(argi, 3);
                    if kind == "Pcpu" {
                        let _ = get_arg(from(argi, 7), &argv, &mut i);
                    }
                    if kind == "cpu" {
                        let _ = get_arg(from(argi, 6), &argv, &mut i);
                    } else if kind == "io" {
                        let _ = get_arg(from(argi, 5), &argv, &mut i);
                    }
                } else if at(argi, 2) == b'P' {
                    let _ = get_arg(from(argi, 3), &argv, &mut i);
                } else {
                    let _ = get_arg(from(argi, 2), &argv, &mut i);
                }
            }
            b's' => erl_start_s(argi, &argv, &mut i),
            b't' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                let (val, overflow, _) = strtol(value);
                if overflow || !(MIN_ATOM_TABLE_SIZE..=MAX_ATOM_TABLE_SIZE).contains(&val) {
                    usage(&format!("bad atom table size {value}"));
                }
                arinsal_term::set_atom_table_limit(val as usize);
            }
            b'T' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                let level = atoi(value);
                if !(0..ERTS_MODIFIED_TIMING_LEVELS).contains(&level) {
                    usage(&format!("bad modified timing level {value}"));
                }
                super::init_modified_timing(Some(level as u8));
            }
            b'R' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                let compat_rel = atoi(value);
                if !(THIS_REL - 2..=THIS_REL).contains(&compat_rel) {
                    usage(&format!("bad compatibility release number {value}"));
                }
            }
            // Handled in early_init; read past the value.
            b'A' => {
                let _ = get_arg(from(argi, 2), &argv, &mut i);
            }
            b'a' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                let size = atoi(value);
                if !(ERTS_ASYNC_THREAD_MIN_STACK_SIZE..=ERTS_ASYNC_THREAD_MAX_STACK_SIZE)
                    .contains(&size)
                {
                    usage(&format!("bad stack size for async threads {value}"));
                }
                crate::drv::set_async_thread_stack_size(size as usize);
            }
            b'r' => {
                if from(argi, 2).starts_with('g') {
                    let _ = get_arg(from(argi, 3), &argv, &mut i);
                }
                // `-r` (erts_ets_realloc_always_moves) is not applied (known gap).
            }
            b'C' => {
                use crate::erl_time_sup::ErtsTimeWarpMode;
                let value = get_arg(from(argi, 2), &argv, &mut i);
                time_warp_mode = match value {
                    "no_time_warp" => ErtsTimeWarpMode::NoTimeWarp,
                    "single_time_warp" => ErtsTimeWarpMode::SingleTimeWarp,
                    "multi_time_warp" => ErtsTimeWarpMode::MultiTimeWarp,
                    _ => usage(&format!("Invalid time warp mode: {value}")),
                };
            }
            b'c' => {
                let rest = from(argi, 2);
                if rest == "false" {
                    time_correction = false;
                } else if rest == "true" {
                    time_correction = true;
                } else if rest.is_empty() {
                    match argv.get(i + 1).map(String::as_str) {
                        Some("false") => {
                            i += 1;
                            time_correction = false;
                        }
                        Some("true") => {
                            i += 1;
                            time_correction = true;
                        }
                        _ => time_correction = false,
                    }
                } else {
                    let value = get_arg(rest, &argv, &mut i);
                    usage(&format!("Invalid time correnction value: {value}"));
                }
            }
            b'W' => {
                let value = get_arg(from(argi, 2), &argv, &mut i);
                match at(value, 0) {
                    letter @ (b'i' | b'e' | b'w') => {
                        crate::utils::set_error_logger_warnings(letter)
                    }
                    _ => usage(&format!("unrecognized warning_map option {value}")),
                }
            }
            b'z' => {
                let sub_param = from(argi, 2);
                if sub_param.starts_with("dbbl") {
                    let value = get_arg(from(sub_param, 4), &argv, &mut i);
                    let new_limit = atoi(value);
                    if !(1..=i32::MAX / 1024).contains(&new_limit) {
                        usage(&format!("Invalid dbbl limit: {new_limit}"));
                    }
                    crate::dist::ERTS_DIST_BUF_BUSY_LIMIT
                        .store(i64::from(new_limit) * 1024, Ordering::Relaxed);
                } else if sub_param.starts_with("dntgc") {
                    let value = get_arg(from(sub_param, 5), &argv, &mut i);
                    if value == "infinity" {
                        node_tab_delete_delay = ERTS_NODE_TAB_DELAY_GC_INFINITY;
                    } else {
                        let (secs, overflow, rest) = strtol(value);
                        if overflow
                            || value.is_empty()
                            || !rest.is_empty()
                            || !(0..=ERTS_NODE_TAB_DELAY_GC_MAX).contains(&secs)
                        {
                            usage(&format!("Invalid delayed node table gc: {value}"));
                        }
                        node_tab_delete_delay = secs as i32;
                    }
                } else if sub_param.starts_with("ebwt") {
                    let value = get_arg(from(sub_param, 4), &argv, &mut i);
                    db_spin_count = match value {
                        "none" => "none",
                        "very_short" => "very_short",
                        "short" => "short",
                        "medium" => "medium",
                        "long" => "long",
                        "very_long" => "very_long",
                        "extremely_long" => "extremely_long",
                        _ => usage(&format!("Invalid ets busy wait threshold: {value}")),
                    };
                } else if sub_param.starts_with("osrl") {
                    let value = get_arg(from(sub_param, 4), &argv, &mut i);
                    let (val, overflow, _) = strtol(value);
                    if overflow || !(1..=ERTS_MAX_PROCESSES).contains(&val) {
                        usage(&format!("Invalid outstanding requests limit {value}"));
                    }
                    sys_proc_outst_req_lim = val as u64;
                } else if sub_param.starts_with("hft") {
                    let value = get_arg(from(sub_param, 3), &argv, &mut i);
                    if value == "infinity" {
                        super::ERTS_HALT_FLUSH_TIMEOUT.store(-1, Ordering::Relaxed);
                    } else {
                        let (val, overflow, _) = strtol(value);
                        if overflow || !(0..=i64::from(i32::MAX)).contains(&val) {
                            usage(&format!("Invalid halt flush timeout {value}"));
                        }
                        super::ERTS_HALT_FLUSH_TIMEOUT.store(val, Ordering::Relaxed);
                    }
                } else {
                    usage(&format!("bad -z option {argi}"));
                }
            }
            _ => usage(&format!("{} unknown flag {argi}", argv[0])),
        }
        i += 1;
    }

    // Restart will not reinstall the break handler.
    crate::sys_signals::HAVE_BREAK_HANDLER.store(have_break_handler, Ordering::Relaxed);
    if super::REPLACE_INTR.load(Ordering::Relaxed) {
        crate::natives::tty::replace_intr();
    }
    crate::trace_bp::configure_debugger(debugger_flags.0, debugger_flags.1);
    let boot_argv = argv.split_off(i.min(argv.len()));

    crate::erl_process::erts_sched_clamp_suggested_stack_sizes(ERTS_SCHED_THREAD_MIN_STACK_SIZE);

    let vm = super::erl_init(
        ncpu,
        proc_tab_sz,
        legacy_proc_tab,
        port_tab_sz,
        port_tab_sz_ignore_files,
        legacy_port_tab,
        sys_proc_outst_req_lim,
        time_correction,
        time_warp_mode,
        node_tab_delete_delay,
        db_spin_count,
    )?;
    Ok((vm, boot_argv))
}

/// The `case 'h':` arm of `erl_start`.
// Port of erts/emulator/beam/erl_init.c:1533-1646 (erl_start, -h), OTP-29.1.1.
fn erl_start_h(argi: &str, argv: &[String], i: &mut usize) {
    use crate::process::max_heap::{MAX_HEAP_INCLUDE_SHARED_BINARIES, MAX_HEAP_KILL, MAX_HEAP_LOG};
    let sub_param = from(argi, 2);
    let max_flag = |bit: u64, label: &str, rest: usize, i: &mut usize| {
        let value = get_arg(from(sub_param, rest), argv, i);
        match value {
            "true" => super::H_MAX_FLAGS.fetch_or(bit, Ordering::Relaxed),
            "false" => super::H_MAX_FLAGS.fetch_and(!bit, Ordering::Relaxed),
            _ => usage(&format!("bad max heap {label} {value}")),
        };
    };
    if sub_param.starts_with("mbs") {
        let value = get_arg(from(sub_param, 3), argv, i);
        let size = atoi(value);
        if size <= 0 {
            usage(&format!("bad heap size {value}"));
        }
        super::BIN_VH_MIN_SIZE.store(size, Ordering::Relaxed);
    } else if sub_param.starts_with("ms") {
        let value = get_arg(from(sub_param, 2), argv, i);
        let size = atoi(value);
        if size <= 0 {
            usage(&format!("bad heap size {value}"));
        }
        super::H_MIN_SIZE.store(size, Ordering::Relaxed);
    } else if sub_param.starts_with("pds") {
        let value = get_arg(from(sub_param, 3), argv, i);
        if !crate::natives::erl_process_dict::erts_pd_set_initial_size(atoi(value)) {
            usage(&format!("bad initial process dictionary size {value}"));
        }
    } else if sub_param.starts_with("mqd") {
        use crate::erl_process::{ERTS_DEFAULT_SPO_FLAGS, SPO_OFF_HEAP_MSGQ, SPO_ON_HEAP_MSGQ};
        let value = get_arg(from(sub_param, 3), argv, i);
        let (clear, set) = match value {
            "on_heap" => (SPO_OFF_HEAP_MSGQ, SPO_ON_HEAP_MSGQ),
            "off_heap" => (SPO_ON_HEAP_MSGQ, SPO_OFF_HEAP_MSGQ),
            _ => usage(&format!("Invalid message_queue_data flag: {value}")),
        };
        ERTS_DEFAULT_SPO_FLAGS.fetch_and(!clear, Ordering::Relaxed);
        ERTS_DEFAULT_SPO_FLAGS.fetch_or(set, Ordering::Relaxed);
    } else if sub_param.starts_with("maxk") {
        max_flag(MAX_HEAP_KILL, "kill", 4, i);
    } else if sub_param.starts_with("maxel") {
        max_flag(MAX_HEAP_LOG, "error logger", 5, i);
    } else if sub_param.starts_with("maxib") {
        max_flag(MAX_HEAP_INCLUDE_SHARED_BINARIES, "include bins", 5, i);
    } else if sub_param.starts_with("max") {
        let value = get_arg(from(sub_param, 3), argv, i);
        // ErtsStrToSint: 0 when no digits.
        let (size, overflow, _) = strtol(value);
        if overflow || !(0..=MAX_SMALL).contains(&size) {
            usage(&format!("bad max heap size {value}"));
        }
        let h_max_size = super::H_MAX_SIZE.load(Ordering::Relaxed);
        let h_min_size = super::H_MIN_SIZE.load(Ordering::Relaxed);
        if h_max_size != 0 && h_max_size < h_min_size as u64 {
            usage(&format!(
                "max heap size ({value}) is not allowed to be smaller than min heap size \
                 ({h_min_size})"
            ));
        }
        super::H_MAX_SIZE.store(size as u64, Ordering::Relaxed);
    } else {
        // Backward compatibility: `-h Size`.
        let value = get_arg(from(argi, 2), argv, i);
        let size = atoi(value);
        if size <= 0 {
            usage(&format!("bad heap size {value}"));
        }
        super::H_MIN_SIZE.store(size, Ordering::Relaxed);
    }
}

/// The `case 'J':` arm of `erl_start`.
// Port of erts/emulator/beam/erl_init.c:1708-1816 (erl_start, -J), OTP-29.1.1.
fn erl_start_j(argi: &str, argv: &[String], i: &mut usize) {
    use crate::beam_jit_main::{
        BEAMASM_PERF_DUMP, BEAMASM_PERF_ENABLED, BEAMASM_PERF_FP, BEAMASM_PERF_MAP,
        ERTS_JIT_PERF_SUPPORT, ERTS_JIT_SINGLE_MAP,
    };
    let sub_param = from(argi, 2);
    match at(sub_param, 0) {
        b'D' => {
            let sub_param = from(sub_param, 1);
            if sub_param.starts_with("dump") {
                let value = get_arg(from(sub_param, 4), argv, i);
                let dump = match value {
                    "true" => true,
                    "false" => false,
                    _ => usage(&format!("bad +JDdump flag {value}")),
                };
                arinsal_beamops::ERTS_JIT_ASM_DUMP.store(dump, Ordering::Relaxed);
            }
        }
        b'P' => {
            let sub_param = from(sub_param, 1);
            if sub_param.starts_with("perfdirectory") {
                let value = get_arg(from(sub_param, 13), argv, i);
                if !cfg!(target_os = "linux") {
                    usage("+JPperfdirectory is not supported on this platform");
                }
                crate::beam_jit_main::set_etrs_jit_perf_directory(value);
            } else if sub_param.starts_with("perf") {
                let value = get_arg(from(sub_param, 4), argv, i);
                if !cfg!(target_os = "linux") {
                    usage("+JPperf is not supported on this platform");
                }
                let support = &ERTS_JIT_PERF_SUPPORT;
                match value {
                    "true" => support.fetch_or(BEAMASM_PERF_ENABLED, Ordering::Relaxed),
                    "false" => support.fetch_and(!BEAMASM_PERF_ENABLED, Ordering::Relaxed),
                    "dump" => support.fetch_or(BEAMASM_PERF_DUMP, Ordering::Relaxed),
                    "map" => {
                        support.fetch_or(BEAMASM_PERF_MAP | BEAMASM_PERF_FP, Ordering::Relaxed)
                    }
                    "fp" => support.fetch_or(BEAMASM_PERF_FP, Ordering::Relaxed),
                    "no_fp" => support.fetch_and(!BEAMASM_PERF_FP, Ordering::Relaxed),
                    _ => usage(&format!("bad +JPperf support flag {value}")),
                };
            } else if sub_param.starts_with("cover") {
                use arinsal_beamops::CoverageMode;
                let value = get_arg(from(sub_param, 5), argv, i);
                let mode = match value {
                    "true" | "line_counters" => CoverageMode::LineCounters,
                    "false" => CoverageMode::None,
                    "function" => CoverageMode::Function,
                    "function_counters" => CoverageMode::FunctionCounters,
                    "line" => CoverageMode::Line,
                    _ => usage(&format!("bad +JPcover flag {value}")),
                };
                super::set_erts_coverage_mode(mode);
            }
        }
        b'M' => {
            let sub_param = from(sub_param, 1);
            if sub_param.starts_with("single") {
                let value = get_arg(from(sub_param, 6), argv, i);
                let single = match value {
                    "true" => true,
                    "false" => false,
                    _ => usage(&format!("bad +JMsingle support flag {value}")),
                };
                ERTS_JIT_SINGLE_MAP.store(single, Ordering::Relaxed);
            } else {
                // erl_init.c prints `arg`, still NULL or the previous switch's value here.
                usage("bad +JM sub-option (null)");
            }
        }
        _ => erts_fprintf_stderr_line(&format!("invalid JIT option {argi}")),
    }
}

/// The `case 's':` arm of `erl_start`.
// Port of erts/emulator/beam/erl_init.c:1924-2209 (erl_start, -s), OTP-29.1.1.
fn erl_start_s(argi: &str, argv: &[String], i: &mut usize) {
    use crate::erl_process::{
        ERTS_SCHED_BALANCE_UTIL, ERTS_SCHED_COMPACT_LOAD, SchedulerType,
        erts_sched_set_busy_wait_threshold, erts_sched_set_wake_cleanup_threshold,
        erts_sched_set_wakeup_other_threshold, erts_sched_set_wakeup_other_type,
    };
    let sub_param = from(argi, 2);
    let stack_size = |kind: SchedulerType, rest: usize, what: &str, i: &mut usize| {
        let value = get_arg(from(sub_param, rest), argv, i);
        let size = atoi(value);
        if !(ERTS_SCHED_THREAD_MIN_STACK_SIZE..=ERTS_SCHED_THREAD_MAX_STACK_SIZE).contains(&size) {
            usage(&format!("bad stack size for {what} threads {value}"));
        }
        crate::erl_process::erts_sched_set_suggested_stack_size(kind, size as usize);
    };
    if sub_param.starts_with("bt") {
        let value = get_arg(from(sub_param, 2), argv, i);
        let res = crate::natives::erl_cpu_topology::erts_init_scheduler_bind_type_string(value);
        if let Err(estr) = res {
            usage(&format!(
                "setting scheduler bind type '{value}' failed: {estr}"
            ));
        }
    } else if sub_param.starts_with("bwtdcpu") {
        let value = get_arg(from(sub_param, 7), argv, i);
        if erts_sched_set_busy_wait_threshold(SchedulerType::DirtyCpu, value) != 0 {
            usage(&format!(
                "bad dirty CPU scheduler busy wait threshold: {value}"
            ));
        }
    } else if sub_param.starts_with("bwtdio") {
        let value = get_arg(from(sub_param, 6), argv, i);
        if erts_sched_set_busy_wait_threshold(SchedulerType::DirtyIo, value) != 0 {
            usage(&format!(
                "bad dirty IO scheduler busy wait threshold: {value}"
            ));
        }
    } else if sub_param.starts_with("bwt") {
        let value = get_arg(from(sub_param, 3), argv, i);
        if erts_sched_set_busy_wait_threshold(SchedulerType::Normal, value) != 0 {
            usage(&format!("bad scheduler busy wait threshold: {value}"));
        }
    } else if sub_param.starts_with("cl") {
        let value = get_arg(from(sub_param, 2), argv, i);
        match value {
            "true" => {
                ERTS_SCHED_COMPACT_LOAD.store(true, Ordering::Relaxed);
                ERTS_SCHED_BALANCE_UTIL.store(false, Ordering::Relaxed);
            }
            "false" => ERTS_SCHED_COMPACT_LOAD.store(false, Ordering::Relaxed),
            _ => usage(&format!("bad scheduler compact load value '{value}'")),
        }
    } else if sub_param.starts_with("ct") {
        // erts_init_cpu_topology_string: a user topology is not ported (known gap); early_init
        // has already skipped reading the detected one.
        let _ = get_arg(from(sub_param, 2), argv, i);
    } else if sub_param.starts_with("ecio") {
        // Eager check io is no longer used.
        let _ = get_arg(from(sub_param, 4), argv, i);
    } else if sub_param.starts_with("pp") {
        let value = get_arg(from(sub_param, 2), argv, i);
        match value {
            "true" => crate::port::ERTS_PORT_PARALLELISM.store(true, Ordering::Relaxed),
            "false" => crate::port::ERTS_PORT_PARALLELISM.store(false, Ordering::Relaxed),
            _ => usage(&format!("bad port parallelism scheduling hint {value}")),
        }
    } else if sub_param.starts_with("tbt") {
        let value = get_arg(from(sub_param, 3), argv, i);
        let res = crate::natives::erl_cpu_topology::erts_init_scheduler_bind_type_string(value);
        if res == Err("invalid type") {
            usage(&format!(
                "setting scheduler bind type '{value}' failed: invalid type"
            ));
        }
    } else if sub_param.starts_with("ub") {
        let value = get_arg(from(sub_param, 2), argv, i);
        match value {
            "true" => ERTS_SCHED_BALANCE_UTIL.store(true, Ordering::Relaxed),
            "false" => ERTS_SCHED_BALANCE_UTIL.store(false, Ordering::Relaxed),
            _ => usage(&format!(
                "bad scheduler utilization balancing  value '{value}'"
            )),
        }
    } else if sub_param.starts_with("wct") {
        let value = get_arg(from(sub_param, 3), argv, i);
        if erts_sched_set_wake_cleanup_threshold(value) != 0 {
            usage(&format!("scheduler wake cleanup threshold: {value}"));
        }
    } else if sub_param.starts_with("wtdcpu") {
        let value = get_arg(from(sub_param, 6), argv, i);
        if erts_sched_set_wakeup_other_threshold(SchedulerType::DirtyCpu, value) != 0 {
            usage(&format!("dirty CPU scheduler wakeup threshold: {value}"));
        }
    } else if sub_param.starts_with("wtdio") {
        let value = get_arg(from(sub_param, 5), argv, i);
        if erts_sched_set_wakeup_other_threshold(SchedulerType::DirtyIo, value) != 0 {
            usage(&format!("dirty IO scheduler wakeup threshold: {value}"));
        }
    } else if sub_param.starts_with("wt") {
        let value = get_arg(from(sub_param, 2), argv, i);
        if erts_sched_set_wakeup_other_threshold(SchedulerType::Normal, value) != 0 {
            usage(&format!("scheduler wakeup threshold: {value}"));
        }
    } else if sub_param.starts_with("ws") {
        let value = get_arg(from(sub_param, 2), argv, i);
        if erts_sched_set_wakeup_other_type(SchedulerType::Normal, value) != 0 {
            usage(&format!("scheduler wakeup strategy: {value}"));
        }
    } else if sub_param.starts_with("ssdcpu") {
        stack_size(SchedulerType::DirtyCpu, 6, "dirty CPU scheduler", i);
    } else if sub_param.starts_with("ssdio") {
        stack_size(SchedulerType::DirtyIo, 5, "dirty IO scheduler", i);
    } else if sub_param.starts_with("ss") {
        stack_size(SchedulerType::Normal, 2, "scheduler", i);
    } else if sub_param.starts_with("fwi") {
        let value = get_arg(from(sub_param, 3), argv, i);
        let (val, overflow, _) = strtol(value);
        if overflow || val < 0 {
            usage(&format!("bad scheduler forced wakeup interval {value}"));
        }
        crate::erl_process::ERTS_RUNQ_SUPERVISION_INTERVAL.store(val as u64, Ordering::Relaxed);
    } else if sub_param.starts_with("srct") {
        // Skip reading the cpu topology, already handled.
    } else {
        usage(&format!("bad scheduling option {argi}"));
    }
}
