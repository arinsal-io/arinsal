//! Code loading and module query natives.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (prepare_loading, finish_loading,
//! has_prepared_code_on_load, delete_module, purge_module, check_process_code,
//! call_on_load is the i_call_on_load_function instruction, finish_after_on_load,
//! beamfile_chunk, beamfile_module_md5, get_debug_info, literal-area collector),
//! OTP-29.1.1.

use crate::code_ix::{
    code_tables, erts_active_code_ix, release_code_load_permission, release_code_mod_permission,
    release_code_stage_permission, try_seize_code_load_permission, try_seize_code_mod_permission,
    try_seize_code_stage_permission,
};
use crate::load::PrepareLoadingError;
use crate::process::Runtime;
use crate::{Process, Vm, VmError, exceptions};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::OwnedTerm;
use arinsal_sched::Pid;
use arinsal_sched::{LiteralCopyHow, Signal, psflg};
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{Atom, MagicBin, Term, TermBuilder, atoms, from_owned, global_atoms, to_owned};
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
fn schedule_commit_code_ix(c_p: &mut Process) {
    let runtime = c_p.runtime;
    let stager = c_p
        .signal_probe()
        .expect("a running stager")
        .erts_proc_inc_refc::<Process>();
    runtime.code.save_stager(stager);
    crate::code_ix::erts_schedule_code_barrier(
        &runtime.code.barrier,
        commit_code_ix,
        runtime as *const Runtime as *mut (),
    );
}

// Port of erts/emulator/beam/beam_bif_load.c:301-320 (commit_code_ix), OTP-29.1.1.
fn commit_code_ix(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<Runtime>(data);
    runtime.code.commit_ended();
    let stager = runtime.code.take_stager();
    release_code_load_permission(runtime);
    let mut status = stager.lock_status();
    if stager.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
        runtime
            .scheduler()
            .expect("commit runs on a scheduler")
            .erts_resume_process_locked(&stager, &mut status);
    }
}

/// Port of erts/emulator/beam/beam_bif_load.c:50-66 (`purge_state`), OTP-29.1.1.
/// One purge may be prepared at a time; funs into the old instance are "pending
/// purge" until it completes or aborts.
#[derive(Default)]
pub(crate) struct PurgeState {
    inner: Mutex<PurgeInner>,
}

#[derive(Default)]
struct PurgeInner {
    module: Option<String>,
    /// `sprocs`: processes suspended in `erts_code_purger:pending_purge_lambda/3`.
    sprocs: Vec<Pid>,
    /// Global fun-table entries whose active code address is in the old module.
    funs: Vec<std::sync::Arc<arinsal_term::FunEntry>>,
    /// The previous old instance during a purge of failed on-load code.
    saved_old: Option<usize>,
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
    /// Returns true when the caller was registered and suspended.
    pub(crate) fn suspend_on_pending_lambda(&self, process: &mut Process, module: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.module.as_deref() != Some(module) {
            return false;
        }
        inner
            .sprocs
            .push(process.self_pid().expect("a running lambda caller"));
        crate::suspend::suspend_self(process);
        true
    }

    fn is_prepared(&self) -> bool {
        self.inner.lock().unwrap().module.is_some()
    }

    fn is_module(&self, name: &str) -> bool {
        self.inner.lock().unwrap().module.as_deref() == Some(name)
    }

    fn has_pending_funs(&self) -> bool {
        !self.inner.lock().unwrap().funs.is_empty()
    }

    // Port of erts/emulator/beam/erl_fun.c:157-189 (fun_purge_foreach,
    // erts_fun_purge_prepare), OTP-29.1.1.
    fn prepare<'a>(
        &self,
        name: &str,
        saved_old: Option<usize>,
        code_ix: usize,
        code: Option<std::ops::Range<usize>>,
        entries: impl Iterator<Item = &'a std::sync::Arc<arinsal_term::FunEntry>>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        inner.module = Some(name.to_owned());
        inner.saved_old = saved_old;
        if let Some(code) = code {
            for entry in entries {
                if entry.prepare_fun_purge(code_ix, code.clone()) {
                    inner.funs.push(std::sync::Arc::clone(entry));
                }
            }
        }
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

    // Port of erts/emulator/beam/erl_fun.c:205-223 (erts_fun_purge_abort_finalize), OTP-29.1.1.
    fn abort_finalize(&self, code_ix: usize) {
        for entry in &self.inner.lock().unwrap().funs {
            entry.abort_fun_purge_finalize(code_ix);
        }
    }

    // Port of erts/emulator/beam/beam_bif_load.c:2010-2059 (finalize_purge_operation), OTP-29.1.1.
    fn finish(&self, runtime: &Runtime) {
        let scheduler = runtime.scheduler().expect("purge has a scheduler");
        let mut inner = self.inner.lock().unwrap();
        inner.module = None;
        for pid in inner.sprocs.drain(..) {
            if let Some(process) = scheduler.erts_proc_lookup_ref(pid) {
                let mut status = process.lock_status();
                if process.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
                    scheduler.erts_resume_process_locked(&process, &mut status);
                }
            }
        }
        inner.funs.clear();
    }
}

