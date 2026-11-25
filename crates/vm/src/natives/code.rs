//! Code loading and module query natives.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (prepare_loading, finish_loading,
//! has_prepared_code_on_load, delete_module, purge_module, check_process_code,
//! call_on_load is the i_call_on_load_function instruction, finish_after_on_load,
//! beamfile_chunk, beamfile_module_md5, get_debug_info, literal-area collector),
//! OTP-29.1.1.

use crate::code_ix::{code_tables, erts_active_code_ix};
use crate::process::Runtime;
use crate::{CodeMeta, Process, Vm, VmError, exceptions};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::OwnedTerm;
use arinsal_sched::Pid;
use arinsal_sched::{DirtyProcess, LiteralCopyHow, RunCtx, Signal, psflg};
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{MagicBin, Term, TermBuilder, atoms, from_owned, global_atoms, to_owned};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

static WAIT_RELEASE_LITERAL_AREA_SWITCH_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();

/// Initialize the `erts_internal` continuation installed by `init_release_literal_areas`.
// Port of erts/emulator/beam/beam_bif_load.c:1604 (`erts_export_put`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_export_ref(
        &WAIT_RELEASE_LITERAL_AREA_SWITCH_EXPORT,
        "erts_internal",
        "wait_release_literal_area_switch",
        1,
    );
}

fn wait_release_literal_area_switch_export() -> &'static arinsal_term::ExportEntry {
    WAIT_RELEASE_LITERAL_AREA_SWITCH_EXPORT
        .get()
        .copied()
        .expect("wait_release_literal_area_switch export initialized by erl_init")
}

/// The code modification permission of a node.
/// Port of erts/emulator/beam/code_ix.c:52-79 (`struct code_permission`,
/// `code_mod_permission`), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct CodeModPermission {
    seized: bool,
    owner: Option<Pid>,
    aux_owner: Option<usize>,
    /// Processes and aux jobs waiting in code-permission queue order.
    queue: VecDeque<CodePermissionWaiter>,
    /// `ERTS_PXSFLG_HANDOVER_CODE_MOD_PERM`: the waiter given the permission by a release
    /// while it was suspended; its retried BIF call finds it already seized.
    handover: Option<Pid>,
    /// `ERTS_PXSFLG_GC`: processes that are garbage collecting, which a release passes over.
    collecting: HashSet<Pid>,
}

enum CodePermissionWaiter {
    Process(Pid),
    Auxiliary {
        key: usize,
        work: Arc<dyn Fn() + Send + Sync>,
    },
}

#[derive(Default)]
struct CodePermissionRelease {
    processes: Vec<Pid>,
    auxiliary: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn lock(runtime: &Runtime) -> std::sync::MutexGuard<'_, CodeModPermission> {
    runtime
        .code_mod_permission
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Seizes the code modification permission for `pid`. When another process holds it, `pid`
/// is suspended and queued, and the caller must yield and retry its BIF call once resumed.
// Port of erts/emulator/beam/code_ix.c:214-290 (try_seize_code_permission) and 378-386
// (erts_try_seize_code_mod_permission), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission(
    runtime: &Runtime,
    process: &mut Process,
    pid: Pid,
) -> bool {
    let mut perm = lock(runtime);
    if perm.handover == Some(pid) {
        // Given to us as a waiter.
        debug_assert!(perm.seized && perm.owner == Some(pid));
        perm.handover = None;
        return true;
    }
    if !perm.seized {
        perm.seized = true;
        perm.owner = Some(pid);
        perm.aux_owner = None;
        return true;
    }
    debug_assert_ne!(perm.owner, Some(pid));
    if !perm
        .queue
        .iter()
        .any(|waiter| matches!(waiter, CodePermissionWaiter::Process(waiting) if *waiting == pid))
    {
        perm.queue.push_back(CodePermissionWaiter::Process(pid));
    }
    // erl_process.c:14215 visits the code-permission lock only when the handover
    // xstate bit is set. A queued waiter is the same kind of process-local mark:
    // exit removes it from this queue and otherwise skips the lock.
    if !runtime.publish_proc_flag(pid, arinsal_sched::proc_flags::CODE_PERM) {
        perm.queue.retain(
            |waiter| !matches!(waiter, CodePermissionWaiter::Process(waiting) if *waiting == pid),
        );
        return false;
    }
    if process.self_pid() == Some(pid) {
        crate::suspend::suspend_self(process);
    }
    false
}

/// Seizes code modification permission from an aux job, or queues that job like erts does.
// Port of erts/emulator/beam/code_ix.c:363-369 (erts_try_seize_code_mod_permission_aux), OTP-29.1.1.
pub(crate) fn try_seize_code_mod_permission_aux(
    runtime: &Runtime,
    key: usize,
    work: Arc<dyn Fn() + Send + Sync>,
) -> bool {
    let mut permission = lock(runtime);
    if permission.seized && permission.aux_owner == Some(key) {
        return true;
    }
    if !permission.seized {
        permission.seized = true;
        permission.owner = None;
        permission.aux_owner = Some(key);
        return true;
    }
    if !permission.queue.iter().any(
        |waiter| matches!(waiter, CodePermissionWaiter::Auxiliary { key: waiting, .. } if *waiting == key),
    ) {
        permission
            .queue
            .push_back(CodePermissionWaiter::Auxiliary { key, work });
    }
    false
}

/// Releases the code modification permission and hands it to the first eligible waiter.
// Port of erts/emulator/beam/code_ix.c:292-357 (release_code_permission) and 388-391
// (erts_release_code_mod_permission), OTP-29.1.1.
pub(crate) fn release_code_mod_permission(runtime: &Runtime) {
    let resume = lock(runtime).release();
    resume_waiters(runtime, resume.processes);
    schedule_aux_code_permission_work(runtime, resume.auxiliary);
}

fn schedule_aux_code_permission_work(runtime: &Runtime, work: Option<Arc<dyn Fn() + Send + Sync>>) {
    if let Some(work) = work
        && let Ok(scheduler) = runtime.scheduler()
    {
        let scheduler_id = arinsal_sched::current_normal_scheduler().map_or(1, |id| id + 1);
        scheduler.erts_schedule_misc_aux_work(scheduler_id, move || work());
    }
}

impl CodeModPermission {
    /// Returns the waiters to resume: the new owner and the ones passed over while they
    /// garbage collect, which retry after the collection.
    fn release(&mut self) -> CodePermissionRelease {
        self.seized = false;
        self.owner = None;
        self.aux_owner = None;
        let mut resume = CodePermissionRelease::default();
        while !self.seized
            && let Some(waiter) = self.queue.pop_front()
        {
            // Avoid processes doing a potentially long GC: resume them and let them retry
            // after the GC. This only happens when the suspended waiter got a GC signal.
            match waiter {
                CodePermissionWaiter::Process(waiter) => {
                    if !self.collecting.contains(&waiter) {
                        self.seized = true;
                        self.owner = Some(waiter);
                        self.handover = Some(waiter);
                    }
                    resume.processes.push(waiter);
                }
                CodePermissionWaiter::Auxiliary { key, work } => {
                    self.seized = true;
                    self.aux_owner = Some(key);
                    resume.auxiliary = Some(work);
                }
            }
        }
        resume
    }
}

fn resume_waiters(runtime: &Runtime, pids: Vec<Pid>) {
    if pids.is_empty() {
        return;
    }
    // Port of erl_process.c:7305 (resume_process): rcount still above zero means a user
    // suspend remains, and the process is not enqueued.
    let wake: Vec<Pid> = pids
        .into_iter()
        .filter(|pid| runtime.resume_internal(*pid))
        .collect();
    signal_resumed(runtime, &wake);
}

fn signal_resumed(runtime: &Runtime, pids: &[Pid]) {
    let Ok(scheduler) = runtime.scheduler() else {
        return;
    };
    for pid in pids {
        // resume_process calls add2runq immediately (erl_process.c:7305, 6868).
        // The waiter joins its own run queue. That queue's scheduler is woken
        // only if it sleeps. Another scheduler takes the waiter by stealing
        // after it ran out of work, or by wakeup_other past its limit.
        let _ = scheduler.wake(*pid);
    }
}

/// Resumes `pid` after an internal suspend, rescheduling it when no suspend remains.
pub(crate) fn resume_suspended(runtime: &Runtime, pid: Pid) {
    resume_waiters(runtime, vec![pid]);
}

/// Port of erts/emulator/beam/beam_bif_load.c (`erts_schedule_code_barrier` of
/// `committer_state.barrier`, `commit_code_ix`), OTP-29.1.1.
fn schedule_commit_code_ix(
    ctx: &mut RunCtx<'_, crate::Process>,
    runtime: &'static Runtime,
    pid: Pid,
    ended: Option<crate::code_ix::EndedStaging>,
) {
    let ticket = ended.map(|ended| ended.disarm()).unwrap_or(0);
    runtime.code.commit_ticket.store(ticket, Ordering::Release);
    runtime.code.commit_pid.store(pid.data(), Ordering::Release);
    crate::code_ix::erts_schedule_code_barrier_from_ctx(
        ctx,
        &runtime.code.barrier,
        commit_code_ix,
        runtime as *const Runtime as *mut (),
    );
}

fn commit_code_ix(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<Runtime>(data);
    let ticket = runtime.code.commit_ticket.swap(0, Ordering::AcqRel);
    if ticket != 0 {
        runtime.code.commit_ended(ticket);
    }
    release_code_mod_permission(runtime);
    let pid = Pid::from_data(runtime.code.commit_pid.swap(0, Ordering::AcqRel));
    resume_suspended(runtime, pid);
}

/// Gives up a permission handed to `pid` that it has not taken yet, so it goes to the next
/// waiter.
// Port of erts/emulator/beam/code_ix.c:430-445 (erts_reject_code_permissions), OTP-29.1.1.
fn reject_code_permissions(perm: &mut CodeModPermission, pid: Pid) -> CodePermissionRelease {
    if perm.handover == Some(pid) {
        perm.handover = None;
        // The process retries the BIF after GC (erl_gc.c:737). It is not put back on
        // the queue here; the retry queues itself if the permission is still held.
        perm.release()
    } else {
        CodePermissionRelease::default()
    }
}

/// An exiting process leaves the wait queue and gives up a permission it was handed but has
/// not taken yet. A permission it holds stays seized, like in erts.
// Port of erts/emulator/beam/erl_process.c:14215-14218 (erts_continue_exit_process) and
// code_ix.c:319 (release_code_permission skips an exiting waiter), OTP-29.1.1.
pub(crate) fn code_mod_permission_process_exit(process: &Process, pid: Pid) {
    let Some(runtime) = &process.runtime else {
        return;
    };
    let resume = {
        let mut perm = lock(runtime);
        perm.queue.retain(
            |waiter| !matches!(waiter, CodePermissionWaiter::Process(waiting) if *waiting == pid),
        );
        perm.collecting.remove(&pid);
        reject_code_permissions(&mut perm, pid)
    };
    resume_waiters(runtime, resume.processes);
    schedule_aux_code_permission_work(runtime, resume.auxiliary);
}

/// Marks `pid` as garbage collecting (`ERTS_PXSFLG_GC`) until [`code_mod_permission_after_gc`];
/// a permission handed to it but not taken yet goes to the next waiter.
// Port of erts/emulator/beam/erl_gc.c:725-742 (erts_garbage_collect_nobump: set
// ERTS_PXSFLG_GC, erts_reject_code_permissions), OTP-29.1.1.
pub(crate) fn code_mod_permission_before_gc(process: &Process, pid: Pid) {
    let Some(runtime) = &process.runtime else {
        return;
    };
    let resume = {
        let mut perm = lock(runtime);
        perm.collecting.insert(pid);
        reject_code_permissions(&mut perm, pid)
    };
    resume_waiters(runtime, resume.processes);
    schedule_aux_code_permission_work(runtime, resume.auxiliary);
}

/// Clears the `ERTS_PXSFLG_GC` mark of [`code_mod_permission_before_gc`].
pub(crate) fn code_mod_permission_after_gc(process: &Process, pid: Pid) {
    if let Some(runtime) = &process.runtime {
        lock(runtime).collecting.remove(&pid);
    }
}

/// Port of erts/emulator/beam/beam_bif_load.c:50-66 (`purge_state`), OTP-29.1.1.
/// One purge may be prepared at a time; funs into the old instance are "pending
/// purge" until it completes or aborts.
#[derive(Default)]
pub(crate) struct PurgeState {
    /// Old module-instance id + 1 while a purge is prepared, 0 otherwise. Read on
    /// every local fun call, so it lives outside the mutex.
    old_id: std::sync::atomic::AtomicUsize,
    inner: Mutex<PurgeInner>,
    stage_released: std::sync::Condvar,
}

#[derive(Default)]
struct PurgeInner {
    module: Option<String>,
    /// `sprocs`: processes suspended in `erts_code_purger:pending_purge_lambda/3`.
    sprocs: Vec<Pid>,
    /// Global fun-table entries whose active code address is in the old module.
    funs: Vec<std::sync::Arc<arinsal_term::FunEntry>>,
    /// `erts_fun_start_staging` stays seized while pending-purge markers exist.
    holds_stage_permission: bool,
}

/// `static ErtsPurgeState purge_state` of beam_bif_load.c: one per runtime system.
static PURGE_STATE: std::sync::LazyLock<PurgeState> = std::sync::LazyLock::new(PurgeState::default);

