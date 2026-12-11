// Port of erts/emulator/beam/erl_bif_persistent.c, OTP-29.1.1.
mod raw;

use super::bif;
use crate::{ProcRef, psflg};
use arinsal_beamasm::ProcessHeader;
use arinsal_pterm::{CopyBudget, EraseContext, PutContext, TableUpdate};
use arinsal_term::{
    ErtsCodePtr, ExportEntry, HeapReservation, MagicBin, ProcessHeapHandle, Term, TermBuilder,
    TermError, atoms, exc,
};
use raw::UpdatePermission;
use std::sync::atomic::Ordering;
use std::task::Poll;

static GET_ALL_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static INFO_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static PUT_COMMON_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();

// Port of erts/emulator/beam/erl_bif_persistent.c (update_table_permission_mtx, update_queue,
// updater_process and thr_prog_op), OTP-29.1.1.
static UPDATE_TABLE_PERMISSION: UpdatePermission = UpdatePermission::new(UpdatePermissionState {
    updater: None,
    queue: None,
});
static THR_PROG_OP: crate::ErtsThrPrgrLaterOp = crate::ErtsThrPrgrLaterOp::new();

/// `sizeof(TrapData)`, the magic binary payload of `alloc_trap_data`.
const TRAP_DATA_SIZE: usize = 40;
/// `sizeof(ErtsPersistentTermPutCommonContext)`.
const PUT_COMMON_CONTEXT_SIZE: usize = 136;
/// `sizeof(ErtsPersistentTermErase1Context)`.
const ERASE_1_CONTEXT_SIZE: usize = 128;

/// `erts_create_magic_binary(c_size, ...)` and `erts_mk_magic_ref`: the magic binary takes its
/// reference number from the scheduler, and `c_size` is the erts structure it stands for.
// Port of erl_bif_persistent.c (alloc_trap_data, put_common, persistent_term_erase_1).
fn magic_state<T>(p: &mut crate::CP<'_>, state: T, c_size: usize) -> Term
where
    T: arinsal_term::MagicPayload,
{
    let state =
        MagicBin::with_erts_payload_size_and_refn(state, c_size, crate::unique::next_ref_words());
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).magic_ref(state)
}

/// Initialize the persistent-term table and its private trap exports.
// Port of erts/emulator/beam/erl_bif_persistent.c (erts_init_bif_persistent_term), OTP-29.1.1.
pub(crate) fn erts_init_bif_persistent_term(schedulers: usize) {
    arinsal_pterm::init_global_store(schedulers);
    crate::natives::bif::erts_init_trap_export(
        &PUT_COMMON_EXPORT,
        "persistent_term",
        "put_common_trap",
        3,
        crate::bif_table::bif!(put_common_trap),
    );
    crate::natives::bif::erts_init_trap_export(
        &GET_ALL_EXPORT,
        "persistent_term",
        "get_all_trap",
        2,
        crate::bif_table::bif!(get_all_trap),
    );
    crate::natives::bif::erts_init_trap_export(
        &INFO_EXPORT,
        "persistent_term",
        "info_trap",
        1,
        crate::bif_table::bif!(info_trap),
    );
}

/// The updater and suspended contenders under `update_table_permission_mtx`.
struct UpdatePermissionState {
    updater: Option<raw::Updater>,
    queue: Option<raw::UpdateQueueItem>,
}

impl UpdatePermission {
    // Port of erl_bif_persistent.c (try_seize_update_permission).
    fn try_seize(&'static self, p: &crate::CP<'_>) -> bool {
        let mut state = self.lock();
        let probe = p.proc_ptr();
        let owner = raw::Updater::new(probe.into_raw());
        if state.updater.is_none() {
            state.updater = Some(owner);
            return true;
        }
        debug_assert_ne!(state.updater, Some(owner));
        let waiter = probe.erts_proc_inc_refc();
        state.queue = Some(raw::UpdateQueueItem::new(waiter, state.queue.take()));
        probe.erts_suspend_self();
        false
    }

