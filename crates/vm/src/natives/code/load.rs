//! Loading: `erts_internal:prepare_loading/2`, `erlang:finish_loading/1`,
//! `erlang:has_prepared_code_on_load/1` and `erlang:finish_after_on_load/2`.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (has_prepared_code_on_load_1,
//! erts_internal_prepare_loading_2, finish_loading_1, exception_list, finish_after_on_load_2),
//! OTP-29.1.1.

use super::staging::staging_epilogue;
use super::{did_trap, make_list, make_tuple};
use crate::code_ix::erts_active_code_ix;
use crate::code_ix::{release_code_load_permission, try_seize_code_load_permission};
use crate::load::LoaderState;
use crate::module::{Module, erts_get_module, erts_put_module};
use crate::natives::bif::{erts_bif_prep_error, erts_bif_yield_ret};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::exc::{EXC_BADARG, EXC_SYSTEM_LIMIT};
use arinsal_term::{Atom, ErtsCodePtr, Term, TermBuilder, atoms};
use std::sync::atomic::Ordering;

/// `erlang:has_prepared_code_on_load/1`.
// Port of erts/emulator/beam/beam_bif_load.c (has_prepared_code_on_load_1), OTP-29.1.1.
pub(crate) extern "C" fn has_prepared_code_on_load_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [prepared] = crate::bif_table::bif_args::<1>(reg);
    has_prepared_code_on_load(prepared).unwrap_or_else(|| crate::natives::bif::bif_badarg(c_p))
}

/// `erts_internal:prepare_loading/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_prepare_loading_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_prepare_loading_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    prepare(p, &args)
}

/// `erlang:finish_loading/1`.
// Port of erts/emulator/beam/beam_bif_load.c (finish_loading_1), OTP-29.1.1.
pub(crate) extern "C" fn finish_loading_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    finish(p, &args)
}

/// `erlang:finish_after_on_load/2`.
// Port of erts/emulator/beam/beam_bif_load.c (finish_after_on_load_2), OTP-29.1.1.
pub(crate) extern "C" fn finish_after_on_load_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    finish_after_on_load_2_body(p, &args)
}

pub(super) fn has_prepared_code_on_load(term: Term) -> Option<Term> {
    let has_on_load = term.with_magic_payload::<LoaderState, _>(LoaderState::has_on_load)?;
    Some(Term::atom(if has_on_load {
        atoms::TRUE
    } else {
        atoms::FALSE
    }))
}

fn list(term: Term) -> Option<Vec<Term>> {
    let mut result = Vec::new();
    // SAFETY: Arguments remain rooted in the calling process heap throughout dispatch.
    let mut iter = unsafe { arinsal_term::ListIter::new(term) };
    result.extend(&mut iter);
    (iter.tail() == Term::NIL).then_some(result)
}

// Port of erts/emulator/beam/beam_bif_load.c:232-264 (erts_internal_prepare_loading_2),
// OTP-29.1.1.
pub(super) fn prepare(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let Some(module) = args.first().and_then(|arg| arg.as_atom()) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(&binary) = args.get(1) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let group_leader = p.process().heap.abi.group_leader;
    let Some(prepared) = arinsal_term::erl_bits::with_aligned_bytes(binary, |bytes| {
        let magic = crate::load::erts_alloc_loader_state();
        let stp = magic
            .downcast_ref::<LoaderState>()
            .expect("allocated loader state");
        crate::load::erts_prepare_loading(stp, group_leader, module, bytes).map(|()| magic)
    }) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let magic = match prepared {
        Ok(magic) => magic,
        Err(error) => return make_tuple(p, &[Term::atom(atoms::ERROR), error.reason()]),
    };
    // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_prepare_loading_2),
    // OTP-29.1.1: `HAlloc(BIF_P, ERTS_MAGIC_REF_THING_SIZE)` takes a heap fragment when the
    // young heap is full, so no collection happens here. The magic binary charges
    // `orig_size` of `erts_alloc_loader_state` (beam_load.c) to the virtual binary heap.
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).magic_ref(magic)
}

// Port of erts/emulator/beam/beam_bif_load.c:340-372 (finish_loading_1), OTP-29.1.1.
fn finish(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    if !try_seize_code_load_permission(p.proc_ptr()) {
        return erts_bif_yield_ret(p, crate::bif_table::BIF_ERLANG_FINISH_LOADING_1, args);
    }
    let result = finish_stage(p, args);
    // A load waiting for its code barrier keeps the permission; commit_code_ix releases it.
    if !did_trap(p.process(), result) {
        release_code_load_permission();
    }
    result
}