/// The runtime system's `purge_state` (beam_bif_load.c).
// Port of erts/emulator/beam/beam_bif_load.c:66 (`purge_state`), OTP-29.1.1.
#[inline]
pub(crate) fn erts_purge_state() -> &'static PurgeState {
    &PURGE_STATE
}

impl PurgeState {
    /// Port of erts/emulator/beam/beam_bif_load.c:1977
    /// (`erts_suspend_process_on_pending_purge_lambda`), OTP-29.1.1.
    /// Returns true when the caller was registered and must suspend itself.
    pub(crate) fn suspend_on_pending_lambda(&self, module: &str, pid: Pid) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.module.as_deref() != Some(module) {
            return false;
        }
        inner.sprocs.push(pid);
        true
    }

    fn is_prepared(&self) -> bool {
        self.inner.lock().unwrap().module.is_some()
    }

    fn is_module(&self, name: &str) -> bool {
        self.inner.lock().unwrap().module.as_deref() == Some(name)
    }

    /// Waits until purge markers no longer prohibit a new code staging area.
    pub(crate) fn wait_for_stage_permission(&self) {
        let mut inner = self.inner.lock().unwrap();
        while inner.holds_stage_permission {
            inner = self
                .stage_released
                .wait(inner)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    /// Acts as a prepared purge with fun entries, for tests of the staging wait.
    #[cfg(test)]
    pub(crate) fn hold_stage_permission_for_test(&self, held: bool) {
        self.inner.lock().unwrap().holds_stage_permission = held;
        self.stage_released.notify_all();
    }

    /// Whether a prepared purge currently holds the code staging permission.
    pub(crate) fn stage_permission_held(&self) -> bool {
        self.inner.lock().unwrap().holds_stage_permission
    }

    // Port of erts/emulator/beam/erl_fun.c:157-189 (fun_purge_foreach,
    // erts_fun_purge_prepare), OTP-29.1.1.
    fn prepare<'a>(
        &self,
        name: &str,
        old: usize,
        code_ix: usize,
        code: Option<std::ops::Range<usize>>,
        entries: impl Iterator<Item = &'a std::sync::Arc<arinsal_term::FunEntry>>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        inner.module = Some(name.to_owned());
        self.old_id.store(old + 1, Ordering::Release);
        if let Some(code) = code {
            for entry in entries {
                if entry.prepare_fun_purge(code_ix, code.clone()) {
                    inner.funs.push(std::sync::Arc::clone(entry));
                }
            }
        }
        inner.holds_stage_permission = !inner.funs.is_empty();
    }

    /// Restores only the active addresses before the abort thread-progress barrier.
    // Port of erts/emulator/beam/erl_fun.c:190-203 (erts_fun_purge_abort_prepare), OTP-29.1.1.
    fn abort_prepare(&self, code_ix: usize) -> bool {
        let inner = self.inner.lock().unwrap();
        for entry in &inner.funs {
            entry.abort_fun_purge_prepare(code_ix);
        }
        !inner.funs.is_empty()
    }

    /// Clears active purge markers before the old code allocation is released.
    // Port of erts/emulator/beam/erl_fun.c:224-239 (erts_fun_purge_complete), OTP-29.1.1.
    fn complete_fun_purge(&self, code_ix: usize) {
        let inner = self.inner.lock().unwrap();
        for entry in &inner.funs {
            entry.complete_fun_purge(code_ix);
        }
    }

    /// Finalizes an aborted or completed purge and returns its suspended processes.
    // Port of erts/emulator/beam/erl_fun.c:205-239 (abort_finalize / purge_complete) and
    // beam_bif_load.c:2010-2036 (finalize_purge_operation), OTP-29.1.1.
    fn finish(&self, aborted: bool, code_ix: usize) -> Vec<Pid> {
        let mut inner = self.inner.lock().unwrap();
        let funs = std::mem::take(&mut inner.funs);
        if aborted {
            for entry in funs {
                entry.abort_fun_purge_finalize(code_ix);
            }
        }
        self.old_id.store(0, Ordering::Release);
        inner.module = None;
        inner.holds_stage_permission = false;
        let pids = std::mem::take(&mut inner.sprocs);
        drop(inner);
        self.stage_released.notify_all();
        pids
    }
}

/// Resume processes suspended on pending-purge lambdas.
/// Port of erts/emulator/beam/beam_bif_load.c:2028-2036 (finalize_purge_operation), OTP-29.1.1.
fn resume_pending_lambda_callers(
    process: &Process,
    _ctx: &mut RunCtx<'_, crate::Process>,
    pids: Vec<Pid>,
) {
    let Some(runtime) = process.runtime else {
        return;
    };
    for pid in pids {
        if runtime.resume_internal(pid) {
            // The signal only reschedules the target; a dead target needs no wake.
            if let Ok(scheduler) = runtime.scheduler() {
                let _ = scheduler.wake(pid);
            }
        }
    }
}

/// `mb->orig_size` of the magic binary `erts_alloc_loader_state` creates:
/// `ERTS_MAGIC_BIN_ORIG_SIZE(sizeof(LoaderState))` for the 64-bit JIT loader, that is the
/// 24-byte magic data offset plus the 568-byte `LoaderState` of beam/jit/load.h.
const LOADER_STATE_MAGIC_ORIG_SIZE: usize = 24 + 568;

// beam_bif_load.c: the prepared-code (LoaderState) magic binary destructor.
arinsal_term::magic_payload!(Prepared => erts_beam_loader_destructor);
struct Prepared {
    bytes: Mutex<Vec<u8>>,
    has_on_load: bool,
    /// Loaded code from `prepare_loading`; taken by the first `finish_loading`.
    module: Mutex<Option<arinsal_loader::Module>>,
    /// BeamAsm output generated by `prepare_loading` and installed by `finish_loading`.
    meta: Mutex<Option<CodeMeta>>,
}

impl Prepared {
    /// Drop the loader state `finish_loading` has already copied into the staged module.
    fn release(&self) {
        *self.bytes.lock().unwrap() = Vec::new();
    }
}

/// `erlang:has_prepared_code_on_load/1`.
// Port of erts/emulator/beam/beam_bif_load.c (has_prepared_code_on_load_1), OTP-29.1.1.
pub(crate) extern "C" fn has_prepared_code_on_load_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [prepared] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    crate::natives::bif::bif_ret(c_p, i, has_prepared_code_on_load(prepared))
}

/// `ERTS_BIF_YIELDn(BIF_TRAP_EXPORT(BIF_x))`: bump remaining reds, then trap to the BIF's
/// own export so the call is retried after the waiter is resumed.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD0..3), OTP-29.1.1.
fn erts_bif_yield(process: &mut Process, bif_number: usize, args: &[Term]) -> VmError {
    crate::bif_traps::vbump_all_reds(process);
    VmError::TrapExport(crate::ExportTrap::new(
        crate::bif_table::trap_export(bif_number),
        args.to_vec(),
    ))
}

/// `ERTS_BIF_YIELD_RETURN`: the loader is resumed with the already-known result.
// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD_RETURN), OTP-29.1.1.
pub(crate) fn erts_bif_yield_return(process: &mut Process, value: Term) -> VmError {
    crate::bif_traps::vbump_all_reds(process);
    VmError::TrapExport(crate::ExportTrap::new(
        crate::natives::sys::bif_return_trap_export(),
        vec![value, Term::atom(atoms::UNDEFINED)],
    ))
}

/// `erts_try_seize_code_load_permission`; on failure `ERTS_BIF_YIELD` to `continuation`.
fn seize_or_yield(
    process: &mut Process,
    pid: Option<Pid>,
    bif_number: usize,
    args: &[Term],
) -> Result<(), VmError> {
    match seize_code_load_permission(process, pid) {
        Ok(()) => Ok(()),
        Err(VmError::Yield) => Err(erts_bif_yield(process, bif_number, args)),
        Err(error) => Err(error),
    }
}

/// `erts_internal:prepare_loading/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_prepare_loading_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_prepare_loading_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<2>(c_p, reg, i, |process, args| {
        prepare(&crate::Vm {}, process, &args)
    })
}

/// `erlang:finish_loading/1`.
// Port of erts/emulator/beam/beam_bif_load.c (finish_loading_1), OTP-29.1.1.
pub(crate) extern "C" fn finish_loading_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched::<1>(c_p, reg, i, |vm, process, ctx, args| {
        finish(vm, process, Some(ctx.esdp()), Some(ctx.pid()), &args)
    })
}

/// `erlang:delete_module/1`.
// Port of erts/emulator/beam/beam_bif_load.c (delete_module_1), OTP-29.1.1.
pub(crate) extern "C" fn delete_module_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_sched::<1>(c_p, reg, i, |_vm, process, ctx, args| {
        delete_module_1_body(process, ctx, &args)
    })
}

/// `erts_internal:purge_module/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_purge_module_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<2>(c_p, reg, i, |_vm, process, ctx, args| {
        purge_module_2_body(process, ctx, &args)
    })
}

/// `erts_internal:check_process_code/1`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_check_process_code_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_check_process_code_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<1>(c_p, reg, i, |process, [module]| {
        let name = module_name(module).ok_or_else(badarg)?;
        let (references, reds) = check_process_code(process, &name);
        process.heap.abi.fcalls = process.heap.abi.fcalls.saturating_sub(reds);
        Ok(Term::atom(if references {
            atoms::TRUE
        } else {
            atoms::FALSE
        }))
    })
}

/// `erts_internal:check_dirty_process_code/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_check_dirty_process_code_2),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_check_dirty_process_code_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<2>(c_p, reg, i, |_vm, process, ctx, args| {
        check_dirty_process_code_2_body(process, ctx, &args)
    })
}

/// `erlang:finish_after_on_load/2`.
// Port of erts/emulator/beam/beam_bif_load.c (finish_after_on_load_2), OTP-29.1.1.
pub(crate) extern "C" fn finish_after_on_load_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<2>(c_p, reg, i, |_vm, process, ctx, args| {
        finish_after_on_load_2_body(process, ctx, &args)
    })
}

/// `erts_internal:beamfile_chunk/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_beamfile_chunk_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_beamfile_chunk_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<2>(c_p, reg, i, |process, args| {
        beamfile_chunk(process, &args)
    })
}

/// `erts_internal:beamfile_module_md5/1`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_beamfile_module_md5_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_beamfile_module_md5_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<1>(c_p, reg, i, |process, [binary]| {
        beamfile_module_md5(process, binary)
    })
}

/// `code:get_debug_info/1`.
// Port of erts/emulator/beam/beam_bif_load.c (code_get_debug_info_1), OTP-29.1.1.
pub(crate) extern "C" fn code_get_debug_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<1>(c_p, reg, i, |process, [module]| {
        get_debug_info(process, module)
    })
}

/// `erts_literal_area_collector:send_copy_request/3`.
// Port of erts/emulator/beam/beam_bif_load.c
// (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_literal_area_collector_send_copy_request_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<3>(c_p, reg, i, |_vm, process, ctx, args| {
        send_copy_request(process, ctx, &args)
    })
}

/// `erts_literal_area_collector:release_area_switch/0`.
// Port of erts/emulator/beam/beam_bif_load.c
// (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_literal_area_collector_release_area_switch_0(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<0>(c_p, reg, i, |_vm, process, ctx, _args| {
        release_area_switch(process, ctx)
    })
}

fn has_prepared_code_on_load(term: Term) -> Result<Term, VmError> {
    // SAFETY: The caller keeps the argument's heap live during this BIF.
    let prepared = unsafe { term.magic_ref() }
        .and_then(|reference| reference.downcast_ref::<Prepared>())
        .ok_or_else(badarg)?;
    Ok(Term::atom(if prepared.has_on_load {
        atoms::TRUE
    } else {
        atoms::FALSE
    }))
}

fn badarg() -> VmError {
    VmError::Trap(exceptions::Trap::error(Term::atom(atoms::BADARG)))
}

fn system_limit() -> VmError {
    VmError::Trap(exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::SYSTEM_LIMIT,
    )))
}

fn list(term: Term) -> Option<Vec<Term>> {
    let mut result = Vec::new();
    // SAFETY: Arguments remain rooted in the calling process heap throughout dispatch.
    let mut iter = unsafe { arinsal_term::ListIter::new(term) };
    result.extend(&mut iter);
    (iter.tail() == Term::NIL).then_some(result)
}

fn make_list(
    process: &mut Process,
    values: impl IntoIterator<Item = Term>,
) -> Result<Term, VmError> {
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
        .list_from_iter(values)
        .map_err(|_| {
            VmError::Trap(exceptions::Trap::error(Term::atom(
                arinsal_term::atoms::SYSTEM_LIMIT,
            )))
        })
}

fn make_tuple(process: &mut Process, values: &[Term]) -> Result<Term, VmError> {
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
        .tuple(values)
        .map_err(|_| {
            VmError::Trap(exceptions::Trap::error(Term::atom(
                arinsal_term::atoms::SYSTEM_LIMIT,
            )))
        })
}

fn info_list(
    process: &mut Process,
    items: impl IntoIterator<Item = Term>,
) -> Result<Term, VmError> {
    make_list(process, items)
}

