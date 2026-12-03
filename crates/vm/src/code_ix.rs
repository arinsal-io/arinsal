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

use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) mod raw;
use raw::RANGES;
pub(crate) use raw::{later_data, magic_from_later_data, magic_payload as raw_magic_payload};

use crate::Process;
use crate::process::Runtime;
use arinsal_sched::{ErtsMiscAuxWorkFunction, ErtsThrPrgrLaterOp, ProcRef, psflg, pxsflg};
pub(crate) use arinsal_term::code_ix::{erts_active_code_ix, erts_staging_code_ix};
use arinsal_term::code_ix::{set_active_code_ix, the_staging_code_index};

pub(crate) use arinsal_term::{ERTS_NUM_CODE_IX, ERTS_SAVE_CALLS_CODE_IX};

/// One of the independent staging and modification permissions in code_ix.c.
// Port of erts/emulator/beam/code_ix.c:52-82 (struct code_permission), OTP-29.1.1.
pub(crate) struct CodePermission {
    lock: Mutex<CodePermissionState>,
    handover_flag: u32,
}

#[derive(Default)]
struct CodePermissionState {
    seized: bool,
    owner: Option<usize>,
    aux_owner: Option<(ErtsMiscAuxWorkFunction, usize)>,
    queue: raw::CodePermissionQueue,
}

enum CodePermissionWaiter {
    Process(ProcRef<Process>),
    Auxiliary {
        func: ErtsMiscAuxWorkFunction,
        arg: usize,
    },
}

impl CodePermission {
    fn new(handover_flag: u32) -> Self {
        Self {
            lock: Mutex::default(),
            handover_flag,
        }
    }

    // Port of erts/emulator/beam/code_ix.c:215-290 (try_seize_code_permission), OTP-29.1.1.
    fn try_seize(&self, c_p: &Process) -> bool {
        let probe = c_p.signal_probe().expect("code permission has a caller");
        let xstate = probe.proc_xstate();
        if xstate.load(Ordering::Relaxed) & self.handover_flag != 0 {
            xstate.fetch_and(!self.handover_flag, Ordering::Relaxed);
            return true;
        }
        let mut perm = self.lock.lock().unwrap();
        let owner = c_p as *const Process as usize;
        if !perm.seized {
            perm.seized = true;
            perm.owner = Some(owner);
            return true;
        }
        debug_assert_ne!(perm.owner, Some(owner));
        let waiter = probe.erts_proc_inc_refc::<Process>();
        probe.erts_suspend_self();
        perm.queue.push(CodePermissionWaiter::Process(waiter));
        false
    }

    // Port of erts/emulator/beam/code_ix.c:215-290 (try_seize_code_permission), OTP-29.1.1.
    fn try_seize_aux(&self, func: ErtsMiscAuxWorkFunction, arg: usize) -> bool {
        let mut perm = self.lock.lock().unwrap();
        if perm.seized {
            if perm.aux_owner.is_some_and(|(owner, owner_arg)| {
                std::ptr::fn_addr_eq(owner, func) && owner_arg == arg
            }) {
                return true;
            }
            perm.queue
                .push(CodePermissionWaiter::Auxiliary { func, arg });
            return false;
        }
        perm.seized = true;
        perm.aux_owner = Some((func, arg));
        true
    }

    // Port of erts/emulator/beam/code_ix.c:292-360 (release_code_permission), OTP-29.1.1.
    fn release(&self, runtime: &Runtime) {
        let mut perm = self.lock.lock().unwrap();
        debug_assert!(perm.seized);
        perm.seized = false;
        perm.owner = None;
        perm.aux_owner = None;
        let scheduler = runtime
            .scheduler()
            .expect("code permission has a scheduler");
        while !perm.seized
            && let Some(waiter) = perm.queue.pop()
        {
            match waiter {
                CodePermissionWaiter::Process(waiter) => {
                    let mut status = waiter.lock_status();
                    if waiter.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
                        if waiter
                            .proc_xstate()
                            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |xstate| {
                                (xstate & pxsflg::GC == 0).then_some(xstate | self.handover_flag)
                            })
                            .is_ok()
                        {
                            perm.seized = true;
                            perm.owner = Some(
                                (&*waiter as *const crate::erl_process::Process<Process>) as usize,
                            );
                        }
                        scheduler.erts_resume_process_locked(&waiter, &mut status);
                    }
                }
                CodePermissionWaiter::Auxiliary { func, arg } => {
                    perm.seized = true;
                    perm.aux_owner = Some((func, arg));
                    let scheduler_id =
                        arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
                            esdp.scheduler_id()
                                .expect("permission release runs on a normal scheduler")
                        })
                        .expect("permission release runs on a scheduler");
                    arinsal_sched::erts_schedule_misc_aux_work(scheduler_id, func, Box::new(arg));
                }
            }
        }
    }
}

