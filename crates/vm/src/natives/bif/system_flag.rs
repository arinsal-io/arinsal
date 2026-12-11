//! `erlang:system_flag/2` and `erts_internal:scheduler_wall_time/1` of bif.c.
//!
//! Port of erts/emulator/beam/bif.c (system_flag_2, erts_internal_scheduler_wall_time_1, the
//! `msacc` and `sched_wall_time` statics), OTP-29.1.1. The scheduler-data items reach `esdp`
//! through `erts_proc_sched_data(c_p)`.

use crate::erl_init::{BIN_VH_MIN_SIZE, ERTS_MAX_GEN_GCS, H_MAX_FLAGS, H_MAX_SIZE, H_MIN_SIZE};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{ErtsCodePtr, Term, atoms, erts_is_atom_utf8_bytes};
use std::sync::atomic::{AtomicI32, Ordering};

use super::trap::{
    await_microstate_modifications_export, await_sched_wall_time_modifications_export,
    bif_return_trap_export, set_cpu_topology_trap, system_flag_scheduler_wall_time_export,
};
use super::{erts_bif_prep_error, erts_bif_prep_trap_ret, erts_bif_yield_ret};

/// `static erts_atomic32_t msacc` in bif.c: the BIF-visible previous enable/disable.
// Port of erts/emulator/beam/bif.c:77, OTP-29.1.1.
static MSACC: AtomicI32 = AtomicI32::new(0);

/// `static erts_atomic32_t sched_wall_time` in bif.c: the previous value
/// `erts_internal:scheduler_wall_time/1` returns.
// Port of erts/emulator/beam/bif.c:78, OTP-29.1.1.
static SCHED_WALL_TIME: AtomicI32 = AtomicI32::new(0);

/// `erlang:system_flag/2`; the scheduler-data items reach `esdp` through
/// `erts_proc_sched_data(c_p)`.
// Port of erts/emulator/beam/bif.c:4972 (system_flag_2), OTP-29.1.1.
pub(crate) extern "C" fn system_flag_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let args = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| system_flag(p, esdp, &args))
            .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)")
            .word(),
    )
}

/// `erts_internal:scheduler_wall_time/1`: any term other than `true` disables accounting;
/// the previous value of the bif.c `sched_wall_time` flag is returned through the trap.
// Port of erts/emulator/beam/bif.c:5306 (erts_internal_scheduler_wall_time_1), OTP-29.1.1.
pub(crate) extern "C" fn scheduler_wall_time_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [enable] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    let new = enable == Term::atom(atoms::TRUE);
    let old = SCHED_WALL_TIME.swap(i32::from(new), Ordering::Relaxed);
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| {
            let reference = crate::erts_sched_wall_time_request(p, esdp, true, new, false, false);
            debug_assert!(!reference.is_non_value());
            erts_bif_prep_trap_ret(
                p,
                await_sched_wall_time_modifications_export(),
                &[
                    reference,
                    Term::atom(if old != 0 { atoms::TRUE } else { atoms::FALSE }),
                ],
            )
        })
        .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)")
        .word(),
    )
}