pub(crate) fn module_info(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let name = module_name(args[0]).ok_or_else(badarg)?;
    let id = code_tables(erts_active_code_ix())
        .loaded
        .get(&name)
        .copied()
        .ok_or_else(badarg)?;
    let module = &code_tables(erts_active_code_ix()).modules[id];
    let meta = code_tables(erts_active_code_ix()).code_meta[id]
        .as_ref()
        .ok_or_else(badarg)?;
    let value = |field: &str, process: &mut Process| -> Result<Term, VmError> {
        match field {
            "module" => Ok(args[0]),
            "exports" => {
                // Port of erts/emulator/beam/erl_bif_info.c:5825 (exported_from_module),
                // OTP-29.1.1. The export index is walked from 0 and consed, which is
                // reverse insertion order. Entries that only exist because something
                // imported them (error-handler trampoline) are not in the export table.
                let exported: std::collections::HashSet<(arinsal_term::Atom, u32)> = module
                    .exports
                    .iter()
                    .map(|export| (export.function_atom, u32::from(export.arity)))
                    .collect();
                let Some(name_atom) = args[0].as_atom() else {
                    return Err(badarg());
                };
                let mut exports = Vec::new();
                for &(module_atom, function_atom, arity) in code_tables(erts_active_code_ix())
                    .exports
                    .order
                    .iter()
                    .rev()
                {
                    if module_atom != name_atom || !exported.contains(&(function_atom, arity)) {
                        continue;
                    }
                    exports.push(make_tuple(
                        process,
                        &[
                            Term::atom(function_atom),
                            Term::small(i64::from(arity)).unwrap(),
                        ],
                    )?);
                }
                info_list(process, exports)
            }
            "functions" => {
                // Port of erts/emulator/beam/erl_bif_info.c:5735 (functions_in_module),
                // OTP-29.1.1. The code header is walked from the end and consed, which
                // is func_info order.
                let mut functions = Vec::with_capacity(module.functions.len());
                for (_, function, arity) in &module.functions {
                    functions.push(make_tuple(
                        process,
                        &[
                            crate::atom_cache::put(function),
                            Term::small(i64::from(*arity)).unwrap(),
                        ],
                    )?);
                }
                info_list(process, functions)
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5772-5805 (nifs_in_module), OTP-29.1.1.
            "nifs" => {
                let mut nifs = Vec::new();
                // `erts_nif_get_funcs(mod->curr.nif)`: the functions of the library entry.
                if let Some(functions) = crate::natives::nif::instance_nif_functions(id) {
                    for (function, arity) in functions {
                        nifs.push(make_tuple(
                            process,
                            &[
                                crate::atom_cache::put(&function),
                                Term::small(i64::from(arity)).unwrap(),
                            ],
                        )?);
                    }
                    return info_list(process, nifs);
                }
                // Natively backed stubs of modules that never ran load_nif are not NIFs in erts.
                let loaded = code_tables(erts_active_code_ix())
                    .loaded_nifs
                    .iter()
                    .any(|key| {
                        key.strip_prefix(&module.name)
                            .is_some_and(|tail| tail.starts_with('#'))
                    });
                for (ordinal, (_, function, arity)) in module.functions.iter().enumerate().rev() {
                    if loaded && module.nif_body(ordinal).is_some() {
                        nifs.push(make_tuple(
                            process,
                            &[
                                crate::atom_cache::put(function),
                                Term::small(i64::from(*arity)).unwrap(),
                            ],
                        )?);
                    }
                }
                info_list(process, nifs)
            }
            "native" => Ok(Term::atom(atoms::FALSE)),
            // Port of erts/emulator/beam/erl_bif_info.c:5817-5823 (native_addresses), OTP-29.1.1.
            "native_addresses" => info_list(process, []),
            // Port of erts/emulator/beam/erl_bif_info.c:5866 (attributes_for_module)
            // and :5889 (compilation_info_for_module), OTP-29.1.1.
            "attributes" | "compile" => {
                let chunk = if field == "attributes" {
                    &meta.beam.attributes
                } else {
                    &meta.beam.compile_info
                };
                let value = chunk
                    .as_ref()
                    .map(|bytes| arinsal_etf::decode(bytes).map_err(|_| badarg()))
                    .transpose()?
                    .unwrap_or(OwnedTerm::Nil);
                let mut heap = ProcessHeapHandle(&mut process.heap);
                from_owned(&value, &mut heap).map_err(|_| badarg())
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5913 (md5_of_module), OTP-29.1.1.
            "md5" => {
                let md5 = meta.md5.ok_or_else(badarg)?;
                let mut heap = ProcessHeapHandle(&mut process.heap);
                from_owned(&OwnedTerm::Binary(md5.to_vec()), &mut heap).map_err(|_| badarg())
            }
            _ => Err(badarg()),
        }
    };
    if args.len() == 2 {
        let field = module_name(args[1]).ok_or_else(badarg)?;
        return value(&field, process);
    }
    let mut pairs = Vec::new();
    // Port of erts/emulator/beam/erl_bif_info.c:5947 (module_info_0), OTP-29.1.1.
    for field in ["module", "exports", "attributes", "compile", "md5"] {
        let field_value = value(field, process)?;
        pairs.push(make_tuple(
            process,
            &[crate::atom_cache::put(field), field_value],
        )?);
    }
    info_list(process, pairs)
}

fn module_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|name| name.to_string())
}

fn prepare(vm: &Vm, process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let Some(name) = args.first().and_then(|arg| module_name(*arg)) else {
        return Err(badarg());
    };
    let Some(owned) = args.get(1).and_then(|term| to_owned(*term).ok()) else {
        return Err(badarg());
    };
    // Move the file bytes out of the decoded term. `OwnedTerm` is `Drop`, so the
    // binary is taken in place instead of cloned and then dropped.
    let mut owned = owned;
    let arinsal_etf::OwnedTerm::Binary(ref mut bytes_slot) = owned else {
        return Err(badarg());
    };
    let bytes = std::mem::take(bytes_slot);
    // Port of erts/emulator/beam/beam_file.c:beamfile_read: the tables; the instructions stay bytes.
    let beam = match arinsal_beam::read(&bytes) {
        Ok(beam) => beam,
        Err(cause) => {
            report_beam_load_error(process, &name, beam_load_reason(&cause));
            let error = make_tuple(
                process,
                &[
                    Term::atom(arinsal_term::atoms::ERROR),
                    Term::atom(arinsal_term::atoms::BADFILE),
                ],
            )?;
            return Ok(error);
        }
    };
    if beam.module != name {
        let error = make_tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::BADFILE),
            ],
        )?;
        return Ok(error);
    }
    // Port of erts/emulator/beam/jit/asm_load.c:1084-1105 (attribute and compile-info
    // chunks must be valid external terms), OTP-29.1.1.
    if [&beam.attributes, &beam.compile_info]
        .into_iter()
        .flatten()
        .any(|chunk| !chunk.is_empty() && arinsal_etf::decode_ext_size(chunk).is_err())
    {
        let error = make_tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::BADFILE),
            ],
        )?;
        return Ok(error);
    }
    // Port of erts/emulator/beam/beam_bif_load.c:150 (prepare_loading_2) and
    // beam_load.c (erts_prepare_loading), OTP-29.1.1: the code is loaded here, so
    // a malformed module is `{error, badfile}` before finish_loading.
    // Static NIF bodies and import classes are bound here, like erts' loader does for the
    // static NIF table (erl_nif.c erts_load_static_nif at load_nif time).
    let mut meta = CodeMeta::from_beam_owned(beam, &bytes);
    // erts has no interpreter form of a module: decode the instructions only for the coverage
    // table and the debugger lines, which are laid out from them.
    if let Err(cause) = vm.decode_for_native_tables(&mut meta.beam) {
        report_beam_load_error(process, &name, beam_load_reason(&cause));
        let error = make_tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::BADFILE),
            ],
        )?;
        return Ok(error);
    }
    let mut module = match vm.prepare_module(&meta.beam, &bytes, meta.md5) {
        Ok(module) => module,
        Err(_) => {
            let error = make_tuple(
                process,
                &[
                    Term::atom(arinsal_term::atoms::ERROR),
                    Term::atom(arinsal_term::atoms::BADFILE),
                ],
            )?;
            return Ok(error);
        }
    };
    vm.intern_prepared_fun_entries(&mut module);
    if let Some(cause) = crate::beam_load::load_code(&mut module, &mut meta) {
        if matches!(
            &cause,
            arinsal_beamjit::CompileError::Parse(message)
                | arinsal_beamjit::CompileError::Assemble(message)
                if message.contains("opcode")
        ) {
            report_beam_load_error(
                process,
                &name,
                BeamLoadReason {
                    line: 436,
                    text: "invalid opcode",
                },
            );
        }
        let error = make_tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::BADFILE),
            ],
        )?;
        return Ok(error);
    }
    if meta.beamasm.is_none() {
        // Port of erts/emulator/beam/beam_load.c:417 (load_code failing): the JIT flavor has
        // no other way to run the module.
        let error = make_tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::BADFILE),
            ],
        )?;
        return Ok(error);
    }
    vm.release_loaded_tables(&mut meta);
    let prepared = Prepared {
        has_on_load: meta
            .beamasm
            .as_ref()
            .and_then(|native| native.on_load_address())
            .is_some(),
        bytes: Mutex::new(bytes),
        module: Mutex::new(Some(module)),
        meta: Mutex::new(Some(meta)),
    };
    // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_prepare_loading_2),
    // OTP-29.1.1: `HAlloc(BIF_P, ERTS_MAGIC_REF_THING_SIZE)` takes a heap fragment when the
    // young heap is full, so no collection happens here. The magic binary charges
    // `orig_size` of `erts_alloc_loader_state` (beam_load.c) to the virtual binary heap.
    let refn = arinsal_sched::unique::ordinary_ref_words(process.next_ref());
    let mut heap = ProcessHeapHandle(&mut process.heap);
    let mut builder = TermBuilder::new(&mut heap);
    let result = builder.magic_ref(MagicBin::with_orig_size_and_refn(
        prepared,
        LOADER_STATE_MAGIC_ORIG_SIZE,
        refn,
    ));
    Ok(result)
}

// Port of erts/emulator/beam/beam_load.c:372-414 (beam_load_report_error), OTP-29.1.1.
fn report_beam_load_error(process: &Process, module: &str, reason: BeamLoadReason) {
    let Some((runtime, pid)) = process.runtime.zip(process.self_pid()) else {
        return;
    };
    let group_leader = process.group_leader_pid(pid).to_term().unwrap_or(Term::NIL);
    let text = format!(
        "beam/beam_load.c({}): Error loading module {}:\n  {}\n",
        reason.line, module, reason.text
    );
    crate::utils::send_error_to_logger_str(runtime, pid, group_leader, &text);
}

#[derive(Clone, Copy)]
struct BeamLoadReason {
    line: u16,
    text: &'static str,
}

fn beam_load_reason(error: &arinsal_beam::BeamError) -> BeamLoadReason {
    let (context, message) = match error {
        arinsal_beam::BeamError::Invalid {
            context, message, ..
        } => {
            if context == "Code" && message.contains("opcode") {
                return BeamLoadReason {
                    line: 436,
                    text: "invalid opcode",
                };
            }
            (context.as_str(), message.as_str())
        }
        arinsal_beam::BeamError::Literal(_) => ("LitT", ""),
    };
    let (line, text) = if context == "IFF" {
        match message
            .strip_prefix("missing ")
            .and_then(|message| message.strip_suffix(" chunk"))
        {
            Some("AtU8" | "Atom") => (148, "missing atom table"),
            Some("Code") => (154, "missing code chunk"),
            Some("ExpT") => (158, "missing export table"),
            Some("ImpT") => (162, "missing import table"),
            _ => (146, "corrupt file header"),
        }
    } else {
        match context {
            "AtU8" | "Atom" => (152, "corrupt atom table"),
            "Code" => (156, "corrupt code chunk"),
            "ExpT" => (160, "corrupt export table"),
            "ImpT" => (164, "corrupt import table"),
            "FunT" => (166, "corrupt lambda table"),
            "Line" => (168, "corrupt line table"),
            value if value.starts_with("LitT") => (170, "corrupt literal table"),
            "LocT" => (172, "corrupt locals table"),
            "Type" => (174, "corrupt type table"),
            "DbgB" => (176, "corrupt BEAM debug information table"),
            "Recs" => (178, "corrupt record table"),
            _ => (146, "corrupt file header"),
        }
    };
    BeamLoadReason { line, text }
}

/// Seizes the code loading permission for the calling process; when another process holds
/// it, the caller is suspended and queued and the returned yield retries the BIF call once
/// the permission is handed over (ERTS_BIF_YIELD to the BIF's own trap export).
// Port of erts/emulator/beam/code_ix.c:407-421 (erts_try_seize_code_load_permission),
// OTP-29.1.1. Arinsal has only the code modification permission: no operation needs the
// staging permission alone while another process holds the modification permission.
fn seize_code_load_permission(process: &mut Process, pid: Option<Pid>) -> Result<(), VmError> {
    let runtime = process.runtime;
    match (runtime, pid) {
        (Some(runtime), Some(pid)) if !try_seize_code_mod_permission(runtime, process, pid) => {
            Err(VmError::Yield)
        }
        _ => Ok(()),
    }
}

