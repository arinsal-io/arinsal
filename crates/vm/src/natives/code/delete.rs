//! `erlang:delete_module/1`: the current code of a module becomes old code.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (delete_module_1), OTP-29.1.1.

use super::staging::staging_epilogue;
use super::{did_trap, module_name};
use crate::code_ix::{release_code_load_permission, try_seize_code_load_permission};
use crate::module::erts_get_module;
use crate::natives::bif::{erts_bif_prep_error, erts_bif_yield_ret};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{ErtsCodePtr, Term, atoms};

/// `erlang:delete_module/1`.
// Port of erts/emulator/beam/beam_bif_load.c (delete_module_1), OTP-29.1.1.
pub(crate) extern "C" fn delete_module_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    delete_module_1_body(p, &args)
}

fn delete_module_1_body(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let Some(name) = module_name(args[0]) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    // Port of erts/emulator/beam/beam_bif_load.c:691-694, OTP-29.1.1.
    if !try_seize_code_load_permission(p.proc_ptr()) {
        return erts_bif_yield_ret(p, crate::bif_table::BIF_ERLANG_DELETE_MODULE_1, args);
    }
    let result = delete(p, args[0], &name);
    // A delete waiting for its code barrier keeps the permission; commit_code_ix releases it.
    if !did_trap(p.process(), result) {
        release_code_load_permission();
    }
    result
}

// Port of erts/emulator/beam/beam_bif_load.c:679-736 (delete_module_1), OTP-29.1.1.
fn delete(p: &mut crate::CP<'_>, module_term: Term, name: &str) -> Term {
    let staging = crate::code_ix::erts_start_staging_code_ix(0);
    let ix = staging.ix();
    let module = erts_get_module(name, ix);
    let (success, res) = match module {
        Some(module) if module.old().is_some() => {
            // The logger call may create export stubs: the staging area is aborted first, so
            // they go to the active tables.
            staging.abort();
            let group_leader = p.heap().abi.group_leader;
            let mut text = b"Module ".to_vec();
            arinsal_arith::printf_term::erts_printf_t(&mut text, module_term, -1);
            text.extend_from_slice(b" must be purged before deleting\n");
            crate::utils::send_error_to_logger_str(group_leader, &String::from_utf8_lossy(&text));
            return erts_bif_prep_error(p, EXC_BADARG);
        }
        None => (false, Term::atom(atoms::UNDEFINED)),
        Some(_) => (true, Term::atom(atoms::TRUE)),
    };
    // Tracing needs to go single threaded.
    let blocking = module.is_some_and(|module| module.curr().is_some() && module.has_breakpoints());
    let finalize = |p: &mut crate::CP<'_>| {
        if let Some(module) = module {
            if blocking {
                crate::trace_bp::module_code_changed(module);
            }
            // delete_code.
            crate::export::delete_code(module.module, ix);
            arinsal_term::delete_module_record_definitions(module.module);
            module.make_current_old();
        }
        staging_epilogue(p, staging, success, blocking, std::iter::empty(), res)
    };
    if blocking {
        let mut result = Term::NIL;
        crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| result = finalize(p));
        return result;
    }
    finalize(p)
}