    // Port of erl_bif_persistent.c (suspend_updater).
    fn suspend_updater(&'static self, p: &crate::CP<'_>) {
        let probe = p.proc_ptr();
        let updater = raw::Updater::new(probe.erts_proc_inc_refc().into_raw());
        debug_assert_eq!(self.lock().updater, Some(updater));
        probe.erts_suspend_self();
    }

    // Port of erl_bif_persistent.c (release_update_permission).
    fn release(&'static self, release_updater: bool) {
        let mut state = self.lock();
        debug_assert!(state.updater.is_some());
        let resume = |p: &ProcRef| {
            let mut status = p.lock_status();
            if p.proc_state().load(Ordering::Relaxed) & psflg::EXITING == 0 {
                crate::erl_process::erts_scheduler().erts_resume_process_locked(p, &mut status);
            }
        };
        if release_updater {
            resume(&state.updater.expect("suspended updater").take_suspended());
        }
        state.updater = None;
        while let Some(mut waiter) = state.queue.take() {
            let (p, next) = waiter.take();
            resume(&p);
            state.queue = next;
            drop(p);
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
    update_permission: bool,
}

arinsal_term::magic_payload!(TrapData => cleanup_trap_data);
arinsal_term::exclusive_magic_payload!(TrapData);

impl TrapData {
    fn new(update_permission: bool) -> Self {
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
        if std::mem::take(&mut self.update_permission) {
            UPDATE_TABLE_PERMISSION.release(false);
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
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    if !UPDATE_TABLE_PERMISSION.try_seize(p) {
        return crate::native_hooks::from_raw(bif::bif_yield(
            p,
            crate::bif_table::BIF_PERSISTENT_TERM_GET_0,
            &[],
        ));
    }
    let state = TrapData::new(true);
    let mref = magic_state(p, state, TRAP_DATA_SIZE);
    crate::native_hooks::from_raw(continue_get_all(p, mref, Term::NIL).word())
}

// Port of erl_bif_persistent.c (persistent_term_get_all_trap).
extern "C" fn get_all_trap(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref, result] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(continue_get_all(p, mref, result).word())
}

fn continue_get_all(p: &mut crate::CP<'_>, mref: Term, result: Term) -> Term {
    mref.with_magic_payload_mut::<TrapData, _>(|state| {
        let bump_reds = state.remaining;
        let result = match do_get_all(p, state, result) {
            Ok(result) => result,
            Err(_) => {
                state.release_update_permission();
                return bif::erts_bif_prep_error(p, exc::EXC_SYSTEM_LIMIT);
            }
        };
        if state.remaining == 0 {
            state.release_update_permission();
            bif::bump_reds(p, i32::try_from(bump_reds).unwrap_or(i32::MAX));
            return result;
        }
        // Port of erts/emulator/beam/erl_bif_persistent.c:353,820 (BUMP_ALL_REDS), OTP-29.1.1.
        bif::bump_all_reds(p);
        bif::erts_bif_prep_trap_ret(p, GET_ALL_EXPORT.get(), &[mref, result])
    })
    .expect("get_all_trap has its TrapData magic reference")
}

// Port of erl_bif_persistent.c (do_get_all).
fn do_get_all(
    p: &mut crate::CP<'_>,
    state: &mut TrapData,
    mut list: Term,
) -> Result<Term, TermError> {
    let remaining = state.remaining.min(p.heap().abi.fcalls.max(0) as usize);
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
        let mut reservation = HeapReservation::new(p.heap_mut(), heap_size);
        let mut builder = TermBuilder::new(&mut reservation);
        for (key_size, bucket) in copy_data {
            let (key, value) = bucket.pair();
            let key = builder.copy_struct(key, key_size);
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
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key] = crate::bif_table::bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(match p.process().persistent_terms().get(key) {
        Some(value) => crate::native_hooks::raw(value),
        None => bif::bif_badarg(c_p),
    })
}

/// `persistent_term:get/2`.
// Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_get_2), OTP-29.1.1.
pub(crate) extern "C" fn persistent_term_get_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, default] = crate::bif_table::bif_args::<2>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        p.process().persistent_terms().get(key).unwrap_or(default),
    ))
}

