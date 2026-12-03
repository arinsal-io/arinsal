// Port of erts/emulator/beam/erl_bif_persistent.c, OTP-29.1.1.
mod raw;

use super::{bif, sys};
use crate::{ExportTrap, Process, VmError, process::Runtime};
use arinsal_beamasm::ProcessHeader;
use arinsal_pterm::{CopyBudget, EraseContext, PutContext, TableUpdate};
use arinsal_sched::{ProcRef, psflg};
use arinsal_term::{
    ExportEntry, HeapReservation, MagicBin, ProcessHeapHandle, Term, TermBuilder, TermError, atoms,
    exc,
};
use std::sync::{Mutex, OnceLock, atomic::Ordering};
use std::task::Poll;

static GET_ALL_EXPORT: OnceLock<ExportEntry> = OnceLock::new();
static INFO_EXPORT: OnceLock<ExportEntry> = OnceLock::new();
static PUT_COMMON_EXPORT: OnceLock<ExportEntry> = OnceLock::new();

/// Initialize the private exports of the persistent-term BIFs.
// Port of erl_bif_persistent.c (erts_init_bif_persistent_term).
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &GET_ALL_EXPORT,
        "persistent_term",
        "get_all_trap",
        2,
        crate::bif_table::bif!(get_all_trap),
    );
    crate::bif_traps::init_hidden_export(
        &INFO_EXPORT,
        "persistent_term",
        "info_trap",
        1,
        crate::bif_table::bif!(info_trap),
    );
    crate::bif_traps::init_hidden_export(
        &PUT_COMMON_EXPORT,
        "persistent_term",
        "put_common_trap",
        3,
        crate::bif_table::bif!(put_common_trap),
    );
}

/// The updater and suspended contenders under `update_table_permission_mtx`.
#[derive(Default)]
pub(crate) struct UpdatePermission(Mutex<UpdatePermissionState>);

#[derive(Default)]
struct UpdatePermissionState {
    updater: Option<raw::Updater>,
    queue: Option<raw::UpdateQueueItem>,
}

impl UpdatePermission {
    // Port of erl_bif_persistent.c (try_seize_update_permission).
    fn try_seize(&self, process: &Process) -> bool {
        let mut state = self.0.lock().unwrap();
        let probe = process.signal_probe().expect("persistent-term BIF process");
        let owner = raw::Updater::new(probe.process_ptr::<Process>().into_raw());
        if state.updater.is_none() {
            state.updater = Some(owner);
            return true;
        }
        debug_assert_ne!(state.updater, Some(owner));
        let waiter = probe.erts_proc_inc_refc::<Process>();
        state.queue = Some(raw::UpdateQueueItem::new(waiter, state.queue.take()));
        probe.erts_suspend_self();
        false
    }

    // Port of erl_bif_persistent.c (suspend_updater).
    fn suspend_updater(&self, process: &Process) {
        let probe = process.signal_probe().expect("persistent-term updater");
        let updater = raw::Updater::new(probe.erts_proc_inc_refc::<Process>().into_raw());
        debug_assert_eq!(self.0.lock().unwrap().updater, Some(updater));
        probe.erts_suspend_self();
    }

    // Port of erl_bif_persistent.c (release_update_permission).
    fn release(&self, runtime: &Runtime, release_updater: bool) {
        let mut state = self.0.lock().unwrap();
        debug_assert!(state.updater.is_some());
        let resume = |process: &ProcRef<Process>| {
            let mut status = process.lock_status();
            if process.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
                let scheduler = runtime.scheduler().expect("persistent-term scheduler");
                scheduler.erts_resume_process_locked(process, &mut status);
            }
        };
        if release_updater {
            resume(&state.updater.expect("suspended updater").take_suspended());
        }
        state.updater = None;
        while let Some(mut waiter) = state.queue.take() {
            let (process, next) = waiter.take();
            resume(&process);
            state.queue = next;
            drop(process);
            waiter.free();
        }
    }
}

// Port of erl_bif_persistent.c (TrapData).
struct TrapData {
    table: arinsal_pterm::TableRef,
    idx: usize,
    remaining: usize,
    memory: usize,
    update_permission: Option<&'static Runtime>,
}

