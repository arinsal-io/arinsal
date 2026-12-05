//! Code indexes: the active and staging generations of a node's code tables.
//!
//! Port of erts/emulator/beam/code_ix.c and code_ix.h, OTP-29.1.1. Every table erts keeps per
//! code index has a slot. The module, export, fun and record tables have their own storage.
//! Readers use the tables of
//! `erts_active_code_ix()`; a loader holding the code modification permission copies the
//! active tables into the staging index, changes them there, and a commit makes them active,
//! so a running process sees either the old or the new generation of every table, never a mix.
//! Native code calls an export through `addresses[active_code_ix]`; a process saving calls
//! runs with `ERTS_SAVE_CALLS_CODE_IX`, whose address of every export is the save_calls
//! dispatch fragment.

use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

pub(crate) mod raw;
use raw::{CodePermission, RANGES};
pub(crate) use raw::{later_data, magic_from_later_data, magic_payload as raw_magic_payload};

use crate::Process;
use crate::{ErtsMiscAuxWorkFunction, ErtsThrPrgrLaterOp, psflg, pxsflg};
pub(crate) use arinsal_term::code_ix::{erts_active_code_ix, erts_staging_code_ix};
use arinsal_term::code_ix::{set_active_code_ix, the_staging_code_index};

pub(crate) use arinsal_term::{ERTS_NUM_CODE_IX, ERTS_SAVE_CALLS_CODE_IX};

impl CodePermission {
    // Port of erts/emulator/beam/code_ix.c:215-290 (try_seize_code_permission), OTP-29.1.1.
    fn try_seize(
        &'static self,
        c_p: Option<&Process>,
        aux_func: Option<ErtsMiscAuxWorkFunction>,
        aux_arg: usize,
    ) -> bool {
        let probe = c_p.map(|p| p.signal_probe().expect("code permission has a caller"));
        if let Some(probe) = probe {
            let xstate = probe.proc_xstate();
            if xstate.load(Ordering::Relaxed) & self.handover_flag != 0 {
                xstate.fetch_and(!self.handover_flag, Ordering::Relaxed);
                return true;
            }
        }
        self.with_lock(|perm, queue| {
            let owner = probe.map_or(std::ptr::null_mut(), |probe| probe.process_ptr().into_raw());
            if !perm.seized {
                perm.owner = owner;
                perm.aux_func = aux_func;
                perm.aux_arg = aux_arg;
                perm.seized = true;
                return true;
            }
            if let (Some(func), Some(current)) = (aux_func, perm.aux_func)
                && std::ptr::fn_addr_eq(func, current)
                && aux_arg == perm.aux_arg
            {
                debug_assert!(perm.owner.is_null());
                return true;
            }
            queue.push(
                || {
                    probe.map(|probe| {
                        debug_assert_ne!(perm.owner, owner);
                        let process = probe.erts_proc_inc_refc();
                        probe.erts_suspend_self();
                        process
                    })
                },
                aux_func,
                aux_arg,
            );
            false
        })
    }

    // Port of erts/emulator/beam/code_ix.c:292-360 (release_code_permission), OTP-29.1.1.
    fn release(&'static self) {
        self.with_lock(|perm, queue| {
            debug_assert!(perm.seized);
            perm.seized = false;
            perm.owner = std::ptr::null_mut();
            perm.aux_func = None;
            perm.aux_arg = 0;
            while !perm.seized
                && let Some(mut waiter) = queue.pop()
            {
                if let Some(process) = waiter.take_process() {
                    let mut status = process.lock_status();
                    if process.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
                        if process
                            .proc_xstate()
                            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |xstate| {
                                (xstate & pxsflg::GC == 0).then_some(xstate | self.handover_flag)
                            })
                            .is_ok()
                        {
                            perm.seized = true;
                            perm.owner = crate::erl_process::ProcPtr::of(&process).into_raw();
                        }
                        process.erts_resume_locked(&mut status);
                    }
                } else {
                    let (func, arg) = waiter.aux_job();
                    let scheduler_id = crate::erts_get_scheduler_data(|esdp| {
                        esdp.scheduler_id()
                            .expect("permission release runs on a normal scheduler")
                    })
                    .expect("permission release runs on a scheduler");
                    perm.seized = true;
                    perm.aux_func = Some(func);
                    perm.aux_arg = arg;
                    raw::schedule_code_mod_aux(scheduler_id, func, arg);
                }
            }
        });
    }
}

