//! The ETS BIFs of erl_db.c that are `bif_table[].f` bodies: `ets:insert/2`,
//! `ets:insert_new/2` and `ets:lookup/2`.
//!
//! Each is called with `(c_p, reg, I)` by `call_light_bif_shared`. A value returns in x0, a
//! failure is `BIF_ERROR`. A list insert traps to its own BIF with a magic-binary state.

use crate::bif_table::bif_args;
use crate::bif_traps::TrapContext;
use crate::natives::ets;
use crate::proc_create::EtsInsert;
use crate::{Process, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{MagicBin, Term, TermBuilder, atoms};

static ETS_DELETE_TRAP_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static ETS_SELECT_TRAP_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static ETS_COUNT_TRAP_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static ETS_INFO_BINARY_EXPORT: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize the hidden ETS continuation exports and the binary information result export.
// Port of erts/emulator/beam/erl_db.c:4817-4846 (erts_db_init), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &ETS_SELECT_TRAP_EXPORT,
        "ets",
        "select_trap",
        1,
        crate::bif_table::bif!(ets_select_trap_1),
    );
    crate::bif_traps::init_hidden_export(
        &ETS_COUNT_TRAP_EXPORT,
        "ets",
        "count_trap",
        1,
        crate::bif_table::bif!(ets_count_trap_1),
    );
    crate::bif_traps::init_hidden_export(
        &ETS_DELETE_TRAP_EXPORT,
        "ets",
        "delete_trap",
        1,
        crate::bif_table::bif!(ets_delete_trap_1),
    );
    crate::bif_traps::init_export_ref(
        &ETS_INFO_BINARY_EXPORT,
        "erts_internal",
        "ets_info_binary",
        1,
    );
}

pub(crate) fn ets_delete_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_DELETE_TRAP_EXPORT
        .get()
        .expect("ets delete trap initialized")
}

pub(crate) fn ets_select_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_SELECT_TRAP_EXPORT
        .get()
        .expect("ets select trap initialized")
}

pub(crate) fn ets_count_trap_export() -> &'static arinsal_term::ExportEntry {
    ETS_COUNT_TRAP_EXPORT
        .get()
        .expect("ets count trap initialized")
}

fn ets_info_binary_export() -> &'static arinsal_term::ExportEntry {
    ETS_INFO_BINARY_EXPORT
        .get()
        .copied()
        .expect("ets_info_binary_trap initialized")
}

/// `BIF_RET` / `BIF_ERROR` of an ETS body, using its export when `db_get_table` returns `TRAP`.
#[inline(always)]
fn finish(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    trap_export: impl FnOnce() -> &'static arinsal_term::ExportEntry,
    result: Result<arinsal_term::Term, VmError>,
) -> u64 {
    match result {
        Ok(value) => crate::native_hooks::raw(value),
        Err(error) => finish_error(c_p, reg, i, trap_export, error),
    }
}

#[cold]
#[inline(never)]
fn finish_error(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    trap_export: impl FnOnce() -> &'static arinsal_term::ExportEntry,
    error: VmError,
) -> u64 {
    match error {
        VmError::Freason(freason) => db_bif_fail(c_p, freason),
        // `db_get_table` found the table busy: `*freason_p = TRAP`.
        VmError::Yield => db_bif_fail_trap(c_p, reg, i, trap_export()),
        error => crate::natives::bif::bif_ret(c_p, i, Err(error)),
    }
}

/// `db_bif_fail`: `p->freason = freason; return THE_NON_VALUE`. A cause the failure names is
/// already in `p->fvalue`. `freason == TRAP` is [`db_bif_fail_trap`].
// Port of erts/emulator/beam/erl_db.c (`db_bif_fail`) and bif.h (`BIF_ERROR`), OTP-29.1.1.
fn db_bif_fail(c_p: *mut ProcessHeader, freason: u64) -> u64 {
    if let Some(process) = crate::native_hooks::process_from_header(c_p) {
        process.heap.abi.exc.freason = freason;
    }
    arinsal_term::THE_NON_VALUE
}

