//! Code indexes: the active and staging generations of a node's code tables.
//!
//! Port of erts/emulator/beam/code_ix.c and code_ix.h, OTP-29.1.1. Every table erts keeps per
//! code index has a slot here. [`CodeTables`] holds the module, export and fun tables.
//! Readers use the tables of
//! `erts_active_code_ix()`; a loader holding the code modification permission copies the
//! active tables into the staging index, changes them there, and a commit makes them active,
//! so a running process sees either the old or the new generation of every table, never a mix.
//! Native code calls an export through `addresses[active_code_ix]`; a process saving calls
//! runs with `ERTS_SAVE_CALLS_CODE_IX`, whose address of every export is the save_calls
//! dispatch fragment.

use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub(crate) mod raw;
use raw::{RANGES, RawSlot, RetireOp};
pub(crate) use raw::{later_data, magic_from_later_data, magic_payload as raw_magic_payload};

use crate::Process;
use crate::load::CodeTables;
use crate::process::Runtime;
use arinsal_sched::{ErtsThrPrgrLaterOp, ProcRef, psflg, pxsflg};
use arinsal_term::FunEntry;

pub(crate) use arinsal_term::{ERTS_NUM_CODE_IX, ERTS_SAVE_CALLS_CODE_IX};

/// Identity of one published version of a code index's tables. Interpreter caches (resolved
/// imports, fun dispatch, return addresses) are only valid for the generation they were made
/// in; generations never repeat, across nodes too, because modules outlive the tables that
/// loaded them.
pub(crate) fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The code modification permission and the staging area it guards.
#[derive(Default)]
struct Permission {
    owner: Option<std::thread::ThreadId>,
    depth: usize,
    /// The staging index's tables while staging is open (`erts_start_staging_code_ix` to
    /// `erts_end_staging_code_ix`).
    work: Option<CodeTables>,
    /// A staging area ended (`erts_end_staging_code_ix`) and waits for its code barrier before
    /// the commit; `work` holds its tables until then.
    ended: bool,
}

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
    aux_owner: Option<usize>,
    queue: raw::CodePermissionQueue,
}

enum CodePermissionWaiter {
    Process(ProcRef<Process>),
    Auxiliary {
        key: usize,
        work: Arc<dyn Fn() + Send + Sync>,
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
    fn try_seize(&self, c_p: &mut Process) -> bool {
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
    fn try_seize_aux(&self, key: usize, work: Arc<dyn Fn() + Send + Sync>) -> bool {
        let mut perm = self.lock.lock().unwrap();
        if perm.seized {
            if perm.aux_owner == Some(key) {
                return true;
            }
            perm.queue
                .push(CodePermissionWaiter::Auxiliary { key, work });
            return false;
        }
        perm.seized = true;
        perm.aux_owner = Some(key);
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
                            perm.owner =
                                Some((&*waiter as *const arinsal_sched::Process<Process>) as usize);
                        }
                        scheduler.erts_resume_process_locked(&waiter, &mut status);
                    }
                }
                CodePermissionWaiter::Auxiliary { key, work } => {
                    perm.seized = true;
                    perm.aux_owner = Some(key);
                    let scheduler_id =
                        arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
                            esdp.scheduler_id()
                                .expect("permission release runs on a normal scheduler")
                        })
                        .expect("permission release runs on a scheduler");
                    scheduler.erts_schedule_misc_aux_work(scheduler_id, move || work());
                }
            }
        }
    }
}

/// Seize code modification permission or suspend the caller in its FIFO.
// Port of erts/emulator/beam/code_ix.c:378 (erts_try_seize_code_mod_permission), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission(c_p: &mut Process) -> bool {
    c_p.runtime.code.code_mod_permission.try_seize(c_p)
}

/// Seize code modification permission from an auxiliary job.
// Port of erts/emulator/beam/code_ix.c:363 (erts_try_seize_code_mod_permission_aux), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission_aux(
    runtime: &Runtime,
    key: usize,
    work: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    runtime.code.code_mod_permission.try_seize_aux(key, work)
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

/// `erts_atomic32_t the_active_code_index` (code_ix.c): the code index every scheduler runs
/// with. JIT code reads it by symbol (`emit_leave_runtime<eCodeIndex>`, the export and fun
/// call sequences), so it has erts' name and C layout (`AtomicU32` is a `u32`).
// Port of erts/emulator/beam/code_ix.c:38-39 (the_active_code_index), OTP-29.1.1.
#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
pub static the_active_code_index: AtomicU32 = AtomicU32::new(0);