/// Port of erts/emulator/beam/code_ix.c:423-427 (erts_release_code_load_permission),
/// OTP-29.1.1.
fn release_code_load_permission(process: &Process, pid: Option<Pid>) {
    if let (Some(runtime), Some(_)) = (&process.runtime, pid) {
        release_code_mod_permission(runtime);
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:340-372 (finish_loading_1), OTP-29.1.1.
fn finish(
    vm: &mut Vm,
    process: &mut Process,
    esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
    pid: Option<Pid>,
    args: &[Term],
) -> Result<Term, VmError> {
    seize_or_yield(
        process,
        pid,
        crate::bif_table::BIF_ERLANG_FINISH_LOADING_1,
        args,
    )?;
    let mut barrier = false;
    let result = finish_stage(vm, process, esdp, pid, args, &mut barrier);
    // A load waiting for its code barrier keeps the permission; commit_code_ix releases it.
    if !barrier {
        release_code_load_permission(process, pid);
    }
    result
}

/// The staging half of `finish_loading/1`; yields when the load is staged and waits for its
/// commit.
fn finish_stage(
    vm: &mut Vm,
    process: &mut Process,
    esdp: Option<&arinsal_sched::ErtsSchedulerData<crate::Process>>,
    pid: Option<Pid>,
    args: &[Term],
    barrier: &mut bool,
) -> Result<Term, VmError> {
    let Some(codes) = args.first().and_then(|term| list(*term)) else {
        return Err(badarg());
    };
    let mut prepared_modules = Vec::with_capacity(codes.len());
    let mut prepared_refs = Vec::with_capacity(codes.len());
    for code in &codes {
        // SAFETY: Each list member is a rooted term in the process heap. The
        // reference stays live until this function returns, so a successful stage
        // can drop the loader state without a second magic-ref borrow.
        let prepared = unsafe { code.magic_ref() }
            .and_then(|reference| reference.downcast_ref::<Prepared>())
            .ok_or_else(badarg)?;
        // Port of erts/emulator/beam/beam_bif_load.c (finish_loading_1): a prepared load that
        // has been finished already is `badarg`.
        let Some(module) = prepared.module.lock().unwrap().take() else {
            return Err(badarg());
        };
        let Some(meta) = prepared.meta.lock().unwrap().take() else {
            return Err(badarg());
        };
        prepared_refs.push(prepared);
        prepared_modules.push((module, meta));
    }
    if prepared_modules.len() > 1
        && prepared_modules.iter().any(|(_, meta)| {
            meta.beamasm
                .as_ref()
                .and_then(|native| native.on_load_address())
                .is_some()
        })
    {
        return Err(VmError::Trap(exceptions::Trap::error(Term::atom(
            arinsal_term::atoms::SYSTEM_LIMIT,
        ))));
    }
    match vm.stage_prepared(prepared_modules) {
        // Port of erts/emulator/beam/beam_bif_load.c:539-571 (staging_epilogue), OTP-29.1.1:
        // after erts_end_staging_code_ix the loader is suspended until every scheduler passed
        // a code barrier, so processes that were already runnable keep running the previous
        // code; commit_code_ix then commits and resumes the loader, which returns the result.
        Ok(staged) => {
            for prepared in prepared_refs {
                prepared.release();
            }
            // The result is known once the modules are staged (exception_list(am_on_load)).
            let res = if staged.on_load.is_empty() {
                Term::atom(arinsal_term::atoms::OK)
            } else {
                let names = make_list(
                    process,
                    staged
                        .on_load
                        .iter()
                        .map(|name| crate::atom_cache::put(name)),
                )?;
                make_tuple(process, &[Term::atom(arinsal_term::atoms::ON_LOAD), names])?
            };
            // Port of erts/emulator/beam/beam_bif_load.c:462-472 and 511-528 (finish_loading_1
            // blocks thread progress when the modules have breakpoints or on_load tracing is
            // enabled; staging_epilogue then commits at once and sets the on_load trace
            // patterns), OTP-29.1.1.
            let blocking = !crate::trace_bp::on_load_patterns_of(process).is_empty()
                || staged
                    .names
                    .iter()
                    .any(|name| crate::trace_bp::module_has_breakpoints(process, name));
            if blocking {
                // Port of erts/emulator/beam/beam_bif_load.c:511-528 (staging_epilogue
                // `is_blocking`: commit while thread progress is blocked, then
                // `erts_blocking_code_barrier`), OTP-29.1.1.
                let publish = |vm: &mut Vm, process: &mut Process| {
                    for name in &staged.names {
                        crate::trace_bp::module_code_changed(process, name);
                    }
                    if let Some(ended) = staged.ended {
                        ended.commit();
                    }
                    for name in staged
                        .names
                        .iter()
                        .filter(|name| !staged.on_load.contains(name))
                    {
                        apply_on_load_patterns(vm, process, name);
                    }
                };
                if let Some(esdp) = esdp {
                    let mut publish = Some(publish);
                    esdp.with_thread_progress_blocked(|| {
                        publish.take().expect("publish runs once")(vm, process);
                        crate::code_ix::erts_blocking_code_barrier();
                    });
                } else {
                    publish(vm, process);
                }
                return Ok(res);
            }
            let (Some(runtime), Some(pid), Some(esdp)) = (process.runtime, pid, esdp) else {
                for name in &staged.names {
                    crate::trace_bp::module_code_changed(process, name);
                }
                if let Some(ended) = staged.ended {
                    ended.commit();
                }
                for name in staged
                    .names
                    .iter()
                    .filter(|name| !staged.on_load.contains(name))
                {
                    apply_on_load_patterns(vm, process, name);
                }
                return Ok(res);
            };
            // Port of erts/emulator/beam/beam_bif_load.c:539-571 (staging_epilogue) and
            // 301-320 (commit_code_ix), OTP-29.1.1: after erts_end_staging_code_ix the loader
            // is suspended until every scheduler passed a code barrier, so processes that were
            // already runnable keep running the previous code; commit_code_ix then commits,
            // releases the permission and resumes the loader, which returns `res` through
            // ERTS_BIF_YIELD_RETURN.
            let ended = staged.ended;
            // Port of erts' staging_epilogue order: queue the barrier before suspending its stager.
            arinsal_sched::RunCtx::with_current(esdp, |ctx| {
                schedule_commit_code_ix(ctx, runtime, pid, ended)
            })
            .expect("finish_loading runs a process on this scheduler");
            crate::suspend::suspend_self(process);
            *barrier = true;
            Err(erts_bif_yield_return(process, res))
        }
        Err(("system_limit", _)) => Err(VmError::Trap(exceptions::Trap::error(Term::atom(
            arinsal_term::atoms::SYSTEM_LIMIT,
        )))),
        Err((reason, modules)) => {
            let names = make_list(
                process,
                modules.iter().map(|name| crate::atom_cache::put(name)),
            )?;
            make_tuple(process, &[crate::atom_cache::put(reason), names])
        }
    }
}

/// Apply every session's `trace_pattern(on_load, ...)` to a freshly loaded module.
// Port of erts/emulator/beam/beam_bif_load.c:944-975 (set_on_load_trace_pattern), OTP-29.1.1.
pub(crate) fn apply_on_load_patterns(vm: &mut Vm, process: &Process, name: &str) {
    let patterns = crate::trace_bp::on_load_patterns_of(process);
    if patterns.is_empty() {
        return;
    }
    let functions = crate::natives::proc::bp_functions(name, "_", None);
    for (session, on_load) in patterns {
        crate::trace_bp::set_trace_pattern(
            process,
            session,
            &functions,
            on_load.match_spec,
            on_load.meta_match_spec,
            crate::trace_bp::BreakOp::Set,
            on_load.flags,
            &on_load.meta_tracer,
        );
    }
    vm.refresh_trace_functions(crate::trace_bp::node_of(process), &functions, false);
}

/// Port of erts/emulator/beam/beam_bif_load.c:593-613 (`erts_check_process_code`):
/// `Module.old` of `erts_get_module(module, erts_active_code_ix())` at check time.
pub(crate) fn check_process_code(process: &mut Process, name: &str) -> (bool, i32) {
    let Some(old) = code_tables(erts_active_code_ix()).loaded.old(name) else {
        return (false, 1);
    };
    let native =
        crate::load::native_code_version(&code_tables(erts_active_code_ix()).code_meta, old);
    let in_native = |address| crate::load::native_code_contains(native.map(Arc::as_ref), address);
    // Port of erts/emulator/beam/beam_bif_load.c:1160-1166, OTP-29.1.1:
    // the current instruction pointer is checked after the two fixed reductions.
    if process.native_pc().is_some_and(in_native) {
        return (true, 2);
    }
    // Port of erts/emulator/beam/beam_bif_load.c (check_process_code:
    // erts_check_nfunc_in_area), OTP-29.1.1.
    if crate::erl_nfunc_sched::erts_check_nfunc_in_area(process, in_native) {
        return (true, 2);
    }
    let stack_words = process.heap.stack_words();
    let references = process.references_code(old, in_native);
    let stack_reds = (stack_words / 32).min((i32::MAX - 3) as usize) as i32;
    (references, 3 + stack_reds)
}

fn beamfile_chunk(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let owned = to_owned(args[0]).map_err(|_| badarg())?;
    let OwnedTerm::Binary(bytes) = &owned else {
        return Err(badarg());
    };
    let Some(chunk) = list(args[1]) else {
        return Err(badarg());
    };
    let Some(id_vec) = chunk
        .iter()
        .map(|byte| {
            byte.as_small()
                .filter(|value| (0..=255).contains(value))
                .map(|value| value as u8)
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Err(badarg());
    };
    let id: Option<[u8; 4]> = id_vec.try_into().ok();
    let Some(id) = id else {
        return Err(badarg());
    };
    let result = arinsal_loader::beamfile_chunk(bytes, id).map_err(|_| badarg())?;
    match result {
        Some(chunk) => {
            let mut heap = ProcessHeapHandle(&mut process.heap);
            from_owned(&OwnedTerm::Binary(chunk), &mut heap).map_err(|_| system_limit())
        }
        None => Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
    }
}

fn beamfile_module_md5(process: &mut Process, binary: Term) -> Result<Term, VmError> {
    let owned = to_owned(binary).map_err(|_| badarg())?;
    let OwnedTerm::Binary(bytes) = &owned else {
        return Err(badarg());
    };
    if arinsal_beam::read(bytes).is_err() {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    }
    let md5 = arinsal_loader::module_uniq(bytes).map_err(|_| badarg())?;
    let mut heap = ProcessHeapHandle(&mut process.heap);
    from_owned(&OwnedTerm::Binary(md5.to_vec()), &mut heap).map_err(|_| system_limit())
}

// Port of erts/emulator/beam/beam_bif_load.c:1275-1450, OTP-29.1.1.
fn get_debug_info(process: &mut Process, module: Term) -> Result<Term, VmError> {
    let name = module_name(module).ok_or_else(badarg)?;
    let id = code_tables(erts_active_code_ix())
        .loaded
        .get(&name)
        .copied()
        .ok_or_else(badarg)?;
    if code_tables(erts_active_code_ix()).modules.get(id).is_none()
        || code_tables(erts_active_code_ix())
            .code_meta
            .get(id)
            .is_none()
    {
        return Err(badarg());
    }
    // The table was decoded at load (erts keeps it in the code header, `BeamCodeHeader::debug`).
    let Some(table) = code_tables(erts_active_code_ix()).code_meta[id]
        .as_ref()
        .and_then(|meta| meta.debug_table.as_ref())
    else {
        return Ok(Term::atom(arinsal_term::atoms::NONE));
    };
    let module = &code_tables(erts_active_code_ix()).modules[id];
    // Items without an `i_debug_line` (never instrumented) have no location and are skipped.
    let mut result = Vec::new();
    for (index, item) in table.iter().enumerate() {
        let Some(line) = module
            .debug_line_items
            .iter()
            .find(|(item, _)| *item as usize == index)
            .map(|(_, line)| *line)
        else {
            continue;
        };
        result.push(OwnedTerm::Tuple(vec![
            OwnedTerm::Int(i64::from(line)),
            item.clone(),
        ]));
    }
    let list = |elems: Vec<OwnedTerm>| OwnedTerm::List {
        elems,
        tail: Box::new(OwnedTerm::Nil),
    };
    let mut heap = ProcessHeapHandle(&mut process.heap);
    from_owned(&list(result), &mut heap).map_err(|_| system_limit())
}

// Port of erts/emulator/beam/beam_bif_load.c:679-745 (delete_module_1), OTP-29.1.1.
fn delete(
    process: &Process,
    name: &str,
) -> Result<(Term, Option<crate::code_ix::EndedStaging>), VmError> {
    enum Outcome {
        NotPurged,
        Undefined,
        Deleted,
    }
    let staging = crate::code_ix::global().start_staging();
    let outcome = staging.with(|tables| {
        if tables.loaded.has_old(name) {
            return Outcome::NotPurged;
        }
        if tables.loaded.make_current_old(name).is_some() {
            crate::load::retract_module_records(name);
            tables.deleted.insert(name.to_owned());
            tables.module_files.remove(name);
            Outcome::Deleted
        } else if tables.known_modules.contains(name) {
            // The module entry remains after purge, so a later delete is still true.
            Outcome::Deleted
        } else {
            Outcome::Undefined
        }
    });
    match outcome {
        Outcome::NotPurged => {
            staging.abort();
            if let (Some(runtime), Some(pid)) = (process.runtime, process.self_pid()) {
                let group_leader = process.group_leader_pid(pid).to_term().unwrap_or(Term::NIL);
                crate::utils::send_error_to_logger_str(
                    runtime,
                    pid,
                    group_leader,
                    &format!(
                        "Module {} must be purged before deleting\n",
                        arinsal_etf::OwnedTerm::Atom(name.to_owned())
                    ),
                );
            }
            Err(badarg())
        }
        Outcome::Undefined => {
            staging.abort();
            Ok((Term::atom(arinsal_term::atoms::UNDEFINED), None))
        }
        Outcome::Deleted => {
            // Port of erts/emulator/beam/beam_bif_load.c:679-720 (delete_module_1 ->
            // delete_code), OTP-29.1.1.
            if let Some(module) = arinsal_term::global_atoms().get(name) {
                staging.with(|tables| crate::export::delete_code(tables, module, staging.ix()));
            }
            crate::trace_bp::module_code_changed(process, name);
            // Port of erts/emulator/beam/beam_bif_load.c (staging_epilogue), OTP-29.1.1:
            // successful nonblocking deletes commit only after the caller's code barrier.
            Ok((Term::atom(arinsal_term::atoms::TRUE), staging.end()))
        }
    }
}

fn module_id_referenced(
    process: &mut Process,
    code_meta: &[Option<std::sync::Arc<crate::load::CodeMeta>>],
    id: usize,
) -> bool {
    let native = crate::load::native_code_version(code_meta, id);
    process.references_code(id, |address| {
        crate::load::native_code_contains(native.map(Arc::as_ref), address)
    })
}

// Port of erts/emulator/beam/beam_bif_load.c:2112-2330 (erts_internal_purge_module_2), OTP-29.1.1.
fn purge(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    name: &str,
    phase: &str,
    args: &[Term],
) -> Result<Term, VmError> {
    let state = crate::natives::code::erts_purge_state();
    match phase {
        "prepare" | "prepare_on_load" if state.is_prepared() => return Err(badarg()),
        "abort" | "complete" if !state.is_module(name) => return Err(badarg()),
        "prepare" | "prepare_on_load" | "abort" | "complete" => {}
        _ => return Err(badarg()),
    }
    // Port of erts/emulator/beam/beam_bif_load.c:2115-2118 and 2235-2238, OTP-29.1.1: the
    // phases that change code wait for the code permission. Arinsal has no separate staging
    // permission, so prepare holds the modification permission only for its own call.
    let seizes = phase != "abort";
    if seizes {
        seize_or_yield(
            process,
            Some(ctx.pid()),
            crate::bif_table::BIF_ERTS_INTERNAL_PURGE_MODULE_2,
            args,
        )?;
    }
    let mut resume = Vec::new();
    // Purging changes the old code of the active code index in place (erts_rwlock_old_code).
    let result = match phase {
        "prepare" | "prepare_on_load" => {
            let old = crate::code_ix::global().update_active(|tables| {
                if phase == "prepare_on_load"
                    && let Some(id) = tables.loaded.take_on_load(name)
                {
                    tables.loaded.set_old(name, id);
                }
                tables.loaded.old(name)
            });
            if let Some(id) = old {
                let code = code_tables(erts_active_code_ix()).code_meta[id]
                    .as_ref()
                    .and_then(|meta| meta.beamasm.as_ref())
                    .map(|native| {
                        let (start, end) = native.code_range();
                        start..end
                    });
                let tables = crate::code_ix::global().active_tables();
                state.prepare(
                    name,
                    id,
                    crate::code_ix::global().active(),
                    code,
                    tables.fun_entries(),
                );
            }
            old.is_some()
        }
        "abort" => {
            let code_ix = crate::code_ix::global().active();
            if state.abort_prepare(code_ix) {
                ctx.block_thread_progress(std::time::Duration::ZERO);
            }
            resume = state.finish(true, code_ix);
            false
        }
        _ => {
            let code_ix = crate::code_ix::global().active();
            state.complete_fun_purge(code_ix);
            // g_code_fix: drop the old version's slot once nothing references it.
            let mut freed = Vec::new();
            let removed = crate::code_ix::global().update_active(|tables| {
                let pending = std::mem::take(&mut *tables.condemned);
                let mut keep = Vec::new();
                for id in pending {
                    if module_id_referenced(process, &tables.code_meta, id) {
                        keep.push(id);
                    } else {
                        freed.extend(tables.release(id));
                    }
                }
                let removed = tables.loaded.take_old(name);
                if let Some(id) = removed {
                    // Port of erts/emulator/beam/beam_bif_load.c:2254-2258, OTP-29.1.1: the
                    // purged instance's NIF library is unloaded even while its slot lingers.
                    crate::natives::nif::unload_instance(id);
                    if module_id_referenced(process, &tables.code_meta, id) {
                        keep.push(id);
                    } else {
                        freed.extend(tables.release(id));
                    }
                }
                *tables.condemned = keep;
                removed.is_some()
            });
            resume = state.finish(false, code_ix);
            // The purge no longer holds the stage permission: free the native code explicitly,
            // under the code modification permission this call holds, then let it drop.
            // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2 complete),
            // OTP-29.1.1.
            for native in freed {
                native.unpublish();
            }
            removed
        }
    };
    if seizes {
        release_code_load_permission(process, Some(ctx.pid()));
    }
    resume_pending_lambda_callers(process, ctx, resume);
    Ok(Term::atom(if result { atoms::TRUE } else { atoms::FALSE }))
}

// Port of erts/emulator/beam/beam_bif_load.c:822-900 (erts_internal_finish_after_on_load_2),
// OTP-29.1.1.
fn finish_on_load(name: &str, keep: bool) -> Result<Term, VmError> {
    finish_after_on_load(name, keep)?;
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

/// erlang:finish_after_on_load/2 for a caller outside any process (`Vm::eval_scheduled`'s
/// `code_server` role); `badarg` when `name` has no pending on_load code.
pub(crate) fn finish_after_on_load(name: &str, keep: bool) -> Result<(), VmError> {
    if !code_tables(erts_active_code_ix()).loaded.has_on_load(name) {
        return Err(badarg());
    }
    let module = arinsal_term::global_atoms().get(name);
    if keep {
        let staging = crate::code_ix::global().start_staging();
        let ix = staging.ix();
        staging.with(|tables| {
            if let Some(module) = module {
                crate::export::finish_after_on_load(tables, module, true, ix);
            }
            if let Some(id) = tables.loaded.take_on_load(name)
                && let Some(previous) = tables.make_current(name, id)
            {
                tables.loaded.set_old(name, previous);
            }
        });
        drop(staging);
    } else if let Some(module) = module {
        let code = crate::code_ix::global();
        crate::export::finish_after_on_load(&code.active_tables(), module, false, code.active());
    }
    Ok(())
}

fn wake_after_code_change(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    result: Result<Term, VmError>,
) -> Result<Term, VmError> {
    if result.is_ok() {
        super::sys::wake_literal_collector(process, ctx.esdp());
    }
    result
}

fn delete_module_1_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    let name = module_name(args[0]).ok_or_else(badarg)?;
    // Port of erts/emulator/beam/beam_bif_load.c:691-694, OTP-29.1.1.
    seize_or_yield(
        process,
        Some(ctx.pid()),
        crate::bif_table::BIF_ERLANG_DELETE_MODULE_1,
        args,
    )?;
    let result = match delete(process, &name) {
        Ok((result, Some(ended))) => {
            if let Some(runtime) = process.runtime {
                let pid = ctx.pid();
                crate::suspend::suspend_self(process);
                schedule_commit_code_ix(ctx, runtime, pid, Some(ended));
                super::sys::wake_literal_collector(process, ctx.esdp());
                return Err(erts_bif_yield_return(process, result));
            }
            ctx.block_thread_progress(std::time::Duration::ZERO);
            ended.commit();
            release_code_load_permission(process, Some(ctx.pid()));
            Ok(result)
        }
        Ok((result, None)) => {
            release_code_load_permission(process, Some(ctx.pid()));
            Ok(result)
        }
        Err(error) => {
            release_code_load_permission(process, Some(ctx.pid()));
            Err(error)
        }
    };
    wake_after_code_change(process, ctx, result)
}

fn purge_module_2_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    let allowed = process
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.reg.whereis_proc_str("erts_code_purger"))
        == Some(ctx.pid());
    if !allowed {
        return Err(notsup());
    }
    let name = module_name(args[0]).ok_or_else(badarg)?;
    let phase = module_name(args[1]).ok_or_else(badarg)?;
    let result = purge(process, ctx, &name, &phase, args);
    wake_after_code_change(process, ctx, result)
}

fn check_dirty_process_code_2_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/beam_bif_load.c:634
    // (erts_internal_check_dirty_process_code_2), OTP-29.1.1.
    // notsup is raised before argument checks when the caller is not a
    // dirty-process signal handler.
    if !dirty_signal_handler(process, ctx.pid()) {
        return Err(notsup());
    }
    let pid = Pid::from_term(args[0]).ok_or_else(badarg)?;
    let name = module_name(args[1]).ok_or_else(badarg)?;
    if pid == ctx.pid() {
        return Ok(Term::atom(arinsal_term::atoms::NORMAL));
    }
    let mut checked = None;
    let atom = match ctx.lock_dirty_process(pid, &mut |target, target_ctx| {
        let exiting = target_ctx
            .proc_state()
            .load(std::sync::atomic::Ordering::Acquire)
            & psflg::EXITING
            != 0;
        checked = Some(if exiting {
            (false, 0)
        } else {
            check_process_code(target, &name)
        });
        true
    }) {
        DirtyProcess::NoProc => atoms::FALSE,
        DirtyProcess::Normal => arinsal_term::atoms::NORMAL,
        DirtyProcess::Busy => crate::atom_cache::put("busy")
            .as_atom()
            .expect("busy is an atom"),
        DirtyProcess::Locked => {
            let (references, reds) = checked.expect("the locked target was checked");
            super::bif::bump_reds(process, reds);
            if references {
                atoms::TRUE
            } else {
                atoms::FALSE
            }
        }
    };
    Ok(Term::atom(atom))
}

