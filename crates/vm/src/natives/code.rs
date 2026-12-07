//! Code loading and module query natives.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (prepare_loading, finish_loading,
//! has_prepared_code_on_load, delete_module, purge_module, check_process_code,
//! call_on_load is the i_call_on_load_function instruction, finish_after_on_load,
//! beamfile_chunk, beamfile_module_md5, get_debug_info, literal-area collector),
//! OTP-29.1.1.

use crate::Pid;
use crate::Process;
use crate::code_ix::{
    erts_active_code_ix, release_code_load_permission, release_code_mod_permission,
    release_code_stage_permission, try_seize_code_load_permission, try_seize_code_mod_permission,
    try_seize_code_stage_permission,
};
use crate::load::PrepareLoadingError;
use crate::module::{
    Module, erts_get_module, erts_put_module, erts_rlock_old_code, erts_rwlock_old_code,
};
use crate::natives::bif::{
    erts_bif_prep_error, erts_bif_prep_trap_ret, erts_bif_prep_yield_return, erts_bif_yield_ret,
};
use crate::psflg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::exc::{EXC_BADARG, EXC_NOTSUP, EXC_SYSTEM_LIMIT};
use arinsal_term::{Atom, HeapReservation, Term, TermBuilder, atoms, global_atoms};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

// Port of erts/emulator/beam/beam_bif_load.c (sys_proc_outstanding_req_limit), OTP-29.1.1.
static SYS_PROC_OUTSTANDING_REQ_LIMIT: AtomicU64 = AtomicU64::new(0);

/// Initialize the outstanding request limit in `erts_beam_bif_load_init`.
pub(crate) fn init_outstanding_system_requests_limit(limit: u64) {
    assert!((1..u64::from(arinsal_term::ptab::PTAB_MAX_SIZE)).contains(&limit));
    SYS_PROC_OUTSTANDING_REQ_LIMIT.store(limit, Ordering::Relaxed);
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

static WAIT_RELEASE_LITERAL_AREA_SWITCH_EXPORT: OnceLock<&'static arinsal_term::ExportEntry> =
    OnceLock::new();

// Port of erts/emulator/beam/beam_bif_load.c (erts_code_purger, erts_literal_area_collector,
// purger_lop_data, later_literal_area_switch), OTP-29.1.1.
pub(crate) static ERTS_CODE_PURGER: OnceLock<crate::ProcRef> = OnceLock::new();
pub(crate) static ERTS_LITERAL_AREA_COLLECTOR: OnceLock<crate::ProcRef> = OnceLock::new();
static PURGER_LOP_DATA: crate::ErtsThrPrgrLaterOp = crate::ErtsThrPrgrLaterOp::new();
static LATER_LITERAL_AREA_SWITCH: crate::ErtsThrPrgrLaterOp = crate::ErtsThrPrgrLaterOp::new();

// Port of erts/emulator/beam/beam_bif_load.c (committer_state), OTP-29.1.1.
static COMMITTER_STATE: CommitterState = CommitterState {
    stager: AtomicPtr::new(std::ptr::null_mut()),
    barrier: crate::code_ix::ErtsCodeBarrier::new(),
};

struct CommitterState {
    stager: AtomicPtr<()>,
    barrier: crate::code_ix::ErtsCodeBarrier,
}

/// Initialize the `erts_internal` continuation installed by `init_release_literal_areas`.
// Port of erts/emulator/beam/beam_bif_load.c:1575,1604 (init_release_literal_areas), OTP-29.1.1.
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
    if stager.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
        stager.erts_resume_locked(&mut status);
    }
}

/// The fields of `purge_state` (beam_bif_load.c:50-66) that `purge_state.mtx` protects.
/// One purge may be prepared at a time; funs into the old instance are "pending
/// purge" until it completes or aborts.
struct PurgeInner {
    module: Option<String>,
    /// `sprocs`: processes suspended in `erts_code_purger:pending_purge_lambda/3`.
    sprocs: Vec<Pid>,
    /// Global fun-table entries whose active code address is in the old module.
    funs: Vec<&'static arinsal_term::FunEntry>,
    /// The previous old instance during a purge of failed on-load code.
    saved_old: Option<crate::module::ModuleInstance>,
}

/// `static ErtsPurgeState purge_state` of beam_bif_load.c: one per runtime system.
static PURGE_STATE: PurgeState = PurgeState::new(PurgeInner {
    module: None,
    sprocs: Vec::new(),
    funs: Vec::new(),
    saved_old: None,
});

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
            if let Some(p) = scheduler.erts_proc_lookup_ref(pid) {
                let mut status = p.lock_status();
                if p.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
                    scheduler.erts_resume_process_locked(&p, &mut status);
                }
            }
        }
        inner.funs.clear();
    }
}

mod raw;
use crate::load::LoaderState;
use raw::PurgeState;

/// `erlang:has_prepared_code_on_load/1`.
// Port of erts/emulator/beam/beam_bif_load.c (has_prepared_code_on_load_1), OTP-29.1.1.
pub(crate) extern "C" fn has_prepared_code_on_load_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [prepared] = crate::bif_table::bif_args::<1>(reg);
    match has_prepared_code_on_load(prepared) {
        Some(value) => value.word(),
        None => crate::natives::bif::bif_badarg(c_p),
    }
}

/// `erts_internal:prepare_loading/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_prepare_loading_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_prepare_loading_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    prepare(p, &args).word()
}

/// `erlang:finish_loading/1`.
// Port of erts/emulator/beam/beam_bif_load.c (finish_loading_1), OTP-29.1.1.
pub(crate) extern "C" fn finish_loading_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    finish(p, &args).word()
}

/// `erlang:delete_module/1`.
// Port of erts/emulator/beam/beam_bif_load.c (delete_module_1), OTP-29.1.1.
pub(crate) extern "C" fn delete_module_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    delete_module_1_body(p, &args).word()
}

/// `erts_internal:purge_module/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_purge_module_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    purge_module_2_body(p, &args).word()
}

/// `erts_internal:check_process_code/1`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_check_process_code_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_check_process_code_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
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
    .word()
}

/// `erts_internal:check_dirty_process_code/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_check_dirty_process_code_2),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_check_dirty_process_code_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    check_dirty_process_code_2_body(p, &args).word()
}

/// `erlang:finish_after_on_load/2`.
// Port of erts/emulator/beam/beam_bif_load.c (finish_after_on_load_2), OTP-29.1.1.
pub(crate) extern "C" fn finish_after_on_load_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    finish_after_on_load_2_body(p, &args).word()
}

/// `erts_internal:beamfile_chunk/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_beamfile_chunk_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_beamfile_chunk_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    beamfile_chunk(p, &args).word()
}