arinsal_term::magic_payload!(TrapData => cleanup_trap_data);
arinsal_term::exclusive_magic_payload!(TrapData);

impl TrapData {
    fn new(update_permission: Option<&'static Runtime>) -> Self {
        let table = raw::trap_table();
        Self {
            remaining: table.len(),
            table,
            idx: 0,
            memory: 0,
            update_permission,
        }
    }

    fn release_update_permission(&mut self) {
        if let Some(runtime) = self.update_permission.take() {
            runtime.persistent_term_permission.release(runtime, false);
        }
    }
}

impl Drop for TrapData {
    // Port of erl_bif_persistent.c (cleanup_trap_data).
    fn drop(&mut self) {
        self.release_update_permission();
    }
}

/// `persistent_term:get/0`.
// Port of erl_bif_persistent.c (persistent_term_get_0).
pub(crate) extern "C" fn persistent_term_get_0(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif::bif_process::<0>(c_p, reg, i, |process, _| {
        if !process
            .runtime
            .persistent_term_permission
            .try_seize(process)
        {
            crate::bif_traps::vbump_all_reds(process);
            return Err(VmError::TrapExport(ExportTrap::new(
                crate::bif_table::trap_export(crate::bif_table::BIF_PERSISTENT_TERM_GET_0),
                vec![],
            )));
        }
        let state = TrapData::new(Some(process.runtime));
        let mref = TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
            .magic_ref(MagicBin::new(state));
        continue_get_all(process, mref, Term::NIL)
    })
}

// Port of erl_bif_persistent.c (persistent_term_get_all_trap).
extern "C" fn get_all_trap(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif::bif_process::<2>(c_p, reg, i, |process, [mref, result]| {
        continue_get_all(process, mref, result)
    })
}

fn continue_get_all(process: &mut Process, mref: Term, result: Term) -> Result<Term, VmError> {
    mref.with_magic_payload_mut::<TrapData, _>(|state| {
        let bump_reds = state.remaining;
        let result = match do_get_all(process, state, result) {
            Ok(result) => result,
            Err(_) => {
                state.release_update_permission();
                return Ok(bif::erts_bif_prep_error(process, exc::EXC_SYSTEM_LIMIT));
            }
        };
        if state.remaining == 0 {
            state.release_update_permission();
            bump_reductions(process, bump_reds);
            return Ok(result);
        }
        process.heap.abi.fcalls = 0;
        Err(VmError::TrapExport(ExportTrap::new(
            GET_ALL_EXPORT
                .get()
                .expect("get_all_trap export initialized"),
            vec![mref, result],
        )))
    })
    .expect("get_all_trap has its TrapData magic reference")
}

// Port of erl_bif_persistent.c (do_get_all).
fn do_get_all(
    process: &mut Process,
    state: &mut TrapData,
    mut list: Term,
) -> Result<Term, TermError> {
    let remaining = state.remaining.min(process.heap.abi.fcalls.max(0) as usize);
    state.remaining -= remaining;
    let mut copy_data = Vec::with_capacity(remaining);
    let mut heap_size = 5 * remaining;
    for _ in 0..remaining {
        let (next_idx, bucket) = state.table.entry_from(state.idx).expect("occupied bucket");
        let key_size = arinsal_term::size_object(bucket.pair().0);
        heap_size += key_size;
        copy_data.push((key_size, bucket));
        state.idx = next_idx;
    }
    if heap_size != 0 {
        let mut reservation = HeapReservation::new(&mut process.heap, heap_size);
        let mut builder = TermBuilder::new(&mut reservation);
        for (key_size, bucket) in copy_data {
            let (key, value) = bucket.pair();
            let key = builder.copy_struct(key, key_size)?;
            let pair = builder.tuple2(key, value);
            list = builder.cons(pair, list);
        }
    }
    Ok(list)
}

/// `persistent_term:get/1`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_get_1), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_get_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [key] = crate::bif_table::bif_args::<1>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    match process.persistent_terms().get(key) {
        Some(value) => crate::native_hooks::raw(value),
        None => bif::bif_badarg(c_p),
    }
}

/// `persistent_term:get/2`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_get_2), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_get_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [key, default] = crate::bif_table::bif_args::<2>(reg);
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    crate::native_hooks::raw(process.persistent_terms().get(key).unwrap_or(default))
}