/// Seize code modification permission or suspend the caller in its FIFO.
// Port of erts/emulator/beam/code_ix.c:378 (erts_try_seize_code_mod_permission), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission(c_p: &Process) -> bool {
    c_p.runtime.code.code_mod_permission.try_seize(c_p)
}

/// Seize code modification permission from an auxiliary job.
// Port of erts/emulator/beam/code_ix.c:363 (erts_try_seize_code_mod_permission_aux), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission_aux(
    runtime: &Runtime,
    func: ErtsMiscAuxWorkFunction,
    arg: usize,
) -> bool {
    runtime.code.code_mod_permission.try_seize_aux(func, arg)
}

/// Release code modification permission and hand it to the next eligible waiter.
// Port of erts/emulator/beam/code_ix.c:388 (erts_release_code_mod_permission), OTP-29.1.1.
pub(crate) fn release_code_mod_permission(runtime: &Runtime) {
    runtime.code.code_mod_permission.release(runtime);
}

/// Seize code staging permission or suspend the caller in its FIFO.
// Port of erts/emulator/beam/code_ix.c:393 (erts_try_seize_code_stage_permission), OTP-29.1.1.
pub(crate) fn try_seize_code_stage_permission(c_p: &mut Process) -> bool {
    c_p.runtime.code.code_stage_permission.try_seize(c_p)
}

/// Release code staging permission and hand it to the next eligible waiter.
// Port of erts/emulator/beam/code_ix.c:403 (erts_release_code_stage_permission), OTP-29.1.1.
pub(crate) fn release_code_stage_permission(runtime: &Runtime) {
    runtime.code.code_stage_permission.release(runtime);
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
    release_code_stage_permission(c_p.runtime);
    false
}

/// Release both load permissions after abort or publication.
// Port of erts/emulator/beam/code_ix.c:425 (erts_release_code_load_permission), OTP-29.1.1.
pub(crate) fn release_code_load_permission(runtime: &Runtime) {
    release_code_mod_permission(runtime);
    release_code_stage_permission(runtime);
}