/// `db_bif_fail` with `freason == TRAP`: `ERTS_BIF_PREP_TRAP(BIF_TRAP_EXPORT(bix), p, arity)`.
/// The BIF retries itself with the arguments it was called with, still in `reg`.
// Port of erts/emulator/beam/erl_db.c:102-115 (db_bif_fail), OTP-29.1.1.
#[cold]
#[inline(never)]
fn db_bif_fail_trap(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    export: &'static arinsal_term::ExportEntry,
) -> u64 {
    let arity = export.arity() as usize;
    let args = crate::bif_table::bif_arg_vec(reg, arity);
    let trap = crate::ExportTrap::new(export, args);
    crate::natives::bif::bif_ret(c_p, i, Err(VmError::TrapExport(trap)))
}

fn insert_body<const NEW: bool>(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let x = bif_args::<2>(reg);
    // `is_list(arg2) && CDR(arg2) != NIL || is_internal_magic_ref(arg2)`.
    if x[1].is_magic_ref() || ets::is_list_insert(x[1]) {
        return ets_insert_2_list_driver::<NEW>(c_p, reg, i, process, x);
    }
    let result = ets::ets_insert_2::<NEW>(process, &x);
    finish(
        c_p,
        reg,
        i,
        || crate::bif_table::trap_export(insert_bif_number(NEW)),
        result,
    )
}

/// `ets_insert_2_list_info` in the magic binary a trapped list insert keeps: the slice state and
/// the list argument the failure names.
struct ListInfo {
    state: EtsInsert,
    list: Term,
}

type ListState = TrapContext<Option<ListInfo>>;

arinsal_term::magic_payload!(ListState => ets_insert_2_list_yield_dtor,);

/// `ets_insert_2_list_driver`: start a list insert, or continue the one its state binary holds,
/// and trap to the BIF itself with `(tid, state_mref)` until it has finished.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2_list_driver), OTP-29.1.1.
fn ets_insert_2_list_driver<const NEW: bool>(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    process: &mut Process,
    x: [Term; 2],
) -> u64 {
    let [tid, list] = x;
    let mut state_mref = None;
    let (state, objects) = if list.is_magic_ref() {
        // `ERTS_MAGIC_BIN_DESTRUCTOR(state_bin) != ets_insert_2_list_yield_dtor`: BADARG.
        match list.with_magic_payload_mut::<ListState, _>(|holder| holder.0.take()) {
            Some(Some(info)) => {
                // erts_set_gc_state(p, 1)
                process.set_gc_enabled(true);
                state_mref = Some(list);
                (Some(info.state), info.list)
            }
            _ => return crate::natives::bif::bif_badarg(c_p),
        }
    } else {
        (None, list)
    };
    let own_list_insert = matches!(state, Some(EtsInsert::Global(_)));
    if let Err(error) = ets::help_busy_table(process, tid, own_list_insert) {
        return match state {
            Some(state) => trap_list(c_p, reg, i, process, NEW, tid, objects, state, state_mref),
            None => finish_error(
                c_p,
                reg,
                i,
                || crate::bif_table::trap_export(insert_bif_number(NEW)),
                error,
            ),
        };
    }
    let Some(caller) = process.self_pid().and_then(|pid| pid.to_term()) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    match ets::insert_list(process, caller, NEW, tid, objects, state) {
        Ok(ets::ListInsert::Value(value)) => crate::native_hooks::raw(value),
        Ok(ets::ListInsert::Trap(state)) => {
            trap_list(c_p, reg, i, process, NEW, tid, objects, state, state_mref)
        }
        Err(error) => {
            // `ERTS_BIF_ERROR_TRAPPED2(p, freason, BIF_TRAP_EXPORT(bix), ctx->tid, ctx->list)`.
            crate::bif_table::set_bif_arg(reg, 1, objects);
            finish_error(
                c_p,
                reg,
                i,
                || crate::bif_table::trap_export(insert_bif_number(NEW)),
                error,
            )
        }
    }
}