/// `persistent_term:info/0`.
// Port of erl_bif_persistent.c (persistent_term_info_0).
pub(crate) extern "C" fn persistent_term_info_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    if !UPDATE_TABLE_PERMISSION.try_seize(p) {
        return crate::native_hooks::from_raw(bif::bif_yield(
            p,
            crate::bif_table::BIF_PERSISTENT_TERM_INFO_0,
            &[],
        ));
    }
    // Unlike get/0, OTP leaves got_update_permission clear in info/0.
    let state = TrapData::new(false);
    let mref = magic_state(p, state, TRAP_DATA_SIZE);
    crate::native_hooks::from_raw(do_info(p, mref).word())
}

// Port of erl_bif_persistent.c (persistent_term_info_trap).
extern "C" fn info_trap(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(do_info(p, mref).word())
}

// Port of erl_bif_persistent.c (do_info).
fn do_info(p: &mut crate::CP<'_>, mref: Term) -> Term {
    mref.with_magic_payload_mut::<TrapData, _>(|state| {
        let bump_reds = state.remaining;
        let entries = state.remaining.min(reds_left(p));
        state.remaining -= entries;
        for _ in 0..entries {
            let (idx, bucket) = state.table.entry_from(state.idx).expect("occupied bucket");
            state.idx = idx;
            state.memory += bucket.bytes();
        }
        if state.remaining != 0 {
            // Port of erts/emulator/beam/erl_bif_persistent.c:599,916 (BUMP_ALL_REDS), OTP-29.1.1.
            bif::bump_all_reds(p);
            return bif::erts_bif_prep_trap_ret(p, INFO_EXPORT.get(), &[mref]);
        }
        let count = state.table.len();
        let memory = state.table.bytes() + state.memory;
        UPDATE_TABLE_PERMISSION.release(false);
        bif::bump_reds(p, i32::try_from(bump_reds).unwrap_or(i32::MAX));
        let mut heap = ProcessHeapHandle(p.heap_mut());
        let count = TermBuilder::new(&mut heap).int_from_i128(count as i128);
        let memory = TermBuilder::new(&mut heap).int_from_i128(memory as i128);
        arinsal_maps::from_list(
            &[
                (crate::atom_cache::put("count"), count),
                (crate::atom_cache::put("memory"), memory),
            ],
            &mut heap,
        )
    })
    .expect("info_trap has its TrapData magic reference")
}

// Port of erl_bif_persistent.c (ErtsPersistentTermPutCommonContext).
#[derive(Default)]
struct PutState {
    context: Option<PutContext>,
    permission: bool,
}

arinsal_term::magic_payload!(PutState => persistent_term_put_common_bin_dtor);
arinsal_term::exclusive_magic_payload!(PutState);

impl Drop for PutState {
    // Port of erl_bif_persistent.c (persistent_term_put_common_bin_dtor).
    fn drop(&mut self) {
        drop(self.context.take());
        if std::mem::take(&mut self.permission) {
            UPDATE_TABLE_PERMISSION.release(false);
        }
    }
}

/// `persistent_term:put/2`.
// Port of erl_bif_persistent.c (persistent_term_put_2).
pub(crate) extern "C" fn persistent_term_put_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key, term] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(put_common(p, key, term, Term::atom(atoms::FALSE)).word())
}

/// `persistent_term:put_new/2`.
// Port of erl_bif_persistent.c (persistent_term_put_new_2).
pub(crate) extern "C" fn persistent_term_put_new_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key, term] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(put_common(p, key, term, Term::atom(atoms::TRUE)).word())
}

// Port of erl_bif_persistent.c (persistent_term_put_common_trap).
extern "C" fn put_common_trap(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key, term, new] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(put_common(p, key, term, new).word())
}