/// `erts_atomic32_t the_staging_code_index` (code_ix.c).
// Port of erts/emulator/beam/code_ix.c:38-39 (the_staging_code_index), OTP-29.1.1.
#[allow(non_upper_case_globals)]
static the_staging_code_index: AtomicU32 = AtomicU32::new(0);

/// The node's code index state; the active and staging indexes are the globals
/// [`the_active_code_index`] and `the_staging_code_index`, as in code_ix.c.
pub(crate) struct CodeIndexes {
    /// `module_tables[ERTS_NUM_CODE_IX]` and the export and fun tables of each code index.
    tables: [RawSlot<CodeTables>; ERTS_NUM_CODE_IX],
    /// Installed when the owning runtime creates its scheduler; boot-time replacements wait here.
    retire_hook: OnceLock<Box<dyn Fn(RetireOp) + Send + Sync>>,
    /// Boot and no-progress replacements stay owned here until scheduler progress resumes or the
    /// code indexes shut down; before scheduler creation there can be no concurrent table reader.
    pending_retired: Mutex<Vec<RetireOp>>,
    code_mod_permission: CodePermission,
    code_stage_permission: CodePermission,
    permission: Mutex<Permission>,
    released: Condvar,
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
        let initial = Arc::new(CodeTables::new());
        crate::beam_catches::beam_catches_init();
        Self {
            tables: std::array::from_fn(|_| RawSlot::new(Arc::clone(&initial))),
            retire_hook: OnceLock::new(),
            pending_retired: Mutex::new(Vec::new()),
            code_mod_permission: CodePermission::new(pxsflg::HANDOVER_CODE_MOD_PERM),
            code_stage_permission: CodePermission::new(pxsflg::HANDOVER_CODE_STAGE_PERM),
            permission: Mutex::default(),
            released: Condvar::new(),
            coverage_mode: Mutex::new(arinsal_loader::CoverageMode::None),
            barrier: ErtsCodeBarrier::new(),
            commit_stager: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// The tables of `erts_active_code_ix()`.
    pub(crate) fn active_tables(&self) -> Arc<CodeTables> {
        // These owned snapshots are used by a few non-scheduler callers too. Serialize the
        // pointer-to-Arc increment with code publication for those readers.
        self.seize(true);
        let tables = self.tables[self.active()].clone_arc();
        self.release();
        tables
    }

    /// Reads the tables visible to a process running `code_ix` without a reader lock.
    // Port of erts/emulator/beam/code_ix.c:51-79 (code-indexed module and export tables), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn with_tables_for_code_ix<R>(
        &self,
        code_ix: usize,
        read: impl FnOnce(&CodeTables) -> R,
    ) -> Option<R> {
        let table_ix = if code_ix == ERTS_SAVE_CALLS_CODE_IX {
            self.active()
        } else {
            code_ix
        };
        self.tables.get(table_ix).map(|tables| tables.read(read))
    }

    fn store_slot(&self, ix: usize, tables: Arc<CodeTables>) {
        self.store_raw_slot(&self.tables[ix], tables);
    }

    fn store_raw_slot<T>(&self, slot: &RawSlot<T>, value: Arc<T>) {
        if let Some(retired) = slot.store(value) {
            self.retire(retired);
        }
    }

    /// Install the runtime's progress queue and release any pre-scheduler boot replacements.
    pub(crate) fn set_retire_hook(&self, hook: impl Fn(RetireOp) + Send + Sync + 'static) {
        let mut pending = self
            .pending_retired
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let _ = self.retire_hook.set(Box::new(hook));
        if let Some(hook) = self.retire_hook.get() {
            for retired in pending.drain(..) {
                hook(retired);
            }
        }
    }

    fn retire(&self, retired: RetireOp) {
        let mut pending = self
            .pending_retired
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(hook) = self.retire_hook.get() {
            drop(pending);
            hook(retired);
        } else {
            pending.push(retired);
        }
    }

    /// Read the active export table without loading the unrelated module-range table.
    // Port of erts/emulator/beam/code_ix.h (`erts_active_code_ix`) and export.c
    // (`erts_find_export_entry` reads only the active export table), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn with_active_tables<R>(&self, read: impl FnOnce(&CodeTables) -> R) -> R {
        let index = self.active();
        self.tables[index].read(read)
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