/// `erts_create_magic_binary` and `erts_mk_magic_ref` of the first trap, then
/// `erts_set_gc_state(p, 0)` and `BIF_TRAP2(BIF_TRAP_EXPORT(bix), p, tid, state_mref)`.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn trap_list(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    i: u64,
    process: &mut Process,
    insert_new: bool,
    tid: Term,
    list: Term,
    state: EtsInsert,
    state_mref: Option<Term>,
) -> u64 {
    let info = ListInfo { state, list };
    let state_mref = match state_mref {
        Some(mref) => {
            mref.with_magic_payload_mut::<ListState, _>(|holder| holder.0 = Some(info));
            mref
        }
        None => {
            let owner = MagicBin::with_erts_payload_size_and_refn(
                TrapContext::new(Some(info)),
                ERTS_LIST_STATE_SIZE,
                arinsal_sched::unique::next_ref_words(),
            );
            let mut heap = ProcessHeapHandle(&mut process.heap);
            match TermBuilder::new(&mut heap).magic_ref(owner) {
                Ok(mref) => mref,
                Err(_) => {
                    return crate::natives::bif::bif_system_limit(c_p);
                }
            }
        }
    };
    process.set_gc_enabled(false);
    // The slice is spent: BUMP_REDS to the end.
    ets::bump_direct(process, isize::MAX);
    let trap = VmError::TrapExport(crate::ExportTrap::new(
        crate::bif_table::trap_export(insert_bif_number(insert_new)),
        vec![tid, state_mref],
    ));
    crate::natives::bif::bif_ret(c_p, i, Err(trap))
}

/// `sizeof(ets_insert_2_list_info)`: the payload size the magic binary reports.
const ERTS_LIST_STATE_SIZE: usize = 88;

const fn insert_bif_number(insert_new: bool) -> usize {
    if insert_new {
        crate::bif_table::BIF_ETS_INSERT_NEW_2
    } else {
        crate::bif_table::BIF_ETS_INSERT_2
    }
}

/// `ets:insert/2`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_insert_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    insert_body::<false>(c_p, reg, i)
}

/// `ets:insert_new/2`.
// Port of erts/emulator/beam/erl_db.c (ets_insert_new_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_insert_new_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    insert_body::<true>(c_p, reg, i)
}

/// `ets:lookup/2`.
// Port of erts/emulator/beam/erl_db.c (ets_lookup_2), OTP-29.1.1.
pub(crate) extern "C" fn ets_lookup_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let x = bif_args::<2>(reg);
    let result = ets::ets_lookup_2(process, &x);
    finish(
        c_p,
        reg,
        i,
        || crate::bif_table::trap_export(crate::bif_table::BIF_ETS_LOOKUP_2),
        result,
    )
}

/// One ETS BIF body: the table operation on the scheduler's data, `BIF_ERROR` on failure.
macro_rules! ets_bif {
    ($name:ident, $kind:ident, $module:literal, $function:literal, $arity:literal) => {
        ets_bif!(
            @body
            $name,
            $kind,
            $module,
            $function,
            $arity,
            || {
                const BIF_NUMBER: usize = crate::bif_table::bif_index($module, $function, $arity);
                crate::bif_table::trap_export(BIF_NUMBER)
            }
        );
    };
    ($name:ident, $kind:ident, $module:literal, $function:literal, $arity:literal, $trap_export:expr) => {
        ets_bif!(@body $name, $kind, $module, $function, $arity, $trap_export);
    };
    (@body $name:ident, $kind:ident, $module:literal, $function:literal, $arity:literal, $trap_export:expr) => {
        #[doc = concat!($module, ":", $function)]
        pub(crate) extern "C" fn $name(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
            let Some(process) = crate::native_hooks::process_from_header(c_p) else {
                return 0;
            };
            process.heap.note_bif_entry();
            let x = bif_args::<$arity>(reg);
            let result = ets_body(process, ets::EtsBif::$kind, &x);
            finish(
                c_p,
                reg,
                i,
                $trap_export,
                result,
            )
        }
    };
}

