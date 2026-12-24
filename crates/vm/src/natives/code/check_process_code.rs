//! Checking processes for references to old code: `erts_internal:check_process_code/1` and
//! `erts_internal:check_dirty_process_code/2`.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (erts_check_process_code,
//! erts_internal_check_process_code_1, erts_internal_check_dirty_process_code_2), OTP-29.1.1.

use super::module_name;
use crate::code_ix::erts_active_code_ix;
use crate::module::{erts_get_module, erts_rlock_old_code};
use crate::natives::bif::erts_bif_prep_error;
use crate::{Pid, Process, psflg};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::exc::{EXC_BADARG, EXC_NOTSUP};
use arinsal_term::{ErtsCodePtr, Term, atoms};

/// `erts_internal:check_process_code/1`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_check_process_code_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_check_process_code_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(name) = module_name(module) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let (heap, _, psd) = p.rootset_mut();
    let (references, reds) = check_process_code(heap, psd, &name);
    crate::natives::bif::bump_reds(p, reds);
    Term::atom(if references {
        atoms::TRUE
    } else {
        atoms::FALSE
    })
}

/// `erts_internal:check_dirty_process_code/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_check_dirty_process_code_2),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_check_dirty_process_code_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    check_dirty_process_code_2_body(p, &args)
}

/// Port of erts/emulator/beam/beam_bif_load.c:593-613 (`erts_check_process_code`):
/// `Module.old` of `erts_get_module(module, erts_active_code_ix())` at check time.
pub(crate) fn check_process_code(
    heap: &mut arinsal_term::ProcessHeap,
    psd: &std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD>,
    name: &(impl crate::module::ModuleKey + ?Sized),
) -> (bool, i32) {
    let code_ix = erts_active_code_ix();
    let Some(module) = erts_get_module(name, code_ix) else {
        return (false, 1);
    };
    let _old_code = erts_rlock_old_code(code_ix);
    let Some(old) = module.old() else {
        return (false, 1);
    };
    let native = old;
    let in_native = |address| native.contains_code(address);
    // Beyond erts: discard map caller metadata before the old image can be freed and its
    // addresses reused. The metadata describes code but does not keep it alive.
    for site in &mut heap.abi.map_callers {
        if in_native(site.ra) {
            site.ra = 0;
        }
    }
    if heap.abi.uniq_map & 3 == 0 && in_native(heap.abi.uniq_map as usize) {
        heap.abi.uniq_map = 0;
    }
    // Port of erts/emulator/beam/beam_bif_load.c:1160-1166, OTP-29.1.1:
    // the current instruction pointer is checked after the two fixed reductions.
    if !heap.abi.i.is_null() && in_native(crate::beam_ranges::erts_tier2_code_pc(heap.abi.i.addr()))
    {
        return (true, 2);
    }
    // Port of erts/emulator/beam/beam_bif_load.c (check_process_code:
    // erts_check_nfunc_in_area), OTP-29.1.1.
    if crate::erl_nfunc_sched::erts_check_nfunc_in_area(psd, in_native) {
        return (true, 2);
    }
    let stack_words = heap.stack_words();
    let references = Process::check_code_roots(heap, in_native);
    let stack_reds = (stack_words / 32).min((i32::MAX - 3) as usize) as i32;
    (references, 3 + stack_reds)
}

fn check_dirty_process_code_2_body(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    // Port of erts/emulator/beam/beam_bif_load.c:634
    // (erts_internal_check_dirty_process_code_2), OTP-29.1.1.
    // notsup is raised before argument checks when the caller is not a
    // dirty-process signal handler.
    let caller = p.process().self_pid().expect("a running signal handler");
    if crate::erts_proc_sched_data_ref(p.process(), |esdp| esdp.is_dirty_signal_handler())
        != Some(true)
    {
        return erts_bif_prep_error(p, EXC_NOTSUP);
    }
    let Some(pid) = Pid::from_term(args[0]) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(module) = args[1].as_atom() else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if pid == caller {
        return Term::atom(arinsal_term::atoms::NORMAL);
    }
    let result = crate::erts_proc_lookup_raw(pid, |target| {
        if !target.in_dirty_state() {
            return (Term::atom(atoms::NORMAL), 0);
        }
        target
            .try_lock_main(|target, state| {
                let (references, reds) = if state.intersects(psflg::EXITING) {
                    (false, 0)
                } else {
                    crate::proc_create::raw::check_process_code(target.as_ptr(), module)
                };
                (
                    Term::atom(if references {
                        atoms::TRUE
                    } else {
                        atoms::FALSE
                    }),
                    reds,
                )
            })
            .unwrap_or_else(|| (crate::atom_cache::put("busy"), 0))
    })
    .unwrap_or((Term::atom(atoms::FALSE), 0));
    crate::natives::bif::bump_reds(p, result.1);
    result.0
}
