//! `erts_internal:processes_next/1`: a scan of the process table in bounded steps.
//! Port of erts/emulator/beam/bif.c (`erts_internal_processes_next_1`) and erl_ptab.c (`erts_ptab_processes_next`),
//! OTP-29.1.1.

use super::badarg;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder};

fn make_list(p: &mut crate::CP<'_>, values: impl IntoIterator<Item = Term>) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).list_from_iter(values)
}

fn make_tuple(p: &mut crate::CP<'_>, values: &[Term]) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).tuple(values)
}

/// `erts_internal:processes_next/1`.
// Port of erts/emulator/beam/bif.c:4107 (erts_internal_processes_next_1) and erl_ptab.c:1473
// (erts_ptab_processes_next), OTP-29.1.1. The cursor is the next process-table index, so
// exiting processes do not invalidate a scan that is already in progress.
pub(crate) extern "C" fn processes_next_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [cursor] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    processes_next(p, cursor)
}

fn processes_next(p: &mut crate::CP<'_>, cursor: Term) -> Term {
    let Some(index) = cursor
        .as_small()
        .and_then(|index| u32::try_from(index).ok())
    else {
        return badarg(p);
    };
    let reds_left = u32::try_from(p.heap().abi.fcalls.max(1)).unwrap_or(1);
    let max_pids = reds_left;
    let limit = index
        .saturating_add(max_pids.saturating_mul(25))
        .min(arinsal_term::ptab::ERTS_PROC.r_o().max());
    if index == limit && index != 0 {
        return Term::atom(arinsal_term::atoms::NONE);
    }
    if index > limit {
        return badarg(p);
    }
    let scheduler = crate::erl_process::erts_scheduler();
    let (pids, scan_end) = scheduler.pids_in_table_range(index, limit, max_pids as usize);
    let pid_terms = pids
        .iter()
        .map(|pid| pid.to_term().expect("a table pid is local"))
        .collect::<Vec<_>>();
    let scanned = ((scan_end.saturating_sub(index) / 25) + 1).min(reds_left);
    // BUMP_REDS on FCALLS; the slice folds it (`fold_fcalls`).
    crate::natives::bif::bump_reds(p, i32::try_from(scanned).unwrap_or(i32::MAX));
    let next = Term::small(i64::from(scan_end)).expect("a small integer");
    let batch = make_list(p, pid_terms);
    make_tuple(p, &[next, batch])
}
