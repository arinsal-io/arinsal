//! The tail shared by the BIFs that change the module table: `staging_epilogue`, the code barrier
//! and `commit_code_ix`.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (committer_state, staging_epilogue,
//! commit_code_ix), OTP-29.1.1.

use crate::code_ix::release_code_load_permission;
use crate::natives::bif::erts_bif_prep_yield_return;
use crate::{Process, psflg};
use arinsal_term::{Atom, Term};
use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::AtomicPtr;

// Port of erts/emulator/beam/beam_bif_load.c (committer_state), OTP-29.1.1.
erts_cache_aligned! {
    static COMMITTER_STATE: CommitterState = CommitterState {
        stager: AtomicPtr::new(std::ptr::null_mut()),
        barrier: crate::code_ix::ErtsCodeBarrier::new(),
    };
}

pub(super) struct CommitterState {
    pub(super) stager: AtomicPtr<Process>,
    barrier: crate::code_ix::ErtsCodeBarrier,
}

/// Port of erts/emulator/beam/beam_bif_load.c (`erts_schedule_code_barrier` of
/// `committer_state.barrier`, `commit_code_ix`), OTP-29.1.1.
fn schedule_commit_code_ix(c_p: &crate::CP<'_>) {
    let stager = c_p.proc_ptr().erts_proc_inc_refc();
    COMMITTER_STATE.save_stager(stager);
    crate::code_ix::erts_schedule_code_barrier(
        &COMMITTER_STATE.barrier,
        commit_code_ix,
        std::ptr::null_mut(),
    );
}

// Port of erts/emulator/beam/beam_bif_load.c:301-320 (commit_code_ix), OTP-29.1.1.
fn commit_code_ix(_data: *mut ()) {
    crate::code_ix::erts_commit_staging_code_ix();
    let stager = COMMITTER_STATE.take_stager();
    release_code_load_permission();
    let mut status = stager.lock_status();
    if !stager.proc_state().read_nob().intersects(psflg::EXITING) {
        stager.erts_resume_locked(&mut status);
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:510-571 (staging_epilogue), OTP-29.1.1. With
// `blocking` the caller runs this with thread progress blocked and releases the permission,
// as it also does when `commit` is false.
pub(super) fn staging_epilogue(
    p: &mut crate::CP<'_>,
    staging: crate::code_ix::Staging,
    commit: bool,
    blocking: bool,
    modules: impl Iterator<Item = Atom>,
    res: Term,
) -> Term {
    if !commit {
        staging.abort();
        return res;
    }
    if blocking {
        staging.end().commit();
        for module in modules {
            crate::natives::erl_bif_trace::set_on_load_trace_pattern(module);
        }
        crate::code_ix::erts_blocking_code_barrier();
        return res;
    }
    // `commit_code_ix` commits the ended staging area after the code barrier.
    let _ended = staging.end();
    schedule_commit_code_ix(p);
    crate::suspend::suspend_self(p);
    erts_bif_prep_yield_return(p, res)
}