/// `persistent_term:info/0`.
// Port of erl_bif_persistent.c (persistent_term_info_0).
pub(crate) extern "C" fn persistent_term_info_0(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif::bif_process::<0>(c_p, reg, i, |process, _| {
        if !process
            .runtime
            .persistent_term_permission
            .try_seize(process)
        {
            return yield_to(
                process,
                crate::bif_table::trap_export(crate::bif_table::BIF_PERSISTENT_TERM_INFO_0),
                vec![],
            );
        }
        // Unlike get/0, OTP leaves got_update_permission clear in info/0.
        let state = TrapData::new(None);
        let mref = TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
            .magic_ref(MagicBin::new(state));
        do_info(process, mref)
    })
}

// Port of erl_bif_persistent.c (persistent_term_info_trap).
extern "C" fn info_trap(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif::bif_process::<1>(c_p, reg, i, |process, [mref]| do_info(process, mref))
}

// Port of erl_bif_persistent.c (do_info).
fn do_info(process: &mut Process, mref: Term) -> Result<Term, VmError> {
    mref.with_magic_payload_mut::<TrapData, _>(|state| {
        let bump_reds = state.remaining;
        let entries = state.remaining.min(reds_left(process));
        state.remaining -= entries;
        for _ in 0..entries {
            let (idx, bucket) = state.table.entry_from(state.idx).expect("occupied bucket");
            state.idx = idx;
            state.memory += bucket.bytes();
        }
        if state.remaining != 0 {
            process.heap.abi.fcalls = 0;
            return Err(VmError::TrapExport(ExportTrap::new(
                INFO_EXPORT.get().expect("info_trap export initialized"),
                vec![mref],
            )));
        }
        let count = state.table.len();
        let memory = state.table.bytes() + state.memory;
        process
            .runtime
            .persistent_term_permission
            .release(process.runtime, false);
        bump_reductions(process, bump_reds);
        let mut heap = ProcessHeapHandle(&mut process.heap);
        let count = TermBuilder::new(&mut heap).int_from_i128(count as i128);
        let memory = TermBuilder::new(&mut heap).int_from_i128(memory as i128);
        arinsal_maps::from_list(
            &[
                (crate::atom_cache::put("count"), count),
                (crate::atom_cache::put("memory"), memory),
            ],
            &mut heap,
        )
        .map_err(|_| VmError::Freason(exc::EXC_SYSTEM_LIMIT))
    })
    .expect("info_trap has its TrapData magic reference")
}

// Port of erl_bif_persistent.c (ErtsPersistentTermPutCommonContext).
#[derive(Default)]
struct PutState {
    context: Option<PutContext>,
    permission: Option<&'static Runtime>,
}

arinsal_term::magic_payload!(PutState => persistent_term_put_common_bin_dtor);
arinsal_term::exclusive_magic_payload!(PutState);

impl Drop for PutState {
    // Port of erl_bif_persistent.c (persistent_term_put_common_bin_dtor).
    fn drop(&mut self) {
        drop(self.context.take());
        if let Some(runtime) = self.permission.take() {
            runtime.persistent_term_permission.release(runtime, false);
        }
    }
}

/// `persistent_term:put/2`.
// Port of erl_bif_persistent.c (persistent_term_put_2).
pub(crate) extern "C" fn persistent_term_put_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif::bif_process::<2>(c_p, reg, i, |process, [key, term]| {
        put_common(process, key, term, Term::atom(atoms::FALSE))
    })
}

/// `persistent_term:put_new/2`.
// Port of erl_bif_persistent.c (persistent_term_put_new_2).
pub(crate) extern "C" fn persistent_term_put_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif::bif_process::<2>(c_p, reg, i, |process, [key, term]| {
        put_common(process, key, term, Term::atom(atoms::TRUE))
    })
}

// Port of erl_bif_persistent.c (persistent_term_put_common_trap).
extern "C" fn put_common_trap(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    bif::bif_process::<3>(c_p, reg, i, |process, [key, term, new]| {
        put_common(process, key, term, new)
    })
}