/// The body of an ETS BIF: the ones with a cached-table fast path, else the general operation.
#[inline(always)]
fn ets_body(process: &mut Process, kind: ets::EtsBif, x: &[Term]) -> Result<Term, VmError> {
    use ets::EtsBif;
    match (kind, x.len()) {
        (EtsBif::LookupElement, _) => ets::ets_lookup_element(process, x),
        (EtsBif::UpdateCounter, _) => ets::ets_update_counter(process, x),
        (EtsBif::Delete, 2) => ets::ets_delete_2(process, x),
        (EtsBif::Info, 2) if x[1] == Term::atom(atoms::BINARY) => {
            // Port of erts/emulator/beam/erl_db.c (ets_info_2: BIF_TRAP1 ets_info_binary_trap).
            Err(VmError::TrapExport(crate::ExportTrap::new(
                ets_info_binary_export(),
                vec![x[0]],
            )))
        }
        _ => ets::ets_call(process, kind, x),
    }
}

pub(crate) extern "C" fn ets_member_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let x = bif_args::<2>(reg);
    let result = ets::ets_member_2(process, &x);
    finish(
        c_p,
        reg,
        i,
        || crate::bif_table::trap_export(crate::bif_table::BIF_ETS_MEMBER_2),
        result,
    )
}

ets_bif!(
    match_spec_test_3,
    MatchSpecTest,
    "erlang",
    "match_spec_test",
    3
);
ets_bif!(
    ets_lookup_binary_info_2,
    LookupBinaryInfo,
    "erts_internal",
    "ets_lookup_binary_info",
    2
);
ets_bif!(
    ets_raw_first_1,
    RawFirst,
    "erts_internal",
    "ets_raw_first",
    1
);
ets_bif!(ets_raw_next_2, RawNext, "erts_internal", "ets_raw_next", 2);
ets_bif!(
    ets_super_user_1,
    SuperUser,
    "erts_internal",
    "ets_super_user",
    1
);
ets_bif!(ets_new_2, New, "ets", "new", 2);
ets_bif!(ets_whereis_1, Whereis, "ets", "whereis", 1);
ets_bif!(ets_rename_2, Rename, "ets", "rename", 2);
ets_bif!(ets_info_1, Info, "ets", "info", 1);
ets_bif!(ets_info_2, Info, "ets", "info", 2);
ets_bif!(ets_delete_1, Delete, "ets", "delete", 1);
ets_bif!(ets_delete_2, Delete, "ets", "delete", 2);
ets_bif!(
    ets_internal_delete_all_2,
    InternalDeleteAll,
    "ets",
    "internal_delete_all",
    2
);
ets_bif!(ets_setopts_2, SetOpts, "ets", "setopts", 2);
ets_bif!(ets_take_2, Take, "ets", "take", 2);
ets_bif!(ets_slot_2, Slot, "ets", "slot", 2);
ets_bif!(ets_first_1, First, "ets", "first", 1);
ets_bif!(ets_first_lookup_1, FirstLookup, "ets", "first_lookup", 1);
ets_bif!(ets_last_1, Last, "ets", "last", 1);
ets_bif!(ets_last_lookup_1, LastLookup, "ets", "last_lookup", 1);
ets_bif!(ets_next_2, Next, "ets", "next", 2);
ets_bif!(ets_next_lookup_2, NextLookup, "ets", "next_lookup", 2);
ets_bif!(ets_prev_2, Prev, "ets", "prev", 2);
ets_bif!(ets_prev_lookup_2, PrevLookup, "ets", "prev_lookup", 2);
ets_bif!(ets_safe_fixtable_2, SafeFixtable, "ets", "safe_fixtable", 2);
ets_bif!(ets_delete_object_2, DeleteObject, "ets", "delete_object", 2);
ets_bif!(ets_give_away_3, GiveAway, "ets", "give_away", 3);
ets_bif!(ets_select_1, Select, "ets", "select", 1);
ets_bif!(ets_select_2, Select, "ets", "select", 2);
ets_bif!(ets_select_3, Select, "ets", "select", 3);
ets_bif!(
    ets_select_reverse_1,
    SelectReverse,
    "ets",
    "select_reverse",
    1
);
ets_bif!(
    ets_select_reverse_2,
    SelectReverse,
    "ets",
    "select_reverse",
    2
);
ets_bif!(
    ets_select_reverse_3,
    SelectReverse,
    "ets",
    "select_reverse",
    3
);
ets_bif!(ets_match_1, Match, "ets", "match", 1);
ets_bif!(ets_match_2, Match, "ets", "match", 2);
ets_bif!(ets_match_3, Match, "ets", "match", 3);
ets_bif!(ets_match_object_1, MatchObject, "ets", "match_object", 1);
ets_bif!(ets_match_object_2, MatchObject, "ets", "match_object", 2);
ets_bif!(ets_match_object_3, MatchObject, "ets", "match_object", 3);
ets_bif!(
    ets_match_spec_compile_1,
    MatchSpecCompile,
    "ets",
    "match_spec_compile",
    1
);
ets_bif!(
    ets_is_compiled_ms_1,
    IsCompiledMs,
    "ets",
    "is_compiled_ms",
    1
);
ets_bif!(
    ets_internal_request_all_0,
    InternalRequestAll,
    "ets",
    "internal_request_all",
    0
);
ets_bif!(
    ets_match_spec_run_r_3,
    MatchSpecRunR,
    "ets",
    "match_spec_run_r",
    3
);
ets_bif!(ets_select_count_2, SelectCount, "ets", "select_count", 2);
ets_bif!(
    ets_internal_select_delete_2,
    InternalSelectDelete,
    "ets",
    "internal_select_delete",
    2
);
ets_bif!(
    ets_select_replace_2,
    SelectReplace,
    "ets",
    "select_replace",
    2
);
ets_bif!(
    ets_lookup_element_3,
    LookupElement,
    "ets",
    "lookup_element",
    3
);
ets_bif!(
    ets_lookup_element_4,
    LookupElement,
    "ets",
    "lookup_element",
    4
);
ets_bif!(
    ets_update_element_3,
    UpdateElement,
    "ets",
    "update_element",
    3
);
ets_bif!(
    ets_update_element_4,
    UpdateElement,
    "ets",
    "update_element",
    4
);
ets_bif!(
    ets_update_counter_3,
    UpdateCounter,
    "ets",
    "update_counter",
    3
);
ets_bif!(
    ets_update_counter_4,
    UpdateCounter,
    "ets",
    "update_counter",
    4
);

