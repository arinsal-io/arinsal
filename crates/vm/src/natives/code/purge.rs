//! Purging of old code: `erts_internal:purge_module/2`, the `purge_state` and the system code
//! purger.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (purge_state, erts_code_purger, purger_lop_data,
//! init_purge_state, erts_internal_purge_module_2, erts_suspend_process_on_pending_purge_lambda,
//! finalize_purge_operation, resume_purger, finalize_purge_abort), OTP-29.1.1.

use super::literal_area::erts_queue_release_literals;
use super::module_name;
use super::raw::PurgeState;
use crate::Pid;
use crate::code_ix::{
    erts_active_code_ix, release_code_mod_permission, release_code_stage_permission,
    try_seize_code_mod_permission, try_seize_code_stage_permission,
};
use crate::module::{erts_get_module, erts_rlock_old_code, erts_rwlock_old_code};
use crate::natives::bif::{erts_bif_prep_error, erts_bif_prep_yield_return, erts_bif_yield_ret};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::exc::{EXC_BADARG, EXC_NOTSUP};
use arinsal_term::{ErtsCodePtr, Term, atoms};
use arinsal_thr_progress::erts_cache_aligned;

// Port of erts/emulator/beam/beam_bif_load.c (erts_code_purger, erts_literal_area_collector,
// purger_lop_data, later_literal_area_switch), OTP-29.1.1.
pub(crate) static ERTS_CODE_PURGER: crate::erl_process::ProcStatic =
    crate::erl_process::ProcStatic::new();

erts_cache_aligned! {
    static PURGER_LOP_DATA: crate::ErtsThrPrgrLaterOp = crate::ErtsThrPrgrLaterOp::new();
}

/// `purge_state.pending_purge_lambda`: `erts_code_purger:pending_purge_lambda/3`.
// Port of erts/emulator/beam/beam_bif_load.c:56,86 (purge_state), OTP-29.1.1.
static PENDING_PURGE_LAMBDA_EXPORT: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// `init_purge_state`: the export of the purger's retry function.
// Port of erts/emulator/beam/beam_bif_load.c:78-99 (init_purge_state), OTP-29.1.1.
pub(super) fn init_purge_state() {
    crate::export::export_put_into(
        &PENDING_PURGE_LAMBDA_EXPORT,
        "erts_code_purger",
        "pending_purge_lambda",
        3,
    );
}

/// `erts_suspend_process_on_pending_purge_lambda` returns this export for the retry.
pub(crate) fn pending_purge_lambda_export() -> &'static arinsal_term::ExportEntry {
    PENDING_PURGE_LAMBDA_EXPORT.get()
}

/// The fields of `purge_state` (beam_bif_load.c:50-66) that `purge_state.mtx` protects.
/// One purge may be prepared at a time; funs into the old instance are "pending
/// purge" until it completes or aborts.
pub(super) struct PurgeInner {
    module: Option<String>,
    /// `sprocs`: processes suspended in `erts_code_purger:pending_purge_lambda/3`.
    sprocs: Vec<Pid>,
    /// Global fun-table entries whose active code address is in the old module.
    funs: Vec<&'static arinsal_term::FunEntry>,
    /// The previous old instance during a purge of failed on-load code.
    saved_old: Option<crate::module::ModuleInstance>,
}

erts_cache_aligned! {
    /// `static ErtsPurgeState purge_state` of beam_bif_load.c: one per runtime system.
    static PURGE_STATE: PurgeState = PurgeState::new(PurgeInner {
        module: None,
        sprocs: Vec::new(),
        funs: Vec::new(),
        saved_old: None,
    });
}

/// The runtime system's `purge_state` (beam_bif_load.c).
// Port of erts/emulator/beam/beam_bif_load.c:66 (`purge_state`), OTP-29.1.1.
#[inline]
pub(crate) fn erts_purge_state() -> &'static PurgeState {
    &PURGE_STATE
}