/// `mb->orig_size` of the magic binary `erts_alloc_loader_state` creates:
/// `ERTS_MAGIC_BIN_ORIG_SIZE(sizeof(LoaderState))` for the 64-bit JIT loader, that is the
/// 24-byte magic data offset plus the 568-byte `LoaderState` of beam/jit/load.h.
const LOADER_STATE_MAGIC_ORIG_SIZE: usize = 24 + 568;

mod raw;
use raw::Prepared;

/// `erlang:has_prepared_code_on_load/1`.
// Port of erts/emulator/beam/beam_bif_load.c (has_prepared_code_on_load_1), OTP-29.1.1.
pub(crate) extern "C" fn has_prepared_code_on_load_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [prepared] = crate::bif_table::bif_args::<1>(reg);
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
    crate::natives::bif::bif_process::<1>(c_p, reg, i, |process, args| finish(process, &args))
}

/// `erlang:delete_module/1`.
// Port of erts/emulator/beam/beam_bif_load.c (delete_module_1), OTP-29.1.1.
pub(crate) extern "C" fn delete_module_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    crate::natives::bif::bif_process::<1>(c_p, reg, i, |process, args| {
        delete_module_1_body(process, &args)
    })
}

/// `erts_internal:purge_module/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_purge_module_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<2>(c_p, reg, i, |process, args| {
        purge_module_2_body(process, &args)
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
    crate::natives::bif::bif_process::<2>(c_p, reg, i, |process, args| {
        check_dirty_process_code_2_body(process, &args)
    })
}