type FreeState = TrapContext<Option<(arinsal_ets::DeletingTable, arinsal_ets::Garbage)>>;

arinsal_term::magic_payload!(FreeState => free_table_continue_destructor,);

/// The state binary of a trapped `ets:delete/1`: the storage still to release.
// Port of erts/emulator/beam/erl_db.c (ets_delete_1: the DbTable pointer packaged for the
// trap), OTP-29.1.1.
pub(crate) fn new_free_state(
    process: &mut Process,
    deleting: arinsal_ets::DeletingTable,
    garbage: arinsal_ets::Garbage,
) -> Result<Term, VmError> {
    let owner = MagicBin::with_erts_payload_size_and_refn(
        TrapContext::new(Some((deleting, garbage))),
        ERTS_FREE_STATE_SIZE,
        arinsal_sched::unique::next_ref_words(),
    );
    let mut heap = ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .magic_ref(owner)
        .map_err(|_| VmError::Freason(arinsal_term::exc::EXC_SYSTEM_LIMIT))
}

const ERTS_FREE_STATE_SIZE: usize = 64;

/// `ets:delete_trap/1`, the hidden export `ets:delete/1` traps to.
// Port of erts/emulator/beam/erl_db.c (ets_delete_trap, free_table_continue), OTP-29.1.1.
pub(crate) extern "C" fn ets_delete_trap_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [state] = bif_args::<1>(reg);
    let initial = process.heap.abi.fcalls.max(0) as isize;
    let mut reds = initial;
    let step = state.with_magic_payload_mut::<FreeState, _>(|holder| {
        let (_, garbage) = holder.0.as_mut()?;
        if garbage.step(&mut reds) {
            holder.0.take().map(|(deleting, _)| (Some(deleting), true))
        } else {
            Some((None, false))
        }
    });
    match step.flatten() {
        None => crate::natives::bif::bif_badarg(c_p),
        Some((_, false)) => {
            ets::bump_direct(process, isize::MAX);
            let trap = VmError::TrapExport(crate::ExportTrap::new(
                ets_delete_trap_export(),
                vec![state],
            ));
            crate::natives::bif::bif_ret(c_p, i, Err(trap))
        }
        Some((Some(deleting), true)) => {
            arinsal_sched::erts_proc_sched_data(process, |_process, esdp| {
                arinsal_sched::RunCtx::with_current(esdp, |ctx| {
                    let owner = ctx.pid();
                    crate::natives::ets::finish_free_table(ctx, deleting, owner, 0);
                })
            })
            .flatten()
            .expect("ets_delete_trap runs on its scheduler");
            ets::bump_direct(process, initial - reds);
            crate::native_hooks::raw(Term::atom(atoms::TRUE))
        }
        Some((None, true)) => crate::natives::bif::bif_badarg(c_p),
    }
}