impl PurgeState {
    /// Port of erts/emulator/beam/beam_bif_load.c:1977
    /// (`erts_suspend_process_on_pending_purge_lambda`), OTP-29.1.1.
    /// Returns true when the caller was registered and suspended.
    pub(crate) fn suspend_on_pending_lambda(
        &'static self,
        p: &mut crate::CP<'_>,
        module: &str,
    ) -> bool {
        let mut inner = self.lock();
        if inner.module.as_deref() != Some(module) {
            return false;
        }
        inner
            .sprocs
            .push(p.process().self_pid().expect("a running lambda caller"));
        crate::suspend::suspend_self(p);
        true
    }

    fn is_prepared(&'static self) -> bool {
        self.lock().module.is_some()
    }

    fn is_module(&'static self, name: &str) -> bool {
        self.lock().module.as_deref() == Some(name)
    }

    fn has_pending_funs(&'static self) -> bool {
        !self.lock().funs.is_empty()
    }

    // Port of erts/emulator/beam/erl_fun.c:157-189 (fun_purge_foreach,
    // erts_fun_purge_prepare), OTP-29.1.1.
    fn prepare(
        &'static self,
        name: &str,
        saved_old: Option<crate::module::ModuleInstance>,
        code_ix: usize,
        code: Option<std::ops::Range<usize>>,
    ) {
        let mut inner = self.lock();
        inner.module = Some(name.to_owned());
        inner.saved_old = saved_old;
        if let Some(code) = code {
            for entry in crate::erl_fun::table().objects(code_ix) {
                if entry.prepare_fun_purge(code_ix, code.clone()) {
                    inner.funs.push(entry);
                }
            }
        }
    }

    /// Restores only the active addresses before the abort thread-progress barrier.
    // Port of erts/emulator/beam/erl_fun.c:190-203 (erts_fun_purge_abort_prepare), OTP-29.1.1.
    fn abort_prepare(&'static self, code_ix: usize) -> bool {
        let inner = self.lock();
        for entry in &inner.funs {
            entry.abort_fun_purge_prepare(code_ix);
        }
        !inner.funs.is_empty()
    }

    /// Clears active purge markers before the old code allocation is released.
    // Port of erts/emulator/beam/erl_fun.c:224-239 (erts_fun_purge_complete), OTP-29.1.1.
    fn complete_fun_purge(&'static self, code_ix: usize) {
        let inner = self.lock();
        for entry in &inner.funs {
            entry.complete_fun_purge(code_ix);
        }
    }

    // Port of erts/emulator/beam/erl_fun.c:205-223 (erts_fun_purge_abort_finalize), OTP-29.1.1.
    fn abort_finalize(&'static self, code_ix: usize) {
        for entry in &self.lock().funs {
            entry.abort_fun_purge_finalize(code_ix);
        }
    }