// Port of erts/emulator/beam/code_ix.c (code_mod_permission, code_stage_permission), OTP-29.1.1.
static CODE_MOD_PERMISSION: CodePermission = CodePermission::new(pxsflg::HANDOVER_CODE_MOD_PERM);
static CODE_STAGE_PERMISSION: CodePermission =
    CodePermission::new(pxsflg::HANDOVER_CODE_STAGE_PERM);

/// Seize code modification permission or suspend the caller in its FIFO.
// Port of erts/emulator/beam/code_ix.c:378 (erts_try_seize_code_mod_permission), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission(c_p: &Process) -> bool {
    CODE_MOD_PERMISSION.try_seize(Some(c_p), None, 0)
}

/// Seize code modification permission from an auxiliary job.
// Port of erts/emulator/beam/code_ix.c:363 (erts_try_seize_code_mod_permission_aux), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission_aux(func: ErtsMiscAuxWorkFunction, arg: usize) -> bool {
    CODE_MOD_PERMISSION.try_seize(None, Some(func), arg)
}

/// Release code modification permission and hand it to the next eligible waiter.
// Port of erts/emulator/beam/code_ix.c:388 (erts_release_code_mod_permission), OTP-29.1.1.
pub(crate) fn release_code_mod_permission() {
    CODE_MOD_PERMISSION.release();
}

/// Seize code staging permission or suspend the caller in its FIFO.
// Port of erts/emulator/beam/code_ix.c:393 (erts_try_seize_code_stage_permission), OTP-29.1.1.
pub(crate) fn try_seize_code_stage_permission(c_p: &mut Process) -> bool {
    CODE_STAGE_PERMISSION.try_seize(Some(c_p), None, 0)
}

/// Release code staging permission and hand it to the next eligible waiter.
// Port of erts/emulator/beam/code_ix.c:403 (erts_release_code_stage_permission), OTP-29.1.1.
pub(crate) fn release_code_stage_permission() {
    CODE_STAGE_PERMISSION.release();
}

/// Seize staging and modification permissions before starting a load.
// Port of erts/emulator/beam/code_ix.c:407 (erts_try_seize_code_load_permission), OTP-29.1.1.
pub(crate) fn try_seize_code_load_permission(c_p: &mut Process) -> bool {
    if !try_seize_code_stage_permission(c_p) {
        return false;
    }
    if try_seize_code_mod_permission(c_p) {
        return true;
    }
    release_code_stage_permission();
    false
}

/// Release both load permissions after abort or publication.
// Port of erts/emulator/beam/code_ix.c:425 (erts_release_code_load_permission), OTP-29.1.1.
pub(crate) fn release_code_load_permission() {
    release_code_mod_permission();
    release_code_stage_permission();
}

/// Reject a handoff before running GC or exiting. A process already holding a permission
/// keeps it until its operation finishes.
// Port of erts/emulator/beam/code_ix.c:430 (erts_reject_code_permissions), OTP-29.1.1.
pub(crate) fn reject_code_permissions(xstate: &AtomicU32, flags: u32) {
    if flags & pxsflg::HANDOVER_CODE_MOD_PERM != 0 {
        release_code_mod_permission();
        xstate.fetch_and(!pxsflg::HANDOVER_CODE_MOD_PERM, Ordering::Relaxed);
    }
    if flags & pxsflg::HANDOVER_CODE_STAGE_PERM != 0 {
        release_code_stage_permission();
        xstate.fetch_and(!pxsflg::HANDOVER_CODE_STAGE_PERM, Ordering::Relaxed);
    }
}

/// Port of erts/emulator/beam/code_ix.h (`ErtsCodeBarrier`), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsCodeBarrier {
    pending_schedulers: AtomicI32,
    later_op: ErtsThrPrgrLaterOp,
    args: std::cell::UnsafeCell<CodeBarrierArgs>,
}

#[repr(C)]
struct CodeBarrierArgs {
    size: usize,
    later_function: Option<fn(*mut ())>,
    later_data: *mut (),
}

impl ErtsCodeBarrier {
    pub(crate) const fn new() -> Self {
        Self {
            pending_schedulers: AtomicI32::new(0),
            later_op: ErtsThrPrgrLaterOp::new(),
            args: std::cell::UnsafeCell::new(CodeBarrierArgs {
                size: 0,
                later_function: None,
                later_data: std::ptr::null_mut(),
            }),
        }
    }
}