// Port of erl_bif_persistent.c (put_common).
fn put_common(process: &mut Process, key: Term, term: Term, new: Term) -> Result<Term, VmError> {
    let mut budget = CopyBudget::from_reds(reds_left(process));
    if let Some(result) = key.with_magic_payload_mut::<PutState, _>(|state| {
        process.erts_set_gc_state_enable();
        put_copy(process, state, &mut budget, key, term, new)
    }) {
        return result;
    }
    let mref = TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
        .magic_ref(MagicBin::new(PutState::default()));
    let runtime = process.runtime;
    if !runtime.persistent_term_permission.try_seize(process) {
        return yield_to(process, put_export(), vec![key, term, new]);
    }
    let context = match raw::put_context(key, term, new == Term::atom(atoms::TRUE)) {
        Ok(Some(context)) => context,
        Ok(None) => {
            runtime.persistent_term_permission.release(runtime, false);
            return Ok(Term::atom(atoms::OK));
        }
        Err(_) => {
            runtime.persistent_term_permission.release(runtime, false);
            return Ok(bif::erts_bif_prep_error(process, exc::EXC_BADARG));
        }
    };
    mref.with_magic_payload_mut::<PutState, _>(|state| {
        state.context = Some(context);
        state.permission = Some(runtime);
        put_copy(process, state, &mut budget, mref, term, new)
    })
    .expect("put_common has its context magic reference")
}

fn put_copy(
    process: &mut Process,
    state: &mut PutState,
    budget: &mut CopyBudget,
    mref: Term,
    term: Term,
    new: Term,
) -> Result<Term, VmError> {
    let context = state.context.as_mut().expect("put_common copy context");
    match context.step(budget) {
        Poll::Pending => {
            process.set_gc_enabled(false);
            process.heap.abi.fcalls = 0;
            Err(VmError::TrapExport(ExportTrap::new(
                put_export(),
                vec![mref, term, new],
            )))
        }
        Poll::Ready(update) => {
            state.context = None;
            let runtime = state
                .permission
                .take()
                .expect("put_common update permission");
            match update {
                Ok(update) => publish(process, update, budget.reductions(), Term::atom(atoms::OK)),
                Err(_) => {
                    runtime.persistent_term_permission.release(runtime, false);
                    Ok(bif::erts_bif_prep_error(process, exc::EXC_SYSTEM_LIMIT))
                }
            }
        }
    }
}

fn put_export() -> &'static ExportEntry {
    PUT_COMMON_EXPORT
        .get()
        .expect("put_common_trap export initialized")
}

// Port of erl_bif_persistent.c (ErtsPersistentTermErase1Context).
#[derive(Default)]
struct EraseState {
    context: Option<EraseContext>,
    permission: Option<&'static Runtime>,
}

arinsal_term::magic_payload!(EraseState => persistent_term_erase_1_ctx_bin_dtor);
arinsal_term::exclusive_magic_payload!(EraseState);

impl Drop for EraseState {
    // Port of erl_bif_persistent.c (persistent_term_erase_1_ctx_bin_dtor).
    fn drop(&mut self) {
        drop(self.context.take());
        if let Some(runtime) = self.permission.take() {
            runtime.persistent_term_permission.release(runtime, false);
        }
    }
}

/// `persistent_term:erase/1` and its BIF trap.
// Port of erl_bif_persistent.c (persistent_term_erase_1).
pub(crate) extern "C" fn persistent_term_erase_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif::bif_process::<1>(c_p, reg, i, |process, [key]| {
        let mut budget = CopyBudget::from_reds(reds_left(process));
        if let Some(result) = key.with_magic_payload_mut::<EraseState, _>(|state| {
            process.erts_set_gc_state_enable();
            erase_copy(process, state, &mut budget, key)
        }) {
            return result;
        }
        let mref = TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
            .magic_ref(MagicBin::new(EraseState::default()));
        let runtime = process.runtime;
        if !runtime.persistent_term_permission.try_seize(process) {
            return yield_to(process, erase_export(), vec![key]);
        }
        let Some(context) = raw::erase_context(key) else {
            runtime.persistent_term_permission.release(runtime, false);
            return Ok(Term::atom(atoms::FALSE));
        };
        mref.with_magic_payload_mut::<EraseState, _>(|state| {
            state.context = Some(context);
            state.permission = Some(runtime);
            erase_copy(process, state, &mut budget, mref)
        })
        .expect("persistent_term_erase has its context magic reference")
    })
}

