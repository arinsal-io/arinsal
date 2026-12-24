//! Code loading and module query natives.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (prepare_loading, finish_loading,
//! has_prepared_code_on_load, delete_module, purge_module, check_process_code,
//! call_on_load is the i_call_on_load_function instruction, finish_after_on_load,
//! beamfile_chunk, beamfile_module_md5, get_debug_info, literal-area collector),
//! OTP-29.1.1.

use crate::Process;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{Term, TermBuilder, global_atoms};
use std::sync::atomic::{AtomicU64, Ordering};

// Port of erts/emulator/beam/beam_bif_load.c (sys_proc_outstanding_req_limit), OTP-29.1.1.
static SYS_PROC_OUTSTANDING_REQ_LIMIT: AtomicU64 = AtomicU64::new(0);

/// `erts_beam_bif_load_init`: the outstanding request limit, `init_release_literal_areas`
/// and `init_purge_state`, in that order.
// Port of erts/emulator/beam/beam_bif_load.c:104-111 (erts_beam_bif_load_init), OTP-29.1.1.
pub(crate) fn erts_beam_bif_load_init(limit: u64) {
    assert!((1..u64::from(arinsal_term::ptab::PTAB_MAX_SIZE)).contains(&limit));
    SYS_PROC_OUTSTANDING_REQ_LIMIT.store(limit, Ordering::Relaxed);
    init_release_literal_areas();
    init_purge_state();
}

/// `erts_get_outstanding_system_requests_limit` of `beam_bif_load.c`.
pub(crate) fn erts_get_outstanding_system_requests_limit() -> u64 {
    SYS_PROC_OUTSTANDING_REQ_LIMIT.load(Ordering::Relaxed)
}

/// `erts_set_outstanding_system_requests_limit` exchanges valid limits and returns the old one.
pub(crate) fn erts_set_outstanding_system_requests_limit(limit: u64) -> Option<u64> {
    (1..u64::from(arinsal_term::ptab::PTAB_MAX_SIZE))
        .contains(&limit)
        .then(|| SYS_PROC_OUTSTANDING_REQ_LIMIT.swap(limit, Ordering::Relaxed))
}

mod beamfile;
#[cfg(test)]
mod boot_loop1_tests;
mod check_process_code;
mod debug_info;
mod delete;
mod literal_area;
mod load;
mod module_info;
mod purge;
mod raw;
mod staging;
#[cfg(test)]
mod tests;

pub(crate) use beamfile::{erts_internal_beamfile_chunk_2, erts_internal_beamfile_module_md5_1};
pub(crate) use check_process_code::{
    check_process_code, erts_internal_check_dirty_process_code_2,
    erts_internal_check_process_code_1,
};
pub(crate) use debug_info::code_get_debug_info_1;
pub(crate) use delete::delete_module_1;
pub(crate) use literal_area::{
    ERTS_LITERAL_AREA_COLLECTOR, erts_block_release_literal_area,
    erts_literal_area_collector_release_area_switch_0,
    erts_literal_area_collector_send_copy_request_3, erts_unblock_release_literal_area,
    notify_release_literals,
};
use literal_area::{init_release_literal_areas, wakeup_literal_area_collector};
pub(crate) use load::{
    erts_internal_prepare_loading_2, finish_after_on_load_2, finish_loading_1,
    has_prepared_code_on_load_1,
};
pub(crate) use module_info::module_info;
pub(crate) use purge::{
    ERTS_CODE_PURGER, erts_internal_purge_module_2, erts_purge_state, pending_purge_lambda_export,
};
use purge::{PurgeInner, init_purge_state};
use staging::CommitterState;

fn did_trap(p: &Process, result: Term) -> bool {
    result == Term::NON_VALUE && p.heap.abi.exc.freason == arinsal_term::exc::TRAP
}

fn make_list(p: &mut crate::CP<'_>, values: impl IntoIterator<Item = Term>) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).list_from_iter(values)
}

fn make_tuple(p: &mut crate::CP<'_>, values: &[Term]) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).tuple(values)
}

fn module_name(term: Term) -> Option<String> {
    Some(global_atoms().text(term.as_atom()?).to_string())
}