/// Port of erts/emulator/beam/code_ix.c:558 (`erts_schedule_code_barrier`) on the
/// `CODE_IX_ISSUE_INSTRUCTION_BARRIERS` path, OTP-29.1.1.
pub(crate) fn erts_schedule_code_barrier(
    barrier: &ErtsCodeBarrier,
    later_function: fn(*mut ()),
    later_data: *mut (),
) {
    erts_schedule_code_barrier_cleanup(barrier, later_function, later_data, 0);
}

/// Port of erts/emulator/beam/code_ix.c:564 (`erts_schedule_code_barrier_cleanup`), OTP-29.1.1.
pub(crate) fn erts_schedule_code_barrier_cleanup(
    barrier: &ErtsCodeBarrier,
    later_function: fn(*mut ()),
    later_data: *mut (),
    size: usize,
) {
    raw::erts_schedule_code_barrier_cleanup(barrier, later_function, later_data, size);
}

/// Port of erts/emulator/beam/code_ix.c:629 (`erts_blocking_code_barrier`), OTP-29.1.1.
pub(crate) fn erts_blocking_code_barrier() {
    raw::erts_blocking_code_barrier();
}

/// Stage the active code tables under code-loading permission.
// Port of erts/emulator/beam/code_ix.c:120 (erts_start_staging_code_ix), OTP-29.1.1.
pub(crate) fn erts_start_staging_code_ix(num_new: usize) -> Staging {
    crate::beam_catches::beam_catches_start_staging();
    let active = erts_active_code_ix();
    let staging = erts_staging_code_ix();
    if active != staging {
        crate::erl_fun::table().start_staging(active, staging);
        crate::export::table().start_staging(active, staging);
        arinsal_term::record_table::table().start_staging(active, staging);
    }
    crate::module::module_start_staging();
    // Preloaded code creates its array on the first update, before index rotation.
    if active != staging {
        RANGES.start_staging(active, staging, num_new);
    }
    Staging {
        ended: false,
        _owner: std::marker::PhantomData,
    }
}

/// Publish the ended staging index after its barrier, with progress blocked, or at boot.
// Port of erts/emulator/beam/code_ix.c:142 (erts_commit_staging_code_ix), OTP-29.1.1.
pub(crate) fn erts_commit_staging_code_ix() {
    let exports = crate::export::table().write_lock();
    let funs = crate::erl_fun::table().write_lock();
    let records = arinsal_term::record_table::table().write_lock();
    let ix = erts_staging_code_ix();
    set_active_code_ix(ix);
    the_staging_code_index.store(((ix + 1) % ERTS_NUM_CODE_IX) as u32, Ordering::Release);
    drop((records, funs, exports));
    crate::natives::nif::invalidate_tracer_callbacks();
}

/// The code index a process runs native code with: `ERTS_SAVE_CALLS_CODE_IX` while it saves
/// calls, otherwise a plain read of `the_active_code_index`.
// Port of erts/emulator/beam/jit/arm/process_main.cpp:236-247 and
// jit/x86/process_main.cpp:289-300, OTP-29.1.1.
#[inline(always)]
pub(crate) fn process_code_ix(saves_calls: bool) -> usize {
    if saves_calls {
        ERTS_SAVE_CALLS_CODE_IX
    } else {
        erts_active_code_ix()
    }
}

/// An open staging area (`erts_start_staging_code_ix` .. `erts_end_staging_code_ix`) holding
/// the code modification permission. [`Staging::end`] ends it for a later commit; dropping it
/// without that aborts it (`erts_abort_staging_code_ix`). Nothing commits implicitly.
pub(crate) struct Staging {
    ended: bool,
    /// The open stage can only be written by the thread that seized it.
    _owner: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// A staging area after `erts_end_staging_code_ix`. The staging code index stays inactive until
/// [`erts_commit_staging_code_ix`].
#[must_use = "an ended staging area is committed by `commit` or by `commit_code_ix`"]
pub(crate) struct EndedStaging(());

impl EndedStaging {
    /// `erts_commit_staging_code_ix`, for a stager that has thread progress blocked or runs
    /// before the scheduler threads.
    pub(crate) fn commit(self) {
        erts_commit_staging_code_ix();
    }
}

impl Staging {
    /// Appends a module image to the ranges of the staging index.
    // Port of erts/emulator/beam/beam_ranges.c:194-219 (erts_update_ranges), OTP-29.1.1.
    pub(crate) fn add_code_range(&self, range: crate::beam_ranges::Range) {
        let index = self.ix();
        RANGES.push_staging(index, index == erts_active_code_ix(), range);
    }