fn finish_after_on_load_2_body(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    let name = module_name(args[0]).ok_or_else(badarg)?;
    let keep = args[1].as_atom().ok_or_else(badarg)?;
    if keep != atoms::TRUE && keep != atoms::FALSE {
        return Err(badarg());
    }
    // Port of erts/emulator/beam/beam_bif_load.c:828-831, OTP-29.1.1.
    seize_or_yield(
        process,
        Some(ctx.pid()),
        crate::bif_table::BIF_ERLANG_FINISH_AFTER_ON_LOAD_2,
        args,
    )?;
    let result = finish_on_load(&name, keep == atoms::TRUE);
    release_code_load_permission(process, Some(ctx.pid()));
    result
}

fn notsup() -> VmError {
    VmError::Trap(exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::NOTSUP,
    )))
}

// Port of erts/emulator/beam/beam_bif_load.c:1804 (`BIF_P != erts_literal_area_collector`),
// OTP-29.1.1.
fn literal_collector(process: &Process, pid: Pid) -> bool {
    process
        .runtime
        .as_ref()
        .is_some_and(|runtime| *runtime.literal_collector.lock().unwrap() == Some(pid))
}

// Port of erts/emulator/beam/beam_bif_load.c:1794
// (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
// Persistent-term and purged-module literal areas share the collector queue.
fn release_area_switch(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) -> Result<Term, VmError> {
    if !literal_collector(process, ctx.pid()) {
        return Err(notsup());
    }
    match process.persistent_terms().collector_switch() {
        arinsal_pterm::RlaSwitch::Done => Ok(Term::atom(arinsal_term::atoms::FALSE)),
        arinsal_pterm::RlaSwitch::Publish { new_area } => {
            // publish_new_info (beam_bif_load.c:1830-1861): resume after thread progress, so
            // every scheduler has observed the new area and block index before scanning.
            let runtime = process
                .runtime
                .expect("the literal area collector runs in a runtime");
            ctx.erts_schedule_thr_prgr_later_op(
                rla_resume,
                runtime as *const Runtime as *mut (),
                runtime.literal_area_switch_later_op.as_list_node(),
            );
            crate::suspend::suspend_self(process);
            if new_area {
                // `ERTS_BIF_YIELD_RETURN(BIF_P, am_true)`.
                return Err(erts_bif_yield_return(
                    process,
                    Term::atom(arinsal_term::atoms::TRUE),
                ));
            }
            // `ERTS_VBUMP_ALL_REDS` + `BIF_TRAP0` to this BIF.
            Err(crate::natives::bif::erts_bif_yield(
                process,
                crate::bif_table::BIF_ERTS_LITERAL_AREA_COLLECTOR_RELEASE_AREA_SWITCH_0,
                &[],
            ))
        }
        // `BIF_TRAP1(wait_release_literal_area_switch, BIF_P, am_copy_literals)`.
        arinsal_pterm::RlaSwitch::Wait => Err(VmError::TrapExport(crate::ExportTrap::new(
            wait_release_literal_area_switch_export(),
            vec![Term::atom(arinsal_term::atoms::COPY_LITERALS)],
        ))),
    }
}

/// Resume the collector when `publish_new_info` passes thread progress.
// Port of erts/emulator/beam/beam_bif_load.c:1610 (`rla_resume`), OTP-29.1.1.
fn rla_resume(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<Runtime>(data);
    let pid = (*runtime
        .literal_collector
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner))
    .expect("thread progress is scheduled by the literal area collector");
    resume_suspended(runtime, pid);
}