// Port of erts/emulator/beam/beam_bif_load.c:340-507 (finish_loading_1), OTP-29.1.1.
fn finish_stage(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let Some(codes) = args.first().and_then(|term| list(*term)) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let mut modules = Vec::with_capacity(codes.len());
    for code in codes {
        // `erts_module_for_prepared_code` reads the header while the BIF arguments own it.
        let Some((module, on_load)) = code
            .with_magic_payload::<LoaderState, _>(|prepared| {
                Some((prepared.module_for_prepared_code()?, prepared.has_on_load()))
            })
            .flatten()
        else {
            return erts_bif_prep_error(p, EXC_BADARG);
        };
        modules.push((code, module, on_load));
    }
    if modules.len() > 1 && modules.iter().any(|&(_, _, on_load)| on_load) {
        return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
    }

    let staging = crate::code_ix::erts_start_staging_code_ix(modules.len());
    let conflicts = {
        let ix = staging.ix();
        for &(_, module, _) in &modules {
            erts_put_module(module).seen.store(0, Ordering::Relaxed);
        }
        let mut duplicates = Vec::new();
        for &(_, module, _) in &modules {
            let entry = erts_get_module(&module, ix).unwrap();
            if entry.seen.swap(1, Ordering::Relaxed) != 0 {
                duplicates.push(module);
            }
        }
        if !duplicates.is_empty() {
            Some(("duplicated", duplicates))
        } else {
            let not_purged = modules
                .iter()
                .filter_map(|&(_, module, _)| {
                    let entry = erts_get_module(&module, ix).unwrap();
                    (entry.curr().is_some() && entry.old().is_some()).then_some(module)
                })
                .collect::<Vec<_>>();
            (!not_purged.is_empty()).then_some(("not_purged", not_purged))
        }
    };
    if let Some((reason, conflicts)) = conflicts {
        let result = load_exception_list(p, crate::atom_cache::put(reason), conflicts);
        return staging_epilogue(p, staging, false, false, std::iter::empty(), result);
    }

    let ix = staging.ix();
    let blocking = crate::natives::erl_bif_trace::erts_is_on_load_trace_enabled()
        || modules.iter().any(|&(_, module, _)| {
            erts_get_module(&module, ix).is_some_and(Module::has_breakpoints)
        });
    let finalize = |p: &mut crate::CP<'_>| {
        if blocking {
            for &(_, module, _) in &modules {
                let entry = erts_get_module(&module, ix).expect("prepared module entry");
                if entry.has_breakpoints() {
                    crate::trace_bp::module_code_changed(entry);
                }
            }
        }
        let mut on_load_modules = Vec::new();
        for &(code, module, on_load) in &modules {
            // The load permission spans validation and transfer. Retain the magic binary
            // until `erts_finish_loading` has released the preparer's scratch state.
            let magic = code
                .magic_owner()
                .expect("validated prepared-code reference");
            let prepared = magic
                .downcast_ref::<LoaderState>()
                .expect("validated loader state");
            crate::load::erts_finish_loading(&staging, prepared);
            if on_load {
                on_load_modules.push(module);
            }
        }
        let res = if on_load_modules.is_empty() {
            Term::atom(atoms::OK)
        } else {
            load_exception_list(p, Term::atom(atoms::ON_LOAD), on_load_modules)
        };
        staging_epilogue(
            p,
            staging,
            true,
            blocking,
            modules
                .iter()
                .filter_map(|&(_, module, on_load)| (!on_load).then_some(module)),
            res,
        )
    };
    if blocking {
        let mut result = Term::NIL;
        crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| result = finalize(p));
        return result;
    }
    finalize(p)
}

// Port of erts/emulator/beam/beam_bif_load.c:326-338 (exception_list), OTP-29.1.1.
fn load_exception_list(p: &mut crate::CP<'_>, reason: Term, modules: Vec<Atom>) -> Term {
    let names = make_list(p, modules.into_iter().rev().map(Term::atom));
    make_tuple(p, &[reason, names])
}

// Port of erts/emulator/beam/beam_bif_load.c:837-938 (erts_internal_finish_after_on_load_2),
// OTP-29.1.1.
fn finish_after_on_load(p: &mut crate::CP<'_>, module: Atom, keep: bool) -> Term {
    if erts_get_module(&module, erts_active_code_ix())
        .and_then(Module::on_load)
        .is_none()
    {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    let result = Term::atom(atoms::TRUE);
    if !keep {
        crate::export::finish_after_on_load(module, false, erts_active_code_ix());
        return result;
    }

    let staging = crate::code_ix::erts_start_staging_code_ix(0);
    let ix = staging.ix();
    let blocking = crate::natives::erl_bif_trace::erts_is_on_load_trace_enabled();
    let scheduler = crate::erl_process::erts_scheduler();
    let finalize = || {
        let entry = erts_get_module(&module, ix).expect("module with pending on_load code");
        entry.finish_on_load();
        crate::export::finish_after_on_load(module, true, ix);
        let curr = entry.curr().expect("current code after finish_on_load");
        curr.erts_unseal_module();
        curr.clear_on_load();
        curr.erts_seal_module();
        staging_epilogue(p, staging, true, blocking, std::iter::once(module), result)
    };
    if blocking {
        let mut result = Term::NIL;
        scheduler.with_thread_progress_blocked(|| result = finalize());
        result
    } else {
        finalize()
    }
}

fn finish_after_on_load_2_body(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let (Some(module), Some(keep)) = (args[0].as_atom(), args[1].as_atom()) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if keep != atoms::TRUE && keep != atoms::FALSE {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    // Port of erts/emulator/beam/beam_bif_load.c:828-831, OTP-29.1.1.
    if !try_seize_code_load_permission(p.proc_ptr()) {
        return erts_bif_yield_ret(p, crate::bif_table::BIF_ERLANG_FINISH_AFTER_ON_LOAD_2, args);
    }
    let result = finish_after_on_load(p, module, keep == atoms::TRUE);
    if !did_trap(p.process(), result) {
        release_code_load_permission();
    }
    result
}