    /// Takes the staging tables for this thread, waiting while another thread holds them.
    /// While an ended staging area waits for its commit only callers that change code in
    /// place (`join_ended`) get them: a new staging area waits for that commit, which is made
    /// once the stager's code barrier passed, never by another thread on its behalf.
    /// Returns whether this thread already held them.
    // Port of erts/emulator/beam/code_ix.c:214-290 (try_seize_code_permission), OTP-29.1.1.
    // Processes queue on the process-based code modification permission
    // (natives/code.rs) before they get here; this only orders the threads that run them.
    fn seize(&self, join_ended: bool) -> bool {
        let me = std::thread::current().id();
        let mut permission = self.lock_permission();
        loop {
            match permission.owner {
                Some(owner) if owner == me => {
                    permission.depth += 1;
                    return true;
                }
                None if join_ended || !permission.ended => {
                    permission.owner = Some(me);
                    permission.depth = 1;
                    return false;
                }
                _ => {
                    // The thread that runs a queued process still waits here for the owner
                    // thread or for an ended staging area's commit, which happens only
                    // after its stager's code barrier. The waiting thread must not hold back that
                    // thread progress, and drops the permission lock before re-entering it.
                    // Port of erts/emulator/beam/erl_thr_progress.c:884-913
                    // (erts_thr_progress_prepare_wait / finalize_wait), OTP-29.1.1.
                    // The wait deactivates this thread first, which can park it for a thread
                    // that blocks progress: the permission lock must not be held across that,
                    // so the wait relocks and rechecks the state under the lock.
                    drop(permission);
                    arinsal_sched::thread_progress_wait(|| {
                        let guard = self.lock_permission();
                        let free = match guard.owner {
                            Some(owner) => owner == me,
                            None => join_ended || !guard.ended,
                        };
                        if !free {
                            drop(
                                self.released
                                    .wait(guard)
                                    .unwrap_or_else(|error| error.into_inner()),
                            );
                        }
                    });
                    permission = self.lock_permission();
                }
            }
        }
    }

    fn release(&self) {
        let mut permission = self.lock_permission();
        permission.depth = permission.depth.saturating_sub(1);
        if permission.depth == 0 {
            permission.owner = None;
            // The tables of an ended staging area stay until its commit.
            if !permission.ended {
                permission.work = None;
            }
            drop(permission);
            self.released.notify_all();
        }
    }