/// `erlang:finish_after_on_load/2`.
// Port of erts/emulator/beam/beam_bif_load.c (finish_after_on_load_2), OTP-29.1.1.
pub(crate) extern "C" fn finish_after_on_load_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process::<2>(c_p, reg, i, |process, args| {
        finish_after_on_load_2_body(process, &args)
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
    crate::natives::bif::bif_process::<3>(c_p, reg, i, |process, args| {
        send_copy_request(process, &args)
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
    crate::natives::bif::bif_process::<0>(c_p, reg, i, |process, _| release_area_switch(process))
}

fn has_prepared_code_on_load(term: Term) -> Result<Term, VmError> {
    let has_on_load = term
        .with_magic_payload::<Prepared, _>(Prepared::has_on_load)
        .ok_or_else(badarg)?;
    Ok(Term::atom(if has_on_load {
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
                let mut heap = ProcessHeapHandle(&mut process.heap);
                from_owned(&OwnedTerm::Binary(meta.beam.checksum.to_vec()), &mut heap)
                    .map_err(|_| badarg())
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

// Port of erts/emulator/beam/beam_bif_load.c:232-264 (erts_internal_prepare_loading_2),
// OTP-29.1.1.
fn prepare(vm: &Vm, process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let Some(name) = args.first().and_then(|arg| module_name(*arg)) else {
        return Err(badarg());
    };
    let binary = *args.get(1).ok_or_else(badarg)?;
    let prepared = arinsal_term::erl_bits::with_aligned_bytes(binary, |bytes| {
        let refn = arinsal_sched::unique::ordinary_ref_words(process.next_ref());
        let magic =
            MagicBin::with_orig_size_and_refn(Prepared::new(), LOADER_STATE_MAGIC_ORIG_SIZE, refn);
        let beam = arinsal_beam::read(bytes).map_err(PrepareLoadingError::Decode)?;
        if beam.module != name {
            return Err(PrepareLoadingError::Module(VmError::Load(beam.module)));
        }
        let code = vm.prepare_loading(beam)?;
        magic
            .downcast_ref::<Prepared>()
            .expect("allocated loader state")
            .prepare(code);
        Ok(magic)
    })
    .ok_or_else(badarg)?;
    let magic = match prepared {
        Ok(magic) => magic,
        Err(error) => {
            match error {
                PrepareLoadingError::Decode(cause) => {
                    report_beam_load_error(process, &name, beam_load_reason(&cause));
                }
                PrepareLoadingError::Compile(
                    arinsal_beamjit::CompileError::Parse(message)
                    | arinsal_beamjit::CompileError::Assemble(message),
                ) if message.contains("opcode") => {
                    report_beam_load_error(
                        process,
                        &name,
                        BeamLoadReason {
                            line: 436,
                            text: "invalid opcode",
                        },
                    );
                }
                _ => {}
            }
            return make_tuple(
                process,
                &[Term::atom(atoms::ERROR), Term::atom(atoms::BADFILE)],
            );
        }
    };
    // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_prepare_loading_2),
    // OTP-29.1.1: `HAlloc(BIF_P, ERTS_MAGIC_REF_THING_SIZE)` takes a heap fragment when the
    // young heap is full, so no collection happens here. The magic binary charges
    // `orig_size` of `erts_alloc_loader_state` (beam_load.c) to the virtual binary heap.
    Ok(TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).magic_ref(magic))
}

// Port of erts/emulator/beam/beam_load.c:372-414 (beam_load_report_error), OTP-29.1.1.
fn report_beam_load_error(process: &Process, module: &str, reason: BeamLoadReason) {
    let runtime = process.runtime;
    let Some(pid) = process.self_pid() else {
        return;
    };
    let group_leader = process.heap.abi.group_leader;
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

// Port of erts/emulator/beam/beam_bif_load.c:340-372 (finish_loading_1), OTP-29.1.1.
fn finish(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    if !try_seize_code_load_permission(process) {
        return Err(erts_bif_yield(
            process,
            crate::bif_table::BIF_ERLANG_FINISH_LOADING_1,
            args,
        ));
    }
    let result = finish_stage(process, args);
    // A load waiting for its code barrier keeps the permission; commit_code_ix releases it.
    if !matches!(result, Err(VmError::TrapExport(_))) {
        release_code_load_permission(process.runtime);
    }
    result
}

// Port of erts/emulator/beam/beam_bif_load.c:340-507 (finish_loading_1), OTP-29.1.1.
fn finish_stage(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let Some(codes) = args.first().and_then(|term| list(*term)) else {
        return Err(badarg());
    };
    let mut modules = Vec::with_capacity(codes.len());
    for code in codes {
        // `erts_module_for_prepared_code` reads the header while the BIF arguments own it.
        let (module, on_load) = code
            .with_magic_payload::<Prepared, _>(|prepared| {
                Some((prepared.module_for_prepared_code()?, prepared.has_on_load()))
            })
            .flatten()
            .ok_or_else(badarg)?;
        modules.push((code, module, on_load));
    }
    if modules.len() > 1 && modules.iter().any(|&(_, _, on_load)| on_load) {
        return Err(system_limit());
    }

    let staging = crate::code_ix::global().start_staging(modules.len());
    let conflicts = staging.with(|tables| {
        for &(_, module, _) in &modules {
            let name = global_atoms().text(module).expect("prepared module atom");
            tables.loaded.put_module(name);
            tables.loaded.entry_mut(&module).unwrap().seen = 0;
        }
        let mut duplicates = Vec::new();
        for &(_, module, _) in &modules {
            let entry = tables.loaded.entry_mut(&module).unwrap();
            if entry.seen != 0 {
                duplicates.push(module);
            }
            entry.seen = 1;
        }
        if !duplicates.is_empty() {
            return Some(("duplicated", duplicates));
        }
        let not_purged = modules
            .iter()
            .filter_map(|&(_, module, _)| {
                let entry = tables.loaded.entry(&module).unwrap();
                (entry.curr.is_some() && entry.old.is_some()).then_some(module)
            })
            .collect::<Vec<_>>();
        (!not_purged.is_empty()).then_some(("not_purged", not_purged))
    });
    if let Some((reason, conflicts)) = conflicts {
        let result = load_exception_list(process, crate::atom_cache::put(reason), conflicts)?;
        return staging_epilogue(process, staging, false, false, std::iter::empty(), result);
    }

    let blocking = !crate::trace_bp::on_load_patterns_of(process).is_empty()
        || modules.iter().any(|&(_, module, _)| {
            let name = global_atoms().text(module).expect("prepared module atom");
            crate::trace_bp::module_has_breakpoints(process, name)
        });
    let finalize = |process: &mut Process| {
        if blocking {
            for &(_, module, _) in &modules {
                let name = global_atoms().text(module).expect("prepared module atom");
                crate::trace_bp::module_code_changed(process, name);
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
                .downcast_ref::<Prepared>()
                .expect("validated loader state");
            let state = prepared.take_code();
            Vm::finish_loading(&staging, state, on_load);
            if on_load {
                on_load_modules.push(module);
            }
        }
        let res = if on_load_modules.is_empty() {
            Term::atom(atoms::OK)
        } else {
            load_exception_list(process, Term::atom(atoms::ON_LOAD), on_load_modules)?
        };
        staging_epilogue(
            process,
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
        let mut result = Ok(Term::NIL);
        process
            .runtime
            .scheduler()?
            .with_thread_progress_blocked(|| result = finalize(process));
        return result;
    }
    finalize(process)
}

// Port of erts/emulator/beam/beam_bif_load.c:326-338 (exception_list), OTP-29.1.1.
fn load_exception_list(
    process: &mut Process,
    reason: Term,
    modules: Vec<Atom>,
) -> Result<Term, VmError> {
    let names = make_list(process, modules.into_iter().rev().map(Term::atom))?;
    make_tuple(process, &[reason, names])
}

// Port of erts/emulator/beam/beam_bif_load.c:510-571 (staging_epilogue), OTP-29.1.1. With
// `blocking` the caller runs this with thread progress blocked and releases the permission,
// as it also does when `commit` is false.
fn staging_epilogue(
    process: &mut Process,
    staging: crate::code_ix::Staging,
    commit: bool,
    blocking: bool,
    modules: impl Iterator<Item = Atom>,
    res: Term,
) -> Result<Term, VmError> {
    if !commit {
        staging.abort();
        return Ok(res);
    }
    if blocking {
        staging.end().commit();
        for module in modules {
            let name = global_atoms().text(module).expect("prepared module atom");
            apply_on_load_patterns(process, name);
        }
        crate::code_ix::erts_blocking_code_barrier();
        return Ok(res);
    }
    // `commit_code_ix` commits the ended staging area after the code barrier.
    let _ended = staging.end();
    schedule_commit_code_ix(process);
    crate::suspend::suspend_self(process);
    Err(erts_bif_yield_return(process, res))
}

/// Apply every session's `trace_pattern(on_load, ...)` to a freshly loaded module.
// Port of erts/emulator/beam/beam_bif_load.c:944-975 (set_on_load_trace_pattern), OTP-29.1.1.
pub(crate) fn apply_on_load_patterns(process: &Process, name: &str) {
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
    let Ok(beam) = arinsal_beam::read(bytes) else {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    };
    let mut heap = ProcessHeapHandle(&mut process.heap);
    from_owned(&OwnedTerm::Binary(beam.checksum.to_vec()), &mut heap).map_err(|_| system_limit())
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

// Port of erts/emulator/beam/beam_bif_load.c:679-736 (delete_module_1), OTP-29.1.1.
fn delete(process: &mut Process, name: &str) -> Result<Term, VmError> {
    enum Module {
        NotPurged,
        Undefined,
        Current,
        // The module entry remains after purge, so a later delete is still true.
        Purged,
    }
    let staging = crate::code_ix::global().start_staging(0);
    let ix = staging.ix();
    let module = staging.with(|tables| {
        if tables.loaded.has_old(name) {
            Module::NotPurged
        } else if tables.loaded.contains_key(name) {
            Module::Current
        } else if tables.known_modules.contains(name) {
            Module::Purged
        } else {
            Module::Undefined
        }
    });
    let (success, res) = match module {
        Module::NotPurged => {
            // The logger call may create export stubs: the staging area is aborted first, so
            // they go to the active tables.
            staging.abort();
            let runtime = process.runtime;
            let pid = process.self_pid().expect("delete_module has a caller");
            let group_leader = process.heap.abi.group_leader;
            crate::utils::send_error_to_logger_str(
                runtime,
                pid,
                group_leader,
                &format!(
                    "Module {} must be purged before deleting\n",
                    arinsal_etf::OwnedTerm::Atom(name.to_owned())
                ),
            );
            return Err(badarg());
        }
        Module::Undefined => (false, Term::atom(atoms::UNDEFINED)),
        Module::Current | Module::Purged => (true, Term::atom(atoms::TRUE)),
    };
    // Tracing needs to go single threaded.
    let current = matches!(module, Module::Current);
    let blocking = current && crate::trace_bp::module_has_breakpoints(process, name);
    let finalize = |process: &mut Process| {
        if current {
            if blocking {
                crate::trace_bp::module_code_changed(process, name);
            }
            // delete_code.
            let module = arinsal_term::global_atoms().get(name);
            staging.with(|tables| {
                tables.loaded.make_current_old(name);
                crate::load::retract_module_records(name);
                tables.deleted.insert(name.to_owned());
                tables.module_files.remove(name);
                if let Some(module) = module {
                    crate::export::delete_code(tables, module, ix);
                }
            });
        }
        staging_epilogue(process, staging, success, blocking, std::iter::empty(), res)
    };
    if blocking {
        let mut result = Ok(Term::NIL);
        process
            .runtime
            .scheduler()?
            .with_thread_progress_blocked(|| result = finalize(process));
        return result;
    }
    finalize(process)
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
fn purge(process: &mut Process, name: &str, phase: &str, args: &[Term]) -> Result<Term, VmError> {
    let runtime = process.runtime;
    let state = erts_purge_state();
    match phase {
        "prepare" | "prepare_on_load" => {
            if state.is_prepared() {
                return purge_badarg(runtime, state);
            }
            if !try_seize_code_stage_permission(process) {
                return Err(erts_bif_yield(
                    process,
                    crate::bif_table::BIF_ERTS_INTERNAL_PURGE_MODULE_2,
                    args,
                ));
            }
            let code = &runtime.code;
            let code_ix = code.active();
            let (old, saved_old) = if phase == "prepare_on_load" {
                code.update_active(|tables| match tables.loaded.take_on_load(name) {
                    Some(on_load) => (Some(on_load), tables.loaded.set_old(name, on_load)),
                    None => (None, None),
                })
            } else {
                (code_tables(code_ix).loaded.old(name), None)
            };
            let Some(id) = old else {
                release_code_stage_permission(runtime);
                return Ok(Term::atom(atoms::FALSE));
            };
            let tables = code.active_tables();
            let range = tables.code_meta[id]
                .as_ref()
                .and_then(|meta| meta.beamasm.as_ref())
                .map(|native| {
                    let (start, end) = native.code_range();
                    start..end
                });
            state.prepare(name, saved_old, code_ix, range, tables.fun_entries());
            if !state.has_pending_funs() {
                release_code_stage_permission(runtime);
            }
            runtime.scheduler()?.erts_schedule_thr_prgr_later_op(
                resume_purger,
                runtime as *const Runtime as *mut (),
                runtime.purger_later_op.as_list_node(),
            );
            crate::suspend::suspend_self(process);
            Err(erts_bif_yield_return(process, Term::atom(atoms::TRUE)))
        }
        "abort" => {
            if !state.is_module(name) {
                return purge_badarg(runtime, state);
            }
            if state.abort_prepare(runtime.code.active()) {
                runtime.scheduler()?.erts_schedule_thr_prgr_later_op(
                    finalize_purge_abort,
                    runtime as *const Runtime as *mut (),
                    runtime.purger_later_op.as_list_node(),
                );
                crate::suspend::suspend_self(process);
                return Err(erts_bif_yield_return(process, Term::atom(atoms::FALSE)));
            }
            state.finish(runtime);
            Ok(Term::atom(atoms::FALSE))
        }
        "complete" => {
            if !state.is_module(name) {
                return purge_badarg(runtime, state);
            }
            if !try_seize_code_mod_permission(process) {
                return Err(erts_bif_yield(
                    process,
                    crate::bif_table::BIF_ERTS_INTERNAL_PURGE_MODULE_2,
                    args,
                ));
            }
            let code_ix = runtime.code.active();
            state.complete_fun_purge(code_ix);
            // g_code_fix: drop the old version's slot once nothing references it.
            let mut freed = Vec::new();
            let saved_old = state.inner.lock().unwrap().saved_old.take();
            let removed = runtime.code.update_active(|tables| {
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
                if let Some(id) = saved_old {
                    tables.loaded.set_old(name, id);
                }
                removed.is_some()
            });
            let literals: Vec<_> = freed
                .into_iter()
                .filter_map(|native| native.unpublish())
                .collect();
            release_code_mod_permission(runtime);
            if state.has_pending_funs() {
                release_code_stage_permission(runtime);
            }
            state.finish(runtime);
            for area in literals {
                process.persistent_terms().retire_module_area(area);
                arinsal_sched::erts_proc_sched_data_ref(process, |esdp| {
                    super::sys::wake_literal_collector(process, esdp);
                })
                .expect("purge has scheduler data");
            }
            Ok(Term::atom(if removed { atoms::TRUE } else { atoms::FALSE }))
        }
        _ => purge_badarg(runtime, state),
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:2330 (raise_badarg), OTP-29.1.1.
fn purge_badarg(runtime: &Runtime, state: &PurgeState) -> Result<Term, VmError> {
    if state.has_pending_funs() {
        release_code_stage_permission(runtime);
    }
    Err(badarg())
}

// Port of erts/emulator/beam/beam_bif_load.c:2064 (resume_purger), OTP-29.1.1.
fn resume_purger(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<Runtime>(data);
    let purger = runtime.code_purger.get().expect("the system purger");
    runtime
        .scheduler()
        .expect("purge has a scheduler")
        .erts_resume_process(purger.clone());
}

// Port of erts/emulator/beam/beam_bif_load.c:2074 (finalize_purge_abort), OTP-29.1.1.
fn finalize_purge_abort(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<Runtime>(data);
    let state = erts_purge_state();
    state.abort_finalize(runtime.code.active());
    release_code_stage_permission(runtime);
    state.finish(runtime);
    resume_purger(data);
}

// Port of erts/emulator/beam/beam_bif_load.c:837-938 (erts_internal_finish_after_on_load_2),
// OTP-29.1.1.
fn finish_after_on_load(process: &mut Process, module: Atom, keep: bool) -> Result<Term, VmError> {
    let name = global_atoms().text(module).ok_or_else(badarg)?;
    if !code_tables(erts_active_code_ix()).loaded.has_on_load(name) {
        return Err(badarg());
    }
    let result = Term::atom(atoms::TRUE);
    let code = crate::code_ix::global();
    if !keep {
        crate::export::finish_after_on_load(&code.active_tables(), module, false, code.active());
        return Ok(result);
    }

    let staging = code.start_staging(0);
    let ix = staging.ix();
    let blocking = !crate::trace_bp::on_load_patterns_of(process).is_empty();
    let scheduler = process.runtime.scheduler()?;
    let finalize = || {
        staging.with(|tables| {
            crate::export::finish_after_on_load(tables, module, true, ix);
            if let Some(id) = tables.loaded.take_on_load(name)
                && let Some(previous) = tables.make_current(name, id)
            {
                tables.loaded.set_old(name, previous);
            }
        });
        staging_epilogue(
            process,
            staging,
            true,
            blocking,
            std::iter::once(module),
            result,
        )
    };
    if blocking {
        let mut result = Ok(Term::NIL);
        scheduler.with_thread_progress_blocked(|| result = finalize());
        result
    } else {
        finalize()
    }
}

fn delete_module_1_body(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let name = module_name(args[0]).ok_or_else(badarg)?;
    // Port of erts/emulator/beam/beam_bif_load.c:691-694, OTP-29.1.1.
    if !try_seize_code_load_permission(process) {
        return Err(erts_bif_yield(
            process,
            crate::bif_table::BIF_ERLANG_DELETE_MODULE_1,
            args,
        ));
    }
    let result = delete(process, &name);
    // A delete waiting for its code barrier keeps the permission; commit_code_ix releases it.
    if !matches!(result, Err(VmError::TrapExport(_))) {
        release_code_load_permission(process.runtime);
    }
    result
}

fn purge_module_2_body(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let allowed = process.runtime.code_purger.get().is_some_and(|purger| {
        process
            .signal_probe()
            .expect("the running caller")
            .is_process(purger)
    });
    if !allowed {
        return Err(notsup());
    }
    let (Some(name), Some(phase)) = (module_name(args[0]), module_name(args[1])) else {
        return purge_badarg(process.runtime, erts_purge_state());
    };
    purge(process, &name, &phase, args)
}

fn check_dirty_process_code_2_body(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/beam_bif_load.c:634
    // (erts_internal_check_dirty_process_code_2), OTP-29.1.1.
    // notsup is raised before argument checks when the caller is not a
    // dirty-process signal handler.
    let caller = process.self_pid().expect("a running signal handler");
    if !dirty_signal_handler(process, caller) {
        return Err(notsup());
    }
    let pid = Pid::from_term(args[0]).ok_or_else(badarg)?;
    let name = module_name(args[1]).ok_or_else(badarg)?;
    if pid == caller {
        return Ok(Term::atom(arinsal_term::atoms::NORMAL));
    }
    let result = arinsal_sched::erts_proc_sched_data_ref(process, |esdp| {
        arinsal_sched::erts_proc_lookup_raw(esdp, pid, |target| {
            if !target.in_dirty_state() {
                return (Term::atom(atoms::NORMAL), 0);
            }
            target
                .try_lock_main(|target, state| {
                    let (references, reds) = if state & psflg::EXITING != 0 {
                        (false, 0)
                    } else {
                        check_process_code(target, &name)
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
        .unwrap_or((Term::atom(atoms::FALSE), 0))
    })
    .expect("a running signal handler has scheduler data");
    super::bif::bump_reds(&mut process.heap.abi.fcalls, &process.psd, result.1);
    Ok(result.0)
}

fn finish_after_on_load_2_body(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let module = args[0].as_atom().ok_or_else(badarg)?;
    let keep = args[1].as_atom().ok_or_else(badarg)?;
    if keep != atoms::TRUE && keep != atoms::FALSE {
        return Err(badarg());
    }
    // Port of erts/emulator/beam/beam_bif_load.c:828-831, OTP-29.1.1.
    if !try_seize_code_load_permission(process) {
        return Err(erts_bif_yield(
            process,
            crate::bif_table::BIF_ERLANG_FINISH_AFTER_ON_LOAD_2,
            args,
        ));
    }
    let result = finish_after_on_load(process, module, keep == atoms::TRUE);
    if !matches!(result, Err(VmError::TrapExport(_))) {
        release_code_load_permission(process.runtime);
    }
    result
}

fn notsup() -> VmError {
    VmError::Trap(exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::NOTSUP,
    )))
}

// Port of erts/emulator/beam/beam_bif_load.c:1804 (`BIF_P != erts_literal_area_collector`),
// OTP-29.1.1.
fn literal_collector(process: &Process) -> bool {
    process
        .runtime
        .literal_collector
        .get()
        .is_some_and(|collector| {
            process
                .signal_probe()
                .expect("a running collector")
                .is_process(collector)
        })
}

// Port of erts/emulator/beam/beam_bif_load.c:1794
// (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
// Persistent-term and purged-module literal areas share the collector queue.
fn release_area_switch(process: &mut Process) -> Result<Term, VmError> {
    if !literal_collector(process) {
        return Err(notsup());
    }
    match process.persistent_terms().collector_switch() {
        arinsal_pterm::RlaSwitch::Done => Ok(Term::atom(arinsal_term::atoms::FALSE)),
        arinsal_pterm::RlaSwitch::Publish { new_area } => {
            // publish_new_info (beam_bif_load.c:1830-1861): resume after thread progress, so
            // every scheduler has observed the new area and block index before scanning.
            let runtime = process.runtime;
            runtime.scheduler()?.erts_schedule_thr_prgr_later_op(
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
    let collector = runtime
        .literal_collector
        .get()
        .expect("the system collector");
    runtime
        .scheduler()
        .expect("collector has a scheduler")
        .erts_resume_process_locked(collector, &mut collector.lock_status());
}

/// Wake the literal collector after the last blocker of an old block index exits.
// Port of erts/emulator/beam/beam_bif_load.c:1684-1724 (wakeup_literal_area_collector), OTP-29.1.1.
pub(crate) fn unblock_release_literal_area(runtime: &'static Runtime) {
    let scheduler = runtime
        .scheduler()
        .expect("literal release unblocks after scheduler initialization");
    let sched_id = arinsal_erts_process::current_normal_scheduler().map_or(1, |worker| worker + 1);
    scheduler.erts_schedule_misc_aux_work(sched_id, move || wakeup_literal_area_collector(runtime));
}

// Port of erts/emulator/beam/beam_bif_load.c:1684 (wakeup_literal_area_collector), OTP-29.1.1.
fn wakeup_literal_area_collector(runtime: &Runtime) {
    let collector = runtime
        .literal_collector
        .get()
        .expect("the system collector");
    let message = crate::process::Message::immediate(Term::atom(atoms::COPY_LITERALS));
    arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        let _ = arinsal_sched::erts_queue_system_message(esdp, collector, message);
    })
    .expect("the collector wakeup runs on a scheduler");
}

// Port of erts/emulator/beam/beam_bif_load.c:1750
// (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
// The collector owns the area selection; each request names its active area.
fn send_copy_request(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    if !literal_collector(process) {
        return Err(notsup());
    }
    let target = Pid::from_term(args[0]).ok_or_else(badarg)?;
    let how = module_name(args[2]).ok_or_else(badarg)?;
    let how = match how.as_str() {
        "init" => LiteralCopyHow::Init,
        "check_gc" => LiteralCopyHow::CheckGc,
        "need_gc" => LiteralCopyHow::NeedGc,
        _ => return Err(badarg()),
    };
    let Some(area_id) = process.persistent_terms().collector_area() else {
        return Err(notsup());
    };
    let requester = process.self_pid().expect("a running collector");
    let request = crate::process::Message::literal_copy_request(args[1], how, target)?;
    // Port of erts/emulator/beam/beam_bif_load.c:1750 (erts_literal_area_collector_send_copy_request_3):
    // `init` is the ERTS_SIG_Q_OP_CLA signal, `check_gc` / `need_gc` schedule a system task
    // (erts_schedule_cla_gc) at the target's user priority.
    arinsal_sched::erts_proc_sched_data_ref(process, |esdp| {
        let failed = if how == LiteralCopyHow::Init {
            let signal = Signal::LiteralAreaCopy(Box::new(arinsal_sched::LiteralAreaCopyRequest {
                area_id,
                request,
                how,
                requester,
                yield_data: None,
            }));
            arinsal_sched::erts_proc_sig_send_signal(esdp, requester, target, signal)
                .err()
                .map(|error| {
                    let (_, Signal::LiteralAreaCopy(request)) = error.into_parts() else {
                        unreachable!("the signal was a literal-area copy request");
                    };
                    request.request
                })
        } else {
            let mut task = Some(crate::signals::Pending {
                id: process.next_ref(),
                from: requester,
                op: crate::signals::RemoteOp::CopyLiteralArea {
                    area_id,
                    request,
                    how,
                },
            });
            let rejected = arinsal_sched::erts_proc_lookup_raw(esdp, target, |target| {
                arinsal_sched::erts_schedule_cla_gc(esdp, target, task.take().unwrap())
            });
            match rejected {
                Some(Ok(())) => None,
                Some(Err(refused)) => Some(refused.task),
                None => task,
            }
            .map(|task| {
                let crate::signals::RemoteOp::CopyLiteralArea { request, .. } = task.op else {
                    unreachable!("the system task was a literal-area copy request");
                };
                request
            })
        };
        if let Some(request) = failed {
            let _ = arinsal_sched::erts_send_message(
                esdp,
                requester,
                requester,
                request.literal_copy_reply(Term::atom(atoms::OK)),
            );
        }
    })
    .expect("a running literal collector has scheduler data");
    Ok(Term::atom(arinsal_term::atoms::OK))
}

fn dirty_signal_handler(process: &Process, pid: Pid) -> bool {
    let runtime = process.runtime;
    runtime.dirty_signal_handlers.lock().unwrap().contains(&pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::natives::erl_bif_coverage::{coverage_mode_from, get_coverage, reset_coverage};
    use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
    use arinsal_loader::CoverageMode;

    /// `erlang:finish_loading/1` of `binaries` in a process of the node, which commits after
    /// its code barrier.
    fn loaded(vm: &mut Vm, bytes: &[u8]) -> OwnedTerm {
        let module = arinsal_beam::parse(bytes).unwrap().module;
        let mut process = Process::new(crate::boot::test_runtime());
        let binary = from_owned(
            &OwnedTerm::Binary(bytes.to_vec()),
            &mut ProcessHeapHandle(&mut process.heap),
        )
        .unwrap();
        let result = vm
            .eval_scheduled(
                "erlang",
                "load_module",
                &[crate::atom_cache::put(&module), binary],
                1,
            )
            .unwrap()
            .term;
        // `load_module/2` reports `finish_loading/1`'s `{Reason,[Module]}` as `{error,Reason}`.
        match &result {
            OwnedTerm::Tuple(fields) => match fields.as_slice() {
                [OwnedTerm::Atom(tag), _] if tag == "module" => OwnedTerm::Atom("ok".into()),
                [OwnedTerm::Atom(tag), reason] if tag == "error" => OwnedTerm::Tuple(vec![
                    reason.clone(),
                    OwnedTerm::List {
                        elems: vec![OwnedTerm::Atom(module.clone())],
                        tail: Box::new(OwnedTerm::Nil),
                    },
                ]),
                _ => panic!("load_module result: {fields:?}"),
            },
            other => panic!("load_module result: {other:?}"),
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
        let mut process = Process::new(crate::boot::test_runtime());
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
        let mut process = Process::new(crate::boot::test_runtime());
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
        let mut process = Process::new(crate::boot::test_runtime());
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
        let actual = to_owned(
            get_debug_info(
                &mut Process::new(crate::boot::test_runtime()),
                crate::atom_cache::put(module),
            )
            .unwrap(),
        )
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
            get_debug_info(
                &mut Process::new(crate::boot::test_runtime()),
                crate::atom_cache::put(debug_module),
            )
            .unwrap(),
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
        let mut process = Process::new(crate::boot::test_runtime());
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
        let deleted = vm
            .eval_scheduled(
                "erlang",
                "delete_module",
                &[crate::atom_cache::put("arinsal_hot_delete")],
                1,
            )
            .unwrap()
            .term;
        assert_eq!(
            deleted,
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
        let control = reference
            .compile_named(
                "arinsal_atomic_control",
                r#"
-module(arinsal_atomic_control).
-export([run/5]).
run(A1,A2,A3,B1,B2) ->
    ok = load(A1,B1),
    ok = load(A2,B2),
    load(A3,B1).
load(A,B) ->
    erlang:finish_loading([erlang:prepare_loading(arinsal_atomic_a,A),
                           erlang:prepare_loading(arinsal_atomic_b,B)]).
"#,
                &[],
            )
            .unwrap();
        reference.load("arinsal_atomic_control", &control).unwrap();
        let expected = reference.call(
            "arinsal_atomic_control",
            "run",
            &[&a1, &a2, &a3, &b1, &b2].map(|bytes| OwnedTerm::Binary(bytes.clone())),
        );
        let CallResult::Ok(expected) = expected else {
            panic!("OTP finish_loading result: {expected:?}");
        };
        let mut vm = crate::boot::test_node();
        assert_eq!(loaded(&mut vm, &control), OwnedTerm::Atom("ok".into()));
        let mut process = Process::new(crate::boot::test_runtime());
        let args = [&a1, &a2, &a3, &b1, &b2].map(|bytes| {
            from_owned(
                &OwnedTerm::Binary(bytes.clone()),
                &mut ProcessHeapHandle(&mut process.heap),
            )
            .unwrap()
        });
        let actual = vm
            .eval_scheduled("arinsal_atomic_control", "run", &args, 1)
            .unwrap()
            .term;
        similar_asserts::assert_eq!(actual, expected);
        similar_asserts::assert_eq!(
            value(&mut vm, "arinsal_atomic_a"),
            OwnedTerm::Atom("v2".into())
        );
        similar_asserts::assert_eq!(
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
                .text(),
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
                let mut process = Process::new(crate::boot::test_runtime());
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
        use similar_asserts::assert_eq;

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
        vm.eval_scheduled(
            "erlang",
            "finish_after_on_load",
            &[
                crate::atom_cache::put("arinsal_hot_onload"),
                Term::atom(atoms::TRUE),
            ],
            1,
        )
        .unwrap();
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
    fn rejected_batches_preserve_prepared_references_and_bind_local_funs() {
        let reference = RefErl::start().expect("OTP 29.1.1");
        let module = "arinsal_prepared_owner";
        let beam = reference
            .compile_named(
                module,
                r#"
-module(arinsal_prepared_owner).
-export([funs/1]).
funs(N) -> {fun(X) -> X + 1 end, fun(X) -> X + N end}.
"#,
                &[],
            )
            .unwrap();
        let control_module = "arinsal_prepared_owner_control";
        let control = reference
            .compile_named(
                control_module,
                r#"
-module(arinsal_prepared_owner_control).
-export([run/1]).
run(Bin) ->
    M = arinsal_prepared_owner,
    P = erlang:prepare_loading(M, Bin),
    Q = erlang:prepare_loading(M, Bin),
    Before = erlang:function_exported(M, funs, 1),
    Invalid = finish([P, not_prepared]),
    Improper = finish([P | not_a_list]),
    DuplicateRef = finish([P, P]),
    DuplicateModule = finish([P, Q]),
    Loaded = finish([P]),
    Consumed = finish([P]),
    {Plain, Captured} = M:funs(9),
    {Before, Invalid, Improper, DuplicateRef, DuplicateModule, Loaded, Consumed,
     erlang:fun_info(Plain, arity), Plain(2),
     erlang:fun_info(Captured, arity), Captured(2), finish([Q])}.
finish(Refs) ->
    try erlang:finish_loading(Refs) catch error:Reason -> Reason end.
"#,
                &[],
            )
            .unwrap();
        reference.load(control_module, &control).unwrap();
        let expected = reference.call(control_module, "run", &[OwnedTerm::Binary(beam.clone())]);
        assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&control).unwrap();
        let mut heap = arinsal_term::VecHeap::new();
        let binary = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
        let result = vm
            .eval_scheduled(control_module, "run", &[binary], 1)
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
    use arinsal_difftest::{CallResult, CompareMode, compare};
    use arinsal_etf::OwnedTerm;
    use arinsal_term::{VecHeap, from_owned};
    use similar_asserts::assert_eq;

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
            let node = crate::boot::test_node();
            let mut input_heap = VecHeap::new();
            let name = crate::atom_cache::put(module);
            let binary = from_owned(&OwnedTerm::Binary(beam), &mut input_heap).unwrap();
            let mut process = Process::new(crate::boot::test_runtime());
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
        let compile =
            |name: &str, source: &str| reference.compile_named(name, source, &[]).unwrap();
        let [a, b] = ["boot_loop1_batch_a", "boot_loop1_batch_b"].map(|module| {
            compile(
                module,
                &format!("-module({module}). -export([run/0]). run() -> ok."),
            )
        });
        let control = compile(
            "boot_loop1_batch_control",
            r#"
-module(boot_loop1_batch_control).
-export([run/2]).
run(A,B) ->
    erlang:finish_loading([erlang:prepare_loading(boot_loop1_batch_a,A),
                           erlang:prepare_loading(boot_loop1_batch_b,B)]).
"#,
        );
        let args = [&a, &b].map(|bytes| OwnedTerm::Binary(bytes.clone()));
        reference
            .load("boot_loop1_batch_control", &control)
            .unwrap();
        let expected = reference.call("boot_loop1_batch_control", "run", &args);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&control).unwrap();
        let mut process = Process::new(crate::boot::test_runtime());
        let args = args.map(|arg| from_owned(&arg, &mut process.heap).unwrap());
        let actual = vm
            .eval_scheduled("boot_loop1_batch_control", "run", &args, 1)
            .unwrap();
        compare(&CallResult::Ok(actual.term), &expected, CompareMode::Exact).unwrap();
        for module in ["boot_loop1_batch_a", "boot_loop1_batch_b"] {
            assert!(
                code_tables(erts_active_code_ix())
                    .loaded
                    .contains_key(module)
            );
        }
    }
}