// Port of erl_bif_persistent.c (put_common).
fn put_common(p: &mut crate::CP<'_>, key: Term, term: Term, new: Term) -> Term {
    let mut budget = CopyBudget::from_reds(reds_left(p));
    if let Some(result) = key.with_magic_payload_mut::<PutState, _>(|state| {
        p.erts_set_gc_state_enable();
        put_copy(p, state, &mut budget, key, term, new)
    }) {
        return result;
    }
    let mref = magic_state(p, PutState::default(), PUT_COMMON_CONTEXT_SIZE);
    if !UPDATE_TABLE_PERMISSION.try_seize(p) {
        return yield_to(p, put_export(), &[key, term, new]);
    }
    let context = match raw::put_context(key, term, new == Term::atom(atoms::TRUE)) {
        Ok(Some(context)) => context,
        Ok(None) => {
            UPDATE_TABLE_PERMISSION.release(false);
            return Term::atom(atoms::OK);
        }
        Err(_) => {
            UPDATE_TABLE_PERMISSION.release(false);
            return bif::erts_bif_prep_error(p, exc::EXC_BADARG);
        }
    };
    mref.with_magic_payload_mut::<PutState, _>(|state| {
        state.context = Some(context);
        state.permission = true;
        put_copy(p, state, &mut budget, mref, term, new)
    })
    .expect("put_common has its context magic reference")
}

fn put_copy(
    p: &mut crate::CP<'_>,
    state: &mut PutState,
    budget: &mut CopyBudget,
    mref: Term,
    term: Term,
    new: Term,
) -> Term {
    let context = state.context.as_mut().expect("put_common copy context");
    match context.step(budget) {
        Poll::Pending => {
            p.set_gc_enabled(false);
            // Port of erts/emulator/beam/erl_bif_persistent.c:290 (TRAPPING_COPY_TABLE: BUMP_ALL_REDS),
            // OTP-29.1.1.
            bif::bump_all_reds(p);
            bif::erts_bif_prep_trap_ret(p, put_export(), &[mref, term, new])
        }
        Poll::Ready(update) => {
            state.context = None;
            assert!(
                std::mem::take(&mut state.permission),
                "put_common update permission"
            );
            match update {
                Ok(update) => publish(p, update, budget.reductions(), Term::atom(atoms::OK)),
                Err(_) => {
                    UPDATE_TABLE_PERMISSION.release(false);
                    bif::erts_bif_prep_error(p, exc::EXC_SYSTEM_LIMIT)
                }
            }
        }
    }
}

fn put_export() -> &'static ExportEntry {
    PUT_COMMON_EXPORT.get()
}

// Port of erl_bif_persistent.c (ErtsPersistentTermErase1Context).
#[derive(Default)]
struct EraseState {
    context: Option<EraseContext>,
    permission: bool,
}

arinsal_term::magic_payload!(EraseState => persistent_term_erase_1_ctx_bin_dtor);
arinsal_term::exclusive_magic_payload!(EraseState);

impl Drop for EraseState {
    // Port of erl_bif_persistent.c (persistent_term_erase_1_ctx_bin_dtor).
    fn drop(&mut self) {
        drop(self.context.take());
        if std::mem::take(&mut self.permission) {
            UPDATE_TABLE_PERMISSION.release(false);
        }
    }
}

/// `persistent_term:erase/1` and its BIF trap.
// Port of erl_bif_persistent.c (persistent_term_erase_1).
pub(crate) extern "C" fn persistent_term_erase_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key] = crate::bif_table::bif_args::<1>(reg);
    let mut budget = CopyBudget::from_reds(reds_left(p));
    if let Some(result) = key.with_magic_payload_mut::<EraseState, _>(|state| {
        p.erts_set_gc_state_enable();
        erase_copy(p, state, &mut budget, key)
    }) {
        return crate::native_hooks::from_raw(result.word());
    }
    let mref = magic_state(p, EraseState::default(), ERASE_1_CONTEXT_SIZE);
    if !UPDATE_TABLE_PERMISSION.try_seize(p) {
        return crate::native_hooks::from_raw(yield_to(p, erase_export(), &[key]).word());
    }
    let Some(context) = raw::erase_context(key) else {
        UPDATE_TABLE_PERMISSION.release(false);
        return crate::native_hooks::from_raw(Term::atom(atoms::FALSE).word());
    };
    crate::native_hooks::from_raw(
        mref.with_magic_payload_mut::<EraseState, _>(|state| {
            state.context = Some(context);
            state.permission = true;
            erase_copy(p, state, &mut budget, mref)
        })
        .expect("persistent_term_erase has its context magic reference")
        .word(),
    )
}

