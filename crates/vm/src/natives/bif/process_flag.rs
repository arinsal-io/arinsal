//! `process_flag/2` and `erts_internal:process_flag/3`.
//!
//! Port of erts/emulator/beam/bif.c (process_flag_2, process_flag_aux,
//! erts_internal_process_flag_3), OTP-29.1.1.

use super::bif_h::bump_reds;
use super::bif_h::erts_bif_prep_error;
use super::bif_h::erts_bif_prep_trap_ret;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `process_flag/2`.
// Port of erts/emulator/beam/bif.c (process_flag_2), OTP-29.1.1.
pub(crate) extern "C" fn process_flag_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [flag, value] = crate::bif_table::bif_args::<2>(reg);
    process_flag(p, flag, value)
}

/// The arms of `process_flag_2`, then `process_flag_aux` (`save_calls`). The scheduling arms
/// change the process struct the scheduler reads (its user priority, run queue binding and
/// signal buffers) through the process itself, as erts changes them on `BIF_P`.
// Port of erts/emulator/beam/bif.c (process_flag_2, process_flag_aux), OTP-29.1.1.
fn process_flag(p: &mut crate::CP<'_>, flag: Term, value: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:2028-2237 (process_flag_2): compare BIF_ARG_1 to
    // each `am_*` in order. `trap_exit` is `BIF_P->flags & F_TRAP_EXIT`, not a string table.
    if flag == Term::atom(atoms::ASYNC_DIST) {
        let old = p.heap().has_flag(arinsal_term::pflags::F_ASYNC_DIST);
        if value == Term::atom(atoms::FALSE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_ASYNC_DIST, false);
        } else if value == Term::atom(atoms::TRUE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_ASYNC_DIST, true);
        } else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return Term::atom(if old { atoms::TRUE } else { atoms::FALSE });
    }
    if flag == Term::atom(atoms::ERROR_HANDLER) {
        if value.as_atom().is_none() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        let old = crate::proc_create::raw::erts_psd_set_term(
            p.psd_mut(),
            crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
            Some(value),
        );
        return old.unwrap_or(Term::atom(atoms::ERROR_HANDLER));
    }
    if flag == Term::atom(atoms::PRIORITY) {
        use crate::Priority;
        let priority = match value.as_atom() {
            Some(atoms::MAX) => Priority::Max,
            Some(atoms::HIGH) => Priority::High,
            Some(atoms::NORMAL) => Priority::Normal,
            Some(atoms::LOW) => Priority::Low,
            _ => {
                return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
            }
        };
        let old = p.process().set_user_priority(
            priority,
            crate::signals::delayed_gc_qmask(p.process().psd()),
        );
        return crate::natives::proc::priority_term(old);
    }
    if flag == Term::atom(atoms::TRAP_EXIT) {
        let old = p.process().trap_exit();
        if value == Term::atom(atoms::TRUE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_TRAP_EXIT, true);
        } else if value == Term::atom(atoms::FALSE) {
            p.heap_mut()
                .set_flag(arinsal_term::pflags::F_TRAP_EXIT, false);
        } else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return Term::atom(if old { atoms::TRUE } else { atoms::FALSE });
    }
    if flag == Term::atom(atoms::SCHEDULER) {
        let Some(sched) = value.as_small().filter(|&sched| sched >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let sched = sched as usize;
        let binding = crate::erts_proc_sched_data_ref(p.process(), |esdp| {
            if sched > esdp.scheduler_count() {
                return None;
            }
            Some(p.process().bind_scheduler(esdp, sched))
        })
        .expect("process_flag runs on its scheduler");
        let Some((old, moves)) = binding else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let old_value = Term::make_small(old as i64);
        if moves {
            // ERTS_BIF_YIELD_RETURN_X(BIF_P, old_value, am_scheduler).
            crate::bif_traps::vbump_all_reds(p);
            return erts_bif_prep_trap_ret(
                p,
                crate::natives::bif::bif_return_trap_export(),
                &[old_value, flag],
            );
        }
        return old_value;
    }
    if flag == Term::atom(atoms::FULLSWEEP_AFTER) {
        let Some(new) = value.as_small().filter(|&n| n >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let old = std::mem::replace(&mut p.heap_mut().abi.max_gen_gcs, new as u16);
        return Term::make_small(i64::from(old));
    }
    if flag == Term::atom(atoms::MIN_HEAP_SIZE) {
        let Some(new) = value.as_small().filter(|&n| n >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let new = crate::erl_gc::process_heap_minimum(
            new,
            crate::erl_init::H_MIN_SIZE.load(std::sync::atomic::Ordering::Relaxed),
        );
        let old = std::mem::replace(&mut p.heap_mut().abi.min_heap_size, new);
        return Term::make_small(old as i64);
    }
    if flag == Term::atom(atoms::MIN_BIN_VHEAP_SIZE) {
        let Some(new) = value.as_small().filter(|&n| n >= 0) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let new = crate::erl_gc::process_heap_minimum(
            new,
            crate::erl_init::BIN_VH_MIN_SIZE.load(std::sync::atomic::Ordering::Relaxed),
        );
        let old = std::mem::replace(&mut p.heap_mut().abi.min_vheap_size, new as u64);
        return Term::make_small(old as i64);
    }
    if flag == Term::atom(atoms::MAX_HEAP_SIZE) {
        return crate::natives::proc::max_heap_flag(p, value);
    }
    if flag == Term::atom(atoms::MESSAGE_QUEUE_DATA) {
        let old = p.erts_change_message_queue_management(value);
        if old.is_non_value() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return old;
    }
    if flag == Term::atom(atoms::SENSITIVE) {
        // Port of erts/emulator/beam/bif.c:2173-2197 (am_sensitive): F_SENSITIVE in
        // ERTS_P_ALL_TRACE_FLAGS(BIF_P), written with BIF_P's locks held.
        let on = if value == Term::atom(atoms::TRUE) {
            true
        } else if value == Term::atom(atoms::FALSE) {
            false
        } else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let old = p
            .process()
            .erts_set_sensitive(on, crate::trace::F_SENSITIVE);
        let old = Term::atom(if old { atoms::TRUE } else { atoms::FALSE });
        // BIF_RET2(old_value, CONTEXT_REDS): rescheduled at once so the setting takes
        // effect.
        bump_reds(p, CONTEXT_REDS);
        return old;
    }
    if flag == Term::atom(atoms::MONITOR_NODES) {
        return crate::node_tables::erts_monitor_nodes(p, value, Term::NIL);
    }
    if let Ok((name, options)) =
        arinsal_term::raw::Tuple2::try_from(flag).map(arinsal_term::raw::Tuple2::pair)
        && name == Term::atom(atoms::MONITOR_NODES)
    {
        return crate::node_tables::erts_monitor_nodes(p, value, options);
    }
    let old = crate::natives::proc::process_flag_aux(p.as_ptr(), None, flag, value);
    if old == Term::atom(atoms::BADARG) {
        return erts_bif_prep_error(
            p,
            arinsal_term::exc::EXC_BADARG | arinsal_term::exc::EXF_HAS_EXT_INFO,
        );
    }
    old
}

/// `CONTEXT_REDS`.
const CONTEXT_REDS: i32 = 4000;

/// `erts_internal:process_flag/3`.
// Port of erts/emulator/beam/bif.c (erts_internal_process_flag_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_process_flag_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [target, name, value] = crate::bif_table::bif_args::<3>(reg);
    crate::natives::proc::process_flag_3(c_p.cast(), target, name, value)
}