    // Port of erts/emulator/beam/beam_bif_load.c:2010-2059 (finalize_purge_operation), OTP-29.1.1.
    fn finish(&'static self) {
        let scheduler = crate::erl_process::erts_scheduler();
        let mut inner = self.lock();
        inner.module = None;
        for pid in inner.sprocs.drain(..) {
            // `rp = erts_pid2proc(NULL, 0, pid, ERTS_PROC_LOCK_STATUS)`, `erts_resume`.
            crate::erl_process::erts_pid2proc_status(pid, |p, status| {
                scheduler.erts_resume_process_locked(p, status);
            });
        }
        inner.funs.clear();
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:2112-2330 (erts_internal_purge_module_2), OTP-29.1.1.
fn purge(p: &mut crate::CP<'_>, name: &str, phase: &str, args: &[Term]) -> Term {
    let state = erts_purge_state();
    match phase {
        "prepare" | "prepare_on_load" => {
            if state.is_prepared() {
                return purge_badarg(p, state);
            }
            if !try_seize_code_stage_permission(p.proc_ptr()) {
                return erts_bif_yield_ret(
                    p,
                    crate::bif_table::BIF_ERTS_INTERNAL_PURGE_MODULE_2,
                    args,
                );
            }
            let code_ix = erts_active_code_ix();
            let Some(module) = erts_get_module(name, code_ix) else {
                release_code_stage_permission();
                return Term::atom(atoms::FALSE);
            };
            let prepare = |old: &crate::module::ModuleInstance, saved_old| {
                let (start, end) = old.code_range();
                state.prepare(name, saved_old, code_ix, Some(start..end));
            };
            let prepared = if phase == "prepare_on_load" {
                let _old_code = erts_rwlock_old_code(code_ix);
                module.on_load().map(|_| {
                    let saved = module.prepare_on_load_purge();
                    prepare(module.old().expect("temporarily old on_load code"), saved);
                })
            } else {
                let _old_code = erts_rlock_old_code(code_ix);
                module.old().map(|old| prepare(old, None))
            };
            if prepared.is_none() {
                release_code_stage_permission();
                return Term::atom(atoms::FALSE);
            }
            if !state.has_pending_funs() {
                release_code_stage_permission();
            }
            crate::erts_schedule_thr_prgr_later_op(
                resume_purger,
                std::ptr::null_mut(),
                PURGER_LOP_DATA.as_list_node(),
            );
            crate::suspend::suspend_self(p);
            erts_bif_prep_yield_return(p, Term::atom(atoms::TRUE))
        }
        "abort" => {
            if !state.is_module(name) {
                return purge_badarg(p, state);
            }
            if state.abort_prepare(erts_active_code_ix()) {
                crate::erts_schedule_thr_prgr_later_op(
                    finalize_purge_abort,
                    std::ptr::null_mut(),
                    PURGER_LOP_DATA.as_list_node(),
                );
                crate::suspend::suspend_self(p);
                return erts_bif_prep_yield_return(p, Term::atom(atoms::FALSE));
            }
            state.finish();
            Term::atom(atoms::FALSE)
        }
        "complete" => {
            if !state.is_module(name) {
                return purge_badarg(p, state);
            }
            if !try_seize_code_mod_permission(p.proc_ptr()) {
                return erts_bif_yield_ret(
                    p,
                    crate::bif_table::BIF_ERTS_INTERNAL_PURGE_MODULE_2,
                    args,
                );
            }
            let code_ix = erts_active_code_ix();
            let module = erts_get_module(name, code_ix).expect("prepared module entry");
            let old_code = erts_rwlock_old_code(code_ix);
            let old = module.old();
            let removed = old.is_some();
            let literals = old.and_then(|old| {
                old.unload_nif();
                crate::load::remove_code_size(old.code_length());
                state.complete_fun_purge(code_ix);
                let saved_old = state.lock().saved_old.take();
                module.purge_old(saved_old, code_ix)
            });
            drop(old_code);
            release_code_mod_permission();
            if state.has_pending_funs() {
                release_code_stage_permission();
            }
            state.finish();
            if let Some(area) = literals {
                erts_queue_release_literals(Some(p.process()), area);
            }
            Term::atom(if removed { atoms::TRUE } else { atoms::FALSE })
        }
        _ => purge_badarg(p, state),
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:2330 (raise_badarg), OTP-29.1.1.
fn purge_badarg(p: &mut crate::CP<'_>, state: &'static PurgeState) -> Term {
    if state.has_pending_funs() {
        release_code_stage_permission();
    }
    erts_bif_prep_error(p, EXC_BADARG)
}

// Port of erts/emulator/beam/beam_bif_load.c:2064 (resume_purger), OTP-29.1.1.
fn resume_purger(_data: *mut ()) {
    let purger = ERTS_CODE_PURGER.get().expect("the system purger");
    crate::erl_process::erts_scheduler().erts_resume_process(purger.clone());
}

// Port of erts/emulator/beam/beam_bif_load.c:2074 (finalize_purge_abort), OTP-29.1.1.
fn finalize_purge_abort(data: *mut ()) {
    let state = erts_purge_state();
    state.abort_finalize(erts_active_code_ix());
    release_code_stage_permission();
    state.finish();
    resume_purger(data);
}

fn purge_module_2_body(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let allowed = ERTS_CODE_PURGER
        .get()
        .is_some_and(|purger| p.proc_ptr().is_process(purger));
    if !allowed {
        return erts_bif_prep_error(p, EXC_NOTSUP);
    }
    let (Some(name), Some(phase)) = (module_name(args[0]), module_name(args[1])) else {
        return purge_badarg(p, erts_purge_state());
    };
    purge(p, &name, &phase, args)
}

/// `erts_internal:purge_module/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_purge_module_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    purge_module_2_body(p, &args)
}