    fn lock_permission(&self) -> std::sync::MutexGuard<'_, Permission> {
        self.permission
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Opens the staging area: the active tables are copied to the staging code index, where
    /// the returned guard's changes stay invisible to running code until it is ended and
    /// committed. Staging areas do not nest, as in erts.
    // Port of erts/emulator/beam/code_ix.c:120-129 (erts_start_staging_code_ix), module.c
    // (module_start_staging) and export.c:277-280 (export_start_staging), OTP-29.1.1.
    pub(crate) fn start_staging(self: &Arc<Self>, num_new: usize) -> Staging {
        let nested = self.seize(false);
        debug_assert!(!nested, "erts_start_staging_code_ix does not nest");
        crate::beam_catches::beam_catches_start_staging();
        let mut copy = CodeTables::clone(&self.active_tables());
        // Port of erts/emulator/beam/module.c:270-308 (`copy_module` /
        // `module_start_staging`), OTP-29.1.1: each code index has its own `Module`
        // objects; `curr` / `old` / `on_load` are copied from active onto them.
        copy.loaded = copy.loaded.unique();
        copy.stage_fun_entries(self.active(), self.staging());
        crate::export::export_start_staging(&copy, self.active(), self.staging());
        self.lock_permission().work = Some(copy);
        self.stage_code_ranges(num_new);
        Staging {
            code: Arc::clone(self),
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
        let mut permission = self.lock_permission();
        // A thread changing code in place also changes the ended tables: wait for it.
        while permission.owner.is_some() {
            permission = self
                .released
                .wait(permission)
                .unwrap_or_else(|error| error.into_inner());
        }
        if !std::mem::take(&mut permission.ended) {
            return;
        }
        let tables = permission.work.take();
        // Commit under the lock: no thread may copy the active tables into a new staging
        // area before they are the committed ones.
        if let Some(tables) = tables {
            self.commit_tables(tables);
        }
        drop(permission);
        self.released.notify_all();
    }

    /// Publishes `tables` as the staging code index's tables and makes that index active.
    // Port of erts/emulator/beam/code_ix.c:142-171 (erts_commit_staging_code_ix), OTP-29.1.1.
    fn commit_tables(&self, mut tables: CodeTables) {
        tables.generation = next_generation();
        let tables = Arc::new(tables);
        self.store_slot(self.staging(), Arc::clone(&tables));
        self.commit_indexes();
        // The oldest code index is only read again once staging copies into it.
        self.store_slot(self.staging(), tables);
        // code_ix.c:169: tracer callbacks resolve again from the new current instance.
        crate::natives::nif::invalidate_tracer_callbacks();
    }

    /// Changes the active tables in place under the code modification permission, the way
    /// erts updates fields of the active index's entries that need no new code index: purging
    /// old code (beam_bif_load.c:2112-2330), binding a NIF library to the current instance
    /// (erl_nif.c:4748) and export stubs (export.c:228-242). Inside this thread's own staging
    /// area the change goes to the staging tables, which it commits next.
    pub(crate) fn update_active<R>(&self, mut change: impl FnMut(&mut CodeTables) -> R) -> R {
        let nested = self.seize(true);
        let (work, ended) = {
            let mut permission = self.lock_permission();
            let ended = permission.ended;
            (
                (nested || ended).then(|| permission.work.take()).flatten(),
                ended,
            )
        };
        let result = match work {
            Some(mut work) if !ended => {
                let result = change(&mut work);
                self.lock_permission().work = Some(work);
                result
            }
            work => {
                let mut tables = self.tables[self.active()].read(CodeTables::clone);
                let result = change(&mut tables);
                self.publish_everywhere(tables);
                // An ended staging area commits a copy of the active tables made before this
                // change: it takes the change too.
                if let Some(mut work) = work {
                    change(&mut work);
                    self.lock_permission().work = Some(work);
                }
                result
            }
        };
        self.release();
        result
    }

    /// Inserts or finds a local fun stub in the active or in-flight staged fun table.
    // Port of erts/emulator/beam/erl_fun.c:299-309 (erts_fun_entry_get_or_make_stub), OTP-29.1.1.
    pub(crate) fn intern_fun_entry(&self, candidate: Arc<FunEntry>) -> Arc<FunEntry> {
        let nested = self.seize(true);
        let (work, ended) = {
            let mut permission = self.lock_permission();
            let ended = permission.ended;
            (
                (nested || ended).then(|| permission.work.take()).flatten(),
                ended,
            )
        };
        let result = match work {
            Some(mut work) if !ended => {
                // erts_fun_entry_get_or_make_stub does not modify the table on a hit. Preserve
                // that path before SharedTable's copy-on-write mutation clones the fun table.
                let result = work
                    .find_fun_entry(candidate.as_ref())
                    .unwrap_or_else(|| work.intern_fun_entry(candidate));
                self.lock_permission().work = Some(work);
                result
            }
            mut work => {
                let mut tables = self.tables[self.active()].read(CodeTables::clone);
                let result = if let Some(existing) = tables.find_fun_entry(candidate.as_ref()) {
                    if let Some(staging) = work.as_mut()
                        && staging.find_fun_entry(existing.as_ref()).is_none()
                    {
                        staging.intern_fun_entry(Arc::clone(&existing));
                    }
                    existing
                } else {
                    let candidate = work.as_mut().map_or(candidate.clone(), |staging| {
                        staging.intern_fun_entry(candidate.clone())
                    });
                    let result = tables.intern_fun_entry(candidate);
                    self.store_raw_slot(&self.tables[self.active()], Arc::new(tables));
                    result
                };
                if let Some(mut staging) = work {
                    if staging.find_fun_entry(result.as_ref()).is_none() {
                        staging.intern_fun_entry(Arc::clone(&result));
                    }
                    self.lock_permission().work = Some(staging);
                }
                result
            }
        };
        self.release();
        result
    }

    /// Publishes `tables` changed in place as the active tables. The tables of the other code
    /// indexes are only read again after the next staging area copies the active ones into
    /// them (readers that already hold them keep their own reference), so they take the new
    /// tables too: in erts purged code is freed even though older code indexes still point
    /// at it, and here they must not keep purged code alive.
    fn publish_everywhere(&self, mut tables: CodeTables) {
        tables.generation = next_generation();
        let tables = Arc::new(tables);
        for ix in 0..ERTS_NUM_CODE_IX {
            self.store_slot(ix, Arc::clone(&tables));
        }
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
        the_active_code_index.load(Ordering::Acquire) as usize
    }

    /// `erts_staging_code_ix`.
    pub(crate) fn staging(&self) -> usize {
        erts_staging_code_ix()
    }

    /// Makes the staging index active and opens the next one for staging.
    // Port of erts/emulator/beam/code_ix.c:142-171 (erts_commit_staging_code_ix), OTP-29.1.1.
    fn commit_indexes(&self) {
        let ix = self.staging();
        the_active_code_index.store(ix as u32, Ordering::Release);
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
        the_active_code_index.load(Ordering::Acquire) as usize
    }
}

/// An open staging area (`erts_start_staging_code_ix` .. `erts_end_staging_code_ix`) holding
/// the code modification permission. [`Staging::end`] ends it for a later commit; dropping it
/// without that aborts it (`erts_abort_staging_code_ix`). Nothing commits implicitly.
pub(crate) struct Staging {
    code: Arc<CodeIndexes>,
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