/// `erts_internal:beamfile_module_md5/1`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_beamfile_module_md5_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_beamfile_module_md5_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [binary] = crate::bif_table::bif_args::<1>(reg);
    beamfile_module_md5(p, binary).word()
}

/// `code:get_debug_info/1`.
// Port of erts/emulator/beam/beam_bif_load.c (code_get_debug_info_1), OTP-29.1.1.
pub(crate) extern "C" fn code_get_debug_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [module] = crate::bif_table::bif_args::<1>(reg);
    get_debug_info(p, module).word()
}

/// `erts_literal_area_collector:send_copy_request/3`.
// Port of erts/emulator/beam/beam_bif_load.c
// (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_literal_area_collector_send_copy_request_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let args = crate::bif_table::bif_args::<3>(reg);
    send_copy_request(c_p.cast(), args).word()
}

/// `erts_literal_area_collector:release_area_switch/0`.
// Port of erts/emulator/beam/beam_bif_load.c
// (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_literal_area_collector_release_area_switch_0(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    release_area_switch(p).word()
}

fn has_prepared_code_on_load(term: Term) -> Option<Term> {
    let has_on_load = term.with_magic_payload::<LoaderState, _>(LoaderState::has_on_load)?;
    Some(Term::atom(if has_on_load {
        atoms::TRUE
    } else {
        atoms::FALSE
    }))
}

fn did_trap(p: &Process, result: Term) -> bool {
    result == Term::NON_VALUE && p.heap.abi.exc.freason == arinsal_term::exc::TRAP
}

fn list(term: Term) -> Option<Vec<Term>> {
    let mut result = Vec::new();
    // SAFETY: Arguments remain rooted in the calling process heap throughout dispatch.
    let mut iter = unsafe { arinsal_term::ListIter::new(term) };
    result.extend(&mut iter);
    (iter.tail() == Term::NIL).then_some(result)
}

fn make_list(p: &mut crate::CP<'_>, values: impl IntoIterator<Item = Term>) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).list_from_iter(values)
}

fn make_tuple(p: &mut crate::CP<'_>, values: &[Term]) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .tuple(values)
        .expect("a code info tuple is far below the tuple arity limit")
}

fn info_list(p: &mut crate::CP<'_>, items: impl IntoIterator<Item = Term>) -> Term {
    make_list(p, items)
}

// Port of erts/emulator/beam/erl_bif_info.c (get_module_info, module_info_0/1), OTP-29.1.1.
pub(crate) fn module_info(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let ix = erts_active_code_ix();
    let Some(name) = args[0].as_atom() else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(instance) = erts_get_module(&name, ix).and_then(Module::curr) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let code = instance;
    let value = |field: &str, p: &mut crate::CP<'_>| -> Term {
        match field {
            "module" => args[0],
            "exports" => {
                // Port of erts/emulator/beam/erl_bif_info.c:5825 (exported_from_module),
                // OTP-29.1.1. The export index is walked from 0 and consed, which is
                // reverse insertion order. The error-handler trampoline marks unresolved imports.
                let mut exports = Vec::new();
                for export in crate::export::exports_of(name, ix).rev() {
                    if crate::export::is_export_trampoline_active(export, ix)
                        && export.trampoline_op() == arinsal_term::OP_CALL_ERROR_HANDLER
                    {
                        continue;
                    }
                    exports.push(make_tuple(
                        p,
                        &[
                            Term::atom(export.function()),
                            Term::small(i64::from(export.arity())).unwrap(),
                        ],
                    ));
                }
                info_list(p, exports)
            }
            "functions" => {
                // Port of erts/emulator/beam/erl_bif_info.c:5735 (functions_in_module),
                // OTP-29.1.1. The code header is walked from the end and consed, which
                // is func_info order.
                let hdr = code.code_hdr();
                let num_functions = crate::code_ix::raw::code_header_num_functions(hdr);
                let mut functions = Vec::with_capacity(num_functions);
                for i in 0..num_functions {
                    let mfa = crate::code_ix::raw::code_header_function_mfa(hdr, i);
                    // A function named `[]` is a stub for a BIF that is ignored.
                    if let Some(function) =
                        Term::from_immed_word(mfa.function).filter(|term| term.is_atom())
                    {
                        functions.push(make_tuple(
                            p,
                            &[function, Term::small(mfa.arity as i64).unwrap()],
                        ));
                    }
                }
                info_list(p, functions)
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5772-5805 (nifs_in_module), OTP-29.1.1.
            "nifs" => {
                let mut nifs = Vec::new();
                // `erts_nif_get_funcs(mod->curr.nif)`: the functions of the library entry.
                if let Some(functions) = crate::natives::nif::instance_nif_functions(instance) {
                    for (function, arity) in functions {
                        nifs.push(make_tuple(
                            p,
                            &[
                                crate::atom_cache::put(&function),
                                Term::small(i64::from(arity)).unwrap(),
                            ],
                        ));
                    }
                }
                info_list(p, nifs)
            }
            "native" => Term::atom(atoms::FALSE),
            // Port of erts/emulator/beam/erl_bif_info.c:5817-5823 (native_addresses), OTP-29.1.1.
            "native_addresses" => info_list(p, []),
            // Port of erts/emulator/beam/erl_bif_info.c:5866 (attributes_for_module)
            // and :5889 (compilation_info_for_module), OTP-29.1.1.
            "attributes" | "compile" => {
                let chunks = crate::code_ix::raw::code_header_chunks(code.code_hdr());
                let chunk = if field == "attributes" {
                    chunks.attr
                } else {
                    chunks.compile
                };
                let Some((ext, size_on_heap)) = chunk else {
                    return Term::NIL;
                };
                let Some(body) = ext.strip_prefix(&[131]) else {
                    return erts_bif_prep_error(p, EXC_BADARG);
                };
                // `beam_load_finish_emit` ran `erts_decode_ext_size` on `ext` and stored
                // `size_on_heap` in the code header, rejecting any invalid chunk at load.
                let body = arinsal_external::external_dec_size::ValidatedBytes::of(
                    Some(arinsal_term::dist_ext::B2tValidation::new(body)),
                    body,
                )
                .expect("chunk validated at load");
                let result = {
                    let mut heap = ProcessHeapHandle(p.heap_mut());
                    let mut reserved = HeapReservation::new(&mut heap, size_on_heap);
                    let result =
                        arinsal_external::external_dec_term::erts_decode_ext(&mut reserved, body);
                    if result.is_some() {
                        reserved.finish();
                    }
                    result
                };
                result.unwrap_or_else(|| erts_bif_prep_error(p, EXC_BADARG))
            }
            // Port of erts/emulator/beam/erl_bif_info.c:5913 (md5_of_module), OTP-29.1.1.
            "md5" => {
                let chunks = crate::code_ix::raw::code_header_chunks(code.code_hdr());
                TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                    .new_binary_from_data(chunks.md5)
            }
            _ => erts_bif_prep_error(p, EXC_BADARG),
        }
    };
    if args.len() == 2 {
        let Some(field) = module_name(args[1]) else {
            return erts_bif_prep_error(p, EXC_BADARG);
        };
        return value(&field, p);
    }
    let mut pairs = Vec::new();
    // Port of erts/emulator/beam/erl_bif_info.c:5947 (module_info_0), OTP-29.1.1.
    for field in ["module", "exports", "attributes", "compile", "md5"] {
        let field_value = value(field, p);
        if field_value == Term::NON_VALUE {
            return field_value;
        }
        pairs.push(make_tuple(p, &[crate::atom_cache::put(field), field_value]));
    }
    info_list(p, pairs)
}