fn system_flag(p: &mut crate::CP<'_>, esdp: &crate::ErtsSchedulerData, args: &[Term]) -> Term {
    // Port of erts/emulator/beam/bif.c:4972-5303 (system_flag_2), OTP-29.1.1: the same
    // `BIF_ARG_1 == am_*` / `ERTS_IS_ATOM_STR` chain in the same order. A known flag with a
    // bad value goes to `error` (`BADARG`); an unknown flag raises `badopt`.
    let [arg1, arg2] = [args[0], args[1]];
    let am = Term::atom;
    if arg1 == am(atoms::MULTI_SCHEDULING) {
        if arg2 == am(atoms::BLOCK)
            || arg2 == am(atoms::UNBLOCK)
            || arg2 == am(atoms::BLOCK_NORMAL)
            || arg2 == am(atoms::UNBLOCK_NORMAL)
        {
            let block = arg2 == am(atoms::BLOCK) || arg2 == am(atoms::BLOCK_NORMAL);
            let normal = arg2 == am(atoms::BLOCK_NORMAL) || arg2 == am(atoms::UNBLOCK_NORMAL);
            return multi_scheduling(p, esdp, arg2, block, normal);
        }
    } else if arg1 == am(atoms::SCHEDULERS_ONLINE) {
        return schedulers_online(p, esdp, arg1, arg2, false);
    } else if arg1 == am(atoms::FULLSWEEP_AFTER) {
        return fullsweep_after(p, arg2);
    } else if arg1 == am(atoms::MIN_HEAP_SIZE) {
        return heap_minimum(p, esdp, arg2, &H_MIN_SIZE);
    } else if arg1 == am(atoms::MIN_BIN_VHEAP_SIZE) {
        return heap_minimum(p, esdp, arg2, &BIN_VH_MIN_SIZE);
    } else if arg1 == am(atoms::MAX_HEAP_SIZE) {
        return max_heap_flag(p, esdp, arg2);
    } else if arg1 == am(atoms::DEBUG_FLAGS) {
        return am(atoms::TRUE);
    } else if arg1 == am(atoms::BACKTRACE_DEPTH) {
        return backtrace_depth(p, arg2);
    } else if arg1 == am(atoms::TRACE_CONTROL_WORD) {
        return crate::natives::erl_db_util::db_set_trace_control_word(arg2)
            .unwrap_or_else(|| erts_bif_prep_error(p, EXC_BADARG));
    } else if arg1 == am(atoms::SEQUENTIAL_TRACER) {
        return crate::seq_trace::set_system_tracer(p, arg2);
    } else if arg1 == am(atoms::RESET_SEQ_TRACE) {
        crate::seq_trace::clear_all(esdp);
        return am(atoms::TRUE);
    } else if arg1 == am(atoms::SCHEDULER_WALL_TIME) {
        // Port of erts/emulator/beam/bif.c:5174-5176 (system_flag_2), OTP-29.1.1.
        // The export owns the per-process reference count and calls the erts_internal
        // scheduler-wall-time BIF only when the node-wide reference count changes.
        if arg2 == am(atoms::TRUE) || arg2 == am(atoms::FALSE) {
            return erts_bif_prep_trap_ret(p, system_flag_scheduler_wall_time_export(), &[arg2]);
        }
    } else if arg1 == am(atoms::DIRTY_CPU_SCHEDULERS_ONLINE) {
        return schedulers_online(p, esdp, arg1, arg2, true);
    } else if arg1 == am(atoms::TIME_OFFSET) && erts_is_atom_utf8_bytes(b"finalize", arg2) {
        // Port of erts/emulator/beam/bif.c (system_flag_2, am_time_offset) and
        // erl_time_sup.c (erts_finalize_time_offset), OTP-29.1.1.
        return crate::atom_cache::put(
            crate::natives::erl_time_sup::erts_finalize_time_offset().as_atom_str(),
        );
    } else if arg1 == am(atoms::MICROSTATE_ACCOUNTING) {
        if let Some(res) = set_microstate(p, esdp, arg2) {
            return res;
        }
    } else if arg1 == am(atoms::OUTSTANDING_SYSTEM_REQUESTS_LIMIT) {
        return outstanding_limit(p, arg2);
    } else if erts_is_atom_utf8_bytes(b"scheduling_statistics", arg1) {
        return scheduling_statistics(p, esdp, arg2);
    } else if erts_is_atom_utf8_bytes(b"internal_cpu_topology", arg1) {
        // Port of erts/emulator/beam/bif.c:5272-5275 (system_flag_2), OTP-29.1.1.
        let res = crate::natives::erl_cpu_topology::erts_set_cpu_topology(p, arg2);
        if !res.is_non_value() {
            return res;
        }
    } else if erts_is_atom_utf8_bytes(b"cpu_topology", arg1) {
        // Port of erts/emulator/beam/bif.c:5276-5283 (system_flag_2), OTP-29.1.1:
        // `BIF_TRAP1(set_cpu_topology_trap, BIF_P, BIF_ARG_2)`.
        warn_deprecated_cpu_topology(p);
        return erts_bif_prep_trap_ret(p, set_cpu_topology_trap(), &[arg2]);
    } else if erts_is_atom_utf8_bytes(b"scheduler_bind_type", arg1) {
        // Port of erts/emulator/beam/bif.c:5284 and
        // erts/emulator/beam/erl_cpu_topology.c:714, OTP-29.1.1.
        warn_deprecated_scheduler_bind(p);
        return crate::natives::erl_cpu_topology::bind_schedulers(p, arg2);
    } else if erts_is_atom_utf8_bytes(b"erts_alloc", arg1) {
        return crate::natives::erl_alloc::erts_alloc_set_dyn_param(p, arg2);
    } else if erts_is_atom_utf8_bytes(b"system_logger", arg1) {
        // `erts_set_system_logger` answers THE_NON_VALUE for an invalid logger.
        let res = crate::erl_trace::erts_set_system_logger(arg2);
        if !res.is_non_value() {
            return res;
        }
    } else {
        return crate::natives::bif::badarg_ext(p, am(atoms::BADOPT));
    }
    // error:
    erts_bif_prep_error(p, EXC_BADARG)
}