    /// Changes the staging code index's tables.
    pub(crate) fn with<R>(&self, change: impl FnOnce(&mut CodeTables) -> R) -> R {
        // Only the permission holder touches the staging tables, so they are taken out while
        // `change` runs: dropping code inside it may stage export changes of its own.
        let mut work = self
            .code
            .lock_permission()
            .work
            .take()
            .expect("the staging tables exist while staging is open");
        let result = change(&mut work);
        self.code.lock_permission().work = Some(work);
        result
    }

    /// The staging code index (`erts_staging_code_ix`).
    pub(crate) fn ix(&self) -> usize {
        self.code.staging()
    }

    /// Ends staging without committing (`erts_end_staging_code_ix`): running code keeps the
    /// active code index until the commit. The stager keeps the process-based code
    /// modification permission until then; the thread is free for other processes, which may
    /// change code in place but not stage before the commit.
    // Port of erts/emulator/beam/code_ix.c:131-140 (erts_end_staging_code_ix), OTP-29.1.1.
    pub(crate) fn end(mut self) -> EndedStaging {
        crate::beam_catches::beam_catches_end_staging(true);
        RANGES.end_staging(self.code.active(), self.ix());
        {
            let mut permission = self.code.lock_permission();
            debug_assert!(permission.depth == 1 && permission.work.is_some());
            permission.owner = None;
            permission.depth = 0;
            permission.ended = true;
        }
        self.ended = true;
        self.code.released.notify_all();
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
            self.code.release();
        }
    }
}

/// `erts_active_code_ix()` (code_ix.h): one atomic load of [`the_active_code_index`].
// Port of erts/emulator/beam/code_ix.h (erts_active_code_ix), OTP-29.1.1.
#[inline(always)]
pub(crate) fn erts_active_code_ix() -> usize {
    the_active_code_index.load(Ordering::Acquire) as usize
}

/// The index available to the writer holding code modification permission.
// Port of erts/emulator/beam/code_ix.h (erts_staging_code_ix), OTP-29.1.1.
pub(crate) fn erts_staging_code_ix() -> usize {
    the_staging_code_index.load(Ordering::Acquire) as usize
}

/// The code-indexed tables of `code_ix`: `module_tables[code_ix]` (module.c),
/// `export_tables[code_ix]` (export.c) and the fun table. A reader holds the reference while it
/// runs, never across a scheduler thread-progress point; a commit never changes a published
/// generation, it publishes a new one and frees the replaced one after thread progress
/// (code_ix.c erts_commit_staging_code_ix).
// Port of erts/emulator/beam/module.c (erts_get_module reads module_tables[code_ix]) and
// export.c (erts_find_export_entry reads export_tables[code_ix]), OTP-29.1.1.
#[inline(always)]
pub(crate) fn code_tables(code_ix: usize) -> &'static CodeTables {
    let table_ix = if code_ix == ERTS_SAVE_CALLS_CODE_IX {
        erts_active_code_ix()
    } else {
        code_ix
    };
    global().tables[table_ix].get()
}

static CODE_IX: OnceLock<Arc<CodeIndexes>> = OnceLock::new();