// `ets:select_trap/1` and `ets:count_trap/1`, the hidden exports a trapped traversal continues
// in. Port of erts/emulator/beam/erl_db.c (ets_select_trap_1, ets_select_count_1), OTP-29.1.1.
ets_bif!(ets_select_trap_1, Select, "ets", "select_trap", 1, || {
    ets_select_trap_export()
});
ets_bif!(
    ets_count_trap_1,
    SelectCount,
    "ets",
    "count_trap",
    1,
    ets_count_trap_export
);

/// `CONTEXT_REDS * 10` list cells per pass of `ets:reverse/3`.
const REVERSE_CELLS: i64 = 40_000;
const CONTEXT_REDS: i64 = 4_000;

/// `ets:reverse/3`: move the cells of the first list onto the second, then return
/// `{Result, Continuation}`; trap to itself every 40000 cells.
// Port of erts/emulator/beam/erl_db_tree.c (ets_select_reverse), OTP-29.1.1.
pub(crate) extern "C" fn ets_reverse_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [a1, a2, a3] = bif_args::<3>(reg);
    let mut heap = ProcessHeapHandle(&mut process.heap);
    if a1 == Term::NIL {
        return match TermBuilder::new(&mut heap).tuple(&[a2, a3]) {
            Ok(pair) => crate::native_hooks::raw(pair),
            Err(_) => crate::natives::bif::bif_system_limit(c_p),
        };
    }
    let mut max_iter = REVERSE_CELLS;
    let mut list = a1;
    let mut result = a2;
    // SAFETY: the lists are terms of the running process's live heap.
    while let Some((head, tail)) = unsafe { list.cons_ref() } {
        max_iter -= 1;
        if max_iter == 0 {
            ets::bump_direct(process, isize::MAX);
            let trap = VmError::TrapExport(crate::ExportTrap::new(
                crate::natives::ets::ets_reverse_export(),
                vec![list, result, a3],
            ));
            return crate::natives::bif::bif_ret(c_p, i, Err(trap));
        }
        let Ok(cell) = TermBuilder::new(&mut heap).cons(head, result) else {
            return crate::natives::bif::bif_system_limit(c_p);
        };
        result = cell;
        list = tail;
    }
    if list != Term::NIL {
        return crate::natives::bif::bif_badarg(c_p);
    }
    ets::bump_direct(process, (CONTEXT_REDS - max_iter / 10) as isize);
    let mut heap = ProcessHeapHandle(&mut process.heap);
    match TermBuilder::new(&mut heap).tuple(&[result, a3]) {
        Ok(pair) => crate::native_hooks::raw(pair),
        Err(_) => crate::natives::bif::bif_system_limit(c_p),
    }
}