fn erase_copy(
    process: &mut Process,
    state: &mut EraseState,
    budget: &mut CopyBudget,
    mref: Term,
) -> Result<Term, VmError> {
    let context = state
        .context
        .as_mut()
        .expect("persistent_term_erase copy context");
    match context.step(budget) {
        Poll::Pending => {
            process.set_gc_enabled(false);
            process.heap.abi.fcalls = 0;
            Err(VmError::TrapExport(ExportTrap::new(
                erase_export(),
                vec![mref],
            )))
        }
        Poll::Ready(update) => {
            state.context = None;
            state.permission = None;
            publish(
                process,
                update,
                budget.reductions(),
                Term::atom(atoms::TRUE),
            )
        }
    }
}

fn erase_export() -> &'static ExportEntry {
    crate::bif_table::trap_export(crate::bif_table::BIF_PERSISTENT_TERM_ERASE_1)
}

/// `erts_internal:erase_persistent_terms/0`.
// Port of erl_bif_persistent.c (erts_internal_erase_persistent_terms_0).
pub(crate) extern "C" fn erase_persistent_terms_0(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    bif::bif_process::<0>(c_p, reg, i, |process, _| {
        if !process
            .runtime
            .persistent_term_permission
            .try_seize(process)
        {
            return yield_to(
                process,
                crate::bif_table::trap_export(
                    crate::bif_table::BIF_ERTS_INTERNAL_ERASE_PERSISTENT_TERMS_0,
                ),
                vec![],
            );
        }
        let update = raw::clear_context();
        publish(process, update, 0, Term::atom(atoms::TRUE))
    })
}

// Port of erl_bif_persistent.c (put_common, persistent_term_erase_1, suspend_updater).
fn publish(
    process: &mut Process,
    update: TableUpdate,
    reds: usize,
    result: Term,
) -> Result<Term, VmError> {
    let runtime = process.runtime;
    let data = raw::update_data(update);
    let scheduled = arinsal_sched::erts_schedule_thr_prgr_later_op_current::<Process>(
        table_updater,
        data,
        runtime.persistent_term_later_op.as_list_node(),
    );
    assert!(scheduled, "persistent-term update runs on a scheduler");
    runtime.persistent_term_permission.suspend_updater(process);
    bump_reductions(process, reds);
    yield_to(
        process,
        sys::bif_return_trap_export(),
        vec![result, Term::atom(atoms::UNDEFINED)],
    )
}

// Port of erl_bif_persistent.c (table_updater).
fn table_updater(data: *mut ()) {
    let runtime = crate::erl_init::erts_runtime().expect("persistent-term runtime");
    raw::table_updater(data);
    runtime.persistent_term_permission.release(runtime, true);
}

// Port of erl_bif_persistent.c (scheduled_deleter, delete_tuple) and beam_bif_load.c
// (erts_queue_release_literals with c_p == NULL).
fn scheduled_deleter(data: *mut ()) {
    let literals = raw::delete_ready(data);
    if literals != 0 {
        arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
            let runtime = crate::erl_init::erts_runtime().expect("persistent-term runtime");
            let Some(collector) = runtime.literal_collector.get() else {
                return;
            };
            for _ in 0..literals {
                let message =
                    arinsal_sched::erts_alloc_message_term(Term::atom(atoms::COPY_LITERALS));
                let _ = arinsal_sched::erts_queue_system_message(esdp, collector, message);
            }
        })
        .expect("persistent-term delete op runs on a scheduler");
    }
}

fn reds_left(process: &Process) -> usize {
    process.heap.abi.fcalls.max(0) as usize
}

fn bump_reductions(process: &mut Process, reds: usize) {
    process.heap.abi.fcalls = (process.heap.abi.fcalls - reds as i32).max(0);
}

fn yield_to(
    process: &mut Process,
    export: &'static ExportEntry,
    args: Vec<Term>,
) -> Result<Term, VmError> {
    crate::bif_traps::vbump_all_reds(process);
    Err(VmError::TrapExport(ExportTrap::new(export, args)))
}