/// Wake the literal collector after the last blocker of an old block index exits.
// Port of erts/emulator/beam/beam_bif_load.c:1684-1724 (wakeup_literal_area_collector), OTP-29.1.1.
pub(crate) fn wakeup_literal_area_collector(runtime: &'static Runtime) {
    let scheduler = runtime
        .scheduler()
        .expect("literal release unblocks after scheduler initialization");
    let sched_id = arinsal_sched::current_normal_scheduler().map_or(1, |worker| worker + 1);
    scheduler.erts_schedule_misc_aux_work(sched_id, move || {
        let pid = (*runtime
            .literal_collector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
        .expect("a zero release counter has a literal collector");
        let message =
            crate::process::Message::copy_from(Term::atom(arinsal_term::atoms::COPY_LITERALS))
                .expect("copy_literals is an immediate message");
        let scheduler = runtime
            .scheduler()
            .expect("literal collector wakeup runs after scheduler initialization");
        let _ = scheduler.send(Term::NIL, pid, message);
    });
}

// Port of erts/emulator/beam/beam_bif_load.c:1750
// (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
// The collector owns the area selection; each request names its active area.
fn send_copy_request(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    if !literal_collector(process, ctx.pid()) {
        return Err(notsup());
    }
    if Pid::from_term(args[0]).is_none() {
        return Err(badarg());
    }
    let how = module_name(args[2]).ok_or_else(badarg)?;
    if !matches!(how.as_str(), "init" | "check_gc" | "need_gc") {
        return Err(badarg());
    }
    let how = match how.as_str() {
        "init" => LiteralCopyHow::Init,
        "check_gc" => LiteralCopyHow::CheckGc,
        "need_gc" => LiteralCopyHow::NeedGc,
        _ => return Err(badarg()),
    };
    let Some(area_id) = process.persistent_terms().collector_area() else {
        return Err(notsup());
    };
    let target = Pid::from_term(args[0]).expect("validated pid");
    let request = crate::process::Message::literal_copy_request(args[1], how, target)?;
    // Port of erts/emulator/beam/beam_bif_load.c:1750 (erts_literal_area_collector_send_copy_request_3):
    // `init` is the ERTS_SIG_Q_OP_CLA signal, `check_gc` / `need_gc` schedule a system task
    // (erts_schedule_cla_gc) at the target's user priority.
    let signal_result = if how == LiteralCopyHow::Init {
        ctx.signal(
            target,
            Signal::LiteralAreaCopy(Box::new(arinsal_sched::LiteralAreaCopyRequest {
                area_id,
                request,
                how,
                requester: ctx.pid(),
                yield_data: None,
            })),
        )
        .is_ok()
    } else {
        let priority = ctx
            .process_priority(target)
            .unwrap_or(arinsal_sched::Priority::Normal);
        let op = crate::signals::RemoteOp::CopyLiteralArea {
            area_id,
            request,
            how,
        };
        let requester = ctx.pid();
        matches!(
            crate::signals::submit_sys_task(process, ctx, requester, target, op, priority)?,
            crate::signals::Submit::Sent
        )
    };
    if !signal_result {
        super::sys::reply_failed_literal_area_request(process, ctx, args[1], how, target)?;
    }
    Ok(Term::atom(arinsal_term::atoms::OK))
}

fn dirty_signal_handler(process: &Process, pid: Pid) -> bool {
    let Some(runtime) = process.runtime.as_ref() else {
        return false;
    };
    runtime.dirty_signal_handlers.lock().unwrap().contains(&pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::natives::erl_bif_coverage::{coverage_mode_from, get_coverage, reset_coverage};
    use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
    use arinsal_loader::CoverageMode;

    fn loaded(vm: &mut Vm, bytes: &[u8]) -> OwnedTerm {
        loaded_many(vm, &[bytes])
    }

    fn loaded_many(vm: &mut Vm, binaries: &[&[u8]]) -> OwnedTerm {
        let mut process = Process::new();
        let mut prepared_count = 0usize;
        for bytes in binaries {
            let beam = arinsal_beam::parse(bytes).unwrap();
            let binary = {
                let mut heap = ProcessHeapHandle(&mut process.heap);
                from_owned(&OwnedTerm::Binary(bytes.to_vec()), &mut heap).unwrap()
            };
            let prepared = prepare(
                vm,
                &mut process,
                &[crate::atom_cache::put(&beam.module), binary],
            )
            .unwrap();
            assert!(process.heap.reserve_stack(1));
            assert!(process.heap.stack_set(0, prepared));
            prepared_count += 1;
        }
        let prepared = (0..prepared_count)
            .rev()
            .map(|index| process.heap.stack_get(index).unwrap())
            .collect::<Vec<_>>();
        let list = make_list(&mut process, prepared).unwrap();
        to_owned(finish_now(vm, &mut process, &[list])).unwrap()
    }

    /// Runs `finish_loading/1` as the scheduler does: the loader yields at its code barrier
    /// and its rescheduled call commits.
    pub(super) fn finish_now(vm: &mut Vm, process: &mut Process, args: &[Term]) -> Term {
        match finish(vm, process, None, None, args) {
            Err(VmError::Yield) => finish(vm, process, None, None, args).unwrap(),
            other => other.unwrap(),
        }
    }

    fn value(vm: &mut Vm, module: &str) -> OwnedTerm {
        // Through a scheduler, which runs the module's native code: a module loaded by
        // `prepare_loading` has no interpreter form to run.
        vm.eval_scheduled(module, "value", &[], 1).unwrap().term
    }

    #[test]
    fn code_bifs_beamfile_chunk_and_md5_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code_bifs beamfile differential test");
            return;
        };
        let module = "code_bifs_beamfile";
        let beam = reference
            .compile_named(
                module,
                "-module(code_bifs_beamfile). -export([run/0]). run() -> ok.",
                &[],
            )
            .unwrap();
        let mut process = Process::new();
        let binary = from_owned(&OwnedTerm::Binary(beam.clone()), &mut process.heap).unwrap();
        let chunk_id = make_list(
            &mut process,
            b"Code"
                .iter()
                .map(|value| Term::small(i64::from(*value)).unwrap()),
        )
        .unwrap();
        let chunk = to_owned(beamfile_chunk(&mut process, &[binary, chunk_id]).unwrap()).unwrap();
        let md5 = to_owned(beamfile_module_md5(&mut process, binary).unwrap()).unwrap();
        let path = std::env::temp_dir().join(format!("{module}-{}.beam", std::process::id()));
        std::fs::write(&path, beam).unwrap();
        let path = path.display().to_string();
        let expected = reference
            .eval(&format!(
                "begin {{ok,B}}=file:read_file(\"{path}\"), {{erts_internal:beamfile_chunk(B,\"Code\"),erts_internal:beamfile_module_md5(B)}} end"
            ))
            .unwrap();
        assert_eq!(
            OwnedTerm::Tuple(vec![chunk, md5]),
            expected,
            "beamfile BIF results"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn code_bifs_function_counters_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code_bifs function coverage differential test");
            return;
        };
        let module = "code_bifs_function_cov";
        let beam = reference
            .compile_named(
                module,
                "-module(code_bifs_function_cov). -export([run/0,f/0]). run() -> f(), f(). f() -> ok.",
                &[],
            )
            .unwrap();
        assert_eq!(
            reference
                .eval("code:set_coverage_mode(function_counters)")
                .unwrap(),
            OwnedTerm::Atom("none".into())
        );
        reference.load(module, &beam).unwrap();
        reference.eval("code_bifs_function_cov:run()").unwrap();
        let expected = reference
            .eval("code:get_coverage(function, code_bifs_function_cov)")
            .unwrap();

        let mut vm = crate::boot::test_node();
        crate::code_ix::global().set_coverage_mode(CoverageMode::FunctionCounters);
        loaded(&mut vm, &beam);
        vm.eval_exported(module, "run", &[]).unwrap();
        let mut process = Process::new();
        let actual = to_owned(
            get_coverage(
                &mut process,
                &[
                    Term::atom(arinsal_term::atoms::FUNCTION),
                    crate::atom_cache::put(module),
                ],
            )
            .unwrap(),
        )
        .unwrap();
        similar_asserts::assert_eq!(actual, expected);
    }

    #[test]
    fn code_bifs_line_counters_and_reset_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code_bifs line coverage differential test");
            return;
        };
        let module = "code_bifs_line_cov";
        let beam = reference
            .compile_named(
                module,
                "-module(code_bifs_line_cov). -export([run/0]). run() -> ok.",
                &[OwnedTerm::Atom("line_coverage".into())],
            )
            .unwrap();
        reference
            .eval("code:set_coverage_mode(line_counters)")
            .unwrap();
        reference.load(module, &beam).unwrap();
        reference.eval("code_bifs_line_cov:run()").unwrap();
        let expected = reference
            .eval("{code:get_coverage(line, code_bifs_line_cov),code:get_coverage(cover_id_line, code_bifs_line_cov)}")
            .unwrap();

        let mut vm = crate::boot::test_node();
        crate::code_ix::global().set_coverage_mode(CoverageMode::LineCounters);
        loaded(&mut vm, &beam);
        vm.eval_exported(module, "run", &[]).unwrap();
        let mut process = Process::new();
        let line = get_coverage(
            &mut process,
            &[
                Term::atom(arinsal_term::atoms::LINE),
                crate::atom_cache::put(module),
            ],
        )
        .unwrap();
        let cover_id = get_coverage(
            &mut process,
            &[
                crate::atom_cache::put("cover_id_line"),
                crate::atom_cache::put(module),
            ],
        )
        .unwrap();
        let actual = to_owned(make_tuple(&mut process, &[line, cover_id]).unwrap()).unwrap();
        similar_asserts::assert_eq!(actual, expected);
        assert_eq!(
            to_owned(reset_coverage(crate::atom_cache::put(module)).unwrap()).unwrap(),
            OwnedTerm::Atom("ok".into())
        );
    }

    #[test]
    fn code_bifs_debug_info_without_debug_chunk_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code_bifs debug info differential test");
            return;
        };
        let module = "code_bifs_debug_info";
        let beam = reference
            .compile_named(
                module,
                "-module(code_bifs_debug_info). -export([run/0]). run() -> ok.",
                &[],
            )
            .unwrap();
        reference.load(module, &beam).unwrap();
        let expected = reference
            .eval("code:get_debug_info(code_bifs_debug_info)")
            .unwrap();
        let mut vm = crate::boot::test_node();
        loaded(&mut vm, &beam);
        let actual =
            to_owned(get_debug_info(&mut Process::new(), crate::atom_cache::put(module)).unwrap())
                .unwrap();
        assert_eq!(actual, expected);

        let debug_module = "code_bifs_debug_chunk";
        let debug_beam = reference
            .compile_named(
                debug_module,
                "-module(code_bifs_debug_chunk). -export([run/1]). run(X) -> Y = X + 1, Y.",
                &[
                    OwnedTerm::Atom("debug_info".into()),
                    OwnedTerm::Atom("beam_debug_info".into()),
                ],
            )
            .unwrap();
        reference.load(debug_module, &debug_beam).unwrap();
        let expected = reference
            .eval("code:get_debug_info(code_bifs_debug_chunk)")
            .unwrap();
        loaded(&mut vm, &debug_beam);
        let actual = to_owned(
            get_debug_info(&mut Process::new(), crate::atom_cache::put(debug_module)).unwrap(),
        )
        .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn code_bifs_function_flags_and_invalid_modes_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code_bifs mode differential test");
            return;
        };
        let module = "code_bifs_function_flags";
        let beam = reference
            .compile_named(
                module,
                "-module(code_bifs_function_flags). -export([run/0,f/0]). run() -> f(). f() -> ok.",
                &[],
            )
            .unwrap();
        assert_eq!(
            reference.eval("code:set_coverage_mode(function)").unwrap(),
            OwnedTerm::Atom("none".into())
        );
        reference.load(module, &beam).unwrap();
        reference.eval("code_bifs_function_flags:run()").unwrap();
        let expected = reference
            .eval("code:get_coverage(function, code_bifs_function_flags)")
            .unwrap();
        let mut vm = crate::boot::test_node();
        crate::code_ix::global().set_coverage_mode(CoverageMode::Function);
        loaded(&mut vm, &beam);
        vm.eval_exported(module, "run", &[]).unwrap();
        let mut process = Process::new();
        let actual = to_owned(
            get_coverage(
                &mut process,
                &[
                    Term::atom(arinsal_term::atoms::FUNCTION),
                    crate::atom_cache::put(module),
                ],
            )
            .unwrap(),
        )
        .unwrap();
        similar_asserts::assert_eq!(actual, expected);
        assert!(coverage_mode_from(crate::atom_cache::put("unknown_mode")).is_none());
    }

    #[test]
    fn two_versions_and_delete_match_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code version differential test");
            return;
        };
        let v1 = reference
            .compile_named(
                "arinsal_hot_versions",
                "-module(arinsal_hot_versions). -export([value/0]). value() -> v1.",
                &[],
            )
            .unwrap();
        let v2 = reference
            .compile_named(
                "arinsal_hot_versions",
                "-module(arinsal_hot_versions). -export([value/0]). value() -> v2.",
                &[],
            )
            .unwrap();
        let mut vm = crate::boot::test_node();
        assert_eq!(loaded(&mut vm, &v1), OwnedTerm::Atom("ok".into()));
        reference.load("arinsal_hot_versions", &v1).unwrap();
        assert_eq!(
            value(&mut vm, "arinsal_hot_versions"),
            OwnedTerm::Atom("v1".into())
        );
        assert_eq!(loaded(&mut vm, &v2), OwnedTerm::Atom("ok".into()));
        reference.load("arinsal_hot_versions", &v2).unwrap();
        assert_eq!(
            value(&mut vm, "arinsal_hot_versions"),
            OwnedTerm::Atom("v2".into())
        );
        assert_eq!(
            code_tables(erts_active_code_ix())
                .loaded
                .has_old("arinsal_hot_versions"),
            reference.call(
                "erlang",
                "check_old_code",
                &[OwnedTerm::Atom("arinsal_hot_versions".into())]
            ) == CallResult::Ok(OwnedTerm::Atom("true".into()))
        );
        assert_eq!(
            loaded(&mut vm, &v1),
            OwnedTerm::Tuple(vec![
                OwnedTerm::Atom("not_purged".into()),
                OwnedTerm::List {
                    elems: vec![OwnedTerm::Atom("arinsal_hot_versions".into())],
                    tail: Box::new(OwnedTerm::Nil)
                }
            ])
        );

        let deletion = reference
            .compile_named(
                "arinsal_hot_delete",
                "-module(arinsal_hot_delete). -export([value/0]). value() -> ok.",
                &[],
            )
            .unwrap();
        assert_eq!(loaded(&mut vm, &deletion), OwnedTerm::Atom("ok".into()));
        reference.load("arinsal_hot_delete", &deletion).unwrap();
        let process = Process::new();
        let (deleted, ended) = delete(&process, "arinsal_hot_delete").unwrap();
        if let Some(ended) = ended {
            ended.commit();
        }
        assert_eq!(
            to_owned(deleted).unwrap(),
            match reference.call(
                "erlang",
                "delete_module",
                &[OwnedTerm::Atom("arinsal_hot_delete".into())]
            ) {
                CallResult::Ok(term) => term,
                other => panic!("{other:?}"),
            }
        );
        assert!(
            !code_tables(erts_active_code_ix())
                .loaded
                .contains_key("arinsal_hot_delete")
        );
    }

    #[test]
    fn multi_module_finish_is_atomic_on_old_code_conflict() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping atomic loading test");
            return;
        };
        let compile = |name: &str, version: &str| {
            reference
                .compile_named(
                    name,
                    &format!("-module({name}). -export([value/0]). value() -> {version}."),
                    &[],
                )
                .unwrap()
        };
        let a1 = compile("arinsal_atomic_a", "v1");
        let a2 = compile("arinsal_atomic_a", "v2");
        let a3 = compile("arinsal_atomic_a", "v3");
        let b1 = compile("arinsal_atomic_b", "v1");
        let b2 = compile("arinsal_atomic_b", "v2");
        let mut vm = crate::boot::test_node();
        assert_eq!(
            loaded_many(&mut vm, &[&a1, &b1]),
            OwnedTerm::Atom("ok".into())
        );
        assert_eq!(
            loaded_many(&mut vm, &[&a2, &b2]),
            OwnedTerm::Atom("ok".into())
        );
        assert_eq!(
            value(&mut vm, "arinsal_atomic_a"),
            OwnedTerm::Atom("v2".into())
        );
        assert_eq!(
            value(&mut vm, "arinsal_atomic_b"),
            OwnedTerm::Atom("v2".into())
        );
        assert_eq!(
            loaded_many(&mut vm, &[&a3, &b1]),
            OwnedTerm::Tuple(vec![
                OwnedTerm::Atom("not_purged".into()),
                OwnedTerm::List {
                    elems: vec![
                        OwnedTerm::Atom("arinsal_atomic_a".into()),
                        OwnedTerm::Atom("arinsal_atomic_b".into())
                    ],
                    tail: Box::new(OwnedTerm::Nil)
                }
            ])
        );
        assert_eq!(
            value(&mut vm, "arinsal_atomic_a"),
            OwnedTerm::Atom("v2".into())
        );
        assert_eq!(
            value(&mut vm, "arinsal_atomic_b"),
            OwnedTerm::Atom("v2".into())
        );
    }

    #[test]
    fn module_info_matches_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping module info differential test");
            return;
        };
        let bytes = reference
            .compile_named(
                "arinsal_hot_info",
                "-module(arinsal_hot_info). -author(test). -export([value/0]). value() -> ok.",
                &[],
            )
            .unwrap();
        reference.load("arinsal_hot_info", &bytes).unwrap();
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&bytes).unwrap();
        let lists = Term::atom(arinsal_term::global_atoms().intern("lists").unwrap());
        similar_asserts::assert_eq!(
            vm.eval_scheduled("code", "ensure_loaded", &[lists], 1)
                .unwrap()
                .text,
            "{module,lists}"
        );
        for module in ["arinsal_hot_info", "lists"] {
            for field in [
                None,
                Some("module"),
                Some("exports"),
                Some("functions"),
                Some("attributes"),
                Some("compile"),
                Some("md5"),
                Some("nifs"),
                Some("native"),
            ] {
                if module == "lists" && (field.is_none() || field == Some("exports")) {
                    continue;
                }
                let mut args = vec![OwnedTerm::Atom(module.into())];
                if let Some(field) = field {
                    args.push(OwnedTerm::Atom(field.into()));
                }
                let expected = reference.call("erlang", "get_module_info", &args);
                let mut process = Process::new();
                let terms: Vec<_> = args
                    .iter()
                    .map(|arg| {
                        let mut heap = ProcessHeapHandle(&mut process.heap);
                        from_owned(arg, &mut heap).unwrap()
                    })
                    .collect();
                let actual =
                    CallResult::Ok(to_owned(module_info(&mut process, &terms).unwrap()).unwrap());
                compare(&actual, &expected, CompareMode::Exact)
                    .unwrap_or_else(|error| panic!("{module} {field:?}: {error}"));
            }
        }
        let expected = reference.call("arinsal_hot_info", "module_info", &[]);
        let actual = vm
            .eval_scheduled("arinsal_hot_info", "module_info", &[], 1)
            .unwrap();
        compare(&CallResult::Ok(actual.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn on_load_stays_pending_until_commit() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping on_load differential test");
            return;
        };
        let bytes = reference.compile_named("arinsal_hot_onload", "-module(arinsal_hot_onload). -on_load(init/0). -export([value/0,init/0]). init() -> ok. value() -> loaded.", &[]).unwrap();
        let mut vm = crate::boot::test_node();
        assert_eq!(
            loaded(&mut vm, &bytes),
            OwnedTerm::Tuple(vec![
                OwnedTerm::Atom("on_load".into()),
                OwnedTerm::List {
                    elems: vec![OwnedTerm::Atom("arinsal_hot_onload".into())],
                    tail: Box::new(OwnedTerm::Nil)
                }
            ])
        );
        assert!(
            !code_tables(erts_active_code_ix())
                .loaded
                .contains_key("arinsal_hot_onload")
        );
        // Running the on_load code itself goes through erlang:call_on_load_function/1
        // (covered by tests/nif_dynamic.rs); here only the pending/commit protocol is checked.
        finish_on_load("arinsal_hot_onload", true).unwrap();
        reference.load("arinsal_hot_onload", &bytes).unwrap();
        let expected = reference.call("arinsal_hot_onload", "value", &[]);
        let actual = CallResult::Ok(value(&mut vm, "arinsal_hot_onload"));
        compare(&actual, &expected, CompareMode::Exact).unwrap();
        // The module has no interpreter form: a scheduler runs its native code.
        let init = vm
            .eval_scheduled("arinsal_hot_onload", "init", &[], 1)
            .unwrap();
        compare(
            &CallResult::Ok(init.term),
            &reference.call("arinsal_hot_onload", "init", &[]),
            CompareMode::Exact,
        )
        .unwrap();
    }

    #[test]
    fn check_process_code_wrappers_match_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping purge differential test");
            return;
        };
        let v1 = reference.compile_named("arinsal_hot_loop", "-module(arinsal_hot_loop). -export([value/0,loop/1]). value() -> v1. loop(Parent) -> Parent ! {ready,self()}, wait(). wait() -> receive stop -> ok after 10 -> wait() end.", &[]).unwrap();
        let v2 = reference.compile_named("arinsal_hot_loop", "-module(arinsal_hot_loop). -export([value/0,loop/1]). value() -> v2. loop(Parent) -> Parent ! {ready,self()}, wait(). wait() -> receive stop -> ok after 10 -> wait() end.", &[]).unwrap();
        let control = reference.compile_named("arinsal_hot_control", "-module(arinsal_hot_control). -export([run/1]). run(Bin) -> process_flag(trap_exit,true), Pid=spawn_link(arinsal_hot_loop,loop,[self()]), receive {ready,Pid} -> ok end, Prep=erlang:prepare_loading(arinsal_hot_loop,Bin), ok=erlang:finish_loading([Prep]), Old=erlang:check_old_code(arinsal_hot_loop), New=arinsal_hot_loop:value(), Check2=erlang:check_process_code(Pid,arinsal_hot_loop), Check3=erlang:check_process_code(Pid,arinsal_hot_loop,[{allow_gc,true}]), Pid ! stop, Exit=receive {'EXIT',Pid,Reason} -> Reason after 2000 -> timeout end, {Old,New,Check2,Check3,Exit}.", &[]).unwrap();
        reference.load("arinsal_hot_loop", &v1).unwrap();
        reference.load("arinsal_hot_control", &control).unwrap();
        let expected = reference.call(
            "arinsal_hot_control",
            "run",
            &[OwnedTerm::Binary(v2.clone())],
        );
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&v1).unwrap();
        vm.load_bytes(&control).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let binary = from_owned(&OwnedTerm::Binary(v2), &mut heap).unwrap();
        let result = vm
            .eval_scheduled("arinsal_hot_control", "run", &[binary], 2)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn cpc_finds_old_return_address_on_target_stack() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping CPC return-address differential test");
            return;
        };
        let wait = reference
            .compile_named(
                "arinsal_cpc_wait",
                "-module(arinsal_cpc_wait). -export([wait/1]). wait(Parent) -> Parent ! {ready,self()}, receive continue -> ok end.",
                &[],
            )
            .unwrap();
        let old = reference
            .compile_named(
                "arinsal_cpc_return",
                "-module(arinsal_cpc_return). -export([hold/1]). hold(Parent) -> arinsal_cpc_wait:wait(Parent), old_return(). old_return() -> old.",
                &[],
            )
            .unwrap();
        let new = reference
            .compile_named(
                "arinsal_cpc_return",
                "-module(arinsal_cpc_return). -export([hold/1]). hold(Parent) -> Parent ! {new,self()}, ok. old_return() -> new.",
                &[],
            )
            .unwrap();
        let control = reference
            .compile_named(
                "arinsal_cpc_control",
                "-module(arinsal_cpc_control). -export([run/1]). run(Bin) -> process_flag(trap_exit,true), Pid=spawn_link(arinsal_cpc_return,hold,[self()]), receive {ready,Pid} -> ok end, Prep=erlang:prepare_loading(arinsal_cpc_return,Bin), ok=erlang:finish_loading([Prep]), Check=erlang:check_process_code(Pid,arinsal_cpc_return), Pid ! continue, Exit=receive {'EXIT',Pid,Reason} -> Reason after 2000 -> timeout end, {Check,Exit}.",
                &[],
            )
            .unwrap();
        reference.load("arinsal_cpc_wait", &wait).unwrap();
        reference.load("arinsal_cpc_return", &old).unwrap();
        reference.load("arinsal_cpc_control", &control).unwrap();
        let expected = reference.call(
            "arinsal_cpc_control",
            "run",
            &[OwnedTerm::Binary(new.clone())],
        );

        let mut vm = crate::boot::test_node();
        vm.load_bytes(&wait).unwrap();
        vm.load_bytes(&old).unwrap();
        vm.load_bytes(&control).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let binary = from_owned(&OwnedTerm::Binary(new), &mut heap).unwrap();
        let result = vm
            .eval_scheduled("arinsal_cpc_control", "run", &[binary], 2)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    /// A process whose native code is inside a BIF that handles signals (demonitor with
    /// flush) still references its module: erts runs check_process_code only at the
    /// process' scheduling point.
    #[test]
    fn cpc_sees_process_inside_signal_handling_bif() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping CPC mid-BIF differential test");
            return;
        };
        let busy_source = "-module(arinsal_cpc_busy). -export([loop/1]). loop(0) -> done; loop(N) -> erlang:demonitor(make_ref(), [flush]), loop(N - 1).";
        let old = reference
            .compile_named("arinsal_cpc_busy", busy_source, &[])
            .unwrap();
        let control = reference
            .compile_named(
                "arinsal_cpc_busy_control",
                "-module(arinsal_cpc_busy_control). -export([run/1]). run(Bin) -> Pid = spawn(arinsal_cpc_busy, loop, [1 bsl 40]), receive after 20 -> ok end, Prep = erlang:prepare_loading(arinsal_cpc_busy, Bin), ok = erlang:finish_loading([Prep]), Res = check(Pid, 300, {0, 0}), exit(Pid, kill), Res. check(_, 0, Acc) -> Acc; check(Pid, N, {T, F}) -> case erlang:check_process_code(Pid, arinsal_cpc_busy) of true -> check(Pid, N - 1, {T + 1, F}); false -> check(Pid, N - 1, {T, F + 1}) end.",
                &[],
            )
            .unwrap();
        reference.load("arinsal_cpc_busy", &old).unwrap();
        reference
            .load("arinsal_cpc_busy_control", &control)
            .unwrap();
        let expected = reference.call(
            "arinsal_cpc_busy_control",
            "run",
            &[OwnedTerm::Binary(old.clone())],
        );

        let mut vm = crate::boot::test_node();
        vm.load_bytes(&old).unwrap();
        vm.load_bytes(&control).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let binary = from_owned(&OwnedTerm::Binary(old), &mut heap).unwrap();
        let result = vm
            .eval_scheduled("arinsal_cpc_busy_control", "run", &[binary], 2)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn code_load_binary_on_load_success_and_failure_match_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping on_load differential test");
            return;
        };
        let ok = reference.compile_named("arinsal_onload_ok", "-module(arinsal_onload_ok). -on_load(init/0). -export([value/0]). init() -> ok. value() -> ok.", &[]).unwrap();
        let bad = reference.compile_named("arinsal_onload_bad", "-module(arinsal_onload_bad). -on_load(init/0). -export([value/0]). init() -> error. value() -> bad.", &[]).unwrap();
        let control = reference.compile_named("arinsal_onload_control", "-module(arinsal_onload_control). -export([run/2]). run(Ok,Bad) -> A=load(arinsal_onload_ok,Ok), B=erlang:module_loaded(arinsal_onload_ok), C=load(arinsal_onload_bad,Bad), D=erlang:module_loaded(arinsal_onload_bad), {A,B,C,D}. load(M,Bin) -> case erlang:prepare_loading(M,Bin) of {error,_}=Error -> Error; Prep -> case erlang:finish_loading([Prep]) of ok -> {module,M}; {on_load,[M]} -> Keep=erlang:call_on_load_function(M)=:=ok, true=erlang:finish_after_on_load(M,Keep), case Keep of true -> {module,M}; false -> {error,on_load_failure} end; {Reason,_} -> {error,Reason} end end.", &[]).unwrap();
        reference.load("arinsal_onload_control", &control).unwrap();
        let expected = reference.call(
            "arinsal_onload_control",
            "run",
            &[
                OwnedTerm::Binary(ok.clone()),
                OwnedTerm::Binary(bad.clone()),
            ],
        );
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&control).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let args = [ok, bad].map(|bytes| from_owned(&OwnedTerm::Binary(bytes), &mut heap).unwrap());
        let result = vm
            .eval_scheduled("arinsal_onload_control", "run", &args, 2)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn unknown_bs_match_subcommand_is_a_badfile_like_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping malformed bit-match differential test");
            return;
        };
        let mut beam = reference
            .compile_named(
                "arinsal_bad_bs_match",
                "-module(arinsal_bad_bs_match). -export([f/1]). f(<<X:16,_/binary>>) -> X.",
                &[],
            )
            .unwrap();
        let command = b"ensure_at_least";
        let replacement = b"future_cool_cmd";
        assert_eq!(command.len(), replacement.len());
        let offset = beam
            .windows(command.len())
            .position(|window| window == command)
            .expect("compiled binary match contains ensure_at_least");
        beam[offset..offset + command.len()].copy_from_slice(replacement);
        let control = reference
            .compile_named(
                "arinsal_bad_bs_match_control",
                "-module(arinsal_bad_bs_match_control). -export([run/1]). run(Bin) -> case erlang:prepare_loading(arinsal_bad_bs_match,Bin) of {error,_}=Error -> Error; Prep -> erlang:finish_loading([Prep]) end.",
                &[],
            )
            .unwrap();
        reference
            .load("arinsal_bad_bs_match_control", &control)
            .unwrap();
        let expected = reference.call(
            "arinsal_bad_bs_match_control",
            "run",
            &[OwnedTerm::Binary(beam.clone())],
        );

        let mut vm = crate::boot::test_node();
        vm.load_bytes(&control).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let binary = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
        let result = vm
            .eval_scheduled("arinsal_bad_bs_match_control", "run", &[binary], 1)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn unsigned_bit_match_sizes_beyond_u64_match_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping wide bit-size differential test");
            return;
        };
        let source = "-module(arinsal_wide_bs_match). -export([run/1]). run(<<Byte:8, _:18446744073709551616>>) -> Byte; run(_) -> no.";
        let beam = reference
            .compile_named("arinsal_wide_bs_match", source, &[])
            .unwrap();
        reference.load("arinsal_wide_bs_match", &beam).unwrap();
        let input = OwnedTerm::Binary(vec![42]);
        let expected = reference.call("arinsal_wide_bs_match", "run", std::slice::from_ref(&input));

        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let input = from_owned(&input, &mut heap).unwrap();
        let result = vm
            .eval_scheduled("arinsal_wide_bs_match", "run", &[input], 1)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn process_holding_old_fun_allows_soft_purge() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping old fun purge differential test");
            return;
        };
        let v1 = reference
            .compile_named(
                "arinsal_fun_purge",
                "-module(arinsal_fun_purge). -export([make/0]). make() -> fun() -> v1 end.",
                &[],
            )
            .unwrap();
        let v2 = reference
            .compile_named(
                "arinsal_fun_purge",
                "-module(arinsal_fun_purge). -export([make/0]). make() -> fun() -> v2 end.",
                &[],
            )
            .unwrap();
        let control = reference.compile_named("arinsal_fun_purge_control", "-module(arinsal_fun_purge_control). -export([run/1]). run(Bin) -> HasPurger=whereis(erts_code_purger)=/=undefined, case HasPurger of true -> ok; false -> register(erts_code_purger,self()) end, process_flag(trap_exit,true), F=arinsal_fun_purge:make(), Parent=self(), Pid=spawn_link(fun() -> Parent ! {ready,self()}, receive stop -> ok end, F end), receive {ready,Pid} -> ok end, Prep=erlang:prepare_loading(arinsal_fun_purge,Bin), ok=erlang:finish_loading([Prep]), Check=erlang:check_process_code(Pid,arinsal_fun_purge), Soft=case HasPurger of true -> erts_code_purger:soft_purge(arinsal_fun_purge); false -> case erlang:check_process_code(Pid,arinsal_fun_purge) of true -> false; false -> case erts_internal:purge_module(arinsal_fun_purge,prepare) of true -> erts_internal:purge_module(arinsal_fun_purge,complete); false -> false end end end, Purged=case HasPurger of true -> case erts_code_purger:purge(arinsal_fun_purge) of {_Old,Killed} -> Killed end; false -> erlang:check_old_code(arinsal_fun_purge) end, Pid ! stop, Exit=receive {'EXIT',Pid,R} -> R after 2000 -> timeout end, {Check,Soft,Purged,Exit}.", &[]).unwrap();
        reference.load("arinsal_fun_purge", &v1).unwrap();
        reference
            .load("arinsal_fun_purge_control", &control)
            .unwrap();
        let expected = reference.call(
            "arinsal_fun_purge_control",
            "run",
            &[OwnedTerm::Binary(v2.clone())],
        );
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&v1).unwrap();
        vm.load_bytes(&control).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let binary = from_owned(&OwnedTerm::Binary(v2), &mut heap).unwrap();
        let result = vm
            .eval_scheduled("arinsal_fun_purge_control", "run", &[binary], 2)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn delete_module_makes_external_call_undef() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping delete differential test");
            return;
        };
        let target = reference
            .compile_named(
                "arinsal_delete_target",
                "-module(arinsal_delete_target). -export([value/0]). value() -> ok.",
                &[],
            )
            .unwrap();
        let control = reference.compile_named("arinsal_delete_control", "-module(arinsal_delete_control). -export([run/0]). run() -> Deleted=erlang:delete_module(arinsal_delete_target), Call=try arinsal_delete_target:value() catch error:undef -> undef end, {Deleted,Call}.", &[]).unwrap();
        reference.load("arinsal_delete_target", &target).unwrap();
        reference.load("arinsal_delete_control", &control).unwrap();
        let expected = reference.call("arinsal_delete_control", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&target).unwrap();
        vm.load_bytes(&control).unwrap();
        let result = vm
            .eval_scheduled("arinsal_delete_control", "run", &[], 1)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }

    #[test]
    fn code_loading_argument_errors_match_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code argument differential test");
            return;
        };
        let control = reference.compile_named("arinsal_code_errors", "-module(arinsal_code_errors). -export([run/0]). run() -> A=code:load_binary(arinsal_missing,[bad],<<>>), B=try code:load_binary(arinsal_missing,42,<<>>) catch error:R1 -> R1 end, C=try erlang:prepare_loading(arinsal_missing,bad) catch error:R2 -> R2 end, D=try erlang:finish_loading(bad) catch error:R3 -> R3 end, E=try erlang:check_old_code(42) catch error:R4 -> R4 end, F=try erlang:delete_module(42) catch error:R5 -> R5 end, G=try erlang:check_process_code(42,arinsal_missing) catch error:R6 -> R6 end, H=try erts_internal:purge_module(arinsal_missing,prepare) catch error:R7 -> R7 end, {A,B,C,D,E,F,G,H}.", &[]).unwrap();
        reference.load("arinsal_code_errors", &control).unwrap();
        let expected = reference.call("arinsal_code_errors", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&control).unwrap();
        let result = vm
            .eval_scheduled("arinsal_code_errors", "run", &[], 1)
            .unwrap();
        compare(&CallResult::Ok(result.term), &expected, CompareMode::Exact).unwrap();
    }
}