fn module_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|name| name.to_string())
}

// Port of erts/emulator/beam/beam_bif_load.c:232-264 (erts_internal_prepare_loading_2),
// OTP-29.1.1.
fn prepare(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let Some(module) = args.first().and_then(|arg| arg.as_atom()) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let name = global_atoms().text(module).expect("atom text").to_string();
    let Some(&binary) = args.get(1) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let group_leader = p.process().heap.abi.group_leader;
    let Some(prepared) = arinsal_term::erl_bits::with_aligned_bytes(binary, |bytes| {
        let magic = crate::load::erts_alloc_loader_state();
        let stp = magic
            .downcast_ref::<LoaderState>()
            .expect("allocated loader state");
        crate::load::erts_prepare_loading(stp, group_leader, module, bytes)?;
        Ok(magic)
    }) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let magic = match prepared {
        Ok(magic) => magic,
        Err(error) => {
            match error {
                PrepareLoadingError::Load { line, text } => {
                    report_beam_load_error(p.process(), &name, BeamLoadReason { line, text });
                }
                PrepareLoadingError::Compile(
                    arinsal_beamjit::CompileError::Parse(message)
                    | arinsal_beamjit::CompileError::Assemble(message),
                ) if message.contains("opcode") => {
                    report_beam_load_error(
                        p.process(),
                        &name,
                        BeamLoadReason {
                            line: 436,
                            text: "invalid opcode".to_owned(),
                        },
                    );
                }
                _ => {}
            }
            return make_tuple(p, &[Term::atom(atoms::ERROR), Term::atom(atoms::BADFILE)]);
        }
    };
    // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_prepare_loading_2),
    // OTP-29.1.1: `HAlloc(BIF_P, ERTS_MAGIC_REF_THING_SIZE)` takes a heap fragment when the
    // young heap is full, so no collection happens here. The magic binary charges
    // `orig_size` of `erts_alloc_loader_state` (beam_load.c) to the virtual binary heap.
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).magic_ref(magic)
}

// Port of erts/emulator/beam/beam_load.c:372-414 (beam_load_report_error), OTP-29.1.1.
fn report_beam_load_error(p: &Process, module: &str, reason: BeamLoadReason) {
    let Some(pid) = p.self_pid() else {
        return;
    };
    let group_leader = p.heap.abi.group_leader;
    let text = format!(
        "beam/beam_load.c({}): Error loading module {}:\n  {}\n",
        reason.line, module, reason.text
    );
    crate::utils::send_error_to_logger_str(pid, group_leader, &text);
}

struct BeamLoadReason {
    line: u16,
    text: String,
}

// Port of erts/emulator/beam/beam_bif_load.c:340-372 (finish_loading_1), OTP-29.1.1.
fn finish(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    if !try_seize_code_load_permission(p.proc_ptr()) {
        return erts_bif_yield_ret(p, crate::bif_table::BIF_ERLANG_FINISH_LOADING_1, args);
    }
    let result = finish_stage(p, args);
    // A load waiting for its code barrier keeps the permission; commit_code_ix releases it.
    if !did_trap(p.process(), result) {
        release_code_load_permission();
    }
    result
}

// Port of erts/emulator/beam/beam_bif_load.c:340-507 (finish_loading_1), OTP-29.1.1.
fn finish_stage(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let Some(codes) = args.first().and_then(|term| list(*term)) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let mut modules = Vec::with_capacity(codes.len());
    for code in codes {
        // `erts_module_for_prepared_code` reads the header while the BIF arguments own it.
        let Some((module, on_load)) = code
            .with_magic_payload::<LoaderState, _>(|prepared| {
                Some((prepared.module_for_prepared_code()?, prepared.has_on_load()))
            })
            .flatten()
        else {
            return erts_bif_prep_error(p, EXC_BADARG);
        };
        modules.push((code, module, on_load));
    }
    if modules.len() > 1 && modules.iter().any(|&(_, _, on_load)| on_load) {
        return erts_bif_prep_error(p, EXC_SYSTEM_LIMIT);
    }

    let staging = crate::code_ix::erts_start_staging_code_ix(modules.len());
    let conflicts = {
        let ix = staging.ix();
        for &(_, module, _) in &modules {
            erts_put_module(module).seen.store(0, Ordering::Relaxed);
        }
        let mut duplicates = Vec::new();
        for &(_, module, _) in &modules {
            let entry = erts_get_module(&module, ix).unwrap();
            if entry.seen.swap(1, Ordering::Relaxed) != 0 {
                duplicates.push(module);
            }
        }
        if !duplicates.is_empty() {
            Some(("duplicated", duplicates))
        } else {
            let not_purged = modules
                .iter()
                .filter_map(|&(_, module, _)| {
                    let entry = erts_get_module(&module, ix).unwrap();
                    (entry.curr().is_some() && entry.old().is_some()).then_some(module)
                })
                .collect::<Vec<_>>();
            (!not_purged.is_empty()).then_some(("not_purged", not_purged))
        }
    };
    if let Some((reason, conflicts)) = conflicts {
        let result = load_exception_list(p, crate::atom_cache::put(reason), conflicts);
        return staging_epilogue(p, staging, false, false, std::iter::empty(), result);
    }

    let ix = staging.ix();
    let blocking = crate::natives::erl_bif_trace::erts_is_on_load_trace_enabled()
        || modules.iter().any(|&(_, module, _)| {
            erts_get_module(&module, ix).is_some_and(Module::has_breakpoints)
        });
    let finalize = |p: &mut crate::CP<'_>| {
        if blocking {
            for &(_, module, _) in &modules {
                let entry = erts_get_module(&module, ix).expect("prepared module entry");
                if entry.has_breakpoints() {
                    crate::trace_bp::module_code_changed(entry);
                }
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
                .downcast_ref::<LoaderState>()
                .expect("validated loader state");
            crate::load::erts_finish_loading(&staging, prepared);
            if on_load {
                on_load_modules.push(module);
            }
        }
        let res = if on_load_modules.is_empty() {
            Term::atom(atoms::OK)
        } else {
            load_exception_list(p, Term::atom(atoms::ON_LOAD), on_load_modules)
        };
        staging_epilogue(
            p,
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
        let mut result = Term::NIL;
        crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| result = finalize(p));
        return result;
    }
    finalize(p)
}