/// Reject a handoff before running GC or exiting. A process already holding a permission
/// keeps it until its operation finishes.
// Port of erts/emulator/beam/code_ix.c:430 (erts_reject_code_permissions), OTP-29.1.1.
pub(crate) fn reject_code_permissions(runtime: &Runtime, xstate: &AtomicU32, flags: u32) {
    if flags & pxsflg::HANDOVER_CODE_MOD_PERM != 0 {
        release_code_mod_permission(runtime);
        xstate.fetch_and(!pxsflg::HANDOVER_CODE_MOD_PERM, Ordering::Relaxed);
    }
    if flags & pxsflg::HANDOVER_CODE_STAGE_PERM != 0 {
        release_code_stage_permission(runtime);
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

/// The node's code index state; the active and staging indexes are the globals
/// `the_active_code_index` and `the_staging_code_index`, as in code_ix.c.
pub(crate) struct CodeIndexes {
    /// The module instances owned by each index (`module.c`).
    pub(crate) modules: crate::module::ModuleTables,
    code_mod_permission: CodePermission,
    code_stage_permission: CodePermission,
    /// `erts_coverage_mode`: applies to modules loaded after it is set.
    coverage_mode: Mutex<arinsal_loader::CoverageMode>,
    /// `committer_state.barrier` of beam_bif_load.c: the later-op node of a staged commit.
    pub(crate) barrier: ErtsCodeBarrier,
    /// `committer_state.stager`; owns one process reference until commit.
    commit_stager: AtomicPtr<()>,
}

impl CodeIndexes {
    // Port of erts/emulator/beam/code_ix.c:100-118 (erts_code_ix_init), OTP-29.1.1: preloading
    // runs with active and staging both zero, and its commit sets things straight.
    pub(crate) fn new() -> Self {
        crate::beam_catches::beam_catches_init();
        Self {
            modules: crate::module::ModuleTables::new(),
            code_mod_permission: CodePermission::new(pxsflg::HANDOVER_CODE_MOD_PERM),
            code_stage_permission: CodePermission::new(pxsflg::HANDOVER_CODE_STAGE_PERM),
            coverage_mode: Mutex::new(arinsal_loader::CoverageMode::None),
            barrier: ErtsCodeBarrier::new(),
            commit_stager: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// Prepares the staging range array; active ranges are copied at end-staging.
    // Port of erts/emulator/beam/beam_ranges.c:118-137 (`erts_start_staging_ranges`), OTP-29.1.1.
    fn stage_code_ranges(&self, num_new: usize) {
        let active = self.active();
        let staging = self.staging();
        // Preloaded code creates its array on the first update, before index rotation.
        if active != staging {
            RANGES.start_staging(active, staging, num_new);
        }
    }

    /// Opens the staging area: the active tables are copied to the staging code index, where
    /// the returned guard's changes stay invisible to running code until it is ended and
    /// committed. Staging areas do not nest, as in erts.
    // Port of erts/emulator/beam/code_ix.c:120-129 (erts_start_staging_code_ix), module.c
    // (module_start_staging) and export.c:277-280 (export_start_staging), OTP-29.1.1.
    pub(crate) fn start_staging(self: &Arc<Self>, num_new: usize) -> Staging {
        crate::beam_catches::beam_catches_start_staging();
        if self.active() != self.staging() {
            crate::erl_fun::table().start_staging(self.active(), self.staging());
            crate::export::table().start_staging(self.active(), self.staging());
            arinsal_term::record_table::table().start_staging(self.active(), self.staging());
        }
        let module_entries_at_start = self.modules.start_staging(self.active(), self.staging());
        self.stage_code_ranges(num_new);
        Staging {
            code: Arc::clone(self),
            module_entries_at_start,
            ended: false,
            _owner: std::marker::PhantomData,
        }
    }

    /// `erts_commit_staging_code_ix` of the ended staging area, and lets threads stage again.
    /// Only reached after the stager's code barrier (`commit_code_ix`), with thread progress
    /// blocked, or before the scheduler threads start.
    // Port of erts/emulator/beam/beam_bif_load.c:301-320 (commit_code_ix) and 515-519
    // (staging_epilogue), erl_init.c:2536, OTP-29.1.1.
    pub(crate) fn commit_ended(&self) {
        self.commit_indexes();
        // code_ix.c:169: tracer callbacks resolve again from the new current instance.
        crate::natives::nif::invalidate_tracer_callbacks();
    }

    pub(crate) fn coverage_mode(&self) -> arinsal_loader::CoverageMode {
        *self
            .coverage_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn set_coverage_mode(&self, mode: arinsal_loader::CoverageMode) {
        *self
            .coverage_mode
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = mode;
    }

    /// `erts_active_code_ix`.
    pub(crate) fn active(&self) -> usize {
        erts_active_code_ix()
    }

    /// `erts_staging_code_ix`.
    pub(crate) fn staging(&self) -> usize {
        erts_staging_code_ix()
    }

    /// Makes the staging index active and opens the next one for staging.
    // Port of erts/emulator/beam/code_ix.c:142-171 (erts_commit_staging_code_ix), OTP-29.1.1.
    fn commit_indexes(&self) {
        let _exports = crate::export::table().write_lock();
        let _funs = crate::erl_fun::table().write_lock();
        let _records = arinsal_term::record_table::table().write_lock();
        let ix = self.staging();
        set_active_code_ix(ix);
        the_staging_code_index.store(((ix + 1) % ERTS_NUM_CODE_IX) as u32, Ordering::Release);
    }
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
    code: Arc<CodeIndexes>,
    module_entries_at_start: usize,
    ended: bool,
    /// The open stage can only be written by the thread that seized it.
    _owner: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// A staging area after `erts_end_staging_code_ix`. The staging code index stays inactive until
/// [`CodeIndexes::commit_ended`].
#[must_use = "an ended staging area is committed by `commit` or by `commit_code_ix`"]
pub(crate) struct EndedStaging {
    code: Arc<CodeIndexes>,
}

impl EndedStaging {
    /// `erts_commit_staging_code_ix`, for a stager that has thread progress blocked or runs
    /// before the scheduler threads.
    pub(crate) fn commit(self) {
        self.code.commit_ended();
    }
}

impl Staging {
    /// Appends a module image to the ranges of the staging index.
    // Port of erts/emulator/beam/beam_ranges.c:194-219 (erts_update_ranges), OTP-29.1.1.
    pub(crate) fn add_code_range(&self, range: crate::beam_ranges::Range) {
        let index = self.ix();
        RANGES.push_staging(index, index == self.code.active(), range);
    }

    /// The staging code index (`erts_staging_code_ix`).
    pub(crate) fn ix(&self) -> usize {
        self.code.staging()
    }

    /// Ends staging without committing (`erts_end_staging_code_ix`): running code keeps the
    /// active code index until the commit. The stager keeps the process-based code
    /// modification permission until then, as in code_ix.c.
    // Port of erts/emulator/beam/code_ix.c:131-140 (erts_end_staging_code_ix), OTP-29.1.1.
    pub(crate) fn end(mut self) -> EndedStaging {
        crate::beam_catches::beam_catches_end_staging(true);
        self.code
            .modules
            .end_staging(self.ix(), self.module_entries_at_start, true);
        RANGES.end_staging(self.code.active(), self.ix());
        self.ended = true;
        EndedStaging {
            code: Arc::clone(&self.code),
        }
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
            self.code
                .modules
                .end_staging(self.ix(), self.module_entries_at_start, false);
        }
    }
}

static CODE_IX: OnceLock<Arc<CodeIndexes>> = OnceLock::new();

/// The process's code indexes. Port of erts/emulator/beam/code_ix.c (the_active_code_index,
/// the_staging_code_index, and the per-index tables): one set per OS process.
pub(crate) fn global() -> &'static Arc<CodeIndexes> {
    CODE_IX.get_or_init(|| {
        // Export table initialization needs the stubs produced by beamasm_init.
        crate::beam_jit_main::beamasm_init();
        crate::export::init_export_table();
        Arc::new(CodeIndexes::new())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_term::{Atom, global_atoms};
    use similar_asserts::assert_eq;

    fn module_atom(name: &str) -> Atom {
        global_atoms().intern(name).unwrap()
    }

    fn initialized_indexes() -> Arc<CodeIndexes> {
        let code = private_indexes();
        code.start_staging(0).end().commit();
        code
    }

    #[test]
    fn commit_rotates_through_the_code_indexes() {
        let indexes = private_indexes();
        assert_eq!((indexes.active(), indexes.staging()), (0, 0));
        indexes.commit_indexes();
        assert_eq!((indexes.active(), indexes.staging()), (0, 1));
        indexes.commit_indexes();
        assert_eq!((indexes.active(), indexes.staging()), (1, 2));
        indexes.commit_indexes();
        assert_eq!((indexes.active(), indexes.staging()), (2, 0));
        assert_eq!(process_code_ix(false), 2);
        assert_eq!(process_code_ix(true), ERTS_SAVE_CALLS_CODE_IX);
    }

    #[test]
    fn save_calls_overrides_the_active_index_the_way_process_main_does() {
        let indexes = private_indexes();
        indexes.commit_indexes();
        similar_asserts::assert_eq!(process_code_ix(false), indexes.active());
        similar_asserts::assert_eq!(process_code_ix(true), ERTS_SAVE_CALLS_CODE_IX);
    }

    /// A fresh index set: these tests assert exact index and table state, which the process's
    /// own indexes (shared with every other test) do not keep.
    fn private_indexes() -> Arc<CodeIndexes> {
        arinsal_difftest::start_test_allocators();
        crate::beam_jit_main::beamasm_init();
        Arc::new(CodeIndexes::new())
    }

    #[test]
    fn staged_changes_become_active_only_on_commit() {
        let code = initialized_indexes();
        let module = module_atom("staged_mod");
        let (active, staging_ix) = (code.active(), code.staging());
        let staging = code.start_staging(0);
        assert_eq!(staging.ix(), staging_ix);
        let staged = code.modules.put(module, staging_ix);
        // Running code still sees the active index without the change.
        assert!(code.modules.get(module, active).is_none());
        assert_eq!(code.active(), active);
        staging.end().commit();
        assert_eq!(code.active(), staging_ix);
        let published = code.modules.get(module, staging_ix).unwrap();
        assert!(std::ptr::eq(published, staged));
        // A reader holding the previous generation keeps its consistent view.
        assert!(code.modules.get(module, active).is_none());
        // The next staging area starts from the new active tables.
        let next = code.start_staging(0);
        let next_entry = code.modules.get(module, next.ix()).unwrap();
        assert_eq!(next_entry.module, module);
        assert!(!std::ptr::eq(next_entry, published));
        next.abort();
    }

    #[test]
    fn export_staging_shares_objects_and_keeps_stubs_on_abort() {
        let code = initialized_indexes();
        let mfa = (module_atom("staged_export"), module_atom("call"), 2);
        let template = crate::export::export_template(mfa);
        let staging = code.start_staging(0);
        let export = crate::export::export_entry_or_stub(&template);
        assert!(crate::export::active_export_entry(mfa).is_none());
        assert!(std::ptr::eq(
            crate::export::find_export_entry(&template, staging.ix()).unwrap(),
            export,
        ));
        staging.abort();

        let staging = code.start_staging(0);
        assert!(std::ptr::eq(
            crate::export::export_entry_or_stub(&template),
            export
        ));
        staging.end().commit();
        assert!(std::ptr::eq(
            crate::export::active_export_entry(mfa).unwrap(),
            export
        ));

        let staging = code.start_staging(0);
        assert!(std::ptr::eq(
            crate::export::find_export_entry(&template, staging.ix()).unwrap(),
            export,
        ));
    }

    #[test]
    fn repeated_fun_stub_hits_keep_active_tables_published_in_place() {
        let code = initialized_indexes();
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
        let staging = code.start_staging(0);
        let canonical = crate::erl_fun::table().upsert(&candidate);
        staging.end().commit();
        let entries = crate::erl_fun::table().len(code.active());
        let bytes = crate::erl_fun::erts_fun_entries_sz();

        for _ in 0..100_000 {
            let result = crate::erl_fun::table().upsert(&candidate);
            assert!(std::ptr::eq(canonical, result));
        }
        assert_eq!(crate::erl_fun::table().len(code.active()), entries);
        assert_eq!(crate::erl_fun::erts_fun_entries_sz(), bytes);
    }

    #[test]
    fn only_a_commit_rotates_the_code_indexes() {
        let code = initialized_indexes();
        let module = module_atom("barrier_mod");
        let staging = code.start_staging(0);
        let staged = code.modules.put(module, staging.ix());
        let ended = staging.end();
        // Ended but not committed: the code barrier has not passed yet.
        assert_eq!((code.active(), code.staging()), (0, 1));
        assert!(code.modules.get(module, code.active()).is_none());
        ended.commit();
        assert!(std::ptr::eq(
            code.modules.get(module, code.active()).unwrap(),
            staged
        ));
        let active = code.active();
        drop(code.start_staging(0));
        assert_eq!(code.active(), active);
    }

    #[test]
    fn aborted_staging_changes_nothing() {
        let code = initialized_indexes();
        let module = module_atom("aborted_mod");
        let (active, staging_ix) = (code.active(), code.staging());
        let staging = code.start_staging(0);
        code.modules.put(module, staging_ix);
        staging.abort();
        assert_eq!((code.active(), code.staging()), (active, staging_ix));
        assert!(code.modules.get(module, active).is_none());
        // A later staging area does not see the aborted change either.
        let staging = code.start_staging(0);
        assert!(code.modules.get(module, staging.ix()).is_none());
        drop(staging);
    }
}