#[cfg(test)]
mod boot_loop1_tests {
    use super::*;
    use arinsal_difftest::RefErl;
    use arinsal_etf::OwnedTerm;
    use arinsal_term::{VecHeap, from_owned};

    #[test]
    fn prepared_code_on_load_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping prepared code differential test");
            return;
        };
        for (module, on_load) in [("boot_loop1_plain", false), ("boot_loop1_on_load", true)] {
            let source = if on_load {
                format!("-module({module}). -on_load(init/0). -export([init/0]). init() -> ok.")
            } else {
                format!("-module({module}). -export([run/0]). run() -> ok.")
            };
            let beam = reference.compile_named(module, &source, &[]).unwrap();
            let path =
                std::env::temp_dir().join(format!("arinsal-{module}-{}.beam", std::process::id()));
            std::fs::write(&path, &beam).unwrap();
            let expression = format!(
                "begin {{ok,B}}=file:read_file(\"{}\"), erlang:has_prepared_code_on_load(erlang:prepare_loading({module},B)) end",
                path.display()
            );
            let expected = reference.eval(&expression).unwrap();
            let mut input_heap = VecHeap::new();
            let name = crate::atom_cache::put(module);
            let binary = from_owned(&OwnedTerm::Binary(beam), &mut input_heap).unwrap();
            // The node first: erts initializes the persistent-term store with erl_init, before
            // any process exists.
            let node = crate::boot::test_node();
            let mut process = Process::new();
            let prepared = prepare(&node, &mut process, &[name, binary]).unwrap();
            drop(node);
            let actual = has_prepared_code_on_load(prepared).unwrap();
            assert_eq!(to_owned(actual).unwrap(), expected, "{module}");
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn finish_loading_accepts_multiple_modules() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping finish_loading differential test");
            return;
        };
        // The node first: erts initializes the persistent-term store with erl_init, before any
        // process exists.
        let mut vm = crate::boot::test_node();
        let mut process = Process::new();
        let mut input_heap = VecHeap::new();
        let mut prepared_count = 0usize;
        let mut paths = Vec::new();
        for module in ["boot_loop1_batch_a", "boot_loop1_batch_b"] {
            let source = format!("-module({module}). -export([run/0]). run() -> ok.");
            let beam = reference.compile_named(module, &source, &[]).unwrap();
            let path =
                std::env::temp_dir().join(format!("arinsal-{module}-{}.beam", std::process::id()));
            std::fs::write(&path, &beam).unwrap();
            paths.push(path);
            let binary = from_owned(&OwnedTerm::Binary(beam), &mut input_heap).unwrap();
            let prepared =
                prepare(&vm, &mut process, &[crate::atom_cache::put(module), binary]).unwrap();
            assert!(process.heap.reserve_stack(1));
            assert!(process.heap.stack_set(0, prepared));
            prepared_count += 1;
        }
        let expression = format!(
            "begin {{ok,A}}=file:read_file(\"{}\"), {{ok,B}}=file:read_file(\"{}\"), erlang:finish_loading([erlang:prepare_loading(boot_loop1_batch_a,A),erlang:prepare_loading(boot_loop1_batch_b,B)]) end",
            paths[0].display(),
            paths[1].display()
        );
        let expected = reference.eval(&expression).unwrap();
        let prepared = (0..prepared_count)
            .rev()
            .map(|index| process.heap.stack_get(index).unwrap())
            .collect::<Vec<_>>();
        let list = make_list(&mut process, prepared).unwrap();
        let actual = super::tests::finish_now(&mut vm, &mut process, &[list]);
        assert_eq!(to_owned(actual).unwrap(), expected);
        assert!(
            code_tables(erts_active_code_ix())
                .loaded
                .contains_key("boot_loop1_batch_a")
        );
        assert!(
            code_tables(erts_active_code_ix())
                .loaded
                .contains_key("boot_loop1_batch_b")
        );
        for path in paths {
            std::fs::remove_file(path).unwrap();
        }
    }
}