    /// The staging code index (`erts_staging_code_ix`).
    pub(crate) fn ix(&self) -> usize {
        erts_staging_code_ix()
    }

    /// Ends staging without committing (`erts_end_staging_code_ix`): running code keeps the
    /// active code index until the commit. The stager keeps the process-based code
    /// modification permission until then, as in code_ix.c.
    // Port of erts/emulator/beam/code_ix.c:131-140 (erts_end_staging_code_ix), OTP-29.1.1.
    pub(crate) fn end(mut self) -> EndedStaging {
        crate::beam_catches::beam_catches_end_staging(true);
        crate::module::module_end_staging(true);
        RANGES.end_staging(erts_active_code_ix(), self.ix());
        self.ended = true;
        EndedStaging(())
    }

    /// Discards every change of this staging area.
    pub(crate) fn abort(self) {
        drop(self);
    }
}

impl Drop for Staging {
    // Port of erts/emulator/beam/code_ix.c:173-182 (erts_abort_staging_code_ix), OTP-29.1.1.
    fn drop(&mut self) {
        if !self.ended {
            crate::beam_catches::beam_catches_end_staging(false);
            crate::module::module_end_staging(false);
        }
    }
}

/// Initialize code-index tables before preloading with both indexes at zero.
// Port of erts/emulator/beam/erl_init.c (erl_init) and code_ix.c (erts_code_ix_init), OTP-29.1.1.
pub(crate) fn erts_code_ix_init() {
    CODE_MOD_PERMISSION.init();
    CODE_STAGE_PERMISSION.init();
    // The Rust export table needs the native stubs produced by beamasm_init.
    crate::beam_jit_main::beamasm_init();
    crate::export::init_export_table();
    crate::beam_catches::beam_catches_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::{erts_get_module, erts_put_module};
    use arinsal_term::{Atom, global_atoms};
    use similar_asserts::assert_eq;

    fn module_atom(name: &str) -> Atom {
        global_atoms().intern(name).unwrap()
    }

    fn initialized_indexes() {
        private_indexes();
        erts_start_staging_code_ix(0).end().commit();
    }

    #[test]
    fn commit_rotates_through_the_code_indexes() {
        private_indexes();
        assert_eq!((erts_active_code_ix(), erts_staging_code_ix()), (0, 0));
        erts_commit_staging_code_ix();
        assert_eq!((erts_active_code_ix(), erts_staging_code_ix()), (0, 1));
        erts_commit_staging_code_ix();
        assert_eq!((erts_active_code_ix(), erts_staging_code_ix()), (1, 2));
        erts_commit_staging_code_ix();
        assert_eq!((erts_active_code_ix(), erts_staging_code_ix()), (2, 0));
        assert_eq!(process_code_ix(false), 2);
        assert_eq!(process_code_ix(true), ERTS_SAVE_CALLS_CODE_IX);
    }

    #[test]
    fn save_calls_overrides_the_active_index_the_way_process_main_does() {
        private_indexes();
        erts_commit_staging_code_ix();
        similar_asserts::assert_eq!(process_code_ix(false), erts_active_code_ix());
        similar_asserts::assert_eq!(process_code_ix(true), ERTS_SAVE_CALLS_CODE_IX);
    }

    /// Initialize the process-wide code and module indexes in this nextest process.
    fn private_indexes() {
        // erl_init.c (early_init): erts_thr_late_init precedes every table lock.
        crate::boot::early_init(1, 1).expect("early_init");
        crate::boot::early_init_thread_topology(1);
        erts_code_ix_init();
        crate::module::init_module_table();
        // erl_init.c (erts_init_trace -> init_tracer_nif): a commit clears the tracer cache.
        crate::natives::erl_nif::init_tracer_nif();
    }

    #[test]
    fn staged_changes_become_active_only_on_commit() {
        initialized_indexes();
        let module = module_atom("staged_mod");
        let (active, staging_ix) = (erts_active_code_ix(), erts_staging_code_ix());
        let staging = erts_start_staging_code_ix(0);
        assert_eq!(staging.ix(), staging_ix);
        let staged = erts_put_module(module);
        // Running code still sees the active index without the change.
        assert!(erts_get_module(&module, active).is_none());
        assert_eq!(erts_active_code_ix(), active);
        staging.end().commit();
        assert_eq!(erts_active_code_ix(), staging_ix);
        let published = erts_get_module(&module, staging_ix).unwrap();
        assert!(std::ptr::eq(published, staged));
        // A reader holding the previous generation keeps its consistent view.
        assert!(erts_get_module(&module, active).is_none());
        // The next staging area starts from the new active tables.
        let next = erts_start_staging_code_ix(0);
        let next_entry = erts_get_module(&module, next.ix()).unwrap();
        assert_eq!(next_entry.module, module);
        assert!(!std::ptr::eq(next_entry, published));
        next.abort();
    }

    #[test]
    fn export_staging_shares_objects_and_keeps_stubs_on_abort() {
        initialized_indexes();
        let mfa = (module_atom("staged_export"), module_atom("call"), 2);
        let template = crate::export::export_template(mfa);
        let staging = erts_start_staging_code_ix(0);
        let export = crate::export::export_entry_or_stub(&template);
        assert!(crate::export::active_export_entry(mfa).is_none());
        assert!(std::ptr::eq(
            crate::export::find_export_entry(&template, staging.ix()).unwrap(),
            export,
        ));
        staging.abort();

        let staging = erts_start_staging_code_ix(0);
        assert!(std::ptr::eq(
            crate::export::export_entry_or_stub(&template),
            export
        ));
        staging.end().commit();
        assert!(std::ptr::eq(
            crate::export::active_export_entry(mfa).unwrap(),
            export
        ));

        let staging = erts_start_staging_code_ix(0);
        assert!(std::ptr::eq(
            crate::export::find_export_entry(&template, staging.ix()).unwrap(),
            export,
        ));
    }

    #[test]
    fn repeated_fun_stub_hits_keep_active_tables_published_in_place() {
        initialized_indexes();
        let candidate = arinsal_term::FunEntry {
            dispatch_target: Default::default(),
            pend_purge_address: Default::default(),
            module: arinsal_term::Atom(0),
            arity: 0,
            index: 17,
            uniq: [23; 16],
            old_uniq: 29,
            old_index: 31,
            pid: arinsal_term::Term::NIL,
            dispatch: Default::default(),
            dispatch_epoch: Default::default(),
        };
        let staging = erts_start_staging_code_ix(0);
        let canonical = crate::erl_fun::table().upsert(&candidate);
        staging.end().commit();
        let entries = crate::erl_fun::table().len(erts_active_code_ix());
        let bytes = crate::erl_fun::erts_fun_entries_sz();

        for _ in 0..100_000 {
            let result = crate::erl_fun::table().upsert(&candidate);
            assert!(std::ptr::eq(canonical, result));
        }
        assert_eq!(crate::erl_fun::table().len(erts_active_code_ix()), entries);
        assert_eq!(crate::erl_fun::erts_fun_entries_sz(), bytes);
    }

    #[test]
    fn only_a_commit_rotates_the_code_indexes() {
        initialized_indexes();
        let module = module_atom("barrier_mod");
        let staging = erts_start_staging_code_ix(0);
        let staged = erts_put_module(module);
        let ended = staging.end();
        // Ended but not committed: the code barrier has not passed yet.
        assert_eq!((erts_active_code_ix(), erts_staging_code_ix()), (0, 1));
        assert!(erts_get_module(&module, erts_active_code_ix()).is_none());
        ended.commit();
        assert!(std::ptr::eq(
            erts_get_module(&module, erts_active_code_ix()).unwrap(),
            staged
        ));
        let active = erts_active_code_ix();
        drop(erts_start_staging_code_ix(0));
        assert_eq!(erts_active_code_ix(), active);
    }

    #[test]
    fn aborted_staging_changes_nothing() {
        initialized_indexes();
        let module = module_atom("aborted_mod");
        let (active, staging_ix) = (erts_active_code_ix(), erts_staging_code_ix());
        let staging = erts_start_staging_code_ix(0);
        erts_put_module(module);
        staging.abort();
        assert_eq!(
            (erts_active_code_ix(), erts_staging_code_ix()),
            (active, staging_ix)
        );
        assert!(erts_get_module(&module, active).is_none());
        // A later staging area does not see the aborted change either.
        let staging = erts_start_staging_code_ix(0);
        assert!(erts_get_module(&module, staging.ix()).is_none());
        drop(staging);
    }
}