/// The process's code indexes. Port of erts/emulator/beam/code_ix.c (the_active_code_index,
/// the_staging_code_index, and the per-index tables): one set per OS process.
pub(crate) fn global() -> &'static Arc<CodeIndexes> {
    CODE_IX.get_or_init(|| {
        // Export table initialization needs the stubs produced by beamasm_init.
        crate::beam_jit_main::beamasm_init();
        Arc::new(CodeIndexes::new())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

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
        let code = private_indexes();
        let before = code.active_tables();
        let (active, staging_ix) = (code.active(), code.staging());
        let staging = code.start_staging(0);
        assert_eq!(staging.ix(), staging_ix);
        staging.with(|tables| {
            tables.loaded.insert("staged_mod", 7);
        });
        // Running code still sees the active index without the change.
        assert!(!code.active_tables().loaded.contains_key("staged_mod"));
        assert_eq!(code.active(), active);
        staging.end().commit();
        assert_eq!(code.active(), staging_ix);
        let after = code.active_tables();
        assert_eq!(after.loaded.get("staged_mod"), Some(&7));
        assert_ne!(after.generation, before.generation);
        // A reader holding the previous generation keeps its consistent view.
        assert!(!before.loaded.contains_key("staged_mod"));
        // The next staging area starts from the new active tables.
        let next = code.start_staging(0);
        assert_eq!(
            next.with(|tables| tables.loaded.get("staged_mod").copied()),
            Some(7)
        );
        next.abort();
    }

    #[test]
    fn repeated_fun_stub_hits_keep_active_tables_published_in_place() {
        let code = private_indexes();
        let candidate = Arc::new(FunEntry {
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
        });
        let canonical = code.intern_fun_entry(Arc::clone(&candidate));
        let tables = &code.tables[code.active()];
        let published = tables.read(std::ptr::from_ref);

        for _ in 0..100_000 {
            let result = code.intern_fun_entry(Arc::clone(&candidate));
            assert!(Arc::ptr_eq(&canonical, &result));
            similar_asserts::assert_eq!(tables.read(std::ptr::from_ref), published);
        }
    }

    #[test]
    fn only_a_commit_rotates_the_code_indexes() {
        let code = private_indexes();
        let staging = code.start_staging(0);
        staging.with(|tables| {
            tables.loaded.insert("barrier_mod", 11);
        });
        let ended = staging.end();
        // Ended but not committed: the code barrier has not passed yet.
        assert_eq!((code.active(), code.staging()), (0, 0));
        assert!(!code.active_tables().loaded.contains_key("barrier_mod"));
        ended.commit();
        assert!(code.active_tables().loaded.contains_key("barrier_mod"));
        let active = code.active();
        drop(code.start_staging(0));
        assert_eq!(code.active(), active);
    }

    #[test]
    fn aborted_staging_changes_nothing() {
        let code = private_indexes();
        let before = code.active_tables();
        let (active, staging_ix) = (code.active(), code.staging());
        let staging = code.start_staging(0);
        staging.with(|tables| {
            tables.loaded.insert("aborted_mod", 1);
        });
        staging.abort();
        assert_eq!((code.active(), code.staging()), (active, staging_ix));
        assert_eq!(code.active_tables().generation, before.generation);
        assert!(!code.active_tables().loaded.contains_key("aborted_mod"));
        // A later staging area does not see the aborted change either.
        let staging = code.start_staging(0);
        assert!(!staging.with(|tables| tables.loaded.contains_key("aborted_mod")));
        drop(staging);
    }

    #[test]
    fn staging_holds_the_code_modification_permission() {
        let code = private_indexes();
        let staging = code.start_staging(0);
        let other = Arc::clone(&code);
        let (sender, receiver) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let staging = other.start_staging(0);
            let seen = staging.with(|tables| tables.loaded.get("first_mod").copied());
            sender.send(seen).unwrap();
        });
        assert!(
            receiver
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err()
        );
        staging.with(|tables| {
            tables.loaded.insert("first_mod", 3);
        });
        staging.end().commit();
        // The second loader stages on top of the first one's committed tables.
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap(),
            Some(3)
        );
        waiter.join().unwrap();
    }

    #[test]
    fn active_updates_keep_the_code_index() {
        let code = private_indexes();
        let before = code.active_tables();
        let (active, staging_ix) = (code.active(), code.staging());
        code.update_active(|tables| {
            tables.loaded.set_old("purged_mod", 4);
        });
        assert_eq!((code.active(), code.staging()), (active, staging_ix));
        let after = code.active_tables();
        assert_eq!(after.loaded.old("purged_mod"), Some(4));
        assert_ne!(after.generation, before.generation);
        // Inside a staging area the update lands in the staging tables.
        let staging = code.start_staging(0);
        code.update_active(|tables| {
            tables.loaded.set_old("staged_purge", 5);
        });
        assert!(!code.active_tables().loaded.has_old("staged_purge"));
        staging.end().commit();
        assert_eq!(code.active_tables().loaded.old("staged_purge"), Some(5));
    }
}
