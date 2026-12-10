//! `early_init`: the scheduler, thread pool and group counts, then the early subsystems.
// Port of erts/emulator/beam/erl_init.c (early_init), OTP-29.1.1.

use super::c_scan::{ScanPair, atoi, sscanf_d, sscanf_pair};
use super::erl_start::{THIS_REL, at, from, get_arg, usage};
use crate::VmError;
use std::sync::atomic::Ordering;

/// `ERTS_MAX_NO_OF_SCHEDULERS` (erl_process.h).
const ERTS_MAX_NO_OF_SCHEDULERS: i32 = 1024;
/// `ERTS_MAX_NO_OF_DIRTY_CPU_SCHEDULERS` (erl_process.h).
const ERTS_MAX_NO_OF_DIRTY_CPU_SCHEDULERS: i32 = ERTS_MAX_NO_OF_SCHEDULERS;
/// `ERTS_MAX_NO_OF_DIRTY_IO_SCHEDULERS` (erl_process.h).
const ERTS_MAX_NO_OF_DIRTY_IO_SCHEDULERS: i32 = ERTS_MAX_NO_OF_SCHEDULERS;
/// `ERTS_MIN_NO_OF_ASYNC_THREADS` (erl_async.h).
const ERTS_MIN_NO_OF_ASYNC_THREADS: i32 = 0;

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
    super::ERTS_COMPAT_REL.store(THIS_REL, Ordering::Relaxed);
    crate::sys_signals::erts_sys_pre_init();
    arinsal_thr_progress::erts_thr_progress_pre_init();
    crate::erl_process::sched_data_key::erts_pre_init_process();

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

    crate::erl_process::erts_early_init_scheduling((schdlrs + 1 + dirty_cpu_scheds) as usize);
    // erts_alloc_init: handles (and removes) the -M flags.
    arinsal_alloc::typed::erts_alloc_init(schdlrs as usize, dirty_cpu_scheds as usize, argv);
    // erl_init.c:1218 initializes the dense errno map before check-I/O.
    arinsal_drv::erts_errno_init();
    // erts_init_check_io: handles (and removes) the -IO and -K flags.
    crate::drv::check_io::erts_init_check_io(argv);
    // Port of erts/emulator/beam/erl_init.c:1235 (early_init), OTP-29.1.1.
    let workers = schdlrs as usize;
    let aux_threads = 1 + arinsal_alloc::typed::dirty_alloc_instances();
    arinsal_thr_progress::erts_thr_progress_init(
        workers,
        workers + aux_threads + 1 + crate::drv::check_io::erts_no_poll_threads(),
        async_max_threads as usize + dirty_cpu_scheds as usize + dirty_io_scheds as usize,
    );
    arinsal_drv::thr_queue::erts_thr_q_init(workers);
    crate::boot::early_init_thread_topology(
        schdlrs as usize,
        pre,
        max_reader_groups.max(0) as usize,
        max_decentralized_counter_groups.max(0) as usize,
        skip_read_topology,
    );
    arinsal_drv::erts_errno_late_init();
    arinsal_erts_process::msacc::erts_msacc_early_init();
    #[cfg(debug_assertions)]
    crate::erl_lock_check::erts_lc_late_init();
    // erl_sys_args: init_smp_sig_notify, init_smp_sig_suspend, then erts_sys_env_init; after
    // erts_thr_late_init (the dispatcher is an ethread thread, sysenv_rwmtx an ethread rwmutex).
    crate::sys_signals::init_smp_sig_notify()?;
    crate::sys_signals::erl_sys_init_smp_sig_suspend();
    crate::erl_osenv::erts_sys_env_init(initial_env);
    // erl_sys_init: the boot tty mode, which the break handler restores while its menu runs,
    // and the reserved crash dump fd.
    crate::natives::tty::erl_sys_init_tty_mode();
    crate::sys_signals::erl_sys_init_crashdump_companion_cube();
    crate::db::ERTS_ETS_REALLOC_ALWAYS_MOVES.store(false, Ordering::Relaxed);
    crate::db::ERTS_ETS_ALWAYS_COMPRESS.store(false, Ordering::Relaxed);
    // erts_dist_buf_busy_limit = ERTS_DE_BUSY_LIMIT.
    crate::dist::ERTS_DIST_BUF_BUSY_LIMIT.store(1024 * 1024, Ordering::Relaxed);
    Ok(ncpu)
}