// Port of erts/emulator/beam/beam_bif_load.c:326-338 (exception_list), OTP-29.1.1.
fn load_exception_list(p: &mut crate::CP<'_>, reason: Term, modules: Vec<Atom>) -> Term {
    let names = make_list(p, modules.into_iter().rev().map(Term::atom));
    make_tuple(p, &[reason, names])
}

// Port of erts/emulator/beam/beam_bif_load.c:510-571 (staging_epilogue), OTP-29.1.1. With
// `blocking` the caller runs this with thread progress blocked and releases the permission,
// as it also does when `commit` is false.
fn staging_epilogue(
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
    // Port of erts/emulator/beam/beam_bif_load.c:1160-1166, OTP-29.1.1:
    // the current instruction pointer is checked after the two fixed reductions.
    if !heap.abi.i.is_null() && in_native(heap.abi.i.addr()) {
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

/// `read_iff_list(iff_list, &res)`: the IFF id of a list of four bytes.
// Port of erts/emulator/beam/beam_bif_load.c:135-163 (read_iff_list), OTP-29.1.1.
fn read_iff_list(mut iff_list: Term) -> Option<u32> {
    let mut iff = 0u32;
    for _ in 0..4 {
        let (octet, tail) = arinsal_term::erl_iolist::iolist_cons(iff_list)?;
        iff_list = tail;
        let octet = octet.as_small().filter(|octet| (0..=255).contains(octet))?;
        iff = (iff << 8) | octet as u32;
    }
    (iff_list == Term::NIL).then_some(iff)
}

// Port of erts/emulator/beam/beam_bif_load.c:165-200 (erts_internal_beamfile_chunk_2),
// OTP-29.1.1.
fn beamfile_chunk(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let Some(search_iff) = read_iff_list(args[1]) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(found) = arinsal_term::erl_bits::with_aligned_bytes(args[0], |start| {
        let iff = arinsal_beamops::iff_init(start)?;
        let chunk = arinsal_beamops::iff_read_chunk(&iff, search_iff)?;
        (!chunk.is_empty()).then(|| {
            (
                chunk.as_ptr() as usize - start.as_ptr() as usize,
                chunk.len(),
            )
        })
    }) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some((offset, size)) = found else {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
    };
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .sub_binary_bif(args[0], offset * 8, size * 8)
        .unwrap_or_else(|_| erts_bif_prep_error(p, EXC_BADARG))
}

// Port of erts/emulator/beam/beam_bif_load.c:205-229 (erts_internal_beamfile_module_md5_1),
// OTP-29.1.1.
fn beamfile_module_md5(p: &mut crate::CP<'_>, binary: Term) -> Term {
    let Some(checksum) = arinsal_term::erl_bits::with_aligned_bytes(binary, |bytes| {
        let mut beam = arinsal_beam::BeamFile::default();
        if arinsal_beamops::beamfile_read(bytes, &mut beam).is_err() {
            return None;
        }
        let checksum = beam.checksum;
        arinsal_beam::beamfile_free(&mut beam);
        Some(checksum)
    }) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    match checksum {
        Some(checksum) => {
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).new_binary_from_data(&checksum)
        }
        None => Term::atom(arinsal_term::atoms::UNDEFINED),
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:1275-1459 (code_get_debug_info_1), OTP-29.1.1.
fn get_debug_info(p: &mut crate::CP<'_>, module: Term) -> Term {
    const MAP3_SZ: usize = 10;
    const LOADER_X_REG: u64 = 0x3;
    const LOADER_Y_REG: u64 = 0x7;

    let Some(module) = module.as_atom() else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(instance) = erts_get_module(&module, erts_active_code_ix()).and_then(Module::curr)
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let hdr = instance.code_hdr();
    let lt = crate::code_ix::raw::code_header_line_table(hdr);
    let Some(items) = crate::code_ix::raw::code_header_debug_items(hdr) else {
        return Term::atom(atoms::NONE);
    };
    let small = |word: u64| crate::native_hooks::from_raw(word).as_small();
    let mut alloc_size = 0usize;
    let active_items: Vec<_> = items
        .iter()
        // An item without an `i_debug_line` (never instrumented) has no location.
        .filter(|item| item.location_index != u32::MAX)
        .map(|item| {
            let terms = crate::code_ix::raw::debug_item_terms(item);
            let num_vars = item.num_vars as usize;
            let calls_terms = &terms[2 * num_vars..];
            // [ {Line, #{frame_size => FrameSize, vars => Pairs, calls => Calls}} ]
            alloc_size += 2 + 3 + MAP3_SZ + num_vars * (2 + 3 + 3);
            let mut n = calls_terms.len();
            while n != 0 {
                let tp = n - 1;
                alloc_size += 2;
                if n > 1 && small(calls_terms[tp - 1]).is_some() {
                    alloc_size += 3;
                    n -= 2;
                } else if n > 2 && small(calls_terms[tp - 2]).is_some_and(|arity| arity <= 255) {
                    alloc_size += 4;
                    n -= 3;
                } else {
                    n -= 1;
                }
            }
            (item, terms)
        })
        .collect();
    if active_items.is_empty() {
        return Term::NIL;
    }
    let am_entry = crate::atom_cache::put("entry");
    let am_x = crate::atom_cache::put("x");
    let am_y = crate::atom_cache::put("y");
    let am_value = crate::atom_cache::put("value");
    let am_frame_size = crate::atom_cache::put("frame_size");
    let am_vars = crate::atom_cache::put("vars");
    let am_calls = crate::atom_cache::put("calls");
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut reserved = HeapReservation::new(&mut heap, alloc_size);
    let mut builder = TermBuilder::new(&mut reserved);
    let mut result = Term::NIL;
    for (item, terms) in active_items.into_iter().rev() {
        let location = crate::code_ix::raw::line_tab_loc(lt, item.location_index as usize);
        let frame_size = match i32::from(item.frame_size) {
            arinsal_beam::BEAMFILE_FRAMESIZE_ENTRY => am_entry,
            arinsal_beam::BEAMFILE_FRAMESIZE_NONE => Term::atom(atoms::NONE),
            words => Term::make_small(i64::from(words)),
        };
        let num_vars = item.num_vars as usize;
        let mut var_list = Term::NIL;
        for pair in terms[..2 * num_vars].as_chunks::<2>().0.iter().rev() {
            // `loader_tag`: an X or Y register, else a live literal value.
            let (tag, value) = match pair[1] & 0xF {
                LOADER_X_REG => (am_x, Term::make_small((pair[1] >> 4) as i64)),
                LOADER_Y_REG => (am_y, Term::make_small((pair[1] >> 4) as i64)),
                _ => (am_value, crate::native_hooks::from_raw(pair[1])),
            };
            let tagged = builder.tuple2(tag, value);
            let var = builder.tuple2(crate::native_hooks::from_raw(pair[0]), tagged);
            var_list = builder.cons(var, var_list);
        }
        // The calls are read from the last term back: `[Arity + MAX_ARG + 1, Function]` is a
        // local call, `[Arity, Module, Function]` a remote one, anything else a live term.
        let calls_terms = &terms[2 * num_vars..];
        let mut calls_list = Term::NIL;
        let mut n = calls_terms.len();
        while n != 0 {
            let tp = n - 1;
            let call = if n > 1
                && let Some(arity) = small(calls_terms[tp - 1])
            {
                let func = crate::native_hooks::from_raw(calls_terms[tp]);
                n -= 2;
                builder.tuple2(func, Term::make_small(arity - 256))
            } else if n > 2 && small(calls_terms[tp - 2]).is_some_and(|arity| arity <= 255) {
                let module = crate::native_hooks::from_raw(calls_terms[tp - 1]);
                let func = crate::native_hooks::from_raw(calls_terms[tp]);
                let arity = crate::native_hooks::from_raw(calls_terms[tp - 2]);
                n -= 3;
                builder.tuple3(module, func, arity)
            } else {
                let call = crate::native_hooks::from_raw(calls_terms[tp]);
                n -= 1;
                call
            };
            calls_list = builder.cons(call, calls_list);
        }
        let map = builder
            .flatmap_from_arrays(
                &[am_frame_size, am_vars, am_calls],
                &[frame_size, var_list, calls_list],
            )
            .expect("debug info map has 3 distinct keys");
        let entry = builder.tuple2(
            Term::make_small(i64::from(crate::beam_ranges::loc_line(location))),
            map,
        );
        result = builder.cons(entry, result);
    }
    reserved.finish();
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
            let pid = p.process().self_pid().expect("delete_module has a caller");
            let group_leader = p.heap().abi.group_leader;
            let mut text = b"Module ".to_vec();
            arinsal_term::printf_term::erts_printf_t(&mut text, module_term, -1);
            text.extend_from_slice(b" must be purged before deleting\n");
            crate::utils::send_error_to_logger_str(
                pid,
                group_leader,
                &String::from_utf8_lossy(&text),
            );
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
            crate::erl_process::erts_scheduler().erts_schedule_thr_prgr_later_op(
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
                crate::erl_process::erts_scheduler().erts_schedule_thr_prgr_later_op(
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

// Port of erts/emulator/beam/beam_bif_load.c:837-938 (erts_internal_finish_after_on_load_2),
// OTP-29.1.1.
fn finish_after_on_load(p: &mut crate::CP<'_>, module: Atom, keep: bool) -> Term {
    if erts_get_module(&module, erts_active_code_ix())
        .and_then(Module::on_load)
        .is_none()
    {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    let result = Term::atom(atoms::TRUE);
    if !keep {
        crate::export::finish_after_on_load(module, false, erts_active_code_ix());
        return result;
    }

    let staging = crate::code_ix::erts_start_staging_code_ix(0);
    let ix = staging.ix();
    let blocking = crate::natives::erl_bif_trace::erts_is_on_load_trace_enabled();
    let scheduler = crate::erl_process::erts_scheduler();
    let finalize = || {
        let entry = erts_get_module(&module, ix).expect("module with pending on_load code");
        entry.finish_on_load();
        crate::export::finish_after_on_load(module, true, ix);
        let curr = entry.curr().expect("current code after finish_on_load");
        curr.erts_unseal_module();
        curr.clear_on_load();
        curr.erts_seal_module();
        staging_epilogue(p, staging, true, blocking, std::iter::once(module), result)
    };
    if blocking {
        let mut result = Term::NIL;
        scheduler.with_thread_progress_blocked(|| result = finalize());
        result
    } else {
        finalize()
    }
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
    let result = crate::erts_proc_sched_data_ref(p.process(), |esdp| {
        crate::erts_proc_lookup_raw(esdp, pid, |target| {
            if !target.in_dirty_state() {
                return (Term::atom(atoms::NORMAL), 0);
            }
            target
                .try_lock_main(|target, state| {
                    let (references, reds) = if state & psflg::EXITING != 0 {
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
        .unwrap_or((Term::atom(atoms::FALSE), 0))
    })
    .expect("a running signal handler has scheduler data");
    super::bif::bump_reds(p, result.1);
    result.0
}

fn finish_after_on_load_2_body(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let (Some(module), Some(keep)) = (args[0].as_atom(), args[1].as_atom()) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if keep != atoms::TRUE && keep != atoms::FALSE {
        return erts_bif_prep_error(p, EXC_BADARG);
    }
    // Port of erts/emulator/beam/beam_bif_load.c:828-831, OTP-29.1.1.
    if !try_seize_code_load_permission(p.proc_ptr()) {
        return erts_bif_yield_ret(p, crate::bif_table::BIF_ERLANG_FINISH_AFTER_ON_LOAD_2, args);
    }
    let result = finish_after_on_load(p, module, keep == atoms::TRUE);
    if !did_trap(p.process(), result) {
        release_code_load_permission();
    }
    result
}

// Port of erts/emulator/beam/beam_bif_load.c:1758,1804 (`BIF_P != erts_literal_area_collector`),
// OTP-29.1.1.
fn literal_collector(p: &Process) -> bool {
    ERTS_LITERAL_AREA_COLLECTOR
        .get()
        .is_some_and(|collector| p.is_process(collector))
}

// Port of erts/emulator/beam/beam_bif_load.c:1794
// (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
// Persistent-term and purged-module literal areas share the collector queue.
fn release_area_switch(p: &mut crate::CP<'_>) -> Term {
    if !literal_collector(p.process()) {
        return erts_bif_prep_error(p, EXC_NOTSUP);
    }
    match p.process().persistent_terms().collector_switch() {
        arinsal_pterm::RlaSwitch::Done => Term::atom(arinsal_term::atoms::FALSE),
        arinsal_pterm::RlaSwitch::Publish { new_area } => {
            // publish_new_info (beam_bif_load.c:1835-1861): resume after thread progress, so
            // every scheduler has observed the new area and block index before scanning.
            crate::erl_process::erts_scheduler().erts_schedule_thr_prgr_later_op(
                rla_resume,
                std::ptr::null_mut(),
                LATER_LITERAL_AREA_SWITCH.as_list_node(),
            );
            crate::suspend::suspend_self(p);
            if new_area {
                // `ERTS_BIF_YIELD_RETURN(BIF_P, am_true)`.
                return erts_bif_prep_yield_return(p, Term::atom(arinsal_term::atoms::TRUE));
            }
            // `ERTS_VBUMP_ALL_REDS` + `BIF_TRAP0` to this BIF.
            erts_bif_yield_ret(
                p,
                crate::bif_table::BIF_ERTS_LITERAL_AREA_COLLECTOR_RELEASE_AREA_SWITCH_0,
                &[],
            )
        }
        // `BIF_TRAP1(wait_release_literal_area_switch, BIF_P, am_copy_literals)`.
        arinsal_pterm::RlaSwitch::Wait => erts_bif_prep_trap_ret(
            p,
            wait_release_literal_area_switch_export(),
            &[Term::atom(arinsal_term::atoms::COPY_LITERALS)],
        ),
    }
}

/// Resume the collector when `publish_new_info` passes thread progress.
// Port of erts/emulator/beam/beam_bif_load.c:1609 (rla_resume), OTP-29.1.1.
fn rla_resume(_data: *mut ()) {
    let collector = ERTS_LITERAL_AREA_COLLECTOR
        .get()
        .expect("the system collector");
    crate::erl_process::erts_scheduler()
        .erts_resume_process_locked(collector, &mut collector.lock_status());
}

/// Block literal-area release on the current normal scheduler.
// Port of erts/emulator/beam/beam_bif_load.c:1654 (erts_block_release_literal_area), OTP-29.1.1.
pub(crate) fn erts_block_release_literal_area() -> u32 {
    let sched_ix = arinsal_erts_process::current_normal_scheduler()
        .expect("erts_block_release_literal_area requires a normal scheduler");
    arinsal_pterm::global_store().block_release(sched_ix)
}

/// Undo [`erts_block_release_literal_area`] and wake the collector when the wait counter hits zero.
// Port of erts/emulator/beam/beam_bif_load.c:1693 (erts_unblock_release_literal_area), OTP-29.1.1.
pub(crate) fn erts_unblock_release_literal_area(sched_block_ix: u32) {
    if arinsal_pterm::global_store().unblock_release(sched_block_ix) {
        let scheduler = crate::erl_process::erts_scheduler();
        let sched_id =
            arinsal_erts_process::current_normal_scheduler().map_or(1, |worker| worker + 1);
        scheduler.erts_schedule_misc_aux_work(sched_id, wakeup_literal_area_collector);
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:1683 (wakeup_literal_area_collector), OTP-29.1.1.
fn wakeup_literal_area_collector() {
    let collector = ERTS_LITERAL_AREA_COLLECTOR
        .get()
        .expect("the system collector");
    let message = crate::erts_alloc_message_term(Term::atom(atoms::COPY_LITERALS));
    crate::erts_get_scheduler_data(|esdp| {
        let _ = crate::erts_queue_system_message(esdp, collector, message);
    })
    .expect("the collector wakeup runs on a scheduler");
}

/// Queue a `copy_literals` message to `erts_literal_area_collector` after pushing a retired area.
// Port of erts/emulator/beam/beam_bif_load.c:2358-2372 (erts_queue_release_literals), OTP-29.1.1.
pub(crate) fn notify_release_literals(c_p: Option<&Process>) {
    let Some(collector) = ERTS_LITERAL_AREA_COLLECTOR.get() else {
        return;
    };
    let message = crate::erts_alloc_message_term(Term::atom(atoms::COPY_LITERALS));
    match c_p {
        None => {
            crate::erts_get_scheduler_data(|esdp| {
                let _ = crate::erts_queue_system_message(esdp, collector, message);
            })
            .expect("erts_queue_release_literals(NULL) runs on a scheduler");
        }
        Some(c_p) => {
            crate::erts_proc_sched_data_ref(c_p, |esdp| {
                let locks = if std::ptr::eq(c_p, &**collector) {
                    crate::ERTS_PROC_LOCK_MAIN
                } else {
                    0
                };
                let _ = crate::erts_queue_proc_message(esdp, c_p, collector, locks, message);
            })
            .expect("erts_queue_release_literals(c_p) runs on a scheduler");
        }
    }
}

/// Queue a retired literal area and notify `erts_literal_area_collector`.
// Port of erts/emulator/beam/beam_bif_load.c:2341 (erts_queue_release_literals), OTP-29.1.1.
pub(crate) fn erts_queue_release_literals(
    c_p: Option<&Process>,
    literals: arinsal_term::LiteralAreaOwner,
) {
    arinsal_pterm::global_store().retire_module_area(literals);
    notify_release_literals(c_p);
}

// Port of erts/emulator/beam/beam_bif_load.c:1750
// (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
fn send_copy_request(c_p: *mut Process, [to, area, how]: [Term; 3]) -> Term {
    use crate::proc_create::raw;
    let p = &mut crate::CP::bif_p(c_p.cast());
    if !literal_collector(p.process()) {
        return erts_bif_prep_error(p, EXC_NOTSUP);
    }
    let requester = p.pid();
    let Some(target) = Pid::from_term(to) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let mut tmp_heap = [0; 4];
    let req_id = arinsal_term::tuple3_at(tmp_heap.as_mut_ptr(), area, how, to);
    raw::with_proc_sched_data(c_p, |esdp| {
        let how = how.as_atom();
        if how == Some(atoms::INIT) {
            crate::natives::sys::erts_proc_sig_send_cla_request(p.process(), target, req_id);
        } else if matches!(how, Some(atoms::CHECK_GC | atoms::NEED_GC)) {
            // Port of erts/emulator/beam/erl_process.c (erts_schedule_cla_gc), OTP-29.1.1.
            let check = Term::atom(if how == Some(atoms::CHECK_GC) {
                atoms::TRUE
            } else {
                atoms::FALSE
            });
            let mut task = Some(crate::SysTask::new(
                crate::signals::ErtsProcSysTaskType::CopyLiteralArea,
                Term::NIL,
                requester.into(),
                Term::atom(atoms::COPY_LITERALS),
                req_id,
                [check, Term::NON_VALUE],
            ));
            let rejected = crate::erts_proc_lookup_raw(esdp, target, |target| {
                crate::erts_schedule_cla_gc(target, task.take().unwrap())
            });
            let task = match rejected {
                Some(Ok(())) => None,
                Some(Err(refused)) => Some(refused.task),
                None => task,
            };
            if let Some(task) = task {
                crate::signals::notify_sys_task_executed(c_p, esdp, task, Term::atom(atoms::OK));
            }
        } else {
            return erts_bif_prep_error(p, EXC_BADARG);
        }
        Term::atom(atoms::OK)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval_carrier::Vm;
    use crate::natives::erl_bif_coverage::coverage_mode_from;
    use arinsal_beamops::CoverageMode;
    use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};
    use arinsal_etf::OwnedTerm;
    use arinsal_term::{from_owned, to_owned};

    /// `erlang:finish_loading/1` of `binaries` in a process of the node, which commits after
    /// its code barrier.
    fn loaded(vm: &mut Vm, bytes: &[u8]) -> OwnedTerm {
        let module = arinsal_beamops::disasm::read(bytes)
            .unwrap()
            .module()
            .to_owned();
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let binary = from_owned(
            &OwnedTerm::Binary(bytes.to_vec()),
            &mut ProcessHeapHandle(p.heap_mut()),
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
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let binary = from_owned(&OwnedTerm::Binary(beam.clone()), p.heap_mut()).unwrap();
        let chunk_id = make_list(
            p,
            b"Code"
                .iter()
                .map(|value| Term::small(i64::from(*value)).unwrap()),
        );
        let chunk = to_owned(beamfile_chunk(p, &[binary, chunk_id])).unwrap();
        let md5 = to_owned(beamfile_module_md5(p, binary)).unwrap();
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
        crate::erl_init::set_erts_coverage_mode(CoverageMode::FunctionCounters);
        loaded(&mut vm, &beam);
        vm.eval_scheduled(module, "run", &[], 1).unwrap();
        let actual = vm
            .eval_scheduled(
                "code",
                "get_coverage",
                &[
                    Term::atom(arinsal_term::atoms::FUNCTION),
                    crate::atom_cache::put(module),
                ],
                1,
            )
            .unwrap()
            .term;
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
        crate::erl_init::set_erts_coverage_mode(CoverageMode::LineCounters);
        loaded(&mut vm, &beam);
        vm.eval_scheduled(module, "run", &[], 1).unwrap();
        let module = crate::atom_cache::put(module);
        let line = vm
            .eval_scheduled(
                "code",
                "get_coverage",
                &[Term::atom(atoms::LINE), module],
                1,
            )
            .unwrap()
            .term;
        let cover_id = vm
            .eval_scheduled(
                "code",
                "get_coverage",
                &[crate::atom_cache::put("cover_id_line"), module],
                1,
            )
            .unwrap()
            .term;
        let actual = OwnedTerm::Tuple(vec![line, cover_id]);
        similar_asserts::assert_eq!(actual, expected);
        similar_asserts::assert_eq!(
            vm.eval_scheduled("code", "reset_coverage", &[module], 1)
                .unwrap()
                .term,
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
        let actual = to_owned(get_debug_info(
            &mut crate::boot::test_empty_process().c_p(),
            crate::atom_cache::put(module),
        ))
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
        let actual = to_owned(get_debug_info(
            &mut crate::boot::test_empty_process().c_p(),
            crate::atom_cache::put(debug_module),
        ))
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
        crate::erl_init::set_erts_coverage_mode(CoverageMode::Function);
        loaded(&mut vm, &beam);
        vm.eval_scheduled(module, "run", &[], 1).unwrap();
        let actual = vm
            .eval_scheduled(
                "code",
                "get_coverage",
                &[
                    Term::atom(arinsal_term::atoms::FUNCTION),
                    crate::atom_cache::put(module),
                ],
                1,
            )
            .unwrap()
            .term;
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
            erts_get_module("arinsal_hot_versions", erts_active_code_ix())
                .is_some_and(|module| module.old().is_some()),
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
            erts_get_module("arinsal_hot_delete", erts_active_code_ix())
                .and_then(Module::curr)
                .is_none()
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
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let args = [&a1, &a2, &a3, &b1, &b2].map(|bytes| {
            from_owned(
                &OwnedTerm::Binary(bytes.clone()),
                &mut ProcessHeapHandle(p.heap_mut()),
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
        crate::fixture_code::load(&mut vm, &bytes).unwrap();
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
                let mut owner = crate::boot::test_empty_process();
                let p = &mut owner.c_p();
                let terms: Vec<_> = args
                    .iter()
                    .map(|arg| {
                        let mut heap = ProcessHeapHandle(p.heap_mut());
                        from_owned(arg, &mut heap).unwrap()
                    })
                    .collect();
                let value = module_info(p, &terms);
                assert_ne!(value, Term::NON_VALUE);
                let actual = CallResult::Ok(to_owned(value).unwrap());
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

    fn rewrite_beam_chunk(beam: &[u8], tag: &[u8; 4], replacement: Option<&[u8]>) -> Vec<u8> {
        assert_eq!(&beam[0..4], b"FOR1");
        assert_eq!(&beam[8..12], b"BEAM");
        let mut out = Vec::with_capacity(beam.len());
        out.extend_from_slice(&beam[0..12]);
        let mut at = 12;
        while at + 8 <= beam.len() {
            let chunk_tag = &beam[at..at + 4];
            let len = u32::from_be_bytes(beam[at + 4..at + 8].try_into().unwrap()) as usize;
            let padded = (len + 3) & !3;
            let body = &beam[at + 8..at + 8 + len];
            if chunk_tag == tag {
                if let Some(new_body) = replacement {
                    out.extend_from_slice(chunk_tag);
                    out.extend_from_slice(&(new_body.len() as u32).to_be_bytes());
                    out.extend_from_slice(new_body);
                    let pad = ((new_body.len() + 3) & !3) - new_body.len();
                    out.resize(out.len() + pad, 0);
                }
            } else {
                out.extend_from_slice(chunk_tag);
                out.extend_from_slice(&(len as u32).to_be_bytes());
                out.extend_from_slice(body);
                let pad = padded - len;
                out.resize(out.len() + pad, 0);
            }
            at += 8 + padded;
        }
        let form_len = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&form_len.to_be_bytes());
        out
    }

    #[test]
    fn module_info_attr_and_compile_sizes_in_code_header() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping code header attr/compile size test");
            return;
        };
        let bytes = reference
            .compile_named(
                "arinsal_hdr_sizes",
                concat!(
                    "-module(arinsal_hdr_sizes). ",
                    "-rich({1.5, <<1,2,3,4>>, #{k => [1, 2, 1000000000000000000000000]}}). ",
                    "-export([value/0]). ",
                    "value() -> ok."
                ),
                &[],
            )
            .unwrap();
        reference.load("arinsal_hdr_sizes", &bytes).unwrap();
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &bytes).unwrap();
        let mod_atom = arinsal_term::global_atoms()
            .intern("arinsal_hdr_sizes")
            .unwrap();
        let instance = erts_get_module(&mod_atom, erts_active_code_ix())
            .and_then(Module::curr)
            .expect("loaded module");
        let chunks = crate::code_ix::raw::code_header_chunks(instance.code_hdr());
        let (attr_bytes, attr_words) = chunks.attr.expect("attr chunk present");
        let (compile_bytes, compile_words) = chunks.compile.expect("compile chunk present");
        assert_eq!(
            attr_words,
            arinsal_external::external_dec_size::erts_decode_ext_size(attr_bytes)
                .unwrap()
                .0
        );
        assert_eq!(
            compile_words,
            arinsal_external::external_dec_size::erts_decode_ext_size(compile_bytes)
                .unwrap()
                .0
        );
        for field in [None, Some("attributes"), Some("compile")] {
            let mut args = vec![OwnedTerm::Atom("arinsal_hdr_sizes".into())];
            if let Some(field) = field {
                args.push(OwnedTerm::Atom(field.into()));
            }
            let expected = reference.call("erlang", "get_module_info", &args);
            let mut owner = crate::boot::test_empty_process();
            let p = &mut owner.c_p();
            let terms: Vec<_> = args
                .iter()
                .map(|arg| {
                    let mut heap = ProcessHeapHandle(p.heap_mut());
                    from_owned(arg, &mut heap).unwrap()
                })
                .collect();
            let value = module_info(p, &terms);
            assert_ne!(value, Term::NON_VALUE);
            compare(
                &CallResult::Ok(to_owned(value).unwrap()),
                &expected,
                CompareMode::Exact,
            )
            .unwrap();
        }
    }

    #[test]
    fn module_info_stripped_and_corrupt_attr_compile_chunks_match_erl() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping stripped/corrupt attr/compile chunk test");
            return;
        };
        let base = reference
            .compile_named(
                "arinsal_chunk_edge",
                "-module(arinsal_chunk_edge). -author(test). -export([v/0]). v() -> ok.",
                &[],
            )
            .unwrap();

        // Stripped Attr and CInf chunks load cleanly and yield [] for attributes and compile.
        let stripped = rewrite_beam_chunk(&rewrite_beam_chunk(&base, b"Attr", None), b"CInf", None);
        reference.load("arinsal_chunk_edge", &stripped).unwrap();
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &stripped).unwrap();
        let mod_atom = arinsal_term::global_atoms()
            .intern("arinsal_chunk_edge")
            .unwrap();
        let instance = erts_get_module(&mod_atom, erts_active_code_ix())
            .and_then(Module::curr)
            .expect("loaded module");
        let chunks = crate::code_ix::raw::code_header_chunks(instance.code_hdr());
        assert!(chunks.attr.is_none());
        assert!(chunks.compile.is_none());
        for field in ["attributes", "compile"] {
            let args = [
                OwnedTerm::Atom("arinsal_chunk_edge".into()),
                OwnedTerm::Atom(field.into()),
            ];
            let expected = reference.call("erlang", "get_module_info", &args);
            let mut owner = crate::boot::test_empty_process();
            let p = &mut owner.c_p();
            let terms: Vec<_> = args
                .iter()
                .map(|arg| {
                    let mut heap = ProcessHeapHandle(p.heap_mut());
                    from_owned(arg, &mut heap).unwrap()
                })
                .collect();
            let value = module_info(p, &terms);
            assert_eq!(value, Term::NIL);
            compare(
                &CallResult::Ok(to_owned(value).unwrap()),
                &expected,
                CompareMode::Exact,
            )
            .unwrap();
        }

        // Corrupted Attr or CInf chunks fail prepare_loading with {error, badfile} as in erts.
        for (tag, bad_bytes) in [
            (b"Attr", &[131u8, 255u8][..]),
            (b"Attr", &[130u8, 106u8][..]),
            (b"CInf", &[131u8, 255u8][..]),
        ] {
            let corrupt = rewrite_beam_chunk(&base, tag, Some(bad_bytes));
            let expected = reference.call(
                "erlang",
                "prepare_loading",
                &[
                    OwnedTerm::Atom("arinsal_chunk_edge".into()),
                    OwnedTerm::Binary(corrupt.clone()),
                ],
            );
            let mut owner = crate::boot::test_empty_process();
            let p = &mut owner.c_p();
            let bin = {
                let mut heap = ProcessHeapHandle(p.heap_mut());
                from_owned(&OwnedTerm::Binary(corrupt), &mut heap).unwrap()
            };
            let result = prepare(p, &[Term::atom(mod_atom), bin]);
            compare(
                &CallResult::Ok(to_owned(result).unwrap()),
                &expected,
                CompareMode::Exact,
            )
            .unwrap();
        }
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
            erts_get_module("arinsal_hot_onload", erts_active_code_ix())
                .and_then(Module::curr)
                .is_none()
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
        crate::fixture_code::load(&mut vm, &v1).unwrap();
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &wait).unwrap();
        crate::fixture_code::load(&mut vm, &old).unwrap();
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &old).unwrap();
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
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
        crate::fixture_code::load(&mut vm, &v1).unwrap();
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &target).unwrap();
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
        crate::fixture_code::load(&mut vm, &control).unwrap();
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
    use arinsal_term::{VecHeap, from_owned, to_owned};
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
            let mut owner = crate::boot::test_empty_process();
            let p = &mut owner.c_p();
            let prepared = prepare(p, &[name, binary]);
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
        crate::fixture_code::load(&mut vm, &control).unwrap();
        let mut owner = crate::boot::test_empty_process();
        let p = &mut owner.c_p();
        let args = args.map(|arg| from_owned(&arg, p.heap_mut()).unwrap());
        let actual = vm
            .eval_scheduled("boot_loop1_batch_control", "run", &args, 1)
            .unwrap();
        compare(&CallResult::Ok(actual.term), &expected, CompareMode::Exact).unwrap();
        for module in ["boot_loop1_batch_a", "boot_loop1_batch_b"] {
            assert!(
                erts_get_module(module, erts_active_code_ix())
                    .and_then(Module::curr)
                    .is_some()
            );
        }
    }
}