// Port of erts/emulator/beam/bif.c (system_flag_2: `erts_send_warning_to_logger_str` with
// the caller's group leader), OTP-29.1.1.
fn send_deprecation_warning(p: &mut crate::CP<'_>, text: &str) {
    let group_leader = p.heap().abi.group_leader;
    crate::utils::send_warning_to_logger_str(group_leader, text);
}

fn warn_deprecated_scheduler_bind(p: &mut crate::CP<'_>) {
    send_deprecation_warning(
        p,
        "A call to erlang:system_flag(scheduler_bind_type, _) was\nmade. The scheduler_bind_type argument is deprecated and\nscheduled for removal in Erlang/OTP 18. For more\ninformation see the erlang:system_flag/2 documentation.\n",
    );
}

fn warn_deprecated_cpu_topology(p: &mut crate::CP<'_>) {
    send_deprecation_warning(
        p,
        "A call to erlang:system_flag(cpu_topology, _) was made.\nThe cpu_topology argument is deprecated and scheduled\nfor removal in Erlang/OTP 18. For more information\nsee the erlang:system_flag/2 documentation.\n",
    );
}

fn multi_scheduling(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    value: Term,
    block: bool,
    normal: bool,
) -> Term {
    // Port of erts/emulator/beam/bif.c:4976-5010 (system_flag_2) and
    // erl_process.c:8484-8665 (erts_block_multi_scheduling), OTP-29.1.1.
    use crate::SchedulerSuspendResult as R;
    let yield_return_x = |p: &mut crate::CP<'_>, res: arinsal_term::Atom| {
        // ERTS_BIF_YIELD_RETURN_X(BIF_P, res, am_multi_scheduling).
        crate::bif_traps::vbump_all_reds(p);
        erts_bif_prep_trap_ret(
            p,
            bif_return_trap_export(),
            &[Term::atom(res), Term::atom(atoms::MULTI_SCHEDULING)],
        )
    };
    match crate::erts_block_multi_scheduling(p, esdp, block, normal, false) {
        R::DoneMschedBlocked => Term::atom(atoms::BLOCKED),
        R::DoneNmschedBlocked => Term::atom(atoms::BLOCKED_NORMAL),
        R::YieldDoneMschedBlocked => yield_return_x(p, atoms::BLOCKED),
        R::YieldDoneNmschedBlocked => yield_return_x(p, atoms::BLOCKED_NORMAL),
        R::Done => Term::atom(atoms::ENABLED),
        R::YieldRestart => erts_bif_yield_ret(
            p,
            crate::bif_table::BIF_ERLANG_SYSTEM_FLAG_2,
            &[Term::atom(atoms::MULTI_SCHEDULING), value],
        ),
        R::YieldDone => yield_return_x(p, atoms::ENABLED),
        R::Invalid => erts_bif_prep_error(p, EXC_BADARG),
    }
}

// Port of erts/emulator/beam/bif.c:5015,5178 (system_flag_2), OTP-29.1.1.
fn schedulers_online(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    flag: Term,
    value: Term,
    dirty: bool,
) -> Term {
    use crate::SchedulerSuspendResult;

    let Some(requested) = value.as_small() else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let mut previous = 0;
    match crate::erts_set_schedulers_online(p, esdp, requested, &mut previous, dirty) {
        SchedulerSuspendResult::Done => Term::make_small(previous as i64),
        SchedulerSuspendResult::YieldRestart => erts_bif_yield_ret(
            p,
            crate::bif_table::BIF_ERLANG_SYSTEM_FLAG_2,
            &[flag, value],
        ),
        SchedulerSuspendResult::YieldDone => {
            crate::natives::raw::erts_vbump_all_reds(p.as_ptr());
            erts_bif_prep_trap_ret(
                p,
                bif_return_trap_export(),
                &[Term::make_small(previous as i64), flag],
            )
        }
        SchedulerSuspendResult::Invalid => erts_bif_prep_error(p, EXC_BADARG),
        _ => unreachable!("online scheduler changes do not return multi-scheduling state"),
    }
}