fn erase_copy(
    p: &mut crate::CP<'_>,
    state: &mut EraseState,
    budget: &mut CopyBudget,
    mref: Term,
) -> Term {
    let context = state
        .context
        .as_mut()
        .expect("persistent_term_erase copy context");
    match context.step(budget) {
        Poll::Pending => {
            p.set_gc_enabled(false);
            // Port of erts/emulator/beam/erl_bif_persistent.c:290 (TRAPPING_COPY_TABLE: BUMP_ALL_REDS),
            // OTP-29.1.1.
            bif::bump_all_reds(p);
            bif::erts_bif_prep_trap_ret(p, erase_export(), &[mref])
        }
        Poll::Ready(update) => {
            state.context = None;
            state.permission = false;
            publish(p, update, budget.reductions(), Term::atom(atoms::TRUE))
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
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    if !UPDATE_TABLE_PERMISSION.try_seize(p) {
        return crate::native_hooks::from_raw(bif::bif_yield(
            p,
            crate::bif_table::BIF_ERTS_INTERNAL_ERASE_PERSISTENT_TERMS_0,
            &[],
        ));
    }
    let update = raw::clear_context();
    crate::native_hooks::from_raw(publish(p, update, 0, Term::atom(atoms::TRUE)).word())
}

// Port of erl_bif_persistent.c (put_common, persistent_term_erase_1, suspend_updater).
fn publish(p: &mut crate::CP<'_>, update: TableUpdate, reds: usize, result: Term) -> Term {
    let data = raw::update_data(update);
    crate::erts_schedule_thr_prgr_later_op(table_updater, data, THR_PROG_OP.as_list_node());
    UPDATE_TABLE_PERMISSION.suspend_updater(p);
    bif::bump_reds(p, i32::try_from(reds).unwrap_or(i32::MAX));
    yield_to(
        p,
        crate::natives::bif::bif_return_trap_export(),
        &[result, Term::atom(atoms::UNDEFINED)],
    )
}

// Port of erl_bif_persistent.c (table_updater).
fn table_updater(data: *mut ()) {
    raw::table_updater(data);
    UPDATE_TABLE_PERMISSION.release(true);
}

/// `func(off_heap)` for the off-heap list of every literal area the persistent terms hold: the
/// active table, the delete queue, the tables of queued `table_updater` later ops and the
/// literal areas waiting for release. The caller blocks thread progress.
// Port of erts/emulator/beam/erl_bif_persistent.c (erts_debug_foreach_persistent_term_off_heap),
// OTP-29.1.1.
pub(crate) fn erts_debug_foreach_persistent_term_off_heap(mut func: impl FnMut(usize)) {
    let mut accessed = arinsal_pterm::AccessedLiteralAreas::default();
    raw::debug_foreach_table_off_heap(&mut accessed, &mut func);
    crate::erl_process::erts_debug_later_op_foreach(table_updater, |_later, data| {
        raw::debug_handle_table(data, &mut accessed, &mut func);
    });
    raw::debug_foreach_release_literal_area_off_heap(&mut accessed, &mut func);
}

// Port of erl_bif_persistent.c (scheduled_deleter, delete_tuple) and beam_bif_load.c
// (erts_queue_release_literals with c_p == NULL).
fn scheduled_deleter(data: *mut ()) {
    for _ in 0..raw::delete_ready(data) {
        crate::natives::code::notify_release_literals(None);
    }
}

fn reds_left(p: &crate::CP<'_>) -> usize {
    p.heap().abi.fcalls.max(0) as usize
}

fn yield_to(p: &mut crate::CP<'_>, export: &'static ExportEntry, args: &[Term]) -> Term {
    crate::bif_traps::vbump_all_reds(p);
    bif::erts_bif_prep_trap_ret(p, export, args)
}