fn fullsweep_after(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(requested) = value.as_small().filter(|n| *n >= 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let stored = u16::try_from(requested).unwrap_or(u16::MAX);
    let previous = ERTS_MAX_GEN_GCS.swap(u32::from(stored), Ordering::Relaxed);
    Term::small(i64::from(previous)).unwrap()
}

fn heap_minimum(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    value: Term,
    slot: &AtomicI32,
) -> Term {
    let previous = slot.load(Ordering::Relaxed);
    let Some(requested) = value.as_small().filter(|n| *n >= 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    crate::erts_thr_progress_block_with_main_released(esdp, || {
        let rounded = arinsal_term::erts_next_heap_size(requested as usize, 0) as i32;
        slot.store(rounded, Ordering::Relaxed);
    });
    Term::make_small(i64::from(previous))
}

// Port of erts/emulator/beam/bif.c (system_flag_2, am_backtrace_depth), OTP-29.1.1.
fn backtrace_depth(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(requested) = value.as_small().filter(|n| *n >= 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    // `MAX_BACKTRACE_SIZE` (error.h).
    let requested = requested.min(64) as i32;
    let previous = crate::erl_init::set_erts_backtrace_depth(requested);
    Term::make_small(i64::from(previous))
}

// Port of erts/emulator/beam/bif.c (system_flag_2, am_outstanding_system_requests_limit), OTP-29.1.1.
fn outstanding_limit(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(requested) = value.as_small().filter(|n| *n > 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(previous) =
        crate::natives::code::erts_set_outstanding_system_requests_limit(requested as u64)
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    Term::make_small(previous as i64)
}

// Port of erts/emulator/beam/bif.c:5258-5271 (system_flag_2), OTP-29.1.1.
fn scheduling_statistics(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    value: Term,
) -> Term {
    use crate::sched_stat::ErtsSchedStatModify as What;
    let what = if erts_is_atom_utf8_bytes(b"disable", value) {
        What::Disable
    } else if erts_is_atom_utf8_bytes(b"enable", value) {
        What::Enable
    } else if erts_is_atom_utf8_bytes(b"clear", value) {
        What::Clear
    } else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    crate::sched_stat::erts_sched_stat_modify(esdp, what);
    Term::atom(atoms::TRUE)
}

fn max_heap_flag(p: &mut crate::CP<'_>, esdp: &crate::ErtsSchedulerData, value: Term) -> Term {
    let Ok(parsed) =
        crate::natives::proc::parse_max_heap_from(value, crate::erl_gc::max_heap_size())
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if parsed.size < H_MIN_SIZE.load(Ordering::Relaxed) as u64 && parsed.size != 0 {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    let mut factory = arinsal_term::HeapFactory::proc_init(p.heap_mut());
    let previous = crate::erl_gc::erts_max_heap_size_map(
        &mut factory,
        p.heap_mut(),
        crate::erl_gc::max_heap_size(),
    );
    factory.close(p.heap_mut());
    crate::erts_thr_progress_block_with_main_released(esdp, || {
        H_MAX_SIZE.store(parsed.size, Ordering::Relaxed);
        H_MAX_FLAGS.store(parsed.flags(), Ordering::Relaxed);
    });
    previous
}

// Port of erts/emulator/beam/bif.c:5226-5256 (system_flag_2, am_microstate_accounting) and
// erl_msacc.c:341 (erts_msacc_request), OTP-29.1.1. `None` is the `error` exit.
fn set_microstate(
    p: &mut crate::CP<'_>,
    esdp: &crate::process::ErtsSchedulerData,
    value: Term,
) -> Option<Term> {
    let old_atom = |old: i32| Term::atom(if old != 0 { atoms::TRUE } else { atoms::FALSE });
    if value == Term::atom(atoms::TRUE) || value == Term::atom(atoms::FALSE) {
        let (action, new) = if value == Term::atom(atoms::TRUE) {
            // ERTS_MSACC_ENABLE = 1, ERTS_MSACC_DISABLE = 0 (erl_msacc.h).
            (crate::MsAccAction::Enable, 1)
        } else {
            (crate::MsAccAction::Disable, 0)
        };
        let old = MSACC.swap(new, Ordering::Relaxed);
        let Some((reference, threads)) = crate::erts_msacc_request(p, esdp, action) else {
            return Some(old_atom(old));
        };
        Some(erts_bif_prep_trap_ret(
            p,
            await_microstate_modifications_export(),
            &[reference, old_atom(old), msacc_threads(threads)],
        ))
    } else if value == Term::atom(atoms::RESET) {
        let request = crate::erts_msacc_request(p, esdp, crate::MsAccAction::Reset);
        let old = MSACC.load(Ordering::Relaxed);
        let (reference, threads) = request.expect("ERTS_MSACC_RESET always sends a request");
        Some(erts_bif_prep_trap_ret(
            p,
            await_microstate_modifications_export(),
            &[reference, old_atom(old), msacc_threads(threads)],
        ))
    } else {
        None
    }
}

fn msacc_threads(threads: usize) -> Term {
    Term::make_small(i64::try_from(threads).unwrap_or(i64::MAX))
}
